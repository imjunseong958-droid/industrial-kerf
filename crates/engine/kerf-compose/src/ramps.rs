//! The sound of a clip that changes speed.
//!
//! FFmpeg's `atempo` takes one tempo. Sending it timed changes drifts, by nearly half a second over
//! a few seconds when measured, so a ramp's sound is made here, by waveform-similarity overlap-add:
//! each grain of output is read from where the ramp says the source is at that moment, shifted by
//! up to [`SEARCH`] to where it lines up best with the grain before. It never drifts, since each
//! grain looks up its place afresh, and it keeps its pitch, as a clip at one speed does.
//!
//! The result is a WAV file, and the project given back plays it at speed 1 in the clip's place, so
//! a render's graph and playback's mixer mix it as they would any media. Files are named by what
//! they depend on, and an edit that leaves a clip alone finds its sound already made.

use crate::sound::{Sounds, RATE};
use kerf_core::raster::handles;
use kerf_model::time::FLICKS_PER_SECOND;
use kerf_model::{AudioInfo, Clip, Content, Id, IdGen, Media, Project, Speed, Time, TrackKind};
use std::borrow::Cow;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Samples in a grain: about 43 ms at 48 kHz.
const WINDOW: usize = 2048;
/// Grains overlap by half, which the window adds back up to exactly 1.
const HOP: usize = WINDOW / 2;
/// How far a grain may move from its place to line up: 10 ms, the most it can be out of sync.
const SEARCH: i64 = 480;

/// How much made sound stays on disk.
const KEPT_BYTES: u64 = 2 << 30;

/// Sound of a stretch of a nested sequence: stereo samples, and the frame of `RATE` they start at.
pub type Read = (Arc<Vec<f32>>, i64);

/// `project` with the sound of every clip on a sound track that ramps made into a file of its own.
/// `nested` gives the sound of `[from, to)` of a nested sequence; playback, which leaves out nested
/// sequences at another speed, gives none. A clip whose sound cannot be read or kept stays as it was
/// and plays at its speed overall.
pub fn with_sound<'a>(
    project: &'a Project,
    mut nested: impl FnMut(&Id, Time, Time) -> Option<Read>,
) -> Cow<'a, Project> {
    let mut made: Option<Project> = None;
    let mut ids: Option<IdGen> = None;
    let sounds = Sounds::default();
    for (s, sequence) in project.sequences.iter().enumerate() {
        for (t, track) in sequence.tracks.iter().enumerate() {
            if track.kind != TrackKind::Audio {
                continue;
            }
            for (c, clip) in track.clips.iter().enumerate() {
                if clip.speed().constant().is_some() {
                    continue;
                }
                let (pre, post) = handles(track, clip);
                let Some((path, length)) =
                    sound_of(project, clip, (pre, post), &sounds, &mut nested)
                else {
                    continue;
                };
                let ids =
                    ids.get_or_insert_with(|| IdGen::new(project.media.iter().map(|m| &m.id)));
                let id = ids.next("ramp");
                let out = made.get_or_insert_with(|| project.clone());
                out.media.push(Media {
                    id: id.clone(),
                    path,
                    rate: sequence.rate,
                    drop_frame: false,
                    start: Time::ZERO,
                    duration: length,
                    video: None,
                    audio: Some(AudioInfo {
                        channels: 2,
                        sample_rate: RATE,
                    }),
                    reel: None,
                    recipe: None,
                    steps: Vec::new(),
                    sync: None,
                });
                out.sequences[s].tracks[t].clips[c].content = Content::Media {
                    media: id,
                    source_in: pre,
                    speed: Speed::ONE,
                };
            }
        }
    }
    made.map_or(Cow::Borrowed(project), Cow::Owned)
}

/// Where a clip's sound was made and how long it is, handles included.
fn sound_of(
    project: &Project,
    clip: &Clip,
    (pre, post): (Time, Time),
    sounds: &Sounds,
    nested: &mut impl FnMut(&Id, Time, Time) -> Option<Read>,
) -> Option<(String, Time)> {
    let speed = clip.speed();
    let map = clip.time_map()?;
    let (source_in, _) = map.range();
    let span = pre + clip.duration + post;
    let frames = usize::try_from(span.flicks() / (FLICKS_PER_SECOND / i64::from(RATE))).ok()?;
    let length = Time::from_flicks(frames as i64 * (FLICKS_PER_SECOND / i64::from(RATE)));
    let mut hash = DefaultHasher::new();
    format!("{speed:?}|{source_in:?}|{:?}|{span:?}", clip.duration).hash(&mut hash);
    match &clip.content {
        Content::Media { media, .. } => {
            let media = project.media(media.as_str())?;
            media.audio.as_ref()?;
            let file = std::fs::metadata(&media.path).ok()?;
            (media.path.as_str(), file.len(), file.modified().ok()).hash(&mut hash);
        }
        Content::Sequence { sequence, .. } => {
            let nested = project.sequence(sequence.as_str())?;
            format!("{nested:?}|{:?}", project.media).hash(&mut hash);
        }
        Content::Generator { .. } | Content::Caption { .. } => return None,
    }
    let folder = kerf_paths::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("ramped-sound");
    std::fs::create_dir_all(&folder).ok()?;
    let path = folder.join(format!("{:016x}.wav", hash.finish()));
    if !path.is_file() {
        let (low, high) = map.window(clip.start - pre, clip.end() + post);
        let (read, first) = match &clip.content {
            Content::Media { media, .. } => (sounds.of(&project.media(media.as_str())?.path)?, 0),
            Content::Sequence { sequence, .. } => nested(sequence, low, high)?,
            _ => return None,
        };
        let mut input = stretch_of(&read, first, low, high);
        if speed.is_reverse() {
            reverse_frames(&mut input);
        }
        let start = speed.played_seconds(-pre.seconds());
        let position = |frame: usize| {
            let at = frame as f64 / f64::from(RATE) - pre.seconds();
            (speed.played_seconds(at) - start) * f64::from(RATE)
        };
        write_wav(&path, &stretch(&input, frames, position))?;
        keep_within(&folder, KEPT_BYTES);
    }
    Some((path.to_string_lossy().into_owned(), length))
}

/// `[low, high)` of a sound starting at frame `first`, silent where the sound has nothing.
fn stretch_of(sound: &[f32], first: i64, low: Time, high: Time) -> Vec<f32> {
    let frame = |time: Time| (time.seconds() * f64::from(RATE)).round() as i64;
    let (from, to) = (frame(low), frame(high));
    let mut out = vec![0.0; 2 * usize::try_from(to - from).unwrap_or(0)];
    for (index, sample) in out.iter_mut().enumerate() {
        let at = 2 * (from - first) + index as i64;
        if let Some(found) = usize::try_from(at).ok().and_then(|at| sound.get(at)) {
            *sample = *found;
        }
    }
    out
}

fn reverse_frames(samples: &mut [f32]) {
    samples.reverse();
    for frame in samples.as_chunks_mut::<2>().0 {
        frame.swap(0, 1);
    }
}

/// `frames` of stereo output from stereo `input`, where `position` says which frame of the input
/// plays at each frame of the output.
pub(crate) fn stretch(input: &[f32], frames: usize, position: impl Fn(usize) -> f64) -> Vec<f32> {
    let mono: Vec<f32> = input
        .as_chunks::<2>()
        .0
        .iter()
        .map(|frame| (frame[0] + frame[1]) / 2.0)
        .collect();
    let window: Vec<f32> = (0..WINDOW)
        .map(|at| {
            let turn = at as f64 / WINDOW as f64 * std::f64::consts::TAU;
            (0.5 - 0.5 * turn.cos()) as f32
        })
        .collect();
    let mut out = vec![0.0; frames * 2];
    let mut previous: Option<i64> = None;
    // The first grain starts half a window early, so the first samples are covered twice over too.
    let mut at = -(HOP as i64);
    while at < frames as i64 {
        let centre = (at + (WINDOW / 2) as i64).clamp(0, frames.saturating_sub(1) as i64);
        let wanted = position(centre as usize).round() as i64 - (WINDOW / 2) as i64;
        let start = match previous {
            Some(previous) => line_up(&mono, previous + HOP as i64, wanted),
            None => wanted,
        };
        for (offset, weight) in window.iter().enumerate() {
            let Some(into) = usize::try_from(at + offset as i64)
                .ok()
                .filter(|i| *i < frames)
            else {
                continue;
            };
            let Some(from) = usize::try_from(start + offset as i64)
                .ok()
                .filter(|from| *from < mono.len())
            else {
                continue;
            };
            out[into * 2] += input[from * 2] * weight;
            out[into * 2 + 1] += input[from * 2 + 1] * weight;
        }
        previous = Some(start);
        at += HOP as i64;
    }
    out
}

/// The start within [`SEARCH`] of `wanted` that lines up best with what follows the last grain,
/// `natural`. Searched coarsely over every eighth start and then finely around the best.
fn line_up(mono: &[f32], natural: i64, wanted: i64) -> i64 {
    // Playing on is as good as it gets, and as a speed of 1 it is the file itself.
    if (natural - wanted).abs() <= 1 {
        return natural;
    }
    let score = |start: i64, stride: usize| -> f64 {
        let (mut product, mut energy) = (0.0f64, 0.0f64);
        for offset in (0..HOP).step_by(stride) {
            let read = |base: i64| {
                usize::try_from(base + offset as i64)
                    .ok()
                    .and_then(|at| mono.get(at))
                    .copied()
                    .unwrap_or(0.0)
            };
            let (a, b) = (f64::from(read(natural)), f64::from(read(start)));
            product += a * b;
            energy += b * b;
        }
        if energy > 1e-9 {
            product / energy.sqrt()
        } else {
            f64::NEG_INFINITY
        }
    };
    let mut best = (wanted, f64::NEG_INFINITY);
    let mut offset = -SEARCH;
    while offset <= SEARCH {
        let found = score(wanted + offset, 4);
        if found > best.1 {
            best = (wanted + offset, found);
        }
        offset += 8;
    }
    if best.1 == f64::NEG_INFINITY {
        return wanted;
    }
    let around = best.0;
    let mut finest = (around, f64::NEG_INFINITY);
    for start in around - 7..=around + 7 {
        let found = score(start, 2);
        if found > finest.1 {
            finest = (start, found);
        }
    }
    finest.0.clamp(wanted - SEARCH, wanted + SEARCH)
}

/// A stereo WAV of 32-bit floats, written whole under a unique temp name before atomic rename.
fn write_wav(path: &std::path::Path, samples: &[f32]) -> Option<()> {
    static NEXT_TMP: AtomicU64 = AtomicU64::new(0);
    let data_bytes = samples.len().checked_mul(4)?;
    let bytes = u32::try_from(data_bytes).ok()?;
    let riff_size = bytes.checked_add(36)?;
    let mut out = Vec::with_capacity(data_bytes.checked_add(44)?);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&3u16.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&RATE.to_le_bytes());
    out.extend_from_slice(&(RATE * 8).to_le_bytes());
    out.extend_from_slice(&8u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&bytes.to_le_bytes());
    for sample in samples {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
    let stem = path.file_stem()?.to_string_lossy();
    let partial: PathBuf =
        path.with_file_name(format!("{stem}.{}.{seq}.partial", std::process::id()));
    if std::fs::write(&partial, out).is_err() {
        let _ = std::fs::remove_file(&partial);
        return None;
    }
    if std::fs::rename(&partial, path).is_err() {
        let _ = std::fs::remove_file(&partial);
        return None;
    }
    Some(())
}

/// Delete the oldest files of `folder` past `budget`.
fn keep_within(folder: &std::path::Path, budget: u64) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    let mut files: Vec<_> = entries
        .flatten()
        .filter_map(|entry| {
            let metadata = entry.metadata().ok()?;
            Some((metadata.modified().ok()?, metadata.len(), entry.path()))
        })
        .collect();
    files.sort();
    let mut total: u64 = files.iter().map(|(_, bytes, _)| bytes).sum();
    for (_, bytes, path) in files {
        if total <= budget {
            break;
        }
        if std::fs::remove_file(path).is_ok() {
            total -= bytes;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const R: f64 = RATE as f64;

    fn sine(frames: usize, hertz: f64) -> Vec<f32> {
        (0..frames)
            .flat_map(|at| {
                let value = (at as f64 / R * hertz * std::f64::consts::TAU).sin() as f32;
                [value, value]
            })
            .collect()
    }

    #[test]
    fn at_speed_one_the_sound_comes_back_exactly() {
        let input = sine(48_000, 440.0);
        let out = stretch(&input, 48_000, |at| at as f64);
        let middle = WINDOW * 2..out.len() - WINDOW * 2;
        for (made, was) in out[middle.clone()].iter().zip(&input[middle]) {
            assert!((made - was).abs() < 1e-3, "{made} against {was}");
        }
    }
}
