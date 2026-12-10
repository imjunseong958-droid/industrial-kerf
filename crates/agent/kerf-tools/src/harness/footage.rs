//! What `look` reads of footage, a media's or the sequence's as it plays: a media's index,
//! frames, contact sheets, and what is said, and the cache the program's are kept in.

use super::tools::LookInput;
use super::{
    inline_image, program, program_position, resolve_project_source_path, MAX_SHEET_FRAMES,
};
use crate::{engine_error, KerfMcpRouter, McpCode, McpError};
use kerf_engine::media::derivatives::{DerivativeCache, SourceIdentity};
use kerf_engine::render::still;
use kerf_lang::Clock;
use kerf_model::{
    catalog_digest, file_stamps_digest, Clip, Content, Media, MerkleHash, Project, ProjectMerkle,
    Time,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// Onsets a media index lists without a range.
const MAX_INDEX_ONSETS: usize = 100;
const SHEET_COLUMNS: usize = 4;
/// How many mixes of a program's sound (each up to 15 minutes, with its
/// transcript) the cache keeps besides the one in use; older revisions'
/// make way.
const KEPT_PROGRAM_SOUNDS: usize = 4;
/// How many captures of a program's frames the cache keeps besides the one
/// in use.
const KEPT_PROGRAM_FRAMES: usize = 32;
/// The categories of the catalog whose effects draw a picture where it is and at its size: a
/// grade, a blur, grain, a key, a burn-in. Any other may make it larger, as a stabilizer, a
/// reframe or a lens does.
const AT_ITS_SIZE: [&str; 10] = [
    "Color Correction",
    "Blur & Sharpen",
    "Channel",
    "Noise & Grain",
    "Stylize",
    "Text",
    "Keying",
    "Matte",
    "Time",
    "Utility",
];
/// Transitions that reveal each picture where it lands and at its size.
const REVEALS: [&str; 2] = ["crossfade", "kernel.transition"];

/// The cues of `transcript`, `offset` seconds later, on `clock`; with
/// `words`, each word's time too.
fn cues(transcript: &kerf_engine::Transcript, offset: f64, clock: &Clock, words: bool) -> Value {
    let at = |seconds: f64| print_seconds(clock, offset + seconds);
    json!(transcript
        .cues
        .iter()
        .map(|cue| {
            let mut value = json!({
                "from": at(cue.start),
                "to": at(cue.end),
                "text": cue.text.trim(),
            });
            if words {
                value["words"] = json!(cue
                    .words
                    .iter()
                    .map(|word| json!({
                        "from": at(word.start),
                        "to": at(word.end),
                        "text": word.text.trim(),
                    }))
                    .collect::<Vec<_>>());
            }
            value
        })
        .collect::<Vec<_>>())
}

/// What is said beside the stretches a transcript may have missed.
const UNHEARD_NOTE: &str = "These stretches sound like speech and the transcript has no words in them: \
    the transcriber may have left something out, as it does with a quiet voice beside a louder one. \
    It may also be music or another sound with a beat. Listen to them before trusting captions or cuts \
    made from this transcript.";

/// Where the sound of `file`, kept by the transcripts the project in `dir` has of it, reads as
/// speech with no words, within `from`–`to` seconds of it, as positions on `clock` `offset`
/// seconds later.
fn unheard(
    file: &std::path::Path,
    dir: &std::path::Path,
    (from, to): (f64, f64),
    offset: f64,
    clock: &Clock,
) -> Vec<Value> {
    kerf_engine::unheard_speech(&file.to_string_lossy(), &DerivativeCache::new(dir))
        .into_iter()
        .filter_map(|stretch| {
            let (start, end) = (stretch.start.max(from), stretch.end.min(to));
            (end - start >= 1.0).then(|| {
                json!({
                    "from": print_seconds(clock, offset + start),
                    "to": print_seconds(clock, offset + end),
                    "seconds": ((end - start) * 10.0).round() / 10.0,
                })
            })
        })
        .collect()
}

fn position(clock: &Clock, text: &str) -> Result<Time, McpError> {
    clock
        .position(text)
        .map_err(|error| McpError::new(McpCode::InvalidArguments, error))
}

/// `seconds` from the clock's origin, on the nearest frame.
fn print_seconds(clock: &Clock, seconds: f64) -> String {
    let time = Time::from_seconds(seconds).unwrap_or(Time::ZERO);
    clock.print_position(clock.rate.round(time))
}

impl KerfMcpRouter {
    pub(super) fn media_index(
        &self,
        project: &Project,
        media: &Media,
        input: &LookInput,
    ) -> Result<Value, McpError> {
        let clock = Clock::of_media(media);
        let mut uses = Vec::new();
        for sequence in &project.sequences {
            let at = Clock::of_sequence(sequence);
            for track in &sequence.tracks {
                for clip in &track.clips {
                    let Content::Media { media: id, .. } = &clip.content else {
                        continue;
                    };
                    if *id != media.id {
                        continue;
                    }
                    let (source_in, source_out) = clip.source_range().unwrap_or_default();
                    uses.push(json!({
                        "clip": clip.id.to_string(),
                        "sequence": sequence.id.to_string(),
                        "track": track.id.to_string(),
                        "at": at.print_position(clip.start),
                        "end": at.print_position(clip.end()),
                        "src": clock.print_position(source_in),
                        "out": clock.print_position(source_out),
                    }));
                }
            }
        }
        let path = resolve_project_source_path(&self.dir, &media.path);
        let mut result = json!({
            "media": media.id.to_string(),
            "path": media.path,
            "start": clock.print_position(Time::ZERO),
            "end": clock.print_position(media.duration),
            "uses": uses,
        });
        if let Some(takes) = self.takes(project, media) {
            if media.recipe.is_some() {
                result["recipe"] = json!(media.recipe);
            }
            result["takes"] = takes;
        }
        let index = kerf_engine::media_index(&path, &DerivativeCache::new(&self.dir), &self.cancel);
        let index_for_facts = index.as_ref().ok().cloned();
        match index {
            Ok(index) => {
                let at = |seconds: f64| print_seconds(&clock, seconds);
                result["cuts"] = json!(index.cuts.iter().map(|cut| at(*cut)).collect::<Vec<_>>());
                result["pauses"] = json!(index
                    .pauses
                    .iter()
                    .map(|(from, to)| json!({"from": at(*from), "to": at(*to)}))
                    .collect::<Vec<_>>());
                result["loudest"] = json!(index
                    .peaks
                    .iter()
                    .map(|peak| json!({"at": at(peak.at), "level": format!("{} dB", peak.level)}))
                    .collect::<Vec<_>>());
                if let Some(tempo) = &index.tempo {
                    result["tempo"] = json!({
                        "bpm": tempo.bpm,
                        "firstBeat": at(tempo.first),
                        "confidence": tempo.confidence,
                    });
                }
                let (from, to) = self.media_range(media, &clock, input)?;
                let onsets: Vec<String> = index
                    .onsets
                    .iter()
                    .filter(|onset| (from..to).contains(*onset))
                    .map(|onset| at(*onset))
                    .collect();
                let ranged = input.from.is_some() || input.to.is_some();
                if !ranged && onsets.len() > MAX_INDEX_ONSETS {
                    result["onsets"] = json!(onsets[..MAX_INDEX_ONSETS]);
                    result["moreOnsets"] = json!(format!(
                        "{} more; pass from and to for those in a range",
                        onsets.len() - MAX_INDEX_ONSETS
                    ));
                } else {
                    result["onsets"] = json!(onsets);
                }
                for (field, times) in [
                    ("beats", &index.beats),
                    ("kicks", &index.kicks),
                    ("snares", &index.snares),
                ] {
                    if !times.is_empty() {
                        let filtered: Vec<String> = times
                            .iter()
                            .filter(|t| (from..to).contains(*t))
                            .map(|t| at(*t))
                            .collect();
                        if !filtered.is_empty() {
                            if !ranged && filtered.len() > MAX_INDEX_ONSETS {
                                result[field] = json!(filtered[..MAX_INDEX_ONSETS]);
                            } else {
                                result[field] = json!(filtered);
                            }
                        }
                    }
                }
            }
            Err(error @ kerf_engine::EngineError::Cancelled) => return Err(engine_error(error)),
            // A media its steps make has no file until it is made, which is no fault of its line.
            Err(_) if (!media.steps.is_empty() || media.recipe.is_some()) && !path.is_file() => {
                result["analysis"] = json!(match kerf_engine::recipe::uncarried(media) {
                    Some(recipe) => format!(
                        "unavailable: `{}` is not made yet, and its steps are in the recipe file `{recipe}`: `edit` with `carry: [\"{}\"]` writes them under the media, and `make` then makes it",
                        media.path, media.id
                    ),
                    None => format!(
                        "unavailable: `{}` is not made yet; `produce` `make` makes it from its steps (`kerf make {}` where the person is asked)",
                        media.path, media.id
                    ),
                });
            }
            Err(error) => result["analysis"] = json!(format!("unavailable: {error}")),
        }
        if input.facts {
            let cache = DerivativeCache::new(&self.dir);
            let at = |seconds: f64| print_seconds(&clock, seconds);
            result["facts"] = match index_for_facts {
                Some(index) => crate::media_facts::sheet(&path, media, &index, &cache, &at),
                None => json!({"unmeasured": "its index could not be made"}),
            };
        }
        if input.transcript {
            result["transcript"] = self.transcript(&path, media, &clock, input)?;
            let (from, to) = self.media_range(media, &clock, input)?;
            let unheard = unheard(&path, &self.dir, (from, to), 0.0, &clock);
            if !unheard.is_empty() {
                result["unheard"] = json!(unheard);
                result["unheardNote"] = json!(UNHEARD_NOTE);
            }
        }
        Ok(result)
    }

    /// `from`–`to` of `media` in seconds, all of it by default.
    fn media_range(
        &self,
        media: &Media,
        clock: &Clock,
        input: &LookInput,
    ) -> Result<(f64, f64), McpError> {
        let from = match &input.from {
            Some(text) => position(clock, text)?,
            None => Time::ZERO,
        };
        let to = match &input.to {
            Some(text) => position(clock, text)?.min(media.duration),
            None => media.duration,
        };
        if from.is_negative() || to <= from {
            return Err(McpError::new(
                McpCode::InvalidArguments,
                format!("choose a range inside media `{}`", media.id),
            ));
        }
        Ok((from.seconds(), to.seconds()))
    }

    /// A contact sheet of `media`: `input.sheet` frames spread over its
    /// range, from its proxy when one is made and wide enough.
    pub(super) fn source_sheet(
        &self,
        media: &Media,
        input: &LookInput,
        width: u32,
    ) -> Result<Value, McpError> {
        if media.video.is_none() {
            return Err(McpError::new(
                McpCode::NoVideo,
                format!("media `{}` has no picture", media.id),
            ));
        }
        let clock = Clock::of_media(media);
        let (from, to) = self.media_range(media, &clock, input)?;
        let count = input.sheet.unwrap_or(MAX_SHEET_FRAMES);
        let times: Vec<f64> = (0..count)
            .map(|index| {
                let time =
                    Time::from_seconds(from + (to - from) * (index as f64 + 0.5) / count as f64)
                        .unwrap_or(Time::ZERO);
                media.rate.round(time).seconds()
            })
            .collect();
        let grabbed = kerf_engine::cached_exact_frames(
            &self.viewable(media, width).to_string_lossy(),
            &DerivativeCache::new(&self.dir),
            &times,
            width,
        )
        .map_err(engine_error)?;
        let paths: Vec<String> = grabbed
            .frames
            .iter()
            .map(|frame| frame.path.clone())
            .collect();
        let labels: Vec<String> = times
            .iter()
            .map(|time| print_seconds(&clock, *time))
            .collect();
        // Each frame with its time on it. The frames are kept by what they are of; the sheet
        // beside them by what it says on them.
        let sheet = Path::new(&paths[0]).with_file_name("sheet-timed.jpg");
        if !sheet.is_file() {
            kerf_engine::create_labelled_contact_sheet(
                &paths,
                &sheet,
                SHEET_COLUMNS.min(count),
                &labels,
                &sheet_font(),
            )
            .map_err(engine_error)?;
        }
        let mut result = json!({
            "media": media.id.to_string(),
            "frames": labels,
            "path": sheet,
        });
        inline_image(&mut result)?;
        Ok(result)
    }

    /// A contact sheet of the sequence: `input.sheet` program frames spread
    /// over its range.
    pub(super) fn program_sheet(
        &self,
        project: &Project,
        revision: u64,
        input: &LookInput,
        width: u32,
        pass: kerf_compose::Pass,
    ) -> Result<Value, McpError> {
        let sequence = program(project, input.sequence.as_deref())?;
        let clock = Clock::of_sequence(sequence);
        let duration = sequence.duration();
        let from = match &input.from {
            Some(text) => program_position(project, sequence, text)?,
            None => Time::ZERO,
        };
        let to = match &input.to {
            Some(text) => program_position(project, sequence, text)?.min(duration),
            None => duration,
        };
        if from.is_negative() || to <= from {
            return Err(McpError::new(
                McpCode::InvalidArguments,
                format!("choose a range inside sequence `{}`", sequence.id),
            ));
        }
        let count = input.sheet.unwrap_or(MAX_SHEET_FRAMES);
        let span = (to - from).seconds();
        let mut times: Vec<Time> = (0..count)
            .map(|index| {
                let offset = Time::from_seconds(span * (index as f64 + 0.5) / count as f64)
                    .unwrap_or(Time::ZERO);
                sequence
                    .rate
                    .round(from + offset)
                    .min(duration - sequence.rate.frame_duration())
            })
            .collect();
        times.dedup();
        let catalog = self.catalog();
        let mut resolved = project.clone();
        kerf_runtime::resolve_media_paths_with_catalog(&mut resolved, &catalog, &self.dir);
        let capture = self.capture_frames_pass(
            &resolved,
            sequence.id.as_str(),
            &times,
            width,
            Some(SHEET_COLUMNS.min(times.len())),
            pass,
        )?;
        let mut result = json!({
            "sequence": sequence.id.to_string(),
            "revision": revision,
            "frames": times.iter().map(|time| clock.print_position(*time)).collect::<Vec<_>>(),
            "path": capture.sheet,
        });
        if pass != kerf_compose::Pass::Picture {
            result["pass"] = json!(pass.name());
        }
        inline_image(&mut result)?;
        Ok(result)
    }

    /// The file to take frames of `media` from at `width`: its proxy when
    /// one is made and wide enough, or else the media itself.
    fn viewable(&self, media: &Media, width: u32) -> PathBuf {
        let path = resolve_project_source_path(&self.dir, &media.path);
        if width > kerf_engine::PROXY_WIDTH {
            return path;
        }
        kerf_engine::cached_proxy(&path, &DerivativeCache::new(&self.dir)).unwrap_or(path)
    }

    /// `project`, whose media paths are resolved, with each media read from its proxy for
    /// `sequence`'s frames at `times`, at most `width` wide, where the proxy shows them as the
    /// media does: at each of `times`, every clip of it drawn then is no larger on such a
    /// frame than the proxy, and nothing makes it larger. Its effects draw it at its size
    /// ([`AT_ITS_SIZE`]), a transition over it is one of Kerf's own ([`REVEALS`]), and it is
    /// neither in depth nor in a sequence nested in this one. A frame of the original is mostly
    /// the keyframe before it decoded on to it, which for 4K HEVC can be seconds; a proxy's
    /// keyframes are close.
    pub(super) fn with_proxies(
        &self,
        project: &Project,
        sequence: &str,
        times: &[Time],
        width: u32,
    ) -> Project {
        let cache = DerivativeCache::new(&self.dir);
        let mut proxies: HashMap<&str, (PathBuf, &Media)> = project
            .media
            .iter()
            .filter(|media| media.video.is_some())
            .filter_map(|media| {
                let proxy = kerf_engine::cached_proxy(Path::new(&media.path), &cache)?;
                Some((media.id.as_str(), (proxy, media)))
            })
            .collect();
        let mut proxied = project.clone();
        let Some(drawn) = project.sequence(sequence).filter(|_| !proxies.is_empty()) else {
            return proxied;
        };
        let catalog = self.catalog();
        let Ok(compositor) = kerf_compose::Compositor::new(
            project,
            &catalog,
            &kerf_compose::ComposeOptions {
                sequence: Some(sequence.to_owned()),
                accel: kerf_compose::Accel::Never,
                ..kerf_compose::ComposeOptions::default()
            },
        ) else {
            return proxied;
        };
        // The frame as it is taken: the canvas, brought down to `width` when wider.
        let canvas = compositor.size();
        let across = f64::from(width.min(canvas.0));
        let frame = (
            across,
            across * f64::from(canvas.1) / f64::from(canvas.0.max(1)),
        );
        let rate = drawn.rate;
        let clips: HashMap<&str, &Clip> = drawn
            .tracks
            .iter()
            .flat_map(|track| &track.clips)
            .map(|clip| (clip.id.as_str(), clip))
            .collect();
        let mut original = HashSet::new();
        for &at in times {
            // What is drawn then, past a clip's ends where a transition draws it.
            for id in compositor.showing(at) {
                match clips.get(id.as_str()).map(|clip| &clip.content) {
                    Some(Content::Media { media, .. }) => {
                        let Some((_, of)) = proxies.get(media.as_str()) else {
                            continue;
                        };
                        let shown = compositor.lands(&id, at);
                        if !shown.is_ok_and(|landing| within_proxy(&landing, of, frame)) {
                            original.insert(media.to_string());
                        }
                    }
                    Some(Content::Sequence { sequence, .. }) => {
                        nested_media(project, sequence.as_str(), &mut original);
                    }
                    _ => {}
                }
            }
            for track in &drawn.tracks {
                let mixes = track
                    .transitions
                    .iter()
                    .filter(|transition| !REVEALS.contains(&transition.fx.as_str()));
                for transition in mixes {
                    let Some(from) = track.clip(transition.from.as_str()) else {
                        continue;
                    };
                    let (before, after) = transition.split_at_cut(rate);
                    let cut = from.end();
                    if cut - before <= at && at < cut + after {
                        for clip in [&transition.from, &transition.to] {
                            if let Some(Content::Media { media, .. }) =
                                track.clip(clip.as_str()).map(|clip| &clip.content)
                            {
                                original.insert(media.to_string());
                            }
                        }
                    }
                }
            }
        }
        proxies.retain(|id, _| !original.contains(*id));
        for media in &mut proxied.media {
            if let Some((proxy, _)) = proxies.get(media.id.as_str()) {
                media.path = proxy.to_string_lossy().into_owned();
            }
        }
        proxied
    }

    fn transcript(
        &self,
        path: &std::path::Path,
        media: &Media,
        clock: &Clock,
        input: &LookInput,
    ) -> Result<Value, McpError> {
        if media.audio.is_none() {
            return Err(McpError::new(
                McpCode::NoAudio,
                format!("media `{}` has no audio", media.id),
            ));
        }
        let from = match &input.from {
            Some(text) => position(clock, text)?,
            None => Time::ZERO,
        };
        let to = match &input.to {
            Some(text) => position(clock, text)?,
            None => media.duration,
        };
        let (from, to) = (from.seconds(), to.seconds().min(media.duration.seconds()));
        if to - from > kerf_engine::MAX_TRANSCRIPTION_RANGE_SECONDS + 1e-9 {
            return Err(McpError::new(
                McpCode::InvalidArguments,
                "a transcript covers at most 15 minutes; choose a range with from and to",
            ));
        }
        let range = kerf_engine::TimeRange::new(from, to)
            .map_err(|error| McpError::new(McpCode::InvalidArguments, error.to_string()))?;
        let result = kerf_engine::transcribe_cached(
            &path.to_string_lossy(),
            &DerivativeCache::new(&self.dir),
            &kerf_engine::TranscriptionOptions::new(range),
            &self.cancel,
            |_| {},
        )
        .map_err(engine_error)?;
        Ok(cues(&result.transcript, 0.0, clock, input.words))
    }

    /// What the sequence says from `from` to `to`, as it plays: its sound
    /// is mixed, with no picture drawn, and transcribed. Times are sequence
    /// positions.
    pub(super) fn program_transcript(
        &self,
        project: &Project,
        revision: u64,
        input: &LookInput,
    ) -> Result<Value, McpError> {
        let sequence = program(project, input.sequence.as_deref())?;
        let clock = Clock::of_sequence(sequence);
        let duration = sequence.duration();
        let from = match &input.from {
            Some(text) => program_position(project, sequence, text)?,
            None => Time::ZERO,
        };
        let to = match &input.to {
            Some(text) => program_position(project, sequence, text)?.min(duration),
            None => duration,
        };
        if from.is_negative() || to <= from {
            return Err(McpError::new(
                McpCode::InvalidArguments,
                format!("choose a range inside sequence `{}`", sequence.id),
            ));
        }
        if (to - from).seconds() > kerf_engine::MAX_TRANSCRIPTION_RANGE_SECONDS + 1e-9 {
            return Err(McpError::new(
                McpCode::InvalidArguments,
                "a transcript covers at most 15 minutes; choose a range with from and to",
            ));
        }
        let catalog = self.catalog();
        let mut resolved = project.clone();
        kerf_runtime::resolve_media_paths_with_catalog(&mut resolved, &catalog, &self.dir);
        kerf_runtime::use_proxies(&mut resolved, &self.dir);
        let entry = self.program_entry(
            &resolved,
            sequence.id.as_str(),
            "program-sound",
            // What mixes the sound, and its version: another mixer is another sound.
            &json!({
                "from": from.flicks(),
                "to": to.flicks(),
                "mixer": kerf_engine::render::sound_mixer(),
            }),
        )?;
        let sound = entry.path("sound.wav");
        if !entry.is_complete(&["sound.wav"]) {
            kerf_engine::render::render_sound_with_catalog(
                &resolved,
                &catalog,
                Some(sequence.id.as_str()),
                Some((from, to)),
                kerf_engine::TRANSCRIPTION_SAMPLE_RATE,
                &sound,
                &self.cancel,
            )
            .map_err(engine_error)?;
            entry.mark_complete(&["sound.wav"]).map_err(engine_error)?;
        }
        // A program's sound is mixed for each revision listened to.
        if let Err(error) = DerivativeCache::new(&self.dir).keep_newest(&entry, KEPT_PROGRAM_SOUNDS)
        {
            log::warn!("older program sounds were not cleared from the cache: {error}");
        }
        let range = kerf_engine::TimeRange::new(0.0, (to - from).seconds())
            .map_err(|error| McpError::new(McpCode::InvalidArguments, error.to_string()))?;
        let result = kerf_engine::transcribe_cached(
            &sound.to_string_lossy(),
            &DerivativeCache::new(&self.dir),
            &kerf_engine::TranscriptionOptions::new(range),
            &self.cancel,
            |_| {},
        )
        .map_err(engine_error)?;
        let mut heard = json!({
            "sequence": sequence.id.to_string(),
            "revision": revision,
            "from": clock.print_position(from),
            "to": clock.print_position(to),
            "transcript": cues(&result.transcript, from.seconds(), &clock, input.words),
        });
        let unheard = unheard(
            &sound,
            &self.dir,
            (0.0, (to - from).seconds()),
            from.seconds(),
            &clock,
        );
        if !unheard.is_empty() {
            heard["unheard"] = json!(unheard);
            heard["unheardNote"] = json!(UNHEARD_NOTE);
        }
        Ok(heard)
    }

    /// A cache entry for what `sequence` of `project`, whose media paths
    /// are resolved, renders to; refused when it cannot be rendered. Keyed by
    /// the sequence's Merkle-DAG root and catalog digest so edits outside this
    /// sequence hit the cache without re-serializing the project.
    pub(super) fn program_entry(
        &self,
        project: &Project,
        sequence: &str,
        kind: &str,
        options: &Value,
    ) -> Result<kerf_engine::media::derivatives::CacheEntry, McpError> {
        let catalog = self.catalog();
        kerf_engine::render::renderable_with_catalog(project, &catalog, Some(sequence))
            .map_err(|error| McpError::new(McpCode::Unrenderable, error.to_string()))?;
        let merkle = ProjectMerkle::compute(project);
        let seq_hash = merkle
            .sequence(sequence)
            .map_or(merkle.root, |seq| seq.root)
            .to_hex();
        let cat_hash = catalog_digest(&catalog).to_hex();
        let identities = kerf_qc::qc::used_media(project)
            .map(|media| {
                SourceIdentity::from_path(std::path::Path::new(&media.path)).map_err(|error| {
                    McpError::new(
                        McpCode::MediaUnavailable,
                        format!("media `{}` cannot be read: {error}", media.id),
                    )
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut options = options.clone();
        options["sequence"] = json!(sequence);
        let files_hash = file_stamps_digest(project, &catalog).to_hex();
        let key_doc = json!({
            "seqMerkle": seq_hash,
            "catalog": cat_hash,
            "files": files_hash,
        });
        DerivativeCache::new(&self.dir)
            .project_entry(&key_doc, &identities, kind, &options)
            .map_err(engine_error)
    }

    pub(super) fn source_frames(
        &self,
        media: &Media,
        at: &[String],
        width: u32,
    ) -> Result<Value, McpError> {
        if media.video.is_none() {
            return Err(McpError::new(
                McpCode::NoVideo,
                format!("media `{}` has no picture", media.id),
            ));
        }
        let clock = Clock::of_media(media);
        let times = at
            .iter()
            .map(|text| {
                let time = position(&clock, text)?;
                if time.is_negative() || time >= media.duration {
                    return Err(McpError::new(
                        McpCode::InvalidArguments,
                        format!("`{text}` is outside media `{}`", media.id),
                    ));
                }
                Ok(time.seconds())
            })
            .collect::<Result<Vec<_>, _>>()?;
        let grabbed = kerf_engine::cached_exact_frames(
            &self.viewable(media, width).to_string_lossy(),
            &DerivativeCache::new(&self.dir),
            &times,
            width,
        )
        .map_err(engine_error)?;
        let mut frames = Vec::new();
        for (text, frame) in at.iter().zip(grabbed.frames) {
            let mut value = json!({"at": text, "path": frame.path});
            inline_image(&mut value)?;
            frames.push(value);
        }
        Ok(json!({"media": media.id.to_string(), "frames": frames}))
    }

    pub(super) fn program_frames(
        &self,
        project: &Project,
        sequence: Option<&str>,
        revision: u64,
        at: &[String],
        width: u32,
        pass: kerf_compose::Pass,
    ) -> Result<Value, McpError> {
        let sequence = program(project, sequence)?;
        let duration = sequence.duration();
        let times = at
            .iter()
            .map(|text| {
                let time = program_position(project, sequence, text)?;
                if time.is_negative() || time >= duration {
                    return Err(McpError::new(
                        McpCode::InvalidArguments,
                        format!(
                            "`{text}` is outside sequence `{}`{}",
                            sequence.id,
                            self.any_pending("proposal")
                        ),
                    ));
                }
                Ok(time)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let catalog = self.catalog();
        let mut resolved = project.clone();
        kerf_runtime::resolve_media_paths_with_catalog(&mut resolved, &catalog, &self.dir);
        let capture =
            self.capture_frames_pass(&resolved, sequence.id.as_str(), &times, width, None, pass)?;
        let mut frames = Vec::new();
        for (text, path) in at.iter().zip(capture.frames) {
            let mut value = json!({"at": text, "path": path});
            inline_image(&mut value)?;
            frames.push(value);
        }
        let mut result =
            json!({"sequence": sequence.id.to_string(), "revision": revision, "frames": frames});
        if pass != kerf_compose::Pass::Picture {
            result["pass"] = json!(pass.name());
        }
        Ok(result)
    }

    /// Render the program at each of `times` at full size and quality and
    /// take its frame there, at most `width` wide; with `columns`, also a
    /// contact sheet of them. `project` has its media paths resolved.
    /// Results are cached by document, media identity, and options.
    pub(super) fn capture_frames(
        &self,
        project: &Project,
        sequence: &str,
        times: &[Time],
        width: u32,
        columns: Option<usize>,
    ) -> Result<Capture, McpError> {
        self.capture_frames_pass(
            project,
            sequence,
            times,
            width,
            columns,
            kerf_compose::Pass::Picture,
        )
    }

    /// Same as [`Self::capture_frames`] for any render [`kerf_compose::Pass`]
    /// (`picture`, `clay`, `depth`, `relative`, `normals`, `motion`, or `ids`).
    pub(super) fn capture_frames_pass(
        &self,
        project: &Project,
        sequence: &str,
        times: &[Time],
        width: u32,
        columns: Option<usize>,
        pass: kerf_compose::Pass,
    ) -> Result<Capture, McpError> {
        let mut options = json!({
            "times": times.iter().map(|time| time.flicks()).collect::<Vec<_>>(),
            "maxWidth": width,
            "columns": columns,
        });
        if pass != kerf_compose::Pass::Picture {
            options["pass"] = json!(pass.name());
        }
        let entry = self.program_entry(project, sequence, "program-frames", &options)?;
        let sequence = program(project, Some(sequence))?;
        let names: Vec<String> = (0..times.len())
            .map(kerf_engine::media::probe::frame_file_name)
            .collect();
        let mut required: Vec<&str> = names.iter().map(String::as_str).collect();
        if columns.is_some() {
            required.push("sheet.jpg");
        }
        if !entry.is_complete(&required) && !times.is_empty() {
            // 1. Key each preview frame by the sequence's Merkle-DAG root, catalog digest,
            //    external file stamps (media + meshes + LUTs), timestamp, preview width, and pass
            //    so repeated iterative edits (where `before` matches the previous edit's `after`)
            //    hit in O(1).
            let catalog = self.catalog();
            let merkle = ProjectMerkle::compute(project);
            let seq_hash = merkle
                .sequence(sequence.id.as_str())
                .map_or(merkle.root, |seq| seq.root);
            let cat_hash = catalog_digest(&catalog);
            let files_stamp = file_stamps_digest(project, &catalog);
            let pass_name = pass.name();

            let mut unique: Vec<Time> = times.to_vec();
            unique.sort_unstable();
            unique.dedup();

            let mut frames_by_time: HashMap<i64, Arc<PreviewRgb>> =
                HashMap::with_capacity(unique.len());
            let mut missing: Vec<Time> = Vec::new();
            for &at in &unique {
                let key = PreviewFrameKey {
                    seq_hash,
                    cat_hash,
                    files_stamp,
                    flicks: at.flicks(),
                    width,
                    pass: pass_name,
                };
                if let Some(hit) = preview_frame_get(&key) {
                    frames_by_time.insert(at.flicks(), hit);
                } else {
                    missing.push(at);
                }
            }

            // 2. Render only cache-missing timestamps directly at proxy scale (e.g. 0.25x for
            //    480px at 1080p -> 480x270 < SMALLEST_PIXELS, skipping GPU warmup and shading 16x
            //    fewer pixels) using a cached CompiledWorldsheet and process-shared DecoderPool.
            if !missing.is_empty() {
                let compositor = if pass == kerf_compose::Pass::Picture {
                    still::drawer_settled_with_catalog(
                        project,
                        &catalog,
                        Some(sequence.id.as_str()),
                    )
                    .map_err(engine_error)?
                } else {
                    let plan = kerf_compose::CompiledWorldsheet::compile_cached(
                        project,
                        &catalog,
                        Some(sequence.id.as_str()),
                    )
                    .map_err(|error| McpError::new(McpCode::HandlerFailed, error.to_string()))?;
                    kerf_compose::Compositor::from_worldsheet(
                        &plan,
                        &kerf_compose::ComposeOptions {
                            sequence: Some(sequence.id.to_string()),
                            pass,
                            captions: false,
                            hard_edges: true,
                            keep_frames: true,
                            frame_folder: kerf_compose::default_frame_folder(),
                            accel: kerf_compose::Accel::Settled,
                            ..Default::default()
                        },
                    )
                    .map_err(|error| McpError::new(McpCode::HandlerFailed, error.to_string()))?
                };
                let (canvas_w, _) = compositor.size();
                let scale = if width > 0 && canvas_w > width {
                    (f64::from(width) / f64::from(canvas_w)).clamp(1.0 / 16.0, 1.0)
                } else {
                    1.0
                };
                for at in missing {
                    let drawn = compositor.frame(at, scale);
                    let rgb = Arc::new(rgba_frame_to_rgb(&drawn));
                    let key = PreviewFrameKey {
                        seq_hash,
                        cat_hash,
                        files_stamp,
                        flicks: at.flicks(),
                        width,
                        pass: pass_name,
                    };
                    preview_frame_put(key, Arc::clone(&rgb));
                    frames_by_time.insert(at.flicks(), rgb);
                }
            }

            // 3. Encode each frame JPEG and optional labelled contact sheet 100% in-process
            //    (zero external `ffmpeg` subprocesses).
            let mut ordered: Vec<Arc<PreviewRgb>> = Vec::with_capacity(times.len());
            for (index, &at) in times.iter().enumerate() {
                let rgb = frames_by_time.get(&at.flicks()).ok_or_else(|| {
                    McpError::new(McpCode::HandlerFailed, "missing rendered preview frame")
                })?;
                write_rgb_jpeg(&entry.path(&names[index]), rgb)?;
                ordered.push(Arc::clone(rgb));
            }
            if let Some(columns) = columns {
                let clock = Clock::of_sequence(sequence);
                let labels: Vec<String> = times
                    .iter()
                    .map(|time| clock.print_position(*time))
                    .collect();
                let sheet = build_labelled_sheet(&ordered, columns.min(times.len()), &labels);
                write_rgb_jpeg(&entry.path("sheet.jpg"), &sheet)?;
            }
            entry.mark_complete(&required).map_err(engine_error)?;
        }
        // Every edit's preview captures two revisions.
        if let Err(error) = DerivativeCache::new(&self.dir).keep_newest(&entry, KEPT_PROGRAM_FRAMES)
        {
            log::warn!("older program frames were not cleared from the cache: {error}");
        }
        Ok(Capture {
            frames: names
                .iter()
                .map(|name| entry.path(name).to_string_lossy().into_owned())
                .collect(),
            sheet: columns.map(|_| entry.path("sheet.jpg").to_string_lossy().into_owned()),
        })
    }
}

/// Frames of the program, and their contact sheet when one was asked for.
pub(super) struct Capture {
    pub(super) frames: Vec<String>,
    pub(super) sheet: Option<String>,
}

/// Whether the picture of `media`, put down as `landing` says on a frame of `frame` pixels,
/// is no larger across or down than its proxy, which is [`kerf_engine::PROXY_WIDTH`] wide in
/// the media's shape, and has only effects that draw it at its size.
fn within_proxy(landing: &kerf_compose::Landing, media: &Media, frame: (f64, f64)) -> bool {
    let at_its_size = landing.effects.iter().all(|id| {
        kerf_model::Catalog::bundled()
            .fx(id)
            .is_some_and(|fx| AT_ITS_SIZE.contains(&fx.category.as_str()))
    });
    let Some(video) = media.video.filter(|_| at_its_size) else {
        return false;
    };
    // An edge of the picture on the frame, in its pixels.
    let corner = landing.on_frame([0.0, 0.0]);
    let edge = |to: [f64; 2]| {
        let to = landing.on_frame(to);
        ((to[0] - corner[0]) * frame.0).hypot((to[1] - corner[1]) * frame.1)
    };
    let proxy = f64::from(kerf_engine::PROXY_WIDTH);
    let tall = proxy * f64::from(video.height) / f64::from(video.width.max(1));
    // A proxy's height is made even: as much as a pixel either way.
    edge([1.0, 0.0]) <= proxy + 1.0 && edge([0.0, 1.0]) <= tall + 1.0
}

/// Add the media of every clip in `sequence` of `project`, and in the sequences it nests, to
/// `media`.
fn nested_media(project: &Project, sequence: &str, media: &mut HashSet<String>) {
    let mut seen = HashSet::new();
    let mut open = vec![sequence.to_owned()];
    while let Some(id) = open.pop() {
        let Some(nested) = project.sequence(&id).filter(|_| seen.insert(id.clone())) else {
            continue;
        };
        for clip in nested.tracks.iter().flat_map(|track| &track.clips) {
            match &clip.content {
                Content::Media { media: of, .. } => {
                    media.insert(of.to_string());
                }
                Content::Sequence { sequence, .. } => open.push(sequence.to_string()),
                Content::Generator { .. } | Content::Caption { .. } => {}
            }
        }
    }
}

/// The font file a sheet's times are drawn in: Kerf's own Inter, written out once where
/// ffmpeg can read it.
fn sheet_font() -> PathBuf {
    static FONT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    FONT.get_or_init(|| {
        let font = kerf_text::fonts::INTER_MEDIUM;
        let path = std::env::temp_dir().join(format!("kerf-inter-medium-{}.ttf", font.len()));
        if fs::metadata(&path).map_or(true, |found| found.len() != font.len() as u64) {
            // Beside it first, so that no reader finds half a font.
            let partial = path.with_extension(format!("{}.part", std::process::id()));
            if fs::write(&partial, font).is_ok() && fs::rename(&partial, &path).is_err() {
                // Only tidying: the next start writes the font again.
                let _ = fs::remove_file(&partial);
            }
        }
        path
    })
    .clone()
}

/// Compact RGB8 preview frame kept in the process-wide Merkle-keyed preview frame LRU.
struct PreviewRgb {
    width: u32,
    height: u32,
    rgb: Vec<u8>,
}

#[derive(Clone, PartialEq, Eq)]
struct PreviewFrameKey {
    seq_hash: MerkleHash,
    cat_hash: MerkleHash,
    files_stamp: MerkleHash,
    flicks: i64,
    width: u32,
    pass: &'static str,
}

const PREVIEW_FRAME_CACHE_CAP: usize = 128;

type PreviewCacheEntry = (PreviewFrameKey, Arc<PreviewRgb>);

fn preview_frame_cache() -> &'static Mutex<VecDeque<PreviewCacheEntry>> {
    static CACHE: OnceLock<Mutex<VecDeque<PreviewCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(VecDeque::with_capacity(PREVIEW_FRAME_CACHE_CAP)))
}

static PREVIEW_FRAME_CACHE_HITS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static PREVIEW_FRAME_CACHE_MISSES: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Return cumulative `(hits, misses)` for the process-wide Merkle-keyed preview frame LRU.
pub(crate) fn preview_frame_cache_stats() -> (u64, u64) {
    (
        PREVIEW_FRAME_CACHE_HITS.load(std::sync::atomic::Ordering::Relaxed),
        PREVIEW_FRAME_CACHE_MISSES.load(std::sync::atomic::Ordering::Relaxed),
    )
}

fn preview_frame_get(key: &PreviewFrameKey) -> Option<Arc<PreviewRgb>> {
    let mut guard = preview_frame_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(pos) = guard.iter().position(|(k, _)| k == key) else {
        PREVIEW_FRAME_CACHE_MISSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return None;
    };
    let entry = guard.remove(pos)?;
    let hit = Arc::clone(&entry.1);
    guard.push_back(entry);
    PREVIEW_FRAME_CACHE_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Some(hit)
}

fn preview_frame_put(key: PreviewFrameKey, frame: Arc<PreviewRgb>) {
    let mut guard = preview_frame_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(pos) = guard.iter().position(|(k, _)| k == &key) {
        guard.remove(pos);
    }
    if guard.len() >= PREVIEW_FRAME_CACHE_CAP {
        guard.pop_front();
    }
    guard.push_back((key, frame));
}

fn rgba_frame_to_rgb(frame: &still::Frame) -> PreviewRgb {
    let pixels = (frame.width as usize).saturating_mul(frame.height as usize);
    let mut rgb = Vec::with_capacity(pixels * 3);
    for px in frame.rgba.as_chunks::<4>().0.iter().take(pixels) {
        rgb.push(px[0]);
        rgb.push(px[1]);
        rgb.push(px[2]);
    }
    rgb.resize(pixels * 3, 0);
    PreviewRgb {
        width: frame.width,
        height: frame.height,
        rgb,
    }
}

fn write_rgb_jpeg(path: &Path, frame: &PreviewRgb) -> Result<(), McpError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| McpError::new(McpCode::HandlerFailed, error.to_string()))?;
    }
    let file = fs::File::create(path)
        .map_err(|error| McpError::new(McpCode::HandlerFailed, error.to_string()))?;
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(BufWriter::new(file), 82);
    encoder
        .encode(
            &frame.rgb,
            frame.width,
            frame.height,
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|error| McpError::new(McpCode::HandlerFailed, error.to_string()))
}

/// Composite `frames` into a `columns × rows` contact sheet RGB8 buffer with crisp high-contrast
/// bottom-left timestamp badges, entirely in-process (zero `ffmpeg` subprocesses).
fn build_labelled_sheet(
    frames: &[Arc<PreviewRgb>],
    columns: usize,
    labels: &[String],
) -> PreviewRgb {
    let cols = columns.max(1);
    let rows = frames.len().div_ceil(cols).max(1);
    let tile_w = frames.iter().map(|f| f.width).max().unwrap_or(1).max(1);
    let tile_h = frames.iter().map(|f| f.height).max().unwrap_or(1).max(1);
    let sheet_w = tile_w * cols as u32;
    let sheet_h = tile_h * rows as u32;
    let mut rgb = vec![0u8; (sheet_w as usize) * (sheet_h as usize) * 3];

    for (idx, frame) in frames.iter().enumerate() {
        let col = (idx % cols) as u32;
        let row = (idx / cols) as u32;
        let ox = col * tile_w;
        let oy = row * tile_h;
        let copy_w = frame.width.min(tile_w) as usize;
        let copy_h = frame.height.min(tile_h) as usize;
        for y in 0..copy_h {
            let src = y * (frame.width as usize) * 3;
            let dst = ((oy as usize + y) * (sheet_w as usize) + ox as usize) * 3;
            rgb[dst..dst + copy_w * 3].copy_from_slice(&frame.rgb[src..src + copy_w * 3]);
        }
        if let Some(label) = labels.get(idx) {
            draw_timestamp_badge(
                &mut rgb,
                (sheet_w, sheet_h),
                (ox, oy),
                (tile_w, tile_h),
                label,
            );
        }
    }

    PreviewRgb {
        width: sheet_w,
        height: sheet_h,
        rgb,
    }
}

/// Draw a semi-transparent dark pill and crisp 5×7 bitmap timestamp in the bottom-left corner
/// of a contact sheet tile.
fn draw_timestamp_badge(
    rgb: &mut [u8],
    (sheet_w, sheet_h): (u32, u32),
    (ox, oy): (u32, u32),
    (tile_w, tile_h): (u32, u32),
    label: &str,
) {
    let scale: u32 = if tile_w >= 320 { 2 } else { 1 };
    let glyph_w = 5 * scale;
    let glyph_h = 7 * scale;
    let advance = 6 * scale;
    let pad_x = 4 * scale;
    let pad_y = 3 * scale;
    let text_w = (label.len() as u32).saturating_mul(advance);
    let box_w = (text_w + pad_x * 2).min(tile_w);
    let box_h = (glyph_h + pad_y * 2).min(tile_h);
    let margin = (4 * scale).min(tile_w.saturating_sub(box_w));
    let bx = ox + margin;
    let by = oy + tile_h.saturating_sub(box_h + margin.min(tile_h.saturating_sub(box_h)));

    for y in by..(by + box_h).min(sheet_h) {
        for x in bx..(bx + box_w).min(sheet_w) {
            let idx = ((y as usize) * (sheet_w as usize) + (x as usize)) * 3;
            rgb[idx] = (u16::from(rgb[idx]) * 3 / 10) as u8;
            rgb[idx + 1] = (u16::from(rgb[idx + 1]) * 3 / 10) as u8;
            rgb[idx + 2] = (u16::from(rgb[idx + 2]) * 3 / 10) as u8;
        }
    }

    let mut cx = bx + pad_x;
    let cy = by + pad_y;
    for ch in label.chars() {
        if cx + glyph_w > bx + box_w {
            break;
        }
        let bits = bitmap_5x7(ch);
        for (row, &row_bits) in bits.iter().enumerate() {
            for col in 0..5u32 {
                if (row_bits >> (4 - col)) & 1 != 0 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let px = cx + col * scale + sx;
                            let py = cy + (row as u32) * scale + sy;
                            if px < sheet_w && py < sheet_h {
                                let idx = ((py as usize) * (sheet_w as usize) + (px as usize)) * 3;
                                rgb[idx] = 245;
                                rgb[idx + 1] = 245;
                                rgb[idx + 2] = 245;
                            }
                        }
                    }
                }
            }
        }
        cx += advance;
    }
}

fn bitmap_5x7(ch: char) -> [u8; 7] {
    match ch {
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        ':' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x00],
        ';' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x08],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        'f' | 'F' => [0x06, 0x08, 0x1E, 0x08, 0x08, 0x08, 0x08],
        's' | 'S' => [0x0E, 0x11, 0x10, 0x0E, 0x01, 0x11, 0x0E],
        _ => [0x00; 7],
    }
}
