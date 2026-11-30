//! Frames drawn by the compositor, written as images.

use crate::error::{EngineError, Result};
use crate::process::ffmpeg::resolve_ffmpeg_bin;
use kerf_compose::ComposeOptions;
pub use kerf_compose::{Compositor, Frame};
use kerf_model::{Catalog, Project, Time};
use std::io::Write;
use std::path::Path;
use std::process::Stdio;

/// Write `frame` to `path` as a PNG.
pub fn write_png(frame: &Frame, path: &Path) -> Result<()> {
    #[expect(
        clippy::disallowed_methods,
        reason = "short-lived and waited on: FFmpeg writes one frame it is given as a PNG"
    )]
    let mut child = crate::process::ffmpeg::hidden_command(resolve_ffmpeg_bin())
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "rawvideo", "-pix_fmt", "rgba", "-s"])
        .arg(format!("{}x{}", frame.width, frame.height))
        .args(["-i", "-", "-frames:v", "1", "-update", "1"])
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    // Read as it writes, so a full stderr cannot stop it taking the frame.
    let errors = crate::process::sidecar::drain_stderr(child.stderr.take());
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(&frame.rgba)?;
    let status = child.wait()?;
    let errors = errors.join().unwrap_or_default();
    if !status.success() {
        return Err(EngineError::msg(format!(
            "ffmpeg could not write {}: {}",
            path.display(),
            errors.trim()
        )));
    }
    Ok(())
}

/// Write a sequence of same-sized RGBA frames produced by `produce` as scaled JPEGs
/// (`frame-000.jpg`, `frame-001.jpg`, ...) in `out_dir` through a single FFmpeg process.
/// Streams frames one at a time so GPU/compositor drawing of frame `i+1` overlaps JPEG encoding
/// of frame `i` with O(1) peak memory and zero intermediate MP4 encode/decode round-trips.
pub fn write_jpegs_from(
    size: (u32, u32),
    out_dir: &Path,
    max_width: u32,
    produce: impl FnOnce(&mut dyn FnMut(&Frame) -> Result<()>) -> Result<()>,
) -> Result<()> {
    std::fs::create_dir_all(out_dir)?;
    let pattern = out_dir.join("frame-%03d.jpg");
    let scale = format!("scale=w='min(iw,{max_width})':h=-2");
    #[expect(
        clippy::disallowed_methods,
        reason = "short-lived and waited on: one FFmpeg process scales and encodes streamed RGBA frames to JPEGs"
    )]
    let mut child = crate::process::ffmpeg::hidden_command(resolve_ffmpeg_bin())
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "rawvideo", "-pix_fmt", "rgba", "-s"])
        .arg(format!("{}x{}", size.0, size.1))
        .args(["-i", "-", "-vf"])
        .arg(&scale)
        .args(["-q:v", "3", "-start_number", "0", "-f", "image2"])
        .arg(&pattern)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let errors = crate::process::sidecar::drain_stderr(child.stderr.take());
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let expected = size.0 as usize * size.1 as usize * 4;
    let produced = {
        let mut emit = |frame: &Frame| -> Result<()> {
            if (frame.width, frame.height) != size || frame.rgba.len() != expected {
                return Err(EngineError::msg(format!(
                    "frame size {}x{} ({} bytes) does not match expected {}x{}",
                    frame.width,
                    frame.height,
                    frame.rgba.len(),
                    size.0,
                    size.1
                )));
            }
            stdin.write_all(&frame.rgba)?;
            Ok(())
        };
        produce(&mut emit)
    };
    drop(stdin);
    let status = child.wait()?;
    let errors = errors.join().unwrap_or_default();
    produced?;
    if !status.success() {
        return Err(EngineError::msg(format!(
            "ffmpeg could not write JPEGs into {}: {}",
            out_dir.display(),
            errors.trim()
        )));
    }
    Ok(())
}

/// What draws the frames of `sequence` (the first when `None`) as a render draws them (captions
/// burned in, hard edges, settled GPU acceleration, shared open decoders and frame cache).
pub fn drawer_settled(project: &Project, sequence: Option<&str>) -> Result<Compositor> {
    Ok(Compositor::new(
        project,
        Catalog::builtin(),
        &ComposeOptions {
            sequence: sequence.map(str::to_owned),
            captions: true,
            hard_edges: true,
            keep_frames: true,
            frame_folder: kerf_compose::default_frame_folder(),
            accel: kerf_compose::Accel::Settled,
            ..Default::default()
        },
    )?)
}

/// What draws the frames of `sequence` (the first when `None`) as [`draw_frame`] draws one,
/// for a run of them. Frames asked of it in order are decoded once through. Asked of
/// [`draw_frame`] one by one, each is decoded again from its media's last keyframe, so that a
/// run of them costs the more the further it is from one: thirty frames four seconds into a
/// clip with one keyframe took 22 s that way, and 2.6 s where every frame was one.
pub fn drawer(project: &Project, sequence: Option<&str>) -> Result<Compositor> {
    Ok(Compositor::new(
        project,
        Catalog::builtin(),
        &ComposeOptions {
            sequence: sequence.map(str::to_owned),
            captions: true,
            keep_frames: true,
            frame_folder: kerf_compose::default_frame_folder(),
            ..Default::default()
        },
    )?)
}

/// The picture of `sequence` (the first when `None`) at sequence time `at`
/// as a render draws it, captions burned in, at `scale` of its canvas (1
/// is full size). Generators, titles among them, draw on their own; clips
/// whose media cannot be read draw nothing.
pub fn draw_frame(
    project: &Project,
    sequence: Option<&str>,
    at: Time,
    scale: f64,
) -> Result<Frame> {
    Ok(drawer(project, sequence)?.frame(at, scale))
}

/// [`draw_frame`], of an HDR sequence, as the 16-bit signal its master gets rather than what a monitor
/// shows of it. For an SDR sequence, its 16-bit picture.
pub fn draw_signal(
    project: &Project,
    sequence: Option<&str>,
    at: Time,
    scale: f64,
) -> Result<Frame> {
    Ok(drawer(project, sequence)?.frame16(at, scale))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_frame(w: u32, h: u32, rgba: [u8; 4]) -> Frame {
        let mut buf = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            buf.extend_from_slice(&rgba);
        }
        Frame {
            width: w,
            height: h,
            rgba: buf,
        }
    }

    #[test]
    fn write_jpegs_from_streams_exact_count_and_rejects_mismatched_size() {
        let dir = tempfile::tempdir().expect("tempdir");
        let frames = [
            solid_frame(64, 36, [240, 20, 20, 255]),
            solid_frame(64, 36, [20, 240, 20, 255]),
            solid_frame(64, 36, [20, 20, 240, 255]),
        ];
        write_jpegs_from((64, 36), dir.path(), 32, |emit| {
            for f in &frames {
                emit(f)?;
            }
            Ok(())
        })
        .expect("streamed JPEGs write");

        for i in 0..3 {
            let p = dir.path().join(format!("frame-{i:03}.jpg"));
            let bytes =
                std::fs::read(&p).unwrap_or_else(|e| panic!("missing {}: {e}", p.display()));
            assert!(
                bytes.len() > 2 && bytes[0] == 0xFF && bytes[1] == 0xD8,
                "{} is not a JPEG",
                p.display()
            );
        }
        assert!(!dir.path().join("frame-003.jpg").exists());

        // Same byte length (36*64*4 == 64*36*4) but transposed dimensions: only our
        // explicit dimension guard catches this before FFmpeg encodes a garbled frame.
        let err = write_jpegs_from((64, 36), dir.path(), 32, |emit| {
            emit(&solid_frame(36, 64, [0, 0, 0, 255]))
        });
        assert!(
            err.is_err(),
            "mismatched frame dimensions must return an error"
        );
    }
}
