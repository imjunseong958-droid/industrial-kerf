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
    pub elapsed_ms: u64,
    /// Ready-to-apply Kerf edit script adding/updating a `gen=camera@1` clip.
    pub script: String,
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

    let solved = camera::solve_with(
        n,
        SolveOptions {
            fov: spec.fov,
            exclude_bbox: spec.exclude_bbox,
            allow_degenerate: true,
        },
        |idx| {
            let (fw, fh, rgba) = frames.get(idx)?;
            Some((*fw, *fh, rgba.clone()))
        },
    )
    .map_err(|unsolved| EngineError::msg(unsolved.to_string()))?;

    let keyframes: Vec<CameraKeyframe> = solved
        .shot
        .cameras
        .iter()
        .filter_map(|cam| {
            let &ts = timestamps_secs.get(cam.frame)?;
            Some(keyframe_from_solved(ts, cam))
        })
        .collect();
    if keyframes.is_empty() {
        return Err(EngineError::msg(
            "camera tracker produced no valid keyframes",
        ));
    }
    let start_secs = timestamps_secs[0];
    let dur_secs = (timestamps_secs[n - 1] - start_secs).max(1.0 / fps.max(1.0));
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
        regime: solved.regime.into(),
        fov_deg: solved.shot.fov,
        keyframes,
        tracked_points: solved.tracked_points,
        inlier_points: solved.inlier_points,
        mean_reproj_px: solved.shot.error,
        gric_homography: solved.gric_homography,
        gric_essential: solved.gric_essential,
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

    let max_frames = spec.max_frames.clamp(3, 64);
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
    for i in 0..sample_count {
        let frac = i as f64 / (sample_count - 1) as f64;
        let ts = from_s + span * frac;
        let at = Time::from_seconds(ts).unwrap_or(Time::ZERO);
        let fr = comp.frame(at, scale);
        frames.push((fr.width as usize, fr.height as usize, fr.rgba));
        timestamps.push(ts);
    }

    let add_track = !seq.tracks.iter().any(|t| t.id.as_str() == spec.track_id);
    track_camera_frames(&frames, &timestamps, fps, spec, add_track)
}
