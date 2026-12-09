//! A render's sound as `kerf_audio` mixes it: the same mix playback plays and audio-reactive
//! pictures read, written as stereo floats for FFmpeg to encode.
//!
//! The mixer reads media through a [`Library`]. Here FFmpeg decodes each file [`BLOCK`] frames
//! at a time, as stereo floats at the mix's rate, and each block is kept beside the render's
//! stretches, named by the FFmpeg that decoded it, the file as it is now, and where the block is.
//! A block is the samples decoding the whole file has there ([`Way`]). FFmpeg's own seek
//! lands near a block, not on it: into AAC it starts up to a frame (about 1024 samples) off, by
//! an amount that changes along the file. So where a file's times are exact, a block is decoded
//! from [`BEFORE`] it, with the file's own times kept, and cut where its times say (see
//! [`block_filters`]); where they are not, the file is decoded from its start, on as the mix
//! reads on, and what it passes on the way that the program reads too is kept, so that nothing
//! is decoded from the start twice ([`Program::reads`]). What the mixer reads is decoded when it
//! is first read, so nothing the mix needs (a grain reaching back, a nested sequence mixed from
//! before where it is heard) can be missed.

use crate::sections::{self, Kept};
use kerf_audio::{Library, Mixer, Program, Reader, CHANNELS, RATE};
use kerf_core::program::secs;
use kerf_media::error::{EngineError, Result};
use kerf_media::ffmpeg_encode::{ffmpeg_version, finished_well};
use kerf_media::process::ffmpeg::{
    hidden_command, probe_timeout, resolve_ffmpeg_bin, resolve_ffprobe_bin,
};
use kerf_media::process::sidecar::{self, CancellationToken, Sidecar};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Frames of a file decoded at once: ten seconds.
const BLOCK: i64 = 480_000;
/// How far before a block FFmpeg is asked to seek: one second, more than an AAC frame or a
/// keyframe-less stretch of most files reaches, and long enough for a resampler to settle.
const BEFORE: i64 = 48_000;
/// A twenty-fifth of a second, in frames: a whole number of samples at 48 kHz, 44.1 kHz and every
/// other rate media commonly has, all multiples of 25 Hz.
const GRID: i64 = 1_920;
/// Blocks held in memory at once, besides those a reader is on: about 120 MB. Only blocks read
/// are held; those a decode from a file's start passes are kept on disk, so that one file read
/// on does not put out another's.
const HELD: usize = 32;
/// Decodes from a file's start running at once, at most: starting another stops the one read
/// least lately, whose blocks the program reads are kept already.
const STREAMS: usize = 8;
/// How far around what the program reads of a file a decode from its start keeps the blocks it
/// passes: a second, more than an effect looks ahead or a grain reaches back.
const MARGIN: i64 = 48_000;
/// How often what stops a decode looks for a cancel.
const WATCH: Duration = Duration::from_millis(20);
/// Frames mixed at a time.
const CHUNK: usize = 1 << 16;
/// What changes whenever the mixer would mix the same program otherwise; part of the name the
/// sound of a render is kept by.
pub(crate) const MIXER: &str = "kerf-audio 1";
/// What changes whenever a file would be decoded into other samples; part of the names blocks
/// and a render's sound are kept by.
pub(crate) const DECODE: &str = "decode 3";
/// The filters every decode ends with: stereo floats at the mix's rate.
const MIX_FORMAT: &str = "aformat=sample_fmts=flt:sample_rates=48000:channel_layouts=stereo";

/// Which of a file's streams is its sound, and how it is decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Decoding {
    /// The stream FFmpeg decodes when none is named, by its index in the file.
    stream: usize,
    way: Way,
}

/// How a file's sound is decoded into blocks. Either way a block is the samples a decode of
/// the whole file from its start has there, after as much silence as the file's sound starts
/// after the file does: when it is heard, as playback times it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Way {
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
    /// When it was read last, counted in reads of any stream.
    last: u64,
    /// Set once it is dropped, for what stops it on a cancel to end with it.
    gone: Arc<AtomicBool>,
}

/// Media files' sound for the mixer, decoded by FFmpeg a block at a time.
pub(crate) struct Decodes {
    kept: Option<Kept>,
    /// Where blocks go that cost a decode from a file's start, when they are not kept: files
    /// that go with this.
    scratch: Option<PathBuf>,
    cancellation: CancellationToken,
    /// Blocks read lately, by name, the latest last.
    held: Mutex<VecDeque<(String, Arc<Vec<f32>>)>>,
    /// Blocks decoded from a file's start, by name, where nothing is kept.
    passed: Mutex<HashMap<String, tempfile::NamedTempFile>>,
    /// The kept files read, which a render marks as used.
    used: Mutex<BTreeSet<PathBuf>>,
    /// What went wrong first, which the mix reads as silence and the render fails with.
    failed: Mutex<Option<String>>,
    /// How each file is decoded, by its identity; `None` for one that could not be, which is
    /// not tried again.
    decodings: Mutex<HashMap<String, Option<Decoding>>>,
    /// The blocks the programs mixed read of each file, by path.
    needs: Mutex<HashMap<String, BTreeSet<i64>>>,
    /// The first block past each file's end, by identity, where it is known; `None` where it
    /// was looked for among what is kept and not found.
    ends: Mutex<HashMap<String, Option<i64>>>,
    /// How many of the mixer's readers each file has, by identity.
    readers: Mutex<HashMap<String, usize>>,
    /// The files being decoded from their start, by identity.
    streams: Mutex<HashMap<String, Stream>>,
    /// Reads of the streams so far.
    reads: AtomicU64,
}

impl std::fmt::Debug for Decodes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Decodes")
            .field("kept", &self.kept)
            .finish_non_exhaustive()
    }
}

impl Decodes {
    /// Blocks kept in `kept`, or where there is none, those that cost a decode from a file's
    /// start in `scratch` (the system's temporary folder when `None`) for as long as this is.
    pub(crate) fn new(
        kept: Option<Kept>,
        scratch: Option<PathBuf>,
        cancellation: &CancellationToken,
    ) -> Arc<Self> {
        Arc::new(Self {
            kept,
            scratch,
            cancellation: cancellation.clone(),
            held: Mutex::new(VecDeque::new()),
            passed: Mutex::new(HashMap::new()),
            used: Mutex::new(BTreeSet::new()),
            failed: Mutex::new(None),
            decodings: Mutex::new(HashMap::new()),
            needs: Mutex::new(HashMap::new()),
            ends: Mutex::new(HashMap::new()),
            readers: Mutex::new(HashMap::new()),
            streams: Mutex::new(HashMap::new()),
            reads: AtomicU64::new(0),
        })
    }

    /// The kept files read, which a render marks as used.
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

    /// Note the blocks of each file that mixing `frames` of `program` from sample `from` reads:
    /// those a decode from a file's start passes on the way to another are kept for it.
    fn need(&self, program: &Program, from: i64, frames: u64) {
        let to = from.saturating_add(i64::try_from(frames).unwrap_or(i64::MAX));
        let mut needs = lock(&self.needs);
        for (path, first, last) in program.reads(from, to, MARGIN) {
            let (first, last) = (first.max(0) / BLOCK, (last - 1).max(0) / BLOCK);
            needs
                .entry(path.to_owned())
                .or_default()
                .extend(first..=last);
        }
    }

    /// A reader of the file `identity` names opens.
    fn opened(&self, identity: &str) {
        *lock(&self.readers).entry(identity.to_owned()).or_default() += 1;
    }

    /// A reader of the file `identity` names, at `path`, is done. Once it has none, its decode
    /// from its start stops, unless the program reads on further into it.
    fn closed(&self, path: &str, identity: &str) {
        {
            let mut readers = lock(&self.readers);
            let count = readers.entry(identity.to_owned()).or_default();
            *count = count.saturating_sub(1);
            if *count > 0 {
                return;
            }
        }
        let mut streams = lock(&self.streams);
        let Some(next) = streams.get(identity).map(|stream| stream.next) else {
            return;
        };
        let ahead = lock(&self.needs)
            .get(path)
            .is_some_and(|blocks| blocks.range(next..).next().is_some());
        if !ahead {
            // Dropped, it is stopped.
            streams.remove(identity);
        }
    }

    /// Block `index` of the file `identity` names, at `path`.
    /// `None` once the file has failed to decode: it is not tried again.
    fn block(&self, path: &str, identity: &str, index: i64) -> Option<Arc<Vec<f32>>> {
        let decoding = self.decoding(path, identity)?;
        if self.end(identity, decoding).is_some_and(|end| index >= end) {
            return Some(Arc::new(Vec::new()));
        }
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
        let decoded = match decoding.way {
            Way::Sought => self.decode(path, decoding.stream, index).map(|block| {
                self.ends_in(identity, decoding, index, &block);
                self.keep(name, block, false)
            }),
            Way::Streamed { .. } => self.stream(path, identity, index, decoding),
        };
        counted(0, 1);
        match decoded {
            Ok(block) => Some(block),
            Err(EngineError::Cancelled) => None,
            Err(error) => {
                self.fail(format!("decoding the sound of {path}: {error}"));
                lock(&self.decodings).insert(identity.to_owned(), None);
                None
            }
        }
    }

    /// How the file `identity` names, at `path`, is decoded: `None` once it has failed to.
    fn decoding(&self, path: &str, identity: &str) -> Option<Decoding> {
        if let Some(known) = lock(&self.decodings).get(identity) {
            return *known;
        }
        match probe(path, &self.cancellation) {
            Ok(decoding) => {
                lock(&self.decodings).insert(identity.to_owned(), Some(decoding));
                Some(decoding)
            }
            // Asked again, a probe that was stopped is tried again.
            Err(EngineError::Cancelled) => None,
            Err(error) => {
                // The one try at decoding the file, counted as a decode tried is.
                if self.kept.is_some() {
                    sections::count_sound_clips(0, 1);
                }
                self.fail(format!("decoding the sound of {path}: {error}"));
                lock(&self.decodings).insert(identity.to_owned(), None);
                None
            }
        }
    }

    /// The first block past the end of the file `identity` names, where that is known: found
    /// by a decode, or kept by an earlier one.
    fn end(&self, identity: &str, decoding: Decoding) -> Option<i64> {
        if let Some(known) = lock(&self.ends).get(identity) {
            return *known;
        }
        let kept = self.kept.as_ref()?;
        let end = kept
            .find(&end_name(identity, decoding), "end")
            .and_then(|file| {
                let end = std::fs::read_to_string(&file).ok()?.trim().parse().ok()?;
                lock(&self.used).insert(file);
                Some(end)
            });
        lock(&self.ends).insert(identity.to_owned(), end);
        end
    }

    /// Note where the file `identity` names ends, if block `index` of it, `block`, is its last.
    fn ends_in(&self, identity: &str, decoding: Decoding, index: i64, block: &[f32]) {
        if block.len() >= BLOCK as usize * CHANNELS {
            return;
        }
        let end = if block.is_empty() { index } else { index + 1 };
        lock(&self.ends).insert(identity.to_owned(), Some(end));
        if let Some(kept) = &self.kept {
            let making = kept.making("end");
            let written = std::fs::write(&making, end.to_string())
                .and_then(|()| kept.keep(&making, &end_name(identity, decoding), "end"));
            match written {
                Ok(file) => {
                    lock(&self.used).insert(file);
                }
                Err(_) => {
                    let _ = std::fs::remove_file(&making);
                }
            }
        }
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

    /// `block`, stored as `name` and held.
    fn keep(&self, name: String, block: Vec<f32>, costly: bool) -> Arc<Vec<f32>> {
        self.store(&name, &block, costly);
        self.hold(name, block)
    }

    /// `block` kept as `name` where blocks are kept; where they are not, one that would cost a
    /// decode from the file's start again (`costly`) is kept for as long as this is.
    fn store(&self, name: &str, block: &[f32], costly: bool) {
        if let Some(kept) = &self.kept {
            let making = kept.making("f32");
            let written = std::fs::write(&making, bytes(block))
                .and_then(|()| kept.keep(&making, name, "f32"));
            match written {
                Ok(file) => {
                    lock(&self.used).insert(file);
                }
                // Not kept, it is decoded again next time.
                Err(_) => {
                    let _ = std::fs::remove_file(&making);
                }
            }
        } else if costly {
            let mut file = tempfile::Builder::new();
            file.prefix("kerf-block-").suffix(".f32");
            let file = match &self.scratch {
                Some(folder) => file.tempfile_in(folder),
                None => file.tempfile(),
            };
            // Not kept, it is decoded again if it is read again.
            if let Ok(mut file) = file
                && file.write_all(&bytes(block)).is_ok()
            {
                lock(&self.passed).insert(name.to_owned(), file);
            }
        }
    }

    fn read_kept(&self, name: &str) -> Option<Vec<f32>> {
        if let Some(kept) = &self.kept {
            let file = kept.find(name, "f32")?;
            let bytes = std::fs::read(&file).ok()?;
            lock(&self.used).insert(file);
            return Some(floats(&bytes));
        }
        let passed = lock(&self.passed);
        Some(floats(&std::fs::read(passed.get(name)?.path()).ok()?))
    }

    /// Block `index` of `path` as one decode from its start has it. The decode goes on from
    /// where it was for a block at or after the next it reads, and starts again for one before.
    /// Of the blocks it passes on the way, those the program reads are kept, so a reader that
    /// reads them later, or backward, does not start it again.
    fn stream(
        &self,
        path: &str,
        identity: &str,
        index: i64,
        decoding: Decoding,
    ) -> Result<Arc<Vec<f32>>> {
        let needed = lock(&self.needs).get(path).cloned().unwrap_or_default();
        let mut streams = lock(&self.streams);
        if streams
            .get(identity)
            .is_none_or(|stream| stream.next > index)
        {
            // Dropped, an earlier decode is stopped.
            streams.remove(identity);
            if streams.len() >= STREAMS
                && let Some(least) = streams
                    .iter()
                    .min_by_key(|(_, stream)| stream.last)
                    .map(|(least, _)| least.clone())
            {
                streams.remove(&least);
            }
            let stream = Stream::start(path, decoding, &self.cancellation)?;
            streams.insert(identity.to_owned(), stream);
        }
        loop {
            let stream = streams
                .get_mut(identity)
                .ok_or_else(|| EngineError::msg("the decode stopped"))?;
            stream.last = self.reads.fetch_add(1, Ordering::Relaxed);
            let at = stream.next;
            let read = stream.read();
            // A decode stopped by a cancel reads as one that ended.
            if self.cancellation.is_cancelled() {
                streams.remove(identity);
                return Err(EngineError::Cancelled);
            }
            let (block, ended) = match read {
                Ok(read) => read,
                Err(error) => {
                    streams.remove(identity);
                    return Err(error);
                }
            };
            stream.next += 1;
            sections::count_streamed();
            if ended {
                let stream = streams
                    .remove(identity)
                    .ok_or_else(|| EngineError::msg("the decode stopped"))?;
                stream.finish()?;
                self.ends_in(identity, decoding, at, &block);
            }
            let name = block_name(identity, at, decoding);
            if at == index {
                return Ok(self.keep(name, block, true));
            }
            if needed.contains(&at) {
                self.store(&name, &block, true);
            }
            if ended {
                // The file ends before the block: there is nothing there.
                return Ok(Arc::new(Vec::new()));
            }
        }
    }

    /// Decode block `index` of stream `stream` of `path` (shorter at the end of the file) on
    /// its own.
    fn decode(&self, path: &str, stream: usize, index: i64) -> Result<Vec<f32>> {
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
            .args(["-copyts", "-start_at_zero", "-i", path, "-map"])
            .arg(format!("0:{stream}"))
            .arg("-af")
            .arg(block_filters(start))
            .args(["-f", "f32le"])
            .arg(scratch.path());
        sections::count_sought();
        finished_well(sidecar::run(command, &self.cancellation, |_| {})?)?;
        let mut block = floats(&std::fs::read(scratch.path())?);
        block.truncate(BLOCK as usize * CHANNELS);
        Ok(block)
    }
}

impl Stream {
    /// A decode of `path` from its start, after the silence before its sound. A cancel stops
    /// it wherever it is, its pipe read or not.
    fn start(path: &str, decoding: Decoding, cancellation: &CancellationToken) -> Result<Self> {
        let Way::Streamed { lead } = decoding.way else {
            return Err(EngineError::msg(
                "a sound sought is not decoded from its start",
            ));
        };
        let mut command = hidden_command(resolve_ffmpeg_bin());
        command
            .args([
                "-hide_banner",
                "-nostats",
                "-v",
                "error",
                "-i",
                path,
                "-map",
            ])
            .arg(format!("0:{}", decoding.stream))
            .args(["-af", MIX_FORMAT, "-f", "f32le", "-"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut sidecar = Sidecar::start(&mut command)?;
        let out = sidecar
            .stdout
            .take()
            .ok_or_else(|| EngineError::msg("FFmpeg's sound cannot be read"))?;
        let stderr = Some(sidecar::drain_stderr(sidecar.stderr.take()));
        let gone = Arc::new(AtomicBool::new(false));
        let (stopper, watching, cancellation) =
            (sidecar.stopper(), gone.clone(), cancellation.clone());
        std::thread::spawn(move || {
            while !watching.load(Ordering::Relaxed) {
                if cancellation.is_cancelled() {
                    stopper.stop(sidecar::GRACE);
                    return;
                }
                std::thread::sleep(WATCH);
            }
        });
        sections::count_stream_opened();
        Ok(Self {
            sidecar,
            out: std::io::BufReader::with_capacity(1 << 20, out),
            stderr,
            next: 0,
            lead,
            last: 0,
            gone,
        })
    }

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

impl Drop for Stream {
    fn drop(&mut self) {
        self.gone.store(true, Ordering::Relaxed);
        sections::count_stream_closed();
    }
}

/// Which of `path`'s sounds FFmpeg decodes, and how, from what FFprobe says of them. It fails
/// where FFprobe cannot say, or has not within [`probe_timeout`], and for a file with no sound.
fn probe(path: &str, cancellation: &CancellationToken) -> Result<Decoding> {
    let mut command = hidden_command(resolve_ffprobe_bin());
    command.args([
        "-v",
        "error",
        "-select_streams",
        "a",
        "-show_entries",
        "stream=index,channels,start_time,time_base,sample_rate:stream_disposition=default:\
         format=start_time",
        path,
    ]);
    let output = output_within(&mut command, cancellation, probe_timeout())?;
    if !output.status.success() {
        let said = String::from_utf8_lossy(&output.stderr);
        return Err(EngineError::msg(format!(
            "FFprobe cannot read it: {}",
            said.trim()
        )));
    }
    decoding_of(&String::from_utf8_lossy(&output.stdout))
        .ok_or_else(|| EngineError::msg("FFprobe finds no sound in it"))
}

/// What `command` printed, run to its end; stopped by `cancellation`, or once it has run for
/// `timeout`, which fails.
fn output_within(
    command: &mut Command,
    cancellation: &CancellationToken,
    timeout: Duration,
) -> Result<std::process::Output> {
    fn reading<R: std::io::Read + Send + 'static>(
        pipe: Option<R>,
    ) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                // What was read before an error is what there is.
                let _ = pipe.read_to_end(&mut bytes);
            }
            bytes
        })
    }
    if cancellation.is_cancelled() {
        return Err(EngineError::Cancelled);
    }
    let mut sidecar = Sidecar::start(
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )?;
    let stdout = reading(sidecar.stdout.take());
    let stderr = reading(sidecar.stderr.take());
    let started = Instant::now();
    loop {
        if let Some(status) = sidecar.try_wait()? {
            return Ok(std::process::Output {
                status,
                stdout: stdout.join().unwrap_or_default(),
                stderr: stderr.join().unwrap_or_default(),
            });
        }
        if cancellation.is_cancelled() {
            sidecar.stopper().stop(sidecar::GRACE);
            sidecar.kill();
            return Err(EngineError::Cancelled);
        }
        if started.elapsed() > timeout {
            sidecar.kill();
            return Err(EngineError::msg(format!(
                "FFprobe did not say what it holds within {} ms (KERF_PROBE_TIMEOUT_MS)",
                timeout.as_millis()
            )));
        }
        std::thread::sleep(WATCH);
    }
}

/// [`probe`], from what FFprobe printed: a `[STREAM]` section of `key=value` for each sound and
/// a `[FORMAT]` one; what a `[PROGRAM]` repeats of the streams is passed over. `None` where
/// there is no sound.
///
/// The sound is the one FFmpeg decodes when no stream is named, chosen as it chooses: the
/// default one before others, then the one with the most channels, then the first. FFmpeg
/// also puts a stream it read no packets of while probing behind the rest, which FFprobe does
/// not say; such a stream has nothing to decode.
fn decoding_of(said: &str) -> Option<Decoding> {
    let (mut streams, mut format) = (Vec::<HashMap<&str, &str>>::new(), HashMap::new());
    let (mut section, mut program) = ("", false);
    for line in said.lines().map(str::trim) {
        match line {
            "[PROGRAM]" => program = true,
            "[/PROGRAM]" => program = false,
            _ if program => {}
            "[STREAM]" => {
                section = "stream";
                streams.push(HashMap::new());
            }
            "[FORMAT]" => section = "format",
            _ => {
                if let Some((key, value)) = line.split_once('=') {
                    match section {
                        "stream" => {
                            if let Some(stream) = streams.last_mut() {
                                stream.insert(key, value);
                            }
                        }
                        "format" => {
                            format.insert(key, value);
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    let number = |fields: &HashMap<&str, &str>, key: &str| -> Option<f64> {
        fields.get(key).and_then(|value| value.parse().ok())
    };
    let score = |stream: &HashMap<&str, &str>| {
        let default = stream.get("DISPOSITION:default") == Some(&"1");
        number(stream, "channels").unwrap_or(0.0) + if default { 5e6 } else { 0.0 }
    };
    let mut chosen: Option<&HashMap<&str, &str>> = None;
    for stream in &streams {
        if chosen.is_none_or(|best| score(stream) > score(best)) {
            chosen = Some(stream);
        }
    }
    let stream = chosen?;
    let index = stream.get("index")?.parse().ok()?;
    let late =
        number(stream, "start_time").unwrap_or(0.0) - number(&format, "start_time").unwrap_or(0.0);
    let lead = (late * f64::from(RATE)).round().max(0.0) as i64;
    let rate: u32 = stream
        .get("sample_rate")
        .and_then(|rate| rate.parse().ok())
        .unwrap_or(0);
    let on_samples = stream
        .get("time_base")
        .and_then(|base| base.split_once('/'))
        .is_some_and(|(num, den)| {
            num == "1"
                && den
                    .parse::<u32>()
                    .is_ok_and(|den| rate > 0 && den.is_multiple_of(rate))
        });
    let way = if rate > 0
        && late.abs() < 0.5 / f64::from(RATE)
        && on_samples
        && rate.is_multiple_of(25)
    {
        Way::Sought
    } else {
        Way::Streamed { lead }
    };
    Some(Decoding { stream: index, way })
}

/// The name block `index` of the file `identity` names is kept by, decoded as `decoding` says.
fn block_name(identity: &str, index: i64, decoding: Decoding) -> String {
    let how = match decoding.way {
        Way::Sought => format!("sought {BEFORE}\n{}", block_filters(index * BLOCK)),
        Way::Streamed { lead } => format!("streamed {lead}\n{MIX_FORMAT}"),
    };
    let mut hash = Sha256::new();
    hash.update(format!(
        "block\n{DECODE}\n{identity}\n{} {index} {BLOCK}\n{how}",
        decoding.stream
    ));
    hex::encode(&hash.finalize()[..16])
}

/// The name where the file `identity` names ends is kept by.
fn end_name(identity: &str, decoding: Decoding) -> String {
    let mut hash = Sha256::new();
    hash.update(format!("end\n{DECODE}\n{identity}\n{decoding:?} {BLOCK}"));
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
/// same FFmpeg and probed by the same FFprobe, which choose its sound and how it is decoded:
/// `None` for one that cannot be read.
fn identity(path: &str) -> Option<String> {
    let file = std::fs::metadata(path).ok()?;
    let changed = file
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    Some(format!(
        "{}\n{}\n{}\n{path}\n{} {}",
        resolve_ffmpeg_bin(),
        ffmpeg_version(),
        resolve_ffprobe_bin(),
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
        self.0.opened(&identity);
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

impl Drop for Blocks {
    fn drop(&mut self) {
        self.decodes.closed(&self.path, &self.identity);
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
    decodes.need(program, from, frames);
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
/// FFmpeg and FFprobe that decode it and say how, the mixer, the part of the sequence mixed,
/// and how it is encoded.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[expect(
        clippy::disallowed_methods,
        reason = "a test runs the programs it checks, and git or FFmpeg to set itself up, and waits on each"
    )]
    fn ffmpeg(args: &[&str]) -> Vec<u8> {
        let output = Command::new(resolve_ffmpeg_bin())
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(args)
            .output()
            .expect("run ffmpeg");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    #[test]
    fn a_decode_from_the_start_read_backward_starts_again_and_reads_the_same() {
        #[expect(
            clippy::disallowed_methods,
            reason = "a test runs the programs it checks, and git or FFmpeg to set itself up, and waits on each"
        )]
        let missing = Command::new(resolve_ffmpeg_bin())
            .arg("-version")
            .output()
            .is_err();
        if missing {
            eprintln!("skipping: FFmpeg is unavailable");
            return;
        }
        let directory = tempfile::tempdir().expect("a folder");
        // Matroska keeps milliseconds, so its sound is decoded from its start.
        let path = directory.path().join("noise.mkv");
        let path = path.to_str().expect("UTF-8");
        ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "anoisesrc=color=pink:sample_rate=48000:seed=3:amplitude=0.3:d=25",
            "-ac",
            "2",
            "-c:a",
            "flac",
            path,
        ]);
        let whole = floats(&ffmpeg(&[
            "-i", path, "-af", MIX_FORMAT, "-f", "f32le", "-",
        ]));
        let decodes = Decodes::new(None, None, &CancellationToken::new());
        let identity = identity(path).expect("the file");
        let decoding = decodes.decoding(path, &identity).expect("probed");
        assert_eq!(decoding.way, Way::Streamed { lead: 0 });
        // Nothing says what is read, so the decode keeps nothing it passes: block 0, read after
        // block 2, is decoded again from the start.
        let block = |index: i64| decodes.block(path, &identity, index).expect("decoded");
        let span = |index: usize| {
            let size = BLOCK as usize * CHANNELS;
            &whole[(index * size).min(whole.len())..((index + 1) * size).min(whole.len())]
        };
        assert_eq!(block(2).as_slice(), span(2));
        assert_eq!(block(0).as_slice(), span(0));
        assert_eq!(block(1).as_slice(), span(1));
        // Past the file's end there is nothing.
        assert!(block(3).is_empty());
        decodes.check().expect("no failure");
    }

    #[test]
    fn the_sound_is_the_stream_ffmpeg_chooses() {
        let said = "[PROGRAM]\n[STREAM]\nindex=1\nchannels=2\n[/STREAM]\n[/PROGRAM]\n\
                    [STREAM]\nindex=1\nsample_rate=48000\nchannels=2\ntime_base=1/48000\n\
                    start_time=0.000000\nDISPOSITION:default=0\n[/STREAM]\n\
                    [STREAM]\nindex=2\nsample_rate=48000\nchannels=6\ntime_base=1/48000\n\
                    start_time=0.040000\nDISPOSITION:default=0\n[/STREAM]\n\
                    [FORMAT]\nstart_time=0.000000\n[/FORMAT]\n";
        assert_eq!(
            decoding_of(said),
            Some(Decoding {
                stream: 2,
                way: Way::Streamed { lead: 1_920 }
            })
        );
        // A default stream comes before one with more channels.
        let defaulted = said.replacen("DISPOSITION:default=0", "DISPOSITION:default=1", 1);
        assert_eq!(
            decoding_of(&defaulted),
            Some(Decoding {
                stream: 1,
                way: Way::Sought
            })
        );
        assert_eq!(decoding_of("[FORMAT]\nstart_time=0\n[/FORMAT]\n"), None);
    }
}
