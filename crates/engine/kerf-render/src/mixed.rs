//! A render's sound as `kerf_audio` mixes it: the same mix playback plays and audio-reactive
//! pictures read, written as stereo floats for FFmpeg to encode.
//!
//! The mixer reads media through a [`Library`]. Here FFmpeg decodes each file [`BLOCK`] frames
//! at a time, as stereo floats at the mix's rate, and each block is kept beside the render's
//! stretches, named by the FFmpeg that decoded it, the file as it is now, and where the block is.
//! A block is the samples decoding the whole file has there ([`Decoding`]). FFmpeg's own seek
//! lands near a block, not on it: into AAC it starts up to a frame (about 1024 samples) off, by
//! an amount that changes along the file. So where a file's times are exact, a block is decoded
//! from [`BEFORE`] it, with the file's own times kept, and cut where its times say (see
//! [`block_filters`]); where they are not, the file is decoded from its start, on as the mix
//! reads on. What the mixer reads is decoded
//! when it is first read, so nothing the mix needs (a grain reaching back, a nested sequence
//! mixed from before where it is heard) can be missed.

use crate::sections::{self, Kept};
use kerf_audio::{Library, Mixer, Program, Reader, CHANNELS, RATE};
use kerf_core::program::secs;
use kerf_media::error::{EngineError, Result};
use kerf_media::ffmpeg_encode::{ffmpeg_version, finished_well};
use kerf_media::process::ffmpeg::{hidden_command, resolve_ffmpeg_bin, resolve_ffprobe_bin};
use kerf_media::process::sidecar::{self, CancellationToken, Sidecar};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

/// Frames of a file decoded at once: ten seconds.
const BLOCK: i64 = 480_000;
/// How far before a block FFmpeg is asked to seek: one second, more than an AAC frame or a
/// keyframe-less stretch of most files reaches, and long enough for a resampler to settle.
const BEFORE: i64 = 48_000;
/// A twenty-fifth of a second, in frames: a whole number of samples at 48 kHz, 44.1 kHz and every
/// other rate media commonly has, all multiples of 25 Hz.
const GRID: i64 = 1_920;
/// Blocks held in memory at once, besides those a reader is on: about 120 MB.
const HELD: usize = 32;
/// Frames mixed at a time.
const CHUNK: usize = 1 << 16;
/// What changes whenever the mixer would mix the same program otherwise; part of the name the
/// sound of a render is kept by.
pub(crate) const MIXER: &str = "kerf-audio 1";
/// What changes whenever a file would be decoded into other samples; part of the names blocks
/// and a render's sound are kept by.
pub(crate) const DECODE: &str = "decode 2";
/// The filters every decode ends with: stereo floats at the mix's rate.
const MIX_FORMAT: &str = "aformat=sample_fmts=flt:sample_rates=48000:channel_layouts=stereo";

/// How a file's sound is decoded into blocks. Either way a block is the samples a decode of
/// the whole file from its start has there, after as much silence as the file's sound starts
/// after the file does: when it is heard, as playback times it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Decoding {
    /// Each block on its own, sought ([`block_filters`]): where that lands on the same samples
    /// (measured to the bit on MP4 and MOV), which is where the sound starts with the file, each
    /// of its timestamps is a whole sample, and its rate meets the mix's on [`GRID`].
    Sought,
    /// One decode from the file's start, read on as the mix reads on, after `lead` frames of
    /// silence. Timestamps coarser than a sample (Matroska and WebM keep milliseconds) put a
    /// sought block off by as much as they are, a sound that starts late puts the first block
    /// off by that, and a rate off the grid resamples each block a fraction of a sample apart.
    Streamed { lead: i64 },
}

/// A file being decoded from its start, as far as `next`, the block it reads next.
struct Stream {
    sidecar: Sidecar,
    out: std::io::BufReader<std::process::ChildStdout>,
    stderr: Option<std::thread::JoinHandle<String>>,
    next: i64,
    /// Frames of silence before the file's sound still to give.
    lead: i64,
}

/// Media files' sound for the mixer, decoded by FFmpeg a block at a time.
pub(crate) struct Decodes {
    kept: Option<Kept>,
    cancellation: CancellationToken,
    /// Blocks read lately, by name, the latest last.
    held: Mutex<VecDeque<(String, Arc<Vec<f32>>)>>,
    /// The kept files read, which a render marks as used.
    used: Mutex<BTreeSet<PathBuf>>,
    /// What went wrong first, which the mix reads as silence and the render fails with.
    failed: Mutex<Option<String>>,
    /// How each file is decoded, by its identity; `None` for one that could not be, which is
    /// not tried again.
    decodings: Mutex<HashMap<String, Option<Decoding>>>,
    /// The files being decoded from their start, by identity.
    streams: Mutex<HashMap<String, Stream>>,
}

impl std::fmt::Debug for Decodes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Decodes")
            .field("kept", &self.kept)
            .finish_non_exhaustive()
    }
}

impl Decodes {
    /// Blocks kept in `kept`, or only in memory where there is none.
    pub(crate) fn new(kept: Option<Kept>, cancellation: &CancellationToken) -> Arc<Self> {
        Arc::new(Self {
            kept,
            cancellation: cancellation.clone(),
            held: Mutex::new(VecDeque::new()),
            used: Mutex::new(BTreeSet::new()),
            failed: Mutex::new(None),
            decodings: Mutex::new(HashMap::new()),
            streams: Mutex::new(HashMap::new()),
        })
    }

    /// The kept files read.
    pub(crate) fn used(&self) -> Vec<PathBuf> {
        lock(&self.used).iter().cloned().collect()
    }

    /// Fail if any file could not be decoded, or the work was stopped.
    pub(crate) fn check(&self) -> Result<()> {
        if self.cancellation.is_cancelled() {
            return Err(EngineError::Cancelled);
        }
        match lock(&self.failed).clone() {
            Some(what) => Err(EngineError::msg(what)),
            None => Ok(()),
        }
    }

    fn fail(&self, what: String) {
        lock(&self.failed).get_or_insert(what);
    }

    /// Block `index` of the file `identity` names, at `path`.
    /// `None` once the file has failed to decode: it is not tried again.
    fn block(&self, path: &str, identity: &str, index: i64) -> Option<Arc<Vec<f32>>> {
        let decoding = self.decoding(path, identity)?;
        let name = block_name(identity, index, decoding);
        {
            let mut held = lock(&self.held);
            if let Some(at) = held.iter().position(|(held, _)| *held == name) {
                let found = held.remove(at)?;
                let block = found.1.clone();
                held.push_back(found);
                return Some(block);
            }
        }
        // Counted as the clips the graph decodes are, where they are kept: kept, or decoded
        // (or tried) now.
        let counted = |kept, decoded| {
            if self.kept.is_some() {
                sections::count_sound_clips(kept, decoded);
            }
        };
        if let Some(block) = self.read_kept(&name) {
            counted(1, 0);
            return Some(self.hold(name, block));
        }
        let decoded = match decoding {
            Decoding::Sought => self.decode(path, index).map(|block| self.keep(name, block)),
            Decoding::Streamed { lead } => self.stream(path, identity, index, lead),
        };
        counted(0, 1);
        match decoded {
            Ok(block) => Some(block),
            Err(error) => {
                if !matches!(error, EngineError::Cancelled) {
                    self.fail(format!("decoding the sound of {path}: {error}"));
                }
                lock(&self.decodings).insert(identity.to_owned(), None);
                None
            }
        }
    }

    /// How the file `identity` names is decoded: `None` once it has failed to.
    fn decoding(&self, path: &str, identity: &str) -> Option<Decoding> {
        if let Some(known) = lock(&self.decodings).get(identity) {
            return *known;
        }
        let decoding = probe(path, &self.cancellation);
        lock(&self.decodings).insert(identity.to_owned(), Some(decoding));
        Some(decoding)
    }

    /// `block`, held in memory as `name`.
    fn hold(&self, name: String, block: Vec<f32>) -> Arc<Vec<f32>> {
        let block = Arc::new(block);
        let mut held = lock(&self.held);
        held.push_back((name, block.clone()));
        while held.len() > HELD {
            held.pop_front();
        }
        block
    }

    /// `block`, kept as `name` where blocks are kept, and held.
    fn keep(&self, name: String, block: Vec<f32>) -> Arc<Vec<f32>> {
        if let Some(kept) = &self.kept {
            let making = kept.making("f32");
            let written = std::fs::write(&making, bytes(&block))
                .map_err(EngineError::from)
                .and_then(|()| Ok(kept.keep(&making, &name, "f32")?));
            match written {
                Ok(file) => {
                    lock(&self.used).insert(file);
                }
                // Not kept, it is decoded again next time.
                Err(_) => {
                    let _ = std::fs::remove_file(&making);
                }
            }
        }
        self.hold(name, block)
    }

    /// Block `index` of `path` as one decode from its start has it, after `lead` frames of
    /// silence. The decode goes on from where it was for a block at or after the next it
    /// reads, and starts again for one before; each block it passes is kept, so one kept or
    /// held is not decoded again.
    fn stream(&self, path: &str, identity: &str, index: i64, lead: i64) -> Result<Arc<Vec<f32>>> {
        let mut streams = lock(&self.streams);
        let reusable = streams
            .get(identity)
            .is_some_and(|stream| stream.next <= index);
        if !reusable {
            // Dropped, an earlier decode is stopped.
            streams.remove(identity);
            streams.insert(identity.to_owned(), start_stream(path, lead)?);
        }
        let decoding = Decoding::Streamed { lead };
        loop {
            if self.cancellation.is_cancelled() {
                streams.remove(identity);
                return Err(EngineError::Cancelled);
            }
            let stream = streams
                .get_mut(identity)
                .ok_or_else(|| EngineError::msg("the decode stopped"))?;
            let at = stream.next;
            let (block, ended) = stream.read()?;
            stream.next += 1;
            if ended {
                let stream = streams
                    .remove(identity)
                    .ok_or_else(|| EngineError::msg("the decode stopped"))?;
                stream.finish()?;
            }
            let block = self.keep(block_name(identity, at, decoding), block);
            if at == index {
                return Ok(block);
            }
            if ended {
                // The file ends before the block: there is nothing there, which is kept too,
                // so that it is not looked for again.
                return Ok(self.keep(block_name(identity, index, decoding), Vec::new()));
            }
        }
    }

    fn read_kept(&self, name: &str) -> Option<Vec<f32>> {
        let file = self.kept.as_ref()?.find(name, "f32")?;
        let bytes = std::fs::read(&file).ok()?;
        lock(&self.used).insert(file);
        Some(floats(&bytes))
    }

    /// Decode block `index` of `path` (shorter at the end of the file) on its own.
    fn decode(&self, path: &str, index: i64) -> Result<Vec<f32>> {
        let start = index * BLOCK;
        let seek = (start - BEFORE).max(0);
        let scratch = tempfile::Builder::new()
            .suffix(".f32")
            .tempfile()
            .map_err(|error| EngineError::msg(format!("a file to decode into: {error}")))?;
        let mut command = hidden_command(resolve_ffmpeg_bin());
        command.args(["-y", "-hide_banner", "-nostats", "-v", "error"]);
        if seek > 0 {
            command.args(["-ss", &secs(kerf_audio::time_of(seek))]);
        }
        command
            .args(["-copyts", "-start_at_zero", "-i", path, "-vn", "-af"])
            .arg(block_filters(start))
            .args(["-f", "f32le"])
            .arg(scratch.path());
        finished_well(sidecar::run(command, &self.cancellation, |_| {})?)?;
        let mut block = floats(&std::fs::read(scratch.path())?);
        block.truncate(BLOCK as usize * CHANNELS);
        Ok(block)
    }
}

impl Stream {
    /// The next block, and whether the file ends with it.
    fn read(&mut self) -> Result<(Vec<f32>, bool)> {
        use std::io::Read;
        let mut block = vec![0.0f32; BLOCK as usize * CHANNELS];
        let silent = self.lead.min(BLOCK);
        self.lead -= silent;
        let mut bytes = vec![0u8; (BLOCK - silent) as usize * CHANNELS * 4];
        let mut filled = 0;
        while filled < bytes.len() {
            match self.out.read(&mut bytes[filled..])? {
                0 => break,
                read => filled += read,
            }
        }
        let decoded = floats(&bytes[..filled]);
        let from = silent as usize * CHANNELS;
        block[from..from + decoded.len()].copy_from_slice(&decoded);
        let ended = filled < bytes.len();
        if ended {
            block.truncate(from + decoded.len());
        }
        Ok((block, ended))
    }

    /// Wait for the decode, which has ended, and fail if it did.
    fn finish(mut self) -> Result<()> {
        let status = self.sidecar.wait()?;
        let said = self
            .stderr
            .take()
            .and_then(|stderr| stderr.join().ok())
            .unwrap_or_default();
        if status.success() {
            Ok(())
        } else {
            Err(EngineError::Ffmpeg {
                code: status.code().unwrap_or(-1),
                stderr: said,
            })
        }
    }
}

/// A decode of `path` from its start, after `lead` frames of silence.
fn start_stream(path: &str, lead: i64) -> Result<Stream> {
    let mut command = hidden_command(resolve_ffmpeg_bin());
    command
        .args(["-hide_banner", "-nostats", "-v", "error", "-i", path, "-vn"])
        .args(["-af", MIX_FORMAT, "-f", "f32le", "-"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut sidecar = Sidecar::start(&mut command)?;
    let out = sidecar
        .stdout
        .take()
        .ok_or_else(|| EngineError::msg("FFmpeg's sound cannot be read"))?;
    let stderr = Some(sidecar::drain_stderr(sidecar.stderr.take()));
    Ok(Stream {
        sidecar,
        out: std::io::BufReader::with_capacity(1 << 20, out),
        stderr,
        next: 0,
        lead,
    })
}

/// How `path` is decoded, from what FFprobe says of its first sound: sought where that is
/// exact ([`Decoding::Sought`]), and from its start otherwise, and where FFprobe cannot say.
fn probe(path: &str, cancellation: &CancellationToken) -> Decoding {
    let mut command = hidden_command(resolve_ffprobe_bin());
    command.args([
        "-v",
        "error",
        "-select_streams",
        "a:0",
        "-show_entries",
        "stream=start_time,time_base,sample_rate:format=start_time",
        path,
    ]);
    let said = sidecar::output_cancellable(&mut command, cancellation)
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default();
    decoding_of(&said)
}

/// [`probe`], from what FFprobe printed: `[STREAM]` and `[FORMAT]` sections of `key=value`.
fn decoding_of(said: &str) -> Decoding {
    let (mut section, mut fields) = ("", HashMap::new());
    for line in said.lines().map(str::trim) {
        match line {
            "[STREAM]" => section = "stream",
            "[FORMAT]" => section = "format",
            _ => {
                if let Some((key, value)) = line.split_once('=') {
                    fields.insert(format!("{section}.{key}"), value.to_owned());
                }
            }
        }
    }
    let seconds = |key: &str| {
        fields
            .get(key)
            .and_then(|value| value.parse::<f64>().ok())
            .unwrap_or(0.0)
    };
    let late = seconds("stream.start_time") - seconds("format.start_time");
    let lead = (late * f64::from(RATE)).round().max(0.0) as i64;
    let rate: u32 = fields
        .get("stream.sample_rate")
        .and_then(|rate| rate.parse().ok())
        .unwrap_or(0);
    let on_samples = fields
        .get("stream.time_base")
        .and_then(|base| base.split_once('/'))
        .is_some_and(|(num, den)| {
            num == "1"
                && den
                    .parse::<u32>()
                    .is_ok_and(|den| rate > 0 && den.is_multiple_of(rate))
        });
    if fields.contains_key("stream.sample_rate")
        && late.abs() < 0.5 / f64::from(RATE)
        && on_samples
        && rate.is_multiple_of(25)
    {
        Decoding::Sought
    } else {
        Decoding::Streamed { lead }
    }
}

/// The name block `index` of the file `identity` names is kept by, decoded as `decoding` says.
fn block_name(identity: &str, index: i64, decoding: Decoding) -> String {
    let how = match decoding {
        Decoding::Sought => format!("sought {BEFORE}\n{}", block_filters(index * BLOCK)),
        Decoding::Streamed { lead } => format!("streamed {lead}\n{MIX_FORMAT}"),
    };
    let mut hash = Sha256::new();
    hash.update(format!(
        "block\n{DECODE}\n{identity}\n{index} {BLOCK}\n{how}"
    ));
    hex::encode(&hash.finalize()[..16])
}

/// FFmpeg's filters for the block starting `start` frames into a file whose times are kept.
///
/// A resampler's output falls a whole number of its samples from where its input starts, so a
/// file decoded from wherever the seek landed would be resampled between the samples a whole
/// decode has, a fraction of a sample off. So the file is first cut on a [`GRID`] step, a time
/// on both its own samples and the mix's at any common rate, then resampled, and then cut on
/// the mix's own samples, after the resampler has settled.
fn block_filters(start: i64) -> String {
    let settled = (start - BEFORE / 2).max(0) / GRID * GRID;
    format!(
        "atrim=start={},aresample={RATE},atrim=start={}:end={},asetpts=PTS-STARTPTS,\
         aformat=sample_fmts=flt:sample_rates={RATE}:channel_layouts=stereo",
        secs(kerf_audio::time_of(settled)),
        secs(kerf_audio::time_of(start)),
        secs(kerf_audio::time_of(start + BLOCK)),
    )
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn floats(bytes: &[u8]) -> Vec<f32> {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|bytes| f32::from_le_bytes(*bytes))
        .collect()
}

fn bytes(samples: &[f32]) -> Vec<u8> {
    samples
        .iter()
        .flat_map(|sample| sample.to_le_bytes())
        .collect()
}

/// The name a file's decoded sound is kept by, for as long as it is the same file decoded by the
/// same FFmpeg: `None` for one that cannot be read.
fn identity(path: &str) -> Option<String> {
    let file = std::fs::metadata(path).ok()?;
    let changed = file
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    Some(format!(
        "{}\n{}\n{path}\n{} {}",
        resolve_ffmpeg_bin(),
        ffmpeg_version(),
        file.len(),
        changed.as_nanos()
    ))
}

/// The [`Library`] of a render's media.
pub(crate) struct Media(pub(crate) Arc<Decodes>);

impl Library for Media {
    fn open(&self, path: &str) -> Option<Box<dyn Reader>> {
        let Some(identity) = identity(path) else {
            self.0.fail(format!("the sound of {path} cannot be read"));
            return None;
        };
        Some(Box::new(Blocks {
            decodes: self.0.clone(),
            path: path.to_owned(),
            identity,
            at: None,
        }))
    }
}

/// A file's sound, read a block at a time.
struct Blocks {
    decodes: Arc<Decodes>,
    path: String,
    identity: String,
    /// The block read last.
    at: Option<(i64, Arc<Vec<f32>>)>,
}

impl Reader for Blocks {
    fn read(&mut self, first: i64, out: &mut [f32]) {
        out.fill(0.0);
        let frames = (out.len() / CHANNELS) as i64;
        let mut at = first.max(0);
        while at < first + frames {
            let index = at.div_euclid(BLOCK);
            if self.at.as_ref().is_none_or(|(held, _)| *held != index) {
                let block = self.decodes.block(&self.path, &self.identity, index);
                self.at = block.map(|block| (index, block));
            }
            let end = ((index + 1) * BLOCK).min(first + frames);
            if let Some((_, block)) = &self.at {
                let from = ((at - index * BLOCK) as usize * CHANNELS).min(block.len());
                let to = ((end - index * BLOCK) as usize * CHANNELS).min(block.len());
                let into = (at - first) as usize * CHANNELS;
                out[into..into + (to - from)].copy_from_slice(&block[from..to]);
            }
            at = end;
        }
    }
}

/// Mix `frames` of `program` from sample `from` of its sequence into `file`, as stereo floats.
pub(crate) fn write(
    program: &Program,
    decodes: &Arc<Decodes>,
    from: i64,
    frames: u64,
    file: &Path,
    cancellation: &CancellationToken,
) -> Result<()> {
    let mut mixer = Mixer::new(program, Arc::new(Media(decodes.clone())), from);
    let mut out = std::io::BufWriter::new(std::fs::File::create(file)?);
    let mut block = vec![0.0f32; CHUNK * CHANNELS];
    let mut left = frames as usize;
    while left > 0 {
        if cancellation.is_cancelled() {
            return Err(EngineError::Cancelled);
        }
        let count = left.min(CHUNK);
        let block = &mut block[..count * CHANNELS];
        mixer.pull(block);
        // A file that cannot be decoded fails the mix as soon as it is read.
        decodes.check()?;
        out.write_all(&bytes(block))?;
        left -= count;
    }
    out.flush()?;
    decodes.check()
}

/// The name a render's mixed sound is kept by: the program's plan (every clip's sound, effect,
/// bus, crossfade and speed, nested sequences included), each file it reads as it is now and the
/// FFmpeg that decodes it and how, the mixer, the part of the sequence mixed, and how it is
/// encoded.
pub(crate) fn name(
    program: &Program,
    from: i64,
    frames: u64,
    encoded: &[String],
) -> Option<String> {
    let mut hash = Sha256::new();
    hash.update(format!(
        "mixed\n{MIXER}\n{DECODE}\n{program:?}\n{from} {frames}\n{encoded:?}\n{BLOCK} {BEFORE} {}\n",
        block_filters(0)
    ));
    for path in program.media() {
        hash.update(identity(path)?);
        hash.update("\n");
    }
    Some(hex::encode(&hash.finalize()[..16]))
}
