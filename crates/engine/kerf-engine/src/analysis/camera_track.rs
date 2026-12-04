//! Zero-model monocular visual odometry & epipolar $\mathrm{SO}(3)/\mathrm{SE}(3)$ camera tracker.
//!
//! Thin engine-layer driver over [`kerf_track::camera::solve_with`], rendering a sequence's
//! background picture at working resolution and formatting solved `gen=camera@1` keyframes
//! (`x`, `y`, `z`, `pan`, `tilt`, `roll`, `fov`, `geodesic=true`) into a ready-to-apply `.kerf`
//! edit script.

use std::time::Instant;

use kerf_compose::{ComposeOptions, Compositor, Pass};
use kerf_model::{Catalog, Project, Time};
use kerf_track::camera::{self, CameraRegime, SolveOptions, SolvedCamera};
use serde::{Deserialize, Serialize};

use crate::error::{EngineError, Result};

/// Kerf's canonical resting vertical field of view in degrees (matches `kerf_geom::place::Camera::RESTING_FOV`).
pub const KERF_RESTING_FOV_DEG: f64 = kerf_geom::place::Camera::RESTING_FOV;

/// Physical camera motion regime selected automatically via Torr's GRIC.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CameraTrackRegime {
    Static,
    PureRotation,
    ParallaxSe3,
}

impl From<CameraRegime> for CameraTrackRegime {
    fn from(regime: CameraRegime) -> Self {
        match regime {
            CameraRegime::Static => Self::Static,
            CameraRegime::PureRotation => Self::PureRotation,
            CameraRegime::ParallaxSe3 => Self::ParallaxSe3,
        }
    }
}

/// Configuration for zero-model camera tracking.
#[derive(Clone, Debug)]
pub struct CameraTrackSpec {
    /// Optional start time within the sequence (defaults to `Time::ZERO`).
    pub from: Option<Time>,
    /// Optional end time within the sequence (defaults to sequence duration).
    pub to: Option<Time>,
    /// Maximum number of sampled frames to track (`3..=64`, default `24`).
    pub max_frames: usize,
    /// Optional known vertical field of view in degrees; when `None`, uses Kerf's resting 40°
    /// (with IAC self-calibration enabled for wide pure-rotation shots).
    pub fov: Option<f64>,
    /// Optional normalized `[x0, y0, x1, y1]` subject box excluded from background corner seeding.
    pub exclude_bbox: Option<[f64; 4]>,
    /// Target track id for the emitted `.kerf` edit script (default `"V_cam"`).
    pub track_id: String,
    /// Target clip id for the emitted `.kerf` edit script (default `"cam1"`).
    pub clip_id: String,
    /// Working resolution width in pixels (`160..=640`, default `384`).
    pub work_width: u32,
}

impl Default for CameraTrackSpec {
    fn default() -> Self {
        Self {
            from: None,
            to: None,
            max_frames: 24,
            fov: None,
            exclude_bbox: None,
            track_id: "V_cam".to_owned(),
            clip_id: "cam1".to_owned(),
            work_width: 384,
        }
    }
}

/// One solved camera pose keyframe in Kerf `gen=camera@1` parameter coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct CameraKeyframe {
    pub at_secs: f64,
    /// Horizontal camera offset in canvas widths.
    pub x: f64,
    /// Vertical camera offset in canvas heights (+Y down).
    pub y: f64,
    /// Depth camera offset in canvas heights (+Z forward).
    pub z: f64,
    /// Yaw in degrees (+pan turns camera right).
    pub pan: f64,
    /// Pitch in degrees (+tilt tilts camera up).
    pub tilt: f64,
    /// Roll in degrees (clockwise about forward axis).
    pub roll: f64,
    /// Vertical field of view in degrees.
    pub fov: f64,
}

/// Complete output of zero-model camera tracking.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CameraTrackResult {
    pub regime: CameraTrackRegime,
    pub fov_deg: f64,
    pub keyframes: Vec<CameraKeyframe>,
    pub tracked_points: usize,
    pub inlier_points: usize,
    /// Mean reprojection error in working-resolution pixels, verified directly against Kerf's
    /// pinhole projection (`kerf_geom::place::Camera::of` model).
    pub mean_reproj_px: f64,
    pub gric_homography: f64,
    pub gric_essential: f64,
    /// Number of hard scene cuts or flash frames detected across the sampled span; when `> 0`,
    /// tracking automatically isolates the longest coherent shot segment.
    #[serde(default)]
    pub cuts_detected: usize,
    pub elapsed_ms: u64,
    /// Ready-to-apply Kerf edit script adding/updating a `gen=camera@1` clip.
    pub script: String,
}

fn frame_luma_downsampled(rgba: &[u8], w: usize, h: usize, dw: usize, dh: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; dw * dh];
    for y in 0..dh {
        let sy = (y * h / dh).min(h.saturating_sub(1));
        for x in 0..dw {
            let sx = (x * w / dw).min(w.saturating_sub(1));
            let o = (sy * w + sx) * 4;
            let r = f32::from(rgba[o]);
            let g = f32::from(rgba[o + 1]);
            let b = f32::from(rgba[o + 2]);
            out[y * dw + x] = (0.299 * r + 0.587 * g + 0.114 * b) / 255.0;
        }
    }
    out
}

/// Detect hard scene cuts and white/black flash frames in `frames` and return
/// `(longest_coherent_range, cuts_detected)`.
fn select_coherent_camera_segment(
    frames: &[(usize, usize, Vec<u8>)],
) -> (std::ops::Range<usize>, usize) {
    let n = frames.len();
    if n < 4 {
        return (0..n, 0);
    }
    let (w, h, _) = frames[0];
    let (dw, dh) = (w.min(96), h.min(54));
    let lumas: Vec<Vec<f32>> = frames
        .iter()
        .map(|(_, _, rgba)| frame_luma_downsampled(rgba, w, h, dw, dh))
        .collect();
    let means: Vec<f64> = lumas
        .iter()
        .map(|l| l.iter().map(|&v| f64::from(v)).sum::<f64>() / l.len().max(1) as f64)
        .collect();
    let mut sorted_means = means.clone();
    sorted_means.sort_by(|a, b| a.total_cmp(b));
    let med_mean = sorted_means[n / 2];

    let mut flash = vec![false; n];
    for i in 0..n {
        flash[i] = (means[i] > 0.87 && means[i] - med_mean > 0.22)
            || (means[i] < 0.03 && med_mean - means[i] > 0.18);
    }

    let mut cuts = 0usize;
    let mut segments: Vec<std::ops::Range<usize>> = Vec::new();
    let mut seg_start: Option<usize> = None;
    for i in 0..n {
        if flash[i] {
            if let Some(s) = seg_start.take() {
                segments.push(s..i);
            }
            cuts += 1;
            continue;
        }
        if let Some(s) = seg_start {
            let mad = lumas[i]
                .iter()
                .zip(&lumas[i - 1])
                .map(|(&a, &b)| f64::from((a - b).abs()))
                .sum::<f64>()
                / lumas[i].len().max(1) as f64;
            if mad > 0.19 {
                segments.push(s..i);
                seg_start = Some(i);
                cuts += 1;
            }
        } else {
            seg_start = Some(i);
        }
    }
    if let Some(s) = seg_start {
        segments.push(s..n);
    }
    let best = segments
        .into_iter()
        .max_by_key(|r| r.end - r.start)
        .filter(|r| r.end - r.start >= 3)
        .unwrap_or(0..n);
    (best, cuts)
}

/// Robust Huber-IRLS 2D similarity `(tx, ty, zoom_alpha)` fallback over dense optical flow when
/// epipolar feature tracking collapses to `Static` on pure-zoom or stepped-frame anime footage.
fn fallback_dense_2d_zoom_pan(
    frames: &[(usize, usize, Vec<u8>)],
    timestamps_secs: &[f64],
    base_fov: f64,
    exclude_bbox: Option<[f64; 4]>,
) -> Option<Vec<CameraKeyframe>> {
    let n = frames.len();
    if n < 3 {
        return None;
    }
    let (w, h, _) = frames[0];
    let dw = w.min(160);
    let dh = ((h * dw) / w.max(1)).clamp(32, 120);
    let lumas: Vec<Vec<f32>> = frames
        .iter()
        .map(|(_, _, rgba)| frame_luma_downsampled(rgba, w, h, dw, dh))
        .collect();
    let cx = 0.5 * dw as f64;
    let cy = 0.5 * dh as f64;
    let half_tan0 = (0.5 * base_fov.to_radians()).tan().max(1e-4);
    let f_px = 0.5 * dh as f64 / half_tan0;

    let mut cum_log_scale = 0.0f64;
    let mut cum_pan_deg = 0.0f64;
    let mut cum_tilt_deg = 0.0f64;
    let mut kfs = Vec::with_capacity(n);
    kfs.push(CameraKeyframe {
        at_secs: timestamps_secs[0],
        x: 0.0,
        y: 0.0,
        z: 0.0,
        pan: 0.0,
        tilt: 0.0,
        roll: 0.0,
        fov: base_fov,
    });

    // Compute per-pair pyramidal dense optical flow + Huber-IRLS 2D similarity in parallel.
    use rayon::prelude::*;
    let deltas: Vec<(f64, f64, f64)> = (1..n)
        .into_par_iter()
        .map(|k| {
            let flow = crate::analysis::interior_flow::compute_dense_flow_pyr(
                &lumas[k - 1],
                &lumas[k],
                dw,
                dh,
            );
            let mut samples: Vec<(f64, f64, f64, f64)> = Vec::new();
            for y in (4..dh.saturating_sub(4)).step_by(3) {
                let yn = y as f64 / dh as f64;
                for x in (4..dw.saturating_sub(4)).step_by(3) {
                    let xn = x as f64 / dw as f64;
                    if let Some([bx0, by0, bx1, by1]) = exclude_bbox
                        && xn >= bx0
                        && xn <= bx1
                        && yn >= by0
                        && yn <= by1
                    {
                        continue;
                    }
                    let idx = y * dw + x;
                    if flow.conf[idx] < 0.12 {
                        continue;
                    }
                    let ux = f64::from(flow.u[idx]);
                    let vy = f64::from(flow.v[idx]);
                    if ux.is_finite() && vy.is_finite() && ux.hypot(vy) < (dw as f64) * 0.25 {
                        samples.push((x as f64 - cx, y as f64 - cy, ux, vy));
                    }
                }
            }
            if samples.len() < 24 {
                return (0.0, 0.0, 0.0);
            }
            // 4-step Huber IRLS solving `u ≈ tx + alpha * rx`, `v ≈ ty + alpha * ry`.
            let (mut tx, mut ty, mut alpha) = (0.0f64, 0.0f64, 0.0f64);
            for _ in 0..4 {
                let mut a00 = 0.0;
                let mut a02 = 0.0;
                let mut a12 = 0.0;
                let mut a22 = 0.0;
                let mut b0 = 0.0;
                let mut b1 = 0.0;
                let mut b2 = 0.0;
                for &(rx, ry, ux, vy) in &samples {
                    let ru = ux - (tx + alpha * rx);
                    let rv = vy - (ty + alpha * ry);
                    let r = ru.hypot(rv);
                    let wt = if r <= 1.2 { 1.0 } else { 1.2 / r };
                    a00 += wt;
                    a02 += wt * rx;
                    a12 += wt * ry;
                    a22 += wt * (rx * rx + ry * ry);
                    b0 += wt * ux;
                    b1 += wt * vy;
                    b2 += wt * (rx * ux + ry * vy);
                }
                if a00 > 1e-6 {
                    let denom = a22 - (a02 * a02 + a12 * a12) / a00;
                    if denom > 1e-6 {
                        alpha = ((b2 - (a02 * b0 + a12 * b1) / a00) / denom).clamp(-0.18, 0.18);
                    }
                    tx = (b0 - a02 * alpha) / a00;
                    ty = (b1 - a12 * alpha) / a00;
                }
            }
            (tx, ty, alpha)
        })
        .collect();

    for (idx, &(tx, ty, alpha)) in deltas.iter().enumerate() {
        let k = idx + 1;
        // Background image shifting right (+tx) means camera panned left (-pan);
        // background expanding outward (+alpha) means camera zoomed in (smaller fov).
        // Use current instantaneous focal length `f_px * scale` so zoom does not bias pan/tilt.
        let f_cur = (f_px * cum_log_scale.exp()).max(1e-3);
        cum_pan_deg = (cum_pan_deg - (tx / f_cur).atan().to_degrees()).clamp(-75.0, 75.0);
        cum_tilt_deg = (cum_tilt_deg + (ty / f_cur).atan().to_degrees()).clamp(-45.0, 45.0);
        cum_log_scale = (cum_log_scale + (1.0 + alpha).clamp(0.75, 1.35).ln()).clamp(-1.2, 1.2);
        let scale = cum_log_scale.exp();
        let fov = (2.0 * (half_tan0 / scale).atan().to_degrees()).clamp(12.0, 95.0);
        kfs.push(CameraKeyframe {
            at_secs: timestamps_secs[k],
            x: 0.0,
            y: 0.0,
            z: 0.0,
            pan: cum_pan_deg,
            tilt: cum_tilt_deg,
            roll: 0.0,
            fov,
        });
    }

    let max_zoom = kfs
        .iter()
        .map(|k| (k.fov - base_fov).abs())
        .fold(0.0f64, f64::max);
    let max_rot = kfs
        .iter()
        .map(|k| k.pan.abs().max(k.tilt.abs()))
        .fold(0.0f64, f64::max);
    if max_zoom >= 2.2 || max_rot >= 1.8 {
        Some(kfs)
    } else {
        None
    }
}

fn keyframe_from_solved(at_secs: f64, c: &SolvedCamera) -> CameraKeyframe {
    CameraKeyframe {
        at_secs,
        x: c.x,
        y: c.y,
        z: c.z,
        pan: c.pan,
        tilt: c.tilt,
        roll: c.roll,
        fov: c.fov,
    }
}

/// Format solved `gen=camera@1` keyframes into a ready-to-apply `.kerf` edit script with
/// `geodesic=true` $SE(3)$ interpolation.
pub fn build_camera_script(
    keyframes: &[CameraKeyframe],
    fps: f64,
    start_secs: f64,
    dur_secs: f64,
    track_id: &str,
    clip_id: &str,
    add_track: bool,
) -> String {
    let r4 = |v: f64| (v * 10_000.0).round() / 10_000.0 + 0.0;
    let r2 = |v: f64| (v * 100.0).round() / 100.0 + 0.0;
    let at_f = (start_secs * fps).round().max(0.0) as i64;
    let dur_f = (dur_secs * fps).round().max(1.0) as i64;

    let mut rel_frames = Vec::with_capacity(keyframes.len());
    let mut last_f = i64::MIN;
    for kf in keyframes {
        let mut rf = ((kf.at_secs - start_secs) * fps).round().max(0.0) as i64;
        if rf <= last_f {
            rf = last_f + 1;
        }
        last_f = rf;
        rel_frames.push(rf);
    }

    let fmt_curve = |vals: Vec<f64>| -> String {
        if vals.len() <= 1 || vals.iter().all(|&v| (v - vals[0]).abs() < 1e-6) {
            return format!("{}", vals.first().copied().unwrap_or(0.0));
        }
        let parts: Vec<String> = rel_frames
            .iter()
            .zip(vals)
            .map(|(&f, v)| format!("{f}f:{v}"))
            .collect();
        format!("{{{}}}", parts.join(" "))
    };

    let cx = fmt_curve(keyframes.iter().map(|k| r4(k.x)).collect());
    let cy = fmt_curve(keyframes.iter().map(|k| r4(k.y)).collect());
    let cz = fmt_curve(keyframes.iter().map(|k| r4(k.z)).collect());
    let cpan = fmt_curve(keyframes.iter().map(|k| r2(k.pan)).collect());
    let ctilt = fmt_curve(keyframes.iter().map(|k| r2(k.tilt)).collect());
    let croll = fmt_curve(keyframes.iter().map(|k| r2(k.roll)).collect());
    let fov = fmt_curve(keyframes.iter().map(|k| r2(k.fov)).collect());

    let mut lines = Vec::new();
    if add_track {
        lines.push(format!("track add {track_id} video"));
    }
    lines.push(format!(
        "overwrite gen=camera@1 at={at_f}f dur={dur_f}f on={track_id} as={clip_id}"
    ));
    lines.push(format!(
        "set {clip_id} geodesic=true fov={fov} x={cx} y={cy} z={cz} pan={cpan} tilt={ctilt} roll={croll}"
    ));
    lines.join("\n")
}

/// Track camera motion directly from a sequence of decoded RGBA8 frames `(width, height, rgba)`
/// sampled at timestamps `timestamps_secs` (100% zero ML, delegating to [`kerf_track::camera::solve_with`]).
pub fn track_camera_frames(
    frames: &[(usize, usize, Vec<u8>)],
    timestamps_secs: &[f64],
    fps: f64,
    spec: &CameraTrackSpec,
    add_track: bool,
) -> Result<CameraTrackResult> {
    let started = Instant::now();
    let n = frames.len();
    if n < 3 || timestamps_secs.len() != n {
        return Err(EngineError::msg(
            "camera tracking requires at least 3 frames with matching timestamps",
        ));
    }
    let (w, h, _) = frames[0];
    if w < 32 || h < 32 {
        return Err(EngineError::msg(
            "camera tracking requires at least 32x32 frames",
        ));
    }
    for (fw, fh, buf) in frames {
        if *fw != w || *fh != h || buf.len() != w * h * 4 {
            return Err(EngineError::msg(
                "camera tracking frames must share identical RGBA8 dimensions",
            ));
        }
    }

    let (seg, cuts_detected) = select_coherent_camera_segment(frames);
    let seg_frames = &frames[seg.clone()];
    let seg_times = &timestamps_secs[seg.clone()];
    let seg_n = seg_frames.len();

    let solved = camera::solve_with(
        seg_n,
        SolveOptions {
            fov: spec.fov,
            exclude_bbox: spec.exclude_bbox,
            allow_degenerate: true,
        },
        |idx| {
            let (fw, fh, rgba) = seg_frames.get(idx)?;
            Some((*fw, *fh, rgba.clone()))
        },
    )
    .map_err(|unsolved| EngineError::msg(unsolved.to_string()))?;

    let mut regime: CameraTrackRegime = solved.regime.into();
    let mut keyframes: Vec<CameraKeyframe> = solved
        .shot
        .cameras
        .iter()
        .filter_map(|cam| {
            let &ts = seg_times.get(cam.frame)?;
            Some(keyframe_from_solved(ts, cam))
        })
        .collect();
    if keyframes.is_empty() {
        return Err(EngineError::msg(
            "camera tracker produced no valid keyframes",
        ));
    }
    if regime == CameraTrackRegime::Static
        && let Some(fallback_kfs) =
            fallback_dense_2d_zoom_pan(seg_frames, seg_times, solved.shot.fov, spec.exclude_bbox)
    {
        regime = CameraTrackRegime::PureRotation;
        keyframes = fallback_kfs;
    }
    let start_secs = seg_times[0];
    let dur_secs = (seg_times[seg_n - 1] - start_secs).max(1.0 / fps.max(1.0));
    let script = build_camera_script(
        &keyframes,
        fps,
        start_secs,
        dur_secs,
        &spec.track_id,
        &spec.clip_id,
        add_track,
    );

    Ok(CameraTrackResult {
        regime,
        fov_deg: solved.shot.fov,
        keyframes,
        tracked_points: solved.tracked_points,
        inlier_points: solved.inlier_points,
        mean_reproj_px: solved.shot.error,
        gric_homography: solved.gric_homography,
        gric_essential: solved.gric_essential,
        cuts_detected,
        elapsed_ms: started.elapsed().as_millis() as u64,
        script,
    })
}

/// Track camera motion across a Kerf sequence (rendering the sequence's background picture at
/// working resolution and emitting a ready-to-apply `gen=camera@1` edit script).
pub fn track_sequence_camera(
    project: &Project,
    sequence: Option<&str>,
    spec: &CameraTrackSpec,
) -> Result<CameraTrackResult> {
    let seq = crate::program::program_sequence(project, sequence)?;
    let seq_id = seq.id.as_str();
    let fps = seq.rate.fps().max(1.0);
    let seq_dur = seq.duration().seconds().max(0.0);
    let from_s = spec
        .from
        .map(|t| t.seconds())
        .unwrap_or(0.0)
        .clamp(0.0, seq_dur);
    let to_s = spec
        .to
        .map(|t| t.seconds())
        .unwrap_or(seq_dur)
        .clamp(from_s, seq_dur);
    let span = to_s - from_s;
    if span <= 1e-4 {
        return Err(EngineError::msg(
            "camera tracking requires a non-empty time span",
        ));
    }

    let max_frames = spec.max_frames.clamp(3, 240);
    let total_seq_frames = ((span * fps).round() as usize + 1).max(3);
    let sample_count = total_seq_frames.min(max_frames).max(3);
    let work_w = spec.work_width.clamp(160, 640);
    let scale = (f64::from(work_w) / f64::from(seq.width.max(1))).min(1.0);

    let comp = Compositor::new(
        project,
        Catalog::builtin(),
        &ComposeOptions {
            sequence: Some(seq_id.to_owned()),
            pass: Pass::Picture,
            captions: false,
            ..ComposeOptions::default()
        },
    )?;

    let mut frames = Vec::with_capacity(sample_count);
    let mut timestamps = Vec::with_capacity(sample_count);
    let max_at = (seq_dur - 1.0 / fps).max(0.0);
    for i in 0..sample_count {
        let frac = i as f64 / (sample_count - 1) as f64;
        let ts = (from_s + span * frac).min(max_at);
        let at = Time::from_seconds(ts).unwrap_or(Time::ZERO);
        let fr = comp.frame(at, scale);
        frames.push((fr.width as usize, fr.height as usize, fr.rgba));
        timestamps.push(ts);
    }

    let add_track = !seq.tracks.iter().any(|t| t.id.as_str() == spec.track_id);
    let mut res = track_camera_frames(&frames, &timestamps, fps, spec, add_track)?;
    if project
        .sequences
        .first()
        .is_some_and(|first| first.id.as_str() != seq_id)
    {
        res.script = format!("use {seq_id}\n{}", res.script);
    }
    Ok(res)
}
