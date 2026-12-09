//! The mixer a program is heard through (`kerf_audio`) against FFmpeg running the filter graph a
//! render compiles for the same program: the graph is what each feature has meant so far, so the
//! mixer is held to it, as closely as each feature allows. Where the graph only comes near what
//! the document asks (keyframes it follows in straight pieces), the mixer is held to the document
//! instead, in `kerf-audio`'s own tests.

use kerf_audio::{Decoded, Library, Program, Reader, RATE};
use kerf_core::program::{compile_program, ProgramOptions};
use kerf_media::process::ffmpeg::resolve_ffmpeg_bin;
use kerf_model::{Catalog, Project};
use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

const SECONDS: usize = 4;

/// Tones at three heights that are loud and soft by turns, a little noise under them, and the
/// right channel not quite the left.
fn music() -> Vec<f32> {
    let mut noise = Noise(0x9E37_79B9_7F4A_7C15);
    (0..SECONDS * RATE as usize)
        .flat_map(|at| {
            let t = at as f64 / f64::from(RATE);
            let loud = if (at / 24_000) % 2 == 0 { 0.6 } else { 0.05 };
            let tones = |shift: f64| {
                [(220.0, 0.5), (1_700.0, 0.3), (6_500.0, 0.2)]
                    .iter()
                    .map(|(hertz, share)| share * (std::f64::consts::TAU * hertz * t + shift).sin())
                    .sum::<f64>()
            };
            [
                (loud * tones(0.0) + 0.02 * noise.next()) as f32,
                (loud * tones(0.4) + 0.02 * noise.next()) as f32,
            ]
        })
        .collect()
}

/// Hiss in bursts, bright (each sample less the one before), as sibilants are.
fn hiss() -> Vec<f32> {
    let mut noise = Noise(0x2545_F491_4F6C_DD1D);
    let mut last = [0.0, 0.0];
    (0..SECONDS * RATE as usize)
        .flat_map(|at| {
            let on = if (at / 9_600) % 3 == 0 { 0.4 } else { 0.01 };
            let mut frame = [0.0f32; 2];
            for (channel, value) in frame.iter_mut().enumerate() {
                let next = noise.next();
                *value = (on * (next - last[channel])) as f32;
                last[channel] = next;
            }
            frame
        })
        .collect()
}

struct Noise(u64);

impl Noise {
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0
    }
}

/// Stereo floats at 48 kHz, as a WAV file.
fn wav(path: &Path, samples: &[f32]) {
    let data = (samples.len() * 4) as u32;
    let mut bytes = Vec::with_capacity(44 + data as usize);
    bytes.extend(b"RIFF");
    bytes.extend((36 + data).to_le_bytes());
    bytes.extend(b"WAVEfmt ");
    bytes.extend(16u32.to_le_bytes());
    bytes.extend(3u16.to_le_bytes());
    bytes.extend(2u16.to_le_bytes());
    bytes.extend(RATE.to_le_bytes());
    bytes.extend((RATE * 8).to_le_bytes());
    bytes.extend(8u16.to_le_bytes());
    bytes.extend(32u16.to_le_bytes());
    bytes.extend(b"data");
    bytes.extend(data.to_le_bytes());
    for sample in samples {
        bytes.extend(sample.to_le_bytes());
    }
    std::fs::write(path, bytes).expect("the media are written");
}

struct Signals(HashMap<String, Arc<Vec<f32>>>);

impl Library for Signals {
    fn open(&self, path: &str) -> Option<Box<dyn Reader>> {
        self.0
            .get(path)
            .map(|sound| Box::new(Decoded(sound.clone())) as Box<dyn Reader>)
    }
}

/// The same media for both: files for FFmpeg, and their samples for the mixer.
struct Media {
    dir: tempfile::TempDir,
    signals: Arc<Signals>,
}

impl Media {
    /// `None`, and the test skipped, where FFmpeg is not there to hold the mixer to.
    #[expect(
        clippy::disallowed_methods,
        reason = "the test asks whether FFmpeg runs before holding the mixer to it"
    )]
    fn new() -> Option<Self> {
        if Command::new(resolve_ffmpeg_bin())
            .arg("-version")
            .output()
            .is_err()
        {
            eprintln!("skipped: ffmpeg is not on PATH");
            return None;
        }
        let dir = tempfile::tempdir().expect("a folder");
        let mut signals = HashMap::new();
        for (name, sound) in [("m.wav", music()), ("h.wav", hiss())] {
            let path = dir.path().join(name);
            wav(&path, &sound);
            signals.insert(path.to_str().expect("UTF-8").to_owned(), Arc::new(sound));
        }
        Some(Self {
            dir,
            signals: Arc::new(Signals(signals)),
        })
    }

    fn project(&self, body: &str) -> Project {
        let path = |name: &str| self.dir.path().join(name).to_str().unwrap().to_owned();
        let text = format!(
            "kerf 1\nproject name=\"parity\"\n\
             media m path=\"{}\" rate=24 dur={SECONDS}s audio=2ch@48000\n\
             media h path=\"{}\" rate=24 dur={SECONDS}s audio=2ch@48000\n\
             sequence s1 rate=24 size=64x36 audio=48000\n{body}",
            path("m.wav"),
            path("h.wav"),
        );
        kerf_lang::parse_document(&text, Catalog::builtin())
            .unwrap_or_else(|errors| panic!("{errors:?}"))
            .project
    }

    /// What FFmpeg mixes running the graph a render compiles.
    #[expect(
        clippy::disallowed_methods,
        reason = "the test runs FFmpeg on the graph it holds the mixer to, and waits on it"
    )]
    fn ffmpeg(&self, project: &Project) -> Vec<f32> {
        let compiled = compile_program(project, Catalog::builtin(), &ProgramOptions::default())
            .expect("compiles");
        let out = self.dir.path().join("mix.f32");
        let output = Command::new(resolve_ffmpeg_bin())
            .args(["-hide_banner", "-loglevel", "error"])
            .args(&compiled.argv[1..])
            .args(["-c:a", "pcm_f32le", "-f", "f32le"])
            .arg(&out)
            .output()
            .expect("ffmpeg runs");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        std::fs::read(&out)
            .expect("the mix")
            .as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| f32::from_le_bytes(*bytes))
            .collect()
    }

    /// What the mixer mixes.
    fn mixer(&self, project: &Project) -> Vec<f32> {
        let program = Program::new(project, Catalog::builtin(), None).expect("the sound plans");
        let frames = kerf_audio::sample_of(program.duration()) as usize;
        program.render(self.signals.clone(), 0, frames)
    }
}

/// How far the mixer is from FFmpeg.
#[derive(Debug)]
struct Off {
    /// The most any sample is off.
    most: f64,
    /// The difference's RMS over FFmpeg's.
    share: f64,
    /// The mixer's level over FFmpeg's, in dB.
    level: f64,
    /// Frames the mixer made less those FFmpeg did.
    length: i64,
}

fn rms(samples: impl Iterator<Item = f64>) -> f64 {
    let (sum, count) = samples.fold((0.0, 0usize), |(sum, count), sample| {
        (sum + sample * sample, count + 1)
    });
    (sum / count.max(1) as f64).sqrt()
}

fn off(media: &Media, body: &str) -> Off {
    let project = media.project(body);
    let (ffmpeg, mixer) = (media.ffmpeg(&project), media.mixer(&project));
    let pairs = || {
        ffmpeg
            .iter()
            .zip(&mixer)
            .map(|(a, b)| (f64::from(*a), f64::from(*b)))
    };
    let reference = rms(pairs().map(|(a, _)| a));
    Off {
        most: pairs().fold(0.0, |most, (a, b)| f64::max(most, (a - b).abs())),
        share: rms(pairs().map(|(a, b)| a - b)) / reference,
        level: 20.0 * (rms(pairs().map(|(_, b)| b)) / reference).log10(),
        length: (mixer.len() as i64 - ffmpeg.len() as i64) / 2,
    }
}

/// A case: its name, the tracks and buses of its sequence, and how near it must be.
type Case<'a> = (&'a str, &'a str, fn(&Off) -> bool);

/// Run each case, show them all, then hold each to its bound.
fn hold(cases: &[Case]) {
    let Some(media) = Media::new() else {
        return;
    };
    let results: Vec<(&str, Off, bool)> = cases
        .iter()
        .map(|(name, body, within)| {
            let off = off(&media, body);
            let good = within(&off);
            (*name, off, good)
        })
        .collect();
    for (name, off, good) in &results {
        eprintln!("{} {name}: {off:?}", if *good { "ok " } else { "OFF" });
    }
    let failed: Vec<&str> = results
        .iter()
        .filter(|(_, _, good)| !good)
        .map(|(name, ..)| *name)
        .collect();
    assert!(failed.is_empty(), "off FFmpeg: {failed:?}");
}

/// The same samples, but for the last bits of a float.
fn same(off: &Off) -> bool {
    off.most < 1e-5 && off.length == 0
}

/// A filter run in other arithmetic: the same to a part in ten thousand.
fn near(off: &Off) -> bool {
    off.share < 1e-4 && off.length == 0
}

#[test]
fn placing_trimming_and_mixing_are_the_same_as_ffmpegs() {
    hold(&[
        (
            "a clip",
            "  track A1 audio\n    clip c1 media=m src=0s at=0s dur=3s\n",
            same,
        ),
        (
            "a clip later, from later in its media",
            "  track A1 audio\n    clip c1 media=m src=0.5s at=0.25s dur=2s\n",
            same,
        ),
        (
            "gain and pan",
            "  track A1 audio\n    clip c1 media=m src=0s at=0s dur=3s\n      set gain=-4.5 pan=0.35\n",
            same,
        ),
        (
            "backwards",
            "  track A1 audio\n    clip c1 media=m src=0.5s at=0s dur=3s speed=-1\n",
            same,
        ),
        (
            "two tracks",
            "  track A1 audio\n    clip c1 media=m src=0s at=0s dur=3s\n  track A2 audio\n    clip c2 media=h src=0s at=1s dur=2s\n      set gain=-3 pan=-0.6\n",
            same,
        ),
        (
            "a linear crossfade",
            "  track A1 audio\n    clip c1 media=m src=0s at=0s dur=2s\n    clip c2 media=h src=1s at=2s dur=1.5s\n    transition x1 from=c1 to=c2 fx=crossfade@1 dur=18f curve=linear\n",
            same,
        ),
        (
            "an equal-power crossfade",
            "  track A1 audio\n    clip c1 media=m src=0s at=0s dur=2s\n    clip c2 media=h src=1s at=2s dur=1.5s\n    transition x1 from=c1 to=c2 fx=crossfade@1 dur=18f curve=equal-power\n",
            same,
        ),
        (
            "buses into buses",
            "  bus b1 gain=-2 pan=0.2 to=b2\n  bus b2 gain=3\n  track A1 audio bus=b1\n    clip c1 media=m src=0s at=0s dur=3s\n  track A2 audio bus=b2\n    clip c2 media=h src=0s at=0s dur=3s\n",
            same,
        ),
        (
            "a nested sequence",
            "  track A1 audio\n    clip n1 seq=inner src=0.5s at=0.25s dur=2s\n      set gain=-2\n\
             sequence inner rate=24 size=64x36 audio=48000\n  bus ib gain=-3\n  track B1 audio bus=ib\n    clip i1 media=m src=0s at=0s dur=3s\n  track B2 audio\n    clip i2 media=h src=0s at=1s dur=2s\n",
            same,
        ),
    ]);
}

#[test]
fn linear_effects_are_ffmpegs_filters() {
    let clip = "  track A1 audio\n    clip c1 media=m src=0s at=0s dur=3s\n";
    let with = |fx: &str| format!("{clip}      fx {fx}\n");
    hold(&[
        ("eq3", &with("audio.eq3 low=6 mid=-4 high=3"), near),
        ("eq3, one band", &with("audio.eq3 mid=5"), near),
        ("eq", &with("audio.eq lowcut_hz=180 presence_db=4"), near),
        ("eq, presence only", &with("audio.eq presence_db=-6"), near),
        ("delay", &with("audio.delay time_ms=137 feedback=0.55 mix=0.45"), near),
        ("reverb", &with("audio.reverb size=0.7 mix=0.35"), near),
        (
            "a bus's eq and delay",
            // Both taken down so that the echoes of their sum do not reach 1, where FFmpeg's clip.
            "  bus b\n    fx audio.eq3 low=-3 high=4\n    fx audio.delay time_ms=60\n  track A1 audio bus=b\n    clip c1 media=m src=0s at=0s dur=3s\n      set gain=-6\n  track A2 audio bus=b\n    clip c2 media=h src=0s at=0s dur=3s\n      set gain=-20\n",
            near,
        ),
        (
            "a bus's eq",
            "  bus b\n    fx audio.eq3 low=-3 high=4\n  track A1 audio bus=b\n    clip c1 media=m src=0s at=0s dur=3s\n",
            near,
        ),
        (
            "a bus's delay",
            "  bus b\n    fx audio.delay time_ms=60\n  track A1 audio bus=b\n    clip c1 media=m src=0s at=0s dur=3s\n",
            near,
        ),
    ]);
}

#[test]
fn ffmpegs_dynamics_are_ported() {
    let clip = "  track A1 audio\n    clip c1 media=m src=0s at=0s dur=3s\n";
    let with = |fx: &str| format!("{clip}      fx {fx}\n");
    let dynamics = |off: &Off| off.share < 1e-5 && off.length == 0;
    hold(&[
        (
            "compressor",
            &with("audio.compressor threshold_db=-18 ratio=4 attack_ms=10 release_ms=120 makeup_db=2"),
            dynamics,
        ),
        (
            "a fast compressor",
            &with("audio.compressor threshold_db=-30 ratio=10 attack_ms=1 release_ms=40"),
            dynamics,
        ),
        ("gate", &with("audio.gate threshold_db=-24"), dynamics),
        (
            "a hard gate",
            &with("audio.gate threshold_db=-20 ratio=10 attack_ms=2 release_ms=60"),
            dynamics,
        ),
        (
            "deesser",
            "  track A1 audio\n    clip c1 media=h src=0s at=0s dur=3s\n      fx audio.deesser amount=0.8\n",
            same,
        ),
        (
            "limiter",
            &format!("{clip}      set gain=8\n      fx audio.limiter limit_db=-3 release_ms=60\n"),
            dynamics,
        ),
        (
            "a limiter pushed hard, letting go fast",
            &format!("{clip}      set gain=18\n      fx audio.limiter limit_db=-9 release_ms=10\n"),
            dynamics,
        ),
        (
            "a limiter on a bus that two tracks feed",
            "  bus b\n    fx audio.limiter limit_db=-6 release_ms=200\n  track A1 audio bus=b\n    clip c1 media=m src=0s at=0s dur=3s\n      set gain=6\n  track A2 audio bus=b\n    clip c2 media=h src=0s at=0.5s dur=2s\n      set gain=6\n",
            dynamics,
        ),
        (
            "a compressor on a bus that two tracks feed",
            "  bus b\n    fx audio.compressor threshold_db=-24 ratio=6 attack_ms=3 release_ms=90\n  track A1 audio bus=b\n    clip c1 media=m src=0s at=0s dur=3s\n  track A2 audio bus=b\n    clip c2 media=h src=0s at=0.5s dur=2s\n",
            dynamics,
        ),
    ]);
}

#[test]
fn what_the_mixer_does_its_own_way_sounds_like_ffmpeg() {
    let clip = "  track A1 audio\n    clip c1 media=m src=0s at=0s dur=3s\n";
    hold(&[
        // Pitch-keeping speed by WSOLA against `atempo`: other grains, so other samples, but as
        // long and as loud.
        (
            "faster",
            "  track A1 audio\n    clip c1 media=m src=0s at=0s dur=2s speed=1.5\n",
            |off| off.level.abs() < 0.5 && off.length == 0,
        ),
        (
            "slower",
            "  track A1 audio\n    clip c1 media=m src=0s at=0s dur=2.5s speed=0.7\n",
            |off| off.level.abs() < 0.5 && off.length == 0,
        ),
        // Keyframed gain: FFmpeg follows the curve in 16 straight pieces, the mixer the curve
        // itself (held to it in `kerf-audio`'s tests), so they are only near.
        (
            "keyframed gain",
            &format!("{clip}      set gain={{0f:-20 30f:0:ease 60f:-8:0.2,0.9,0.4,1}}\n"),
            |off| off.level.abs() < 0.5 && off.share < 0.1 && off.length == 0,
        ),
        // Keyframed pan FFmpeg evaluates at every sample, as the mixer does.
        (
            "keyframed pan",
            &format!("{clip}      set pan={{0f:-1 60f:1:ease}}\n"),
            same,
        ),
    ]);
}

/// FFmpeg's `aecho` clips what it makes to ±1, where the mixer leaves it to what follows (a
/// limiter, a bus that turns it down): alone on a clip, FFmpeg's is the mixer's clipped.
#[test]
fn ffmpegs_echoes_clip_where_the_mixers_do_not() {
    let Some(media) = Media::new() else {
        return;
    };
    let project = media.project(
        "  track A1 audio\n    clip c1 media=h src=0s at=0s dur=3s\n      fx audio.delay time_ms=60 feedback=0.8 mix=0.9\n",
    );
    let (ffmpeg, mixer) = (media.ffmpeg(&project), media.mixer(&project));
    assert_eq!(ffmpeg.len(), mixer.len());
    assert!(
        mixer.iter().any(|sample| sample.abs() > 1.2),
        "the echoes go over 1"
    );
    let most = ffmpeg
        .iter()
        .zip(&mixer)
        .map(|(ffmpeg, mixer)| (ffmpeg - mixer.clamp(-1.0, 1.0)).abs())
        .fold(0f32, f32::max);
    assert!(most < 1e-6, "{most}");
}

/// FFmpeg's `afftdn` gives its sound back 1200 samples (25 ms) late, so that a clip denoised in a
/// render is heard after its picture; the mixer gives it back in time. Lined up, the two are near
/// (they are other designs).
#[test]
fn denoising_is_in_time_where_ffmpegs_is_late() {
    const LATE: usize = 1200;
    let Some(media) = Media::new() else {
        return;
    };
    let project = media.project(
        "  track A1 audio\n    clip c1 media=m src=0s at=0s dur=3s\n      fx audio.denoise reduction_db=12 noise_db=-40\n",
    );
    let (ffmpeg, mixer) = (media.ffmpeg(&project), media.mixer(&project));
    let share = |late: usize| {
        let pairs = || {
            ffmpeg[late * 2..]
                .iter()
                .zip(&mixer)
                .map(|(a, b)| (f64::from(*a), f64::from(*b)))
        };
        rms(pairs().map(|(a, b)| a - b)) / rms(pairs().map(|(a, _)| a))
    };
    assert!(share(LATE) < 0.05, "lined up, {}", share(LATE));
    assert!(
        share(0) > 0.5,
        "FFmpeg's is in time after all: {}",
        share(0)
    );
    // And the mixer's is in time: the tones come out where they went in.
    let dry =
        media.mixer(&media.project("  track A1 audio\n    clip c1 media=m src=0s at=0s dur=3s\n"));
    let off = rms(dry.iter().zip(&mixer).map(|(a, b)| f64::from(a - b)))
        / rms(dry.iter().map(|a| f64::from(*a)));
    assert!(off < 0.05, "{off}");
}

/// Sequences nested as deep as a render nests them are mixed, and one deeper is refused by both,
/// however the nesting is reached: straight down, or through a sequence the program also holds
/// higher up. A clip that is not heard is not looked into by either.
#[test]
fn the_mixer_nests_sequences_as_deep_as_a_render_does() {
    // `n1` holds `n2`, ... `n{depth}` holds media; `top` is the program's tracks.
    let project = |depth: usize, top: &str| {
        let mut text = format!(
            "kerf 1\nproject name=\"nesting\"\n\
             media m path=\"m.wav\" rate=24 dur={SECONDS}s audio=2ch@48000\n\
             sequence s1 rate=24 size=64x36 audio=48000\n{top}"
        );
        for level in 1..=depth {
            let source = if level == depth {
                "media=m".to_owned()
            } else {
                format!("seq=n{}", level + 1)
            };
            text.push_str(&format!(
                "sequence n{level} rate=24 size=64x36 audio=48000\n  track B1 audio\n    clip c{level} {source} src=0s at=0s dur=1s\n"
            ));
        }
        kerf_lang::parse_document(&text, Catalog::builtin())
            .unwrap_or_else(|errors| panic!("{errors:?}"))
            .project
    };
    let holding = |sequence: &str| {
        format!("  track A1 audio\n    clip t1 seq={sequence} src=0s at=0s dur=1s\n")
    };
    let mut cases = Vec::new();
    for depth in 13..=17 {
        cases.push((format!("{depth} deep"), project(depth, &holding("n1"))));
    }
    for depth in 13..=17 {
        // `n8` is planned first where it is shallow, then reached again eight deeper.
        let top = format!(
            "{}  track A2 audio\n    clip t2 seq=n1 src=0s at=0s dur=1s\n",
            holding("n8")
        );
        cases.push((
            format!("{depth} deep, and its 8th held too"),
            project(depth, &top),
        ));
    }
    // Played from past the end of what it holds (which a document cannot say, but a model
    // edited can hold): not heard at all.
    let mut unheard = project(20, &holding("n1"));
    if let kerf_model::Content::Sequence { source_in, .. } =
        &mut unheard.sequences[0].tracks[0].clips[0].content
    {
        *source_in = kerf_model::Time::from_seconds(2.0).expect("a time");
    }
    cases.push(("too deep, unheard".into(), unheard));
    let mut mixed = Vec::new();
    for (name, project) in &cases {
        let render = compile_program(project, Catalog::builtin(), &ProgramOptions::default());
        let mixer = Program::new(project, Catalog::builtin(), None);
        eprintln!(
            "{name}: render {:?}, mixer {:?}",
            render.as_ref().err(),
            mixer.as_ref().err()
        );
        assert_eq!(render.is_ok(), mixer.is_ok(), "{name}");
        mixed.push(mixer.is_ok());
    }
    assert!(
        mixed.contains(&true) && mixed.contains(&false),
        "the cases reach the limit from both sides"
    );
}

/// What `program` writes to its output, when it runs and succeeds.
#[expect(
    clippy::disallowed_methods,
    reason = "the test makes and reads its media with FFmpeg, and waits on it"
)]
fn run(program: &str, args: &[&str]) -> Option<Vec<u8>> {
    let output = Command::new(program).args(args).output().ok()?;
    output.status.success().then_some(output.stdout)
}

/// `path`'s first sound decoded whole by FFmpeg, as stereo floats at the mix's rate, after as
/// much silence as it starts after the file does: when each sample is heard.
fn decoded_whole(path: &str) -> Vec<f32> {
    let ffprobe = kerf_media::process::ffmpeg::resolve_ffprobe_bin();
    let said = run(
        ffprobe,
        &[
            "-v",
            "error",
            "-select_streams",
            "a:0",
            "-show_entries",
            "stream=start_time:format=start_time",
            "-of",
            "csv=p=0",
            path,
        ],
    )
    .expect("FFprobe reads it");
    let starts: Vec<f64> = String::from_utf8_lossy(&said)
        .split_whitespace()
        .filter_map(|line| line.trim_end_matches(',').parse().ok())
        .collect();
    // The stream's first (MPEG-TS says it again for its program), the file's last.
    let late = match (starts.first(), starts.last()) {
        (Some(stream), Some(file)) if starts.len() > 1 => stream - file,
        _ => 0.0,
    };
    let lead = (late * f64::from(RATE)).round() as usize;
    let raw = run(
        resolve_ffmpeg_bin(),
        &[
            "-v",
            "error",
            "-i",
            path,
            "-map",
            "0:a:0",
            "-af",
            "aformat=sample_fmts=flt:sample_rates=48000:channel_layouts=stereo",
            "-f",
            "f32le",
            "-",
        ],
    )
    .expect("FFmpeg decodes it");
    let mut samples = vec![0.0; lead * 2];
    samples.extend(
        raw.as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| f32::from_le_bytes(*bytes)),
    );
    samples
}

/// A render reads a file's sound ten seconds at a time, and each piece is the samples a decode
/// of the whole file has there, whatever holds the sound: MP4, whose times are its samples;
/// Matroska and WebM, whose times are milliseconds; MPEG-TS; a sound that starts after the
/// picture; a rate that is no multiple of 25 Hz; and a file with two sounds, of which the render
/// hears the first, stereo from 40 ms on, though the second, 5.1 from the start, is the default.
/// Two clips read across the joins at 10 and 20 seconds, one of them from inside the other's
/// reach.
#[test]
fn a_render_hears_each_file_as_it_decodes_whole() {
    let ffmpeg = resolve_ffmpeg_bin();
    if run(ffmpeg, &["-version"]).is_none() {
        eprintln!("skipping: ffmpeg is not installed");
        return;
    }
    let dir = tempfile::tempdir().expect("a folder");
    let tone = |rate: u32| {
        format!(
            "aevalsrc=0.3*sin(2*PI*(300+10*t)*t)+0.05*sin(2*PI*5000*t)\
             |0.3*sin(2*PI*(500+7*t)*t):s={rate}:d=25"
        )
    };
    let picture = "testsrc=s=64x36:r=25:d=25";
    let cases = [
        ("aac.mp4", 48_000, "aac"),
        ("aac.mkv", 48_000, "aac"),
        ("opus.webm", 48_000, "libopus"),
        ("late.mkv", 48_000, "aac"),
        ("late.ts", 48_000, "aac"),
        ("odd.wav", 47_952, "pcm_s16le"),
        ("two.mkv", 48_000, "aac"),
    ];
    for (name, rate, codec) in cases {
        let path = dir.path().join(name).to_string_lossy().into_owned();
        let tone = tone(rate);
        let other = format!("sine=frequency=710:sample_rate={rate}:d=25");
        let mut args = vec!["-v", "error", "-y"];
        // The sound 40 ms after the picture.
        if name.starts_with("late") {
            args.extend(["-f", "lavfi", "-i", picture, "-itsoffset", "0.04"]);
        }
        if name.starts_with("two") {
            args.extend(["-f", "lavfi", "-i", picture, "-itsoffset", "0.04"]);
        }
        args.extend(["-f", "lavfi", "-i", &tone]);
        if name.starts_with("late") {
            args.extend(["-c:v", "mpeg2video"]);
        }
        if name.starts_with("two") {
            args.extend(["-f", "lavfi", "-i", &other]);
            args.extend(["-map", "0", "-map", "1", "-map", "2", "-c:v", "mpeg2video"]);
            // The second is the default and has more channels: what FFmpeg, unasked, and
            // libav's best stream would both choose.
            args.extend(["-ac:a:0", "2", "-ac:a:1", "6"]);
            args.extend(["-disposition:a:0", "0", "-disposition:a:1", "default"]);
        }
        args.extend(["-c:a", codec, &path]);
        if run(ffmpeg, &args).is_none() {
            eprintln!("skipping {name}: this FFmpeg cannot make it");
            continue;
        }
        let text = format!(
            "kerf 1\nproject name=\"decoded\"\n\
             media m path=\"{path}\" rate=25 dur=25s audio=2ch@{rate}\n\
             sequence s1 rate=25 size=64x36 audio=48000\n\
             \x20 track A1 audio\n\
             \x20   clip a1 media=m src=1s at=0s dur=22s\n\
             \x20 track A2 audio\n\
             \x20   clip a2 media=m src=12s at=2s dur=3s\n"
        );
        let project = kerf_lang::parse_document(&text, Catalog::builtin())
            .unwrap_or_else(|errors| panic!("{errors:?}"))
            .project;
        let (mixed, _) = kerf_render::mix_sound(
            &project,
            Catalog::builtin(),
            None,
            None,
            &kerf_render::CacheFolder::At(dir.path().join("sections")),
            &kerf_media::process::sidecar::CancellationToken::new(),
        )
        .unwrap_or_else(|error| panic!("{name}: {error}"));
        let mixed: Vec<f32> = std::fs::read(mixed.path())
            .expect("the mix")
            .as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| f32::from_le_bytes(*bytes))
            .collect();
        let whole = decoded_whole(&path);
        let at = |seconds: usize| seconds * RATE as usize * 2;
        let mut heard = whole[at(1)..at(23)].to_vec();
        for (into, sample) in heard[at(2)..at(5)].iter_mut().zip(&whole[at(12)..]) {
            *into += sample;
        }
        assert_eq!(mixed.len(), heard.len(), "{name}");
        let (worst, at) = mixed
            .iter()
            .zip(&heard)
            .map(|(a, b)| (a - b).abs())
            .enumerate()
            .fold(
                (0.0f32, 0),
                |most, (at, off)| {
                    if off > most.0 {
                        (off, at)
                    } else {
                        most
                    }
                },
            );
        eprintln!("{name}: at most {worst:e} from its whole decode");
        // A sample early or late is 0.2 or more here, a resampler a fraction of a sample apart
        // 1e-3. What is allowed is AAC decoded from a second before a join, not from the start,
        // which comes out of its decoder 2e-5 apart at most: -84 dB.
        assert!(
            worst <= 1e-4,
            "{name}: {worst} from its whole decode {:.4} s into the mix",
            (at / 2) as f64 / f64::from(RATE)
        );
    }
}
