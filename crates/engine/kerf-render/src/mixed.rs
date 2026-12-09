//! A render's sound as `kerf_audio` mixes it: the same mix playback plays and audio-reactive
//! pictures read, written as stereo floats for FFmpeg to encode.
//!
//! The mixer reads media through a [`Library`]. Here FFmpeg decodes each file [`BLOCK`] frames
//! at a time, as stereo floats at the mix's rate, and each block is kept beside the render's
//! stretches, named by the FFmpeg that decoded it, the file as it is now, and where the block is.
//! FFmpeg's own seek lands near a block, not on it: into AAC it starts up to a frame (about
//! 1024 samples) off, by an amount that changes along the file. So a block is decoded from
//! [`BEFORE`] it, with the file's own times kept, and cut where its times say, which gives the
//! samples decoding the whole file would (see [`block_filters`]). What the mixer reads is decoded
//! when it is first read, so nothing the mix needs (a grain reaching back, a nested sequence
//! mixed from before where it is heard) can be missed.

use crate::sections::{self, Kept};
use kerf_audio::{Library, Mixer, Program, Reader, CHANNELS, RATE};
use kerf_core::program::secs;
use kerf_media::error::{EngineError, Result};
use kerf_media::ffmpeg_encode::{ffmpeg_version, finished_well};
use kerf_media::process::ffmpeg::{hidden_command, resolve_ffmpeg_bin};
use kerf_media::process::sidecar::{self, CancellationToken};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, VecDeque};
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
    fn block(&self, path: &str, identity: &str, index: i64) -> Option<Arc<Vec<f32>>> {
        let mut hash = Sha256::new();
        hash.update(format!(
            "block\n{identity}\n{index} {BEFORE}\n{}",
            block_filters(index * BLOCK)
        ));
        let name = hex::encode(&hash.finalize()[..16]);
        {
            let mut held = lock(&self.held);
            if let Some(at) = held.iter().position(|(held, _)| *held == name) {
                let found = held.remove(at)?;
                let block = found.1.clone();
                held.push_back(found);
                return Some(block);
            }
        }
        // Counted as the clips the graph decodes are, where they are kept: kept, or decoded now.
        let counted = |kept, decoded| {
            if self.kept.is_some() {
                sections::count_sound_clips(kept, decoded);
            }
        };
        let block = match self.read_kept(&name) {
            Some(block) => {
                counted(1, 0);
                block
            }
            None => match self.decode(path, index, &name) {
                Ok(block) => {
                    counted(0, 1);
                    block
                }
                Err(error) => {
                    self.fail(format!("decoding the sound of {path}: {error}"));
                    return None;
                }
            },
        };
        let block = Arc::new(block);
        let mut held = lock(&self.held);
        held.push_back((name, block.clone()));
        while held.len() > HELD {
            held.pop_front();
        }
        Some(block)
    }

    fn read_kept(&self, name: &str) -> Option<Vec<f32>> {
        let file = self.kept.as_ref()?.find(name, "f32")?;
        let bytes = std::fs::read(&file).ok()?;
        lock(&self.used).insert(file);
        Some(floats(&bytes))
    }

    /// Decode block `index` of `path` (shorter at the end of the file), and keep it as `name`.
    fn decode(&self, path: &str, index: i64, name: &str) -> Result<Vec<f32>> {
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
        if let Some(kept) = &self.kept {
            let making = kept.making("f32");
            let written = std::fs::write(&making, bytes(&block))
                .map_err(EngineError::from)
                .and_then(|()| Ok(kept.keep(&making, name, "f32")?));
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
        Ok(block)
    }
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
        "mixed\n{MIXER}\n{program:?}\n{from} {frames}\n{encoded:?}\n{BLOCK} {BEFORE} {}\n",
        block_filters(0)
    ));
    for path in program.media() {
        hash.update(identity(path)?);
        hash.update("\n");
    }
    Some(hex::encode(&hash.finalize()[..16]))
}
