//! The program's sound, mixed live by the mixer a render and the compositor hear it through
//! (`kerf_audio`), with each media file's sound decoded by libav as it plays.

use crate::libav;
use crate::PlaybackError;
use ffmpeg_next as ffmpeg;
use ffmpeg_next::format::context::Input;
use ffmpeg_next::util::format::Sample;
use ffmpeg_next::{decoder, filter, media, ChannelLayout, Rescale};
use kerf_audio::Program;
use kerf_core::program::SAMPLE_RATE;
use kerf_model::{Catalog, Id, Project, Time, TrackKind};
use std::collections::VecDeque;
use std::sync::{Arc, OnceLock};

/// The mix is stereo, as a render's is.
pub(crate) const CHANNELS: usize = 2;
/// How far before where it is read a file's decoding starts after a seek, as FFmpeg's command
/// line seeks an input with reordered pictures (`3 * AV_TIME_BASE / 23`): the first samples heard
/// come out of a decoder that has warmed up.
const PREROLL_MICROS: i64 = 3_000_000 / 23;
/// How much of a file is decoded at once for a read before what is decoded: a clip played
/// backward reads its media backward.
const BACKWARD: i64 = 4 * SAMPLE_RATE as i64;
/// How far past what is decoded a read decodes on to, rather than seeking.
const AHEAD: i64 = 2 * SAMPLE_RATE as i64;

/// The program's sound from some time on, stereo at [`SAMPLE_RATE`].
pub(crate) struct Mixer {
    /// `None` for a program that cannot be mixed, which plays silence.
    mixer: Option<kerf_audio::Mixer>,
    /// The program sample the next frame mixed plays at.
    cursor: i64,
}

impl Mixer {
    /// Mix `program` from `at` seconds of it on.
    pub fn new(program: Option<&Program>, at: f64) -> Self {
        let cursor = Time::from_seconds(at.max(0.0)).map_or(0, kerf_audio::sample_of);
        Self {
            mixer: program.map(|program| kerf_audio::Mixer::new(program, media(), cursor)),
            cursor,
        }
    }

    /// The next `frames` frames of the mix, interleaved.
    pub fn mix(&mut self, frames: usize) -> Vec<f32> {
        let mut mixed = vec![0.0; frames * CHANNELS];
        if let Some(mixer) = &mut self.mixer {
            mixer.pull(&mut mixed);
        }
        self.cursor += frames as i64;
        mixed
    }

    /// The program time, in seconds, the next frame mixed plays at.
    pub fn position(&self) -> f64 {
        self.cursor as f64 / f64::from(SAMPLE_RATE)
    }
}

/// The sound of `project`'s program, as the mixer plans it: `None` for a program it cannot mix,
/// which plays silence, as a render of it fails.
pub(crate) fn program_sound(
    project: &Project,
    catalog: &Catalog,
    sequence_id: Option<&str>,
) -> Option<Program> {
    Program::new(project, catalog, sequence_id)
        .inspect_err(|error| log::warn!("the program plays no sound: {error}"))
        .ok()
}

/// The sound of `project`'s program with only the audio tracks `solo` of
/// its program sequence heard, for monitoring: the others are muted in a
/// copy, so a solo mixes exactly as a render of those tracks would, nested
/// sequences and all, and the project itself never changes. A track muted
/// in the project stays muted. `None` when no id in `solo` names an audio
/// track of the program sequence, and the whole mix plays.
pub(crate) fn soloed_sounds(
    project: &Project,
    sequence_id: Option<&str>,
    solo: &[Id],
) -> Option<Option<Program>> {
    let seq_idx = match sequence_id {
        Some(id) => project.sequences.iter().position(|s| s.id == id)?,
        None => {
            if project.sequences.is_empty() {
                return None;
            }
            0
        }
    };
    let sequence = &project.sequences[seq_idx];
    let heard = |kind: TrackKind, id: &Id| kind == TrackKind::Audio && solo.contains(id);
    if !sequence
        .tracks
        .iter()
        .any(|track| heard(track.kind, &track.id))
    {
        return None;
    }
    let mut soloed = project.clone();
    for track in &mut soloed.sequences[seq_idx].tracks {
        if track.kind == TrackKind::Audio && !heard(track.kind, &track.id) {
            track.muted = true;
        }
    }
    Some(program_sound(&soloed, Catalog::builtin(), sequence_id))
}

/// Media files' sound, as the mixer reads it while it plays: each read as it is needed.
fn media() -> Arc<dyn kerf_audio::Library> {
    static MEDIA: OnceLock<Arc<dyn kerf_audio::Library>> = OnceLock::new();
    MEDIA.get_or_init(|| Arc::new(Media)).clone()
}

struct Media;

impl kerf_audio::Library for Media {
    fn open(&self, path: &str) -> Option<Box<dyn kerf_audio::Reader>> {
        // A file that cannot be read is silent, as a clip whose media is missing is.
        Streamed::open(path)
            .inspect_err(|error| log::warn!("{path} plays no sound: {error}"))
            .ok()
            .map(|streamed| Box::new(streamed) as Box<dyn kerf_audio::Reader>)
    }
}

/// A media file's sound, decoded by libav into stereo floats at [`SAMPLE_RATE`] around where it
/// is read: on from there as it plays, a few seconds at a time behind it as it is read
/// backward, and from anywhere after a seek. Its samples are timed from the file's start as
/// FFmpeg's command line times them, past the samples a codec primes with.
struct Streamed {
    input: Input,
    decoder: decoder::Audio,
    graph: filter::Graph,
    stream: usize,
    time_base: ffmpeg::Rational,
    rate: i32,
    /// The file's own start, in microseconds.
    first: i64,
    /// Where the next frame starts, in samples at `rate` from the file's start, for a frame
    /// without a timestamp.
    expected: Option<i64>,
    /// No more packets are read; `flushed` once the filters know it.
    eof: bool,
    flushed: bool,
    /// The samples decoded, interleaved, from file sample `base` on; `None` until the first
    /// frame since the file was opened or sought in says where they start.
    decoded: VecDeque<f32>,
    base: Option<i64>,
    /// The file sample decoding was last started for: nothing before `base` from here on is
    /// in the file.
    from: i64,
}

impl Streamed {
    fn open(path: &str) -> Result<Self, PlaybackError> {
        libav::ensure_init().map_err(audio_error)?;
        let input = ffmpeg::format::input(&path).map_err(ffmpeg_error)?;
        let (stream, time_base, parameters) = {
            let stream = input
                .streams()
                .best(media::Type::Audio)
                .ok_or_else(|| PlaybackError::Audio(format!("{path}: no audio stream")))?;
            (stream.index(), stream.time_base(), stream.parameters())
        };
        let decoder = ffmpeg::codec::context::Context::from_parameters(parameters)
            .and_then(|context| {
                let mut decoder = context.decoder();
                decoder.set_packet_time_base(time_base);
                decoder.audio()
            })
            .map_err(ffmpeg_error)?;
        let rate = decoder.rate().max(1) as i32;
        // SAFETY: `input` owns a valid, opened format context.
        #[expect(
            unsafe_code,
            reason = "ffmpeg-next has no accessor for the format context's start_time"
        )]
        let first = unsafe { (*input.as_ptr()).start_time };
        let first = if first == ffmpeg::ffi::AV_NOPTS_VALUE {
            0
        } else {
            first
        };
        let graph = clip_graph(&decoder, rate, "anull")?;
        Ok(Self {
            input,
            decoder,
            graph,
            stream,
            time_base,
            rate,
            first,
            expected: None,
            eof: false,
            flushed: false,
            decoded: VecDeque::new(),
            base: None,
            from: 0,
        })
    }

    /// Decode again from a little before file sample `at`.
    fn seek(&mut self, at: i64) -> Result<(), PlaybackError> {
        let micros = at * 1_000_000 / i64::from(SAMPLE_RATE) + self.first - PREROLL_MICROS;
        // A seek that fails reads from where the file is, which is timed just the same.
        let _ = self.input.seek(micros, ..micros);
        self.decoder.flush();
        self.graph = clip_graph(&self.decoder, self.rate, "anull")?;
        self.expected = None;
        self.eof = false;
        self.flushed = false;
        self.decoded.clear();
        self.base = None;
        self.from = at;
        Ok(())
    }

    /// The file sample after the last decoded.
    fn end(&self) -> Option<i64> {
        self.base
            .map(|base| base + (self.decoded.len() / CHANNELS) as i64)
    }

    /// Decode some more; false once the file has no more.
    fn more(&mut self) -> Result<bool, PlaybackError> {
        loop {
            let mut filtered = ffmpeg::frame::Audio::empty();
            let pulled = self
                .graph
                .get("out")
                .ok_or_else(|| PlaybackError::Audio("missing abuffersink".into()))?
                .sink()
                .frame(&mut filtered);
            match pulled {
                Ok(()) => {
                    let samples = libav::packed_f32(&filtered).map_err(audio_error)?;
                    if !samples.is_empty() {
                        self.decoded.extend(samples);
                        return Ok(true);
                    }
                }
                Err(error) if libav::is_eof(&error) => return Ok(false),
                Err(error) if libav::is_again(&error) => {
                    if self.flushed {
                        return Ok(false);
                    }
                    self.pump()?;
                }
                Err(error) => return Err(ffmpeg_error(error)),
            }
        }
    }

    fn pump(&mut self) -> Result<(), PlaybackError> {
        if self.eof {
            self.flushed = true;
            if let Some(mut source) = self.graph.get("in")
                && let Err(error) = source.source().flush()
            {
                log::warn!(
                    "the filters were not told the sound ended, so they may hold back its last: {error}"
                );
            }
            return Ok(());
        }
        let packet = self
            .input
            .packets()
            .next()
            .map(|(stream, packet)| (stream.index(), packet));
        match packet {
            Some((index, packet)) if index == self.stream => {
                loop {
                    match self.decoder.send_packet(&packet) {
                        Ok(()) => break,
                        Err(error) if libav::is_again(&error) => self.drain()?,
                        Err(error) if libav::is_eof(&error) => {
                            self.eof = true;
                            break;
                        }
                        Err(error) => return Err(ffmpeg_error(error)),
                    }
                }
                self.drain()
            }
            Some(_) => Ok(()),
            None => {
                self.eof = true;
                if let Err(error) = self.decoder.send_eof() {
                    log::warn!(
                        "the decoder was not told its input ended, so it may hold back its last sound: {error}"
                    );
                }
                self.drain()
            }
        }
    }

    /// Hand the decoded frames to the filters, timed from the file's start in samples, as
    /// FFmpeg's command line times them.
    fn drain(&mut self) -> Result<(), PlaybackError> {
        let zero = self
            .first
            .rescale(ffmpeg::rescale::TIME_BASE, self.time_base);
        let mut decoded = ffmpeg::frame::Audio::empty();
        loop {
            match self.decoder.receive_frame(&mut decoded) {
                Ok(()) => {}
                Err(error) if libav::is_again(&error) || libav::is_eof(&error) => return Ok(()),
                Err(error) => return Err(ffmpeg_error(error)),
            }
            let Some(at) = decoded
                .timestamp()
                .map(|at| (at - zero).rescale(self.time_base, (1, self.rate)))
                .or(self.expected)
            else {
                continue;
            };
            self.expected = Some(at + decoded.samples() as i64);
            if self.base.is_none() {
                // What comes out of the filters starts where this does.
                self.base =
                    Some((i128::from(at) * i128::from(SAMPLE_RATE) / i128::from(self.rate)) as i64);
            }
            decoded.set_pts(Some(at));
            self.graph
                .get("in")
                .ok_or_else(|| PlaybackError::Audio("missing abuffer source".into()))?
                .source()
                .add(&decoded)
                .map_err(ffmpeg_error)?;
        }
    }
}

impl kerf_audio::Reader for Streamed {
    fn read(&mut self, first: i64, out: &mut [f32]) {
        out.fill(0.0);
        let end = first + (out.len() / CHANNELS) as i64;
        let back = (end - BACKWARD).max(0);
        let behind = back < self.from && self.base.is_some_and(|base| first < base);
        let far = self.end().is_some_and(|decoded| first > decoded + AHEAD);
        let sought = if behind {
            self.seek(back)
        } else if far {
            self.seek(first)
        } else {
            Ok(())
        };
        if sought.is_err() {
            return;
        }
        while self.end().is_none_or(|decoded| decoded < end) {
            match self.more() {
                Ok(true) => {}
                Ok(false) | Err(_) => break,
            }
        }
        let Some(base) = self.base else {
            return;
        };
        // What a backward read reaches back to is kept; what is further behind is let go.
        let keep = (first - BACKWARD - base).clamp(0, (self.decoded.len() / CHANNELS) as i64);
        self.decoded.drain(..keep as usize * CHANNELS);
        let base = base + keep;
        self.base = Some(base);
        let (from, to) = (first.max(base), end.min(self.end().unwrap_or(base)));
        for at in from..to {
            let (into, held) = (
                (at - first) as usize * CHANNELS,
                (at - base) as usize * CHANNELS,
            );
            out[into] = self.decoded[held];
            out[into + 1] = self.decoded[held + 1];
        }
    }
}

/// The graph that runs a clip's `chain` on what `decoder` decodes, into
/// packed stereo floats at [`SAMPLE_RATE`].
fn clip_graph(
    decoder: &decoder::Audio,
    rate: i32,
    chain: &str,
) -> Result<filter::Graph, PlaybackError> {
    let layout = decoder.channel_layout();
    let layout = if layout.is_empty() {
        ChannelLayout::default(i32::from(decoder.channels()))
    } else {
        layout
    };
    let args = format!(
        "time_base=1/{rate}:sample_rate={rate}:sample_fmt={}:channel_layout=0x{:x}",
        decoder.format().name(),
        layout.bits()
    );
    graph(&args, chain, SAMPLE_RATE, ChannelLayout::STEREO)
}

/// `chain` from an `abuffer` taking `args`, into packed floats at `rate`
/// in `layout`.
fn graph(
    args: &str,
    chain: &str,
    rate: u32,
    layout: ChannelLayout,
) -> Result<filter::Graph, PlaybackError> {
    let mut graph = filter::Graph::new();
    let buffer = filter::find("abuffer")
        .ok_or_else(|| PlaybackError::Audio("libavfilter abuffer is unavailable".into()))?;
    let sink = filter::find("abuffersink")
        .ok_or_else(|| PlaybackError::Audio("libavfilter abuffersink is unavailable".into()))?;
    graph.add(&buffer, "in", args).map_err(ffmpeg_error)?;
    graph.add(&sink, "out", "").map_err(ffmpeg_error)?;
    let chain = format!(
        "{chain},aformat=sample_fmts=flt:sample_rates={rate}:channel_layouts=0x{:x}",
        layout.bits()
    );
    graph
        .output("in", 0)
        .map_err(ffmpeg_error)?
        .input("out", 0)
        .map_err(ffmpeg_error)?
        .parse(&chain)
        .map_err(ffmpeg_error)?;
    graph.validate().map_err(ffmpeg_error)?;
    Ok(graph)
}

/// The mix resampled for an output device that takes another rate or
/// other channels.
pub(crate) struct Resampler {
    graph: filter::Graph,
    pts: i64,
}

impl Resampler {
    /// `None` when the device takes the mix as it is.
    pub fn new(rate: u32, channels: usize) -> Result<Option<Self>, PlaybackError> {
        if rate == SAMPLE_RATE && channels == CHANNELS {
            return Ok(None);
        }
        let args = format!(
            "time_base=1/{SAMPLE_RATE}:sample_rate={SAMPLE_RATE}:sample_fmt=flt:channel_layout=stereo"
        );
        let layout = ChannelLayout::default(channels.max(1) as i32);
        let graph = graph(&args, &format!("aresample={}", rate.max(1)), rate, layout)?;
        Ok(Some(Self { graph, pts: 0 }))
    }

    /// The device's samples for `mixed`, interleaved; the resampler keeps
    /// back the few it needs to filter on.
    pub fn convert(&mut self, mixed: &[f32]) -> Result<Vec<f32>, PlaybackError> {
        let frames = mixed.len() / CHANNELS;
        let mut frame = ffmpeg::frame::Audio::new(
            Sample::F32(ffmpeg::format::sample::Type::Packed),
            frames,
            ChannelLayout::STEREO,
        );
        frame.set_rate(SAMPLE_RATE);
        frame.set_pts(Some(self.pts));
        self.pts += frames as i64;
        for (bytes, sample) in frame
            .data_mut(0)
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(mixed)
        {
            bytes.copy_from_slice(&sample.to_ne_bytes());
        }
        self.graph
            .get("in")
            .ok_or_else(|| PlaybackError::Audio("missing abuffer source".into()))?
            .source()
            .add(&frame)
            .map_err(ffmpeg_error)?;
        let mut converted = Vec::new();
        loop {
            let mut out = ffmpeg::frame::Audio::empty();
            let pulled = self
                .graph
                .get("out")
                .ok_or_else(|| PlaybackError::Audio("missing abuffersink".into()))?
                .sink()
                .frame(&mut out);
            match pulled {
                Ok(()) => converted.extend(libav::packed_f32(&out).map_err(audio_error)?),
                Err(error) if libav::is_again(&error) || libav::is_eof(&error) => {
                    return Ok(converted)
                }
                Err(error) => return Err(ffmpeg_error(error)),
            }
        }
    }
}

fn ffmpeg_error(error: ffmpeg::Error) -> PlaybackError {
    audio_error(libav::map_error(error))
}

fn audio_error(error: PlaybackError) -> PlaybackError {
    match error {
        PlaybackError::Ffmpeg(message) => PlaybackError::Audio(message),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::{Mixer, CHANNELS};
    use crate::timeline::PlaybackTimeline;
    use kerf_core::program::{compile_program, ProgramOptions};
    use kerf_model::{Catalog, Project, Time};
    use std::path::{Path, PathBuf};
    use std::process::Command;

    #[expect(
        clippy::disallowed_methods,
        reason = "a test runs the programs it checks, and git or FFmpeg to set itself up, and waits on each"
    )]
    fn ffmpeg() -> Option<PathBuf> {
        let binary = std::env::var_os("KERF_FFMPEG").map_or_else(|| "ffmpeg".into(), PathBuf::from);
        let output = Command::new(&binary).arg("-version").output().ok()?;
        output.status.success().then_some(binary)
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "a test runs the programs it checks, and git or FFmpeg to set itself up, and waits on each"
    )]
    fn run(ffmpeg: &Path, args: &[&str]) {
        let output = Command::new(ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(args)
            .output()
            .expect("run ffmpeg");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// The sound a render of `range` mixes.
    fn rendered(
        ffmpeg: &Path,
        project: &Project,
        range: Option<(Time, Time)>,
        out: &Path,
    ) -> Vec<f32> {
        let options = ProgramOptions {
            range,
            ..ProgramOptions::default()
        };
        let compiled = compile_program(project, Catalog::builtin(), &options).expect("compiles");
        let mut args: Vec<&str> = compiled.argv[1..].iter().map(String::as_str).collect();
        let out = out.to_str().expect("UTF-8 path");
        args.extend(["-c:a", "pcm_f32le", "-f", "f32le", out]);
        run(ffmpeg, &args);
        std::fs::read(out)
            .expect("rendered sound")
            .as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
            .collect()
    }

    /// The sound playback mixes from `at` seconds on.
    fn live(project: &Project, at: f64, samples: usize) -> Vec<f32> {
        let timeline = PlaybackTimeline::from_project(project).expect("timeline");
        let mut mixer = Mixer::new(timeline.sounds().as_ref(), at);
        let mut mixed = Vec::new();
        while mixed.len() < samples {
            mixed.extend(mixer.mix(1024));
        }
        mixed.truncate(samples);
        mixed
    }

    fn rms(samples: impl Iterator<Item = f32>) -> f64 {
        let (sum, count) = samples.fold((0.0, 0), |(sum, count), sample| {
            (sum + f64::from(sample).powi(2), count + 1)
        });
        (sum / f64::from(count.max(1))).sqrt()
    }

    /// How far `live` is from `rendered`, against how loud the render is.
    fn difference(rendered: &[f32], live: &[f32]) -> f64 {
        let error = rms(rendered.iter().zip(live).map(|(a, b)| a - b));
        error / rms(rendered.iter().copied())
    }

    /// Dialog, a tone in AAC beside a picture, and music, pink noise at
    /// 44.1 kHz.
    fn fixtures(ffmpeg: &Path, directory: &Path) -> (String, String) {
        let encode = |name: &str, args: &str| {
            let path = directory
                .join(name)
                .to_str()
                .expect("UTF-8 path")
                .to_owned();
            run(
                ffmpeg,
                &[args.split(' ').collect(), vec![path.as_str()]].concat(),
            );
            path
        };
        let dialog = encode(
            "dialog.mp4",
            "-f lavfi -i testsrc2=size=64x36:rate=30 -f lavfi -i sine=frequency=440:sample_rate=48000 \
             -t 4 -c:v libx264 -pix_fmt yuv420p -c:a aac -ac 2",
        );
        let music = encode(
            "music.wav",
            "-f lavfi -i anoisesrc=color=pink:sample_rate=44100:seed=7:amplitude=0.3 \
             -t 4 -ac 2 -c:a pcm_s16le",
        );
        (dialog, music)
    }

    #[test]
    fn the_live_mix_sounds_like_a_render() {
        let Some(ffmpeg) = ffmpeg() else {
            eprintln!("skipping the live mix check: ffmpeg is unavailable");
            return;
        };
        let directory = tempfile::tempdir().expect("temporary directory");
        let (dialog, music) = fixtures(&ffmpeg, directory.path());
        // Dialog crossfades on A1 under music on A2; A3 plays a clip
        // backward and a nested sequence of both.
        let text = format!(
            "kerf 1\nproject name=\"Mix\"\n\
             media d path=\"{dialog}\" rate=30 dur=4s video=64x36 audio=2ch@48000\n\
             media m path=\"{music}\" rate=30 dur=4s audio=2ch@44100\n\
             sequence s1 rate=30 size=64x36 audio=48000\n\
             \x20 track A1 audio\n\
             \x20   clip a1 media=d src=0.5s at=0s dur=1s\n\
             \x20   clip a2 media=d src=2s at=1s dur=1s\n\
             \x20     set gain={{0f:-12 15f:0:ease}}\n\
             \x20   transition x1 from=a1 to=a2 fx=crossfade@1 dur=10f\n\
             \x20 track A2 audio\n\
             \x20   clip m1 media=m src=0s at=0.5s dur=2s\n\
             \x20     set gain=-6 pan=-0.3\n\
             \x20     fx audio.eq3 low=4 high=-3\n\
             \x20 track A3 audio\n\
             \x20   clip r1 media=d src=1s at=1.5s dur=1s speed=-1\n\
             \x20   clip n1 seq=inner src=0s at=2.5s dur=1s\n\
             \x20     set gain=-3\n\
             sequence inner rate=30 size=64x36 audio=48000\n\
             \x20 track A1 audio\n\
             \x20   clip i1 media=m src=1s at=0s dur=1s\n\
             \x20 track A2 audio\n\
             \x20   clip i2 media=d src=0s at=0.5s dur=1s\n"
        );
        let project = kerf_lang::parse_document(&text, Catalog::builtin())
            .unwrap_or_else(|errors| panic!("{errors:?}"))
            .project;
        let out = directory.path().join("render.f32");
        let whole = rendered(&ffmpeg, &project, None, &out);
        assert_eq!(whole.len(), 168_000 * CHANNELS);
        let played = live(&project, 0.0, whole.len());
        let from_start = difference(&whole, &played);
        // From inside the crossfade, against a render of the rest.
        let at = Time::from_seconds(1.1).unwrap();
        let rest = rendered(
            &ffmpeg,
            &project,
            Some((at, Time::from_seconds(3.5).unwrap())),
            &out,
        );
        let resumed = live(&project, 1.1, rest.len());
        let from_seek = difference(&rest, &resumed);
        eprintln!(
            "live mix against a render: {from_start:e} from the start, {from_seek:e} from a seek"
        );
        assert!(from_start < 1e-3, "{from_start}");
        assert!(from_seek < 1e-3, "{from_seek}");
    }
}
