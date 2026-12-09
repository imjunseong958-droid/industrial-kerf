//! Where a mixer reads the sound of media files: stereo at [`RATE`](crate::RATE), from any
//! frame. Decoding is the caller's; this crate only reads what a [`Reader`] gives.

use std::sync::Arc;

/// A file's sound, stereo at [`RATE`](crate::RATE), counted in frames from its start.
pub trait Reader: Send {
    /// Frames `[first, first + out.len() / 2)`, interleaved, into `out`; silence where the file
    /// has none, before its start and past its end. A reader that streams is read forward most
    /// of the time and may be slower when asked for what it passed.
    fn read(&mut self, first: i64, out: &mut [f32]);
}

/// Opens the sound of media files by path.
pub trait Library: Send + Sync {
    /// A reader of `path`'s sound; `None` for a file with none, or one that cannot be read, which
    /// is then silent.
    fn open(&self, path: &str) -> Option<Box<dyn Reader>>;
}

/// A sound decoded whole: interleaved stereo frames from the file's start.
#[derive(Clone, Debug)]
pub struct Decoded(pub Arc<Vec<f32>>);

impl Reader for Decoded {
    fn read(&mut self, first: i64, out: &mut [f32]) {
        copy_from(&self.0, first, out);
    }
}

/// Frames of `sound` from `first` into `out`, silence outside it.
pub(crate) fn copy_from(sound: &[f32], first: i64, out: &mut [f32]) {
    let frames = (sound.len() / 2) as i64;
    let wanted = (out.len() / 2) as i64;
    let (lo, hi) = (first.clamp(0, frames), (first + wanted).clamp(0, frames));
    out.fill(0.0);
    if lo < hi {
        let into = ((lo - first) * 2) as usize;
        let count = ((hi - lo) * 2) as usize;
        let from = (lo * 2) as usize;
        out[into..into + count].copy_from_slice(&sound[from..from + count]);
    }
}
