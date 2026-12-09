//! Load caller-supplied PNG or video files as [`kerf_render::still::KpbExtraPass`] buffers
//! (for `"projected"` appearance plates and `"trust"` epistemic certainty maps).

use kerf_media::error::{EngineError, Result};
use kerf_model::Time;
use kerf_render::still::KpbExtraPass;
use std::io::Read;
use std::path::Path;

const MAX_EXTRA_PASS_SIDE: u32 = 8192;
const MAX_EXTRA_PASS_FRAMES: usize = 4096;

/// Owned frame buffer ready to borrow as a [`KpbExtraPass`] when packing a `.kpb` bundle.
#[derive(Clone, Debug)]
pub struct OwnedKpbExtraPass {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub frames: u32,
    pub channels: u8,
    pub data: Vec<u8>,
    pub nearest: bool,
}

impl OwnedKpbExtraPass {
    /// Borrow this buffer as a [`KpbExtraPass`] for [`kerf_render::still::MultipassBundleSpec`].
    pub fn as_kpb(&self) -> KpbExtraPass<'_> {
        KpbExtraPass {
            name: &self.name,
            width: self.width,
            height: self.height,
            frames: self.frames,
            channels: self.channels,
            data: &self.data,
            nearest: self.nearest,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileMagic {
    Png,
    StillOther,
    VideoOrOther,
}

fn sniff_magic(path: &Path) -> Result<FileMagic> {
    let pre = std::fs::metadata(path)
        .map_err(|e| EngineError::msg(format!("reading `{}`: {e}", path.display())))?;
    if !pre.is_file() {
        return Err(EngineError::msg(format!(
            "`{}` is not a regular file",
            path.display()
        )));
    }
    let mut f = std::fs::File::open(path)
        .map_err(|e| EngineError::msg(format!("opening `{}`: {e}", path.display())))?;
    let post = f
        .metadata()
        .map_err(|e| EngineError::msg(format!("stat `{}`: {e}", path.display())))?;
    if !post.is_file() {
        return Err(EngineError::msg(format!(
            "`{}` is not a regular file",
            path.display()
        )));
    }
    let mut head = [0u8; 12];
    let mut filled = 0usize;
    while filled < head.len() {
        match f.read(&mut head[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(EngineError::msg(format!(
                    "reading `{}`: {e}",
                    path.display()
                )));
            }
        }
    }
    if filled >= 8 && head[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return Ok(FileMagic::Png);
    }
    if (filled >= 3 && head[..3] == [0xFF, 0xD8, 0xFF])
        || (filled >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP")
    {
        return Ok(FileMagic::StillOther);
    }
    Ok(FileMagic::VideoOrOther)
}

/// Options for loading an external PNG or video pass via [`load_kpb_extra_pass`].
#[derive(Clone, Copy, Debug)]
pub struct KpbExtraLoadOptions<'a> {
    pub name: &'a str,
    pub target_size: (u32, u32),
    pub fps: u32,
    pub frame_count: usize,
    pub still_at: Option<Time>,
    pub channels: u8,
    pub nearest: bool,
}

/// Load a PNG image or video file into an [`OwnedKpbExtraPass`] ready for `KPB1` packing.
///
/// - PNG files are decoded losslessly in pure Rust (`kerf_world::projection::read_png_rgb` /
///   `read_png_grey`) with zero FFmpeg overhead and broadcast across the bundle's frames.
/// - Video (or JPEG/WebP) files are decoded in a single bounded aspect-preserving cover-crop pass
///   (`kerf_media::media::index::cover_frames`), handling rotation/SAR cleanly and stopping after
///   `frame_count` frames.
pub fn load_kpb_extra_pass(
    path: &Path,
    opts: &KpbExtraLoadOptions<'_>,
) -> Result<OwnedKpbExtraPass> {
    let name = opts.name;
    let channels = opts.channels;
    if !matches!(channels, 1 | 3) {
        return Err(EngineError::msg(format!(
            "extra pass `{name}` channels must be 1 or 3, got {channels}"
        )));
    }
    if opts.target_size.0 == 0
        || opts.target_size.1 == 0
        || opts.target_size.0 > MAX_EXTRA_PASS_SIDE
        || opts.target_size.1 > MAX_EXTRA_PASS_SIDE
    {
        return Err(EngineError::msg(format!(
            "extra pass `{name}` target size {}x{} must be within 1..={MAX_EXTRA_PASS_SIDE}",
            opts.target_size.0, opts.target_size.1
        )));
    }
    if opts.still_at.is_none()
        && (opts.frame_count == 0 || opts.frame_count > MAX_EXTRA_PASS_FRAMES)
    {
        return Err(EngineError::msg(format!(
            "extra pass `{name}` frame_count {} must be within 1..={MAX_EXTRA_PASS_FRAMES}",
            opts.frame_count
        )));
    }

    let magic = sniff_magic(path)?;
    if magic == FileMagic::Png {
        let (width, height, data) = if channels == 1 {
            kerf_world::projection::read_png_grey(path)?
        } else {
            kerf_world::projection::read_png_rgb(path)?
        };
        return Ok(OwnedKpbExtraPass {
            name: name.to_owned(),
            width,
            height,
            frames: 1,
            channels,
            data,
            nearest: opts.nearest,
        });
    }

    let tw = opts.target_size.0.max(16) & !1;
    let th = opts.target_size.1.max(16) & !1;
    let still_secs = if let Some(at) = opts.still_at {
        if magic == FileMagic::StillOther {
            Some(0.0)
        } else {
            let path_str = path.to_string_lossy();
            let probed = kerf_media::media::probe::info(&path_str).ok();
            let clamped = match probed.as_ref().and_then(|p| p.duration) {
                Some(d) if d > 0.0 => {
                    let frame_step = probed
                        .as_ref()
                        .and_then(|p| p.fps)
                        .filter(|&r| r.is_finite() && r > 0.0)
                        .map_or(1e-3, |r| 1.0 / r);
                    at.seconds().clamp(0.0, (d - frame_step).max(0.0))
                }
                _ => at.seconds().max(0.0),
            };
            Some(clamped)
        }
    } else {
        None
    };

    let want = if still_secs.is_some() {
        1
    } else {
        opts.frame_count.max(1)
    };
    let (data, frames) = kerf_media::media::index::cover_frames(
        path,
        opts.fps.max(1),
        (tw, th),
        want,
        still_secs,
        channels == 1,
    )?;
    Ok(OwnedKpbExtraPass {
        name: name.to_owned(),
        width: tw,
        height: th,
        frames: frames as u32,
        channels,
        data,
        nearest: opts.nearest,
    })
}
