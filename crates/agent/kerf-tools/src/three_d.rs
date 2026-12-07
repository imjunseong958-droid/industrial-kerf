//! Shared 3D viewport & visual-odometry planning helpers used by both the agent MCP harness
//! (`kerf-tools`) and the desktop editor bridge (`kerf-bridge`):
//! - O(1) hard-edged `Pass::Ids` pixel picking (`pick_clip_at_sequence_with_catalog`).
//! - Zero-model GRIC SO(3)/SE(3) moving-camera tracking with automatic existing camera track
//!   reuse and fresh non-retired clip ID allocation (`plan_track_camera_resolved`).

use kerf_compose::{Accel, ComposeOptions, Compositor, Pass};
use kerf_engine::analysis::camera_track::{
    track_sequence_camera, CameraShotResult, CameraTrackResult, CameraTrackSpec,
};
use kerf_model::{Catalog, Content, Project, Time, TrackKind};
use std::borrow::Cow;
use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::sync::Arc;

/// Maximum pick buffer width in pixels; fast enough for interactive clicks (<15 ms) while
/// preserving crisp hard-edge silhouettes for 3D meshes.
const PICK_MAX_WIDTH: f64 = 320.0;

/// Maximum per-channel sum RGB distance when matching a sampled `Pass::Ids` pixel to a clip ID
/// color (`ID_COLORS` are widely separated in RGB space, so `<= 6` prevents false hits).
const ID_MATCH_TOLERANCE: i32 = 6;

/// O(1) pixel picking in `sequence` (or the first sequence when `None`) at `at` seconds using
/// Kerf's hard-edged `Pass::Ids` pass. `x_norm` and `y_norm` are normalized `[0.0, 1.0]` canvas
/// coordinates (top-left origin).
pub fn pick_clip_at_sequence_with_catalog(
    project: &Project,
    catalog: &Catalog,
    sequence: Option<&str>,
    at: f64,
    x_norm: f64,
    y_norm: f64,
) -> Result<Option<String>, String> {
    if !at.is_finite() || at < 0.0 || !x_norm.is_finite() || !y_norm.is_finite() {
        return Err("pick coordinates and time must be finite (at >= 0)".to_owned());
    }
    let Some(seq) = sequence
        .and_then(|id| project.sequence(id))
        .or_else(|| project.sequences.first())
    else {
        return Ok(None);
    };
    let options = ComposeOptions {
        sequence: Some(seq.id.as_str().to_owned()),
        pass: Pass::Ids,
        hard_edges: true,
        accel: Accel::Never,
        ..ComposeOptions::default()
    };
    let compositor = Compositor::new(project, catalog, &options).map_err(|err| err.to_string())?;
    let id_colors = compositor.ids();
    if id_colors.is_empty() {
        return Ok(None);
    }
    let (cw, _) = compositor.size();
    let scale = (PICK_MAX_WIDTH / f64::from(cw.max(1))).min(1.0);
    let frame = compositor.frame(Time::from_seconds(at.max(0.0)).unwrap_or(Time::ZERO), scale);
    if frame.width == 0 || frame.height == 0 || frame.rgba.len() < 4 {
        return Ok(None);
    }

    let cx = ((x_norm.clamp(0.0, 1.0) * f64::from(frame.width - 1)).round() as i32)
        .clamp(0, frame.width as i32 - 1);
    let cy = ((y_norm.clamp(0.0, 1.0) * f64::from(frame.height - 1)).round() as i32)
        .clamp(0, frame.height as i32 - 1);

    // Sample center pixel first, then 8-connected neighbors in case the click landed on a 1px
    // quantization boundary between two meshes or at the silhouette edge.
    const OFFSETS: [(i32, i32); 9] = [
        (0, 0),
        (-1, 0),
        (1, 0),
        (0, -1),
        (0, 1),
        (-1, -1),
        (1, -1),
        (-1, 1),
        (1, 1),
    ];
    for (dx, dy) in OFFSETS {
        let px = cx + dx;
        let py = cy + dy;
        if px < 0 || py < 0 || px >= frame.width as i32 || py >= frame.height as i32 {
            continue;
        }
        let idx = ((py as u32 * frame.width + px as u32) as usize) * 4;
        if idx + 3 >= frame.rgba.len() {
            continue;
        }
        let rgb = [frame.rgba[idx], frame.rgba[idx + 1], frame.rgba[idx + 2]];
        if rgb[0] < 8 && rgb[1] < 8 && rgb[2] < 8 {
            continue;
        }
        let matched = id_colors
            .iter()
            .filter_map(|(id, color)| {
                let dist = (i32::from(rgb[0]) - i32::from(color[0])).abs()
                    + (i32::from(rgb[1]) - i32::from(color[1])).abs()
                    + (i32::from(rgb[2]) - i32::from(color[2])).abs();
                (dist <= ID_MATCH_TOLERANCE).then_some((dist, id))
            })
            .min_by_key(|(dist, _)| *dist);
        if let Some((_, id)) = matched {
            return Ok(Some(id.clone()));
        }
    }
    Ok(None)
}

/// How existing 3D overlay clips (`gen=mesh`, `gen=camera`) are treated before visual odometry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CameraStripPolicy {
    /// Strip `gen=mesh` and `gen=camera` when the sequence holds real video `Content::Media`
    /// (agent default: preserves pure-3D synthetic test scenes with animated cameras).
    AutoVideoMedia,
    /// Explicitly strip (`true`) or preserve (`false`) `gen=mesh` and `gen=camera`.
    Explicit(bool),
    /// Editor Track Cam policy: always strip `gen=camera` (so re-tracking never compounds a
    /// prior tracked camera) and strip `gen=mesh` whenever non-3D visual content is present.
    EditorBackground,
}

/// Parameters for [`plan_track_camera_resolved`].
#[derive(Clone, Debug)]
pub struct TrackCameraParams {
    pub from: Option<Time>,
    pub to: Option<Time>,
    pub max_frames: Option<usize>,
    pub fov: Option<f64>,
    pub exclude_bbox: Option<[f64; 4]>,
    pub track: Option<String>,
    pub clip: Option<String>,
    pub work_width: Option<u32>,
    pub split_cuts: bool,
    pub strip_policy: CameraStripPolicy,
}

impl Default for TrackCameraParams {
    fn default() -> Self {
        Self {
            from: None,
            to: None,
            max_frames: None,
            fov: None,
            exclude_bbox: None,
            track: None,
            clip: None,
            work_width: None,
            split_cuts: true,
            strip_policy: CameraStripPolicy::AutoVideoMedia,
        }
    }
}

/// Outcome of [`plan_track_camera_resolved`].
#[derive(Debug)]
pub struct TrackCameraOutcome {
    pub result: CameraTrackResult,
    pub background_only: bool,
    pub camera_clips: Vec<String>,
    pub shot_groups: usize,
}

/// Chronological clip IDs and distinct visual-location group count across tracked shots.
pub fn summarize_shots(shots: &[CameraShotResult]) -> (Vec<String>, usize) {
    let mut ordered: Vec<&CameraShotResult> = shots.iter().collect();
    ordered.sort_by(|a, b| {
        a.start_secs
            .total_cmp(&b.start_secs)
            .then_with(|| a.index.cmp(&b.index))
    });
    let camera_clips = ordered.iter().map(|s| s.clip_id.clone()).collect();
    let shot_groups = ordered
        .iter()
        .map(|s| s.shot_group)
        .collect::<BTreeSet<_>>()
        .len();
    (camera_clips, shot_groups)
}

/// Allocate the next free `cam{N}` clip ID that is neither currently in `project` nor retired.
pub fn next_camera_clip_id(project: &Project) -> String {
    let taken: HashSet<&str> = project
        .ids()
        .map(|id| id.as_str())
        .chain(project.retired.iter().map(|id| id.as_str()))
        .collect();
    let mut n = 1usize;
    loop {
        let cand = format!("cam{n}");
        if !taken.contains(cand.as_str()) {
            return cand;
        }
        n += 1;
    }
}

/// Plan a zero-model GRIC SO(3)/SE(3) camera track on a media-resolved `project`.
///
/// Reuses an existing `gen=camera` track when `params.track` is omitted (falling back to
/// `"V_cam"`), and allocates a fresh non-retired `cam{N}` clip ID when `params.clip` is omitted
/// so re-running camera tracking never collides on `id.taken` / `id.retired`.
pub fn plan_track_camera_resolved(
    resolved: &Project,
    catalog: Arc<Catalog>,
    dir: &Path,
    sequence: Option<&str>,
    params: &TrackCameraParams,
) -> Result<TrackCameraOutcome, kerf_engine::EngineError> {
    let seq = match sequence {
        Some(sid) => resolved
            .sequences
            .iter()
            .find(|s| s.id.as_str() == sid)
            .ok_or_else(|| kerf_engine::EngineError::msg(format!("unknown sequence `{sid}`")))?,
        None => resolved
            .sequences
            .first()
            .ok_or_else(|| kerf_engine::EngineError::msg("project has no sequence"))?,
    };
    let seq_id = seq.id.as_str();

    let existing_cam_track = seq
        .tracks
        .iter()
        .find(|t| {
            t.clips.iter().any(
                |c| matches!(&c.content, Content::Generator { fx, .. } if fx.as_str() == "camera"),
            )
        })
        .map(|t| t.id.as_str().to_owned());

    let track_id = params
        .track
        .clone()
        .or(existing_cam_track)
        .unwrap_or_else(|| "V_cam".to_owned());
    let clip_id = params
        .clip
        .clone()
        .unwrap_or_else(|| next_camera_clip_id(resolved));
    let reserved_ids: Vec<String> = resolved
        .ids()
        .map(|id| id.as_str().to_owned())
        .chain(resolved.retired.iter().map(|id| id.as_str().to_owned()))
        .collect();

    let mut spec = CameraTrackSpec {
        from: params.from,
        to: params.to,
        fov: params.fov.filter(|v| v.is_finite()),
        exclude_bbox: params.exclude_bbox,
        track_id,
        clip_id,
        split_cuts: params.split_cuts,
        project_dir: Some(dir.to_path_buf()),
        catalog: Some(catalog),
        reserved_ids,
        ..CameraTrackSpec::default()
    };
    if let Some(m) = params.max_frames {
        spec.max_frames = m.clamp(3, 240);
    }
    if let Some(ww) = params.work_width {
        spec.work_width = ww;
    }

    let (strip_camera, strip_meshes, background_only) = match params.strip_policy {
        CameraStripPolicy::AutoVideoMedia => {
            let has_video_media = seq.tracks.iter().any(|track| {
                track.kind == TrackKind::Video
                    && track.clips.iter().any(|clip| {
                        matches!(&clip.content, Content::Media { media, .. }
                            if resolved.media(media.as_str()).is_some_and(|m| m.video.is_some()))
                    })
            });
            (has_video_media, has_video_media, has_video_media)
        }
        CameraStripPolicy::Explicit(bg) => (bg, bg, bg),
        CameraStripPolicy::EditorBackground => {
            let has_non_mesh_visual = seq.tracks.iter().any(|t| {
                t.kind == TrackKind::Video
                    && t.clips.iter().any(|c| {
                        !matches!(&c.content, Content::Generator { fx, .. }
                            if fx == "mesh" || fx == "camera" || fx == "light")
                    })
            });
            (true, has_non_mesh_visual, has_non_mesh_visual)
        }
    };

    let track_project: Cow<'_, Project> = if strip_camera || strip_meshes {
        let mut stripped = resolved.clone();
        if let Some(s) = stripped
            .sequences
            .iter_mut()
            .find(|s| s.id.as_str() == seq_id)
        {
            for track in &mut s.tracks {
                track.clips.retain(|c| {
                    !matches!(&c.content, Content::Generator { fx, .. }
                        if (strip_camera && fx == "camera") || (strip_meshes && fx == "mesh"))
                });
            }
        }
        Cow::Owned(stripped)
    } else {
        Cow::Borrowed(resolved)
    };

    let result = track_sequence_camera(&track_project, Some(seq_id), &spec)?;
    let (camera_clips, shot_groups) = summarize_shots(&result.shots);
    Ok(TrackCameraOutcome {
        result,
        background_only,
        camera_clips,
        shot_groups,
    })
}

/// Result of planning a zero-model drag-box 4D rigid fit on a sequence.
#[derive(Clone, Debug)]
pub struct Fit3dPlan {
    pub mesh_clip: String,
    pub full_script: String,
    pub mean_iou: f64,
    pub homography_stabilized: bool,
    pub interior_flow_active: bool,
    pub elapsed_ms: f64,
}

/// Request parameters for zero-model drag-box 4D rigid fitting on a sequence.
#[derive(Clone, Debug)]
pub struct Fit3dSpec<'a> {
    pub clip: &'a str,
    pub bbox: [f64; 4],
    pub mesh: Option<&'a str>,
    pub keyframes: Option<usize>,
    pub from: Option<f64>,
    pub to: Option<f64>,
}

fn sanitize_mesh_kind(mesh: Option<&str>) -> &'static str {
    match mesh.map(str::trim).unwrap_or("box") {
        "ball" | "sphere" => "ball",
        "cylinder" => "cylinder",
        "car" => "car",
        "human" | "humanoid" => "human",
        _ => "box",
    }
}

fn next_mesh_clip_id(project: &Project) -> String {
    let existing: HashSet<&str> = project
        .ids()
        .map(|id| id.as_str())
        .chain(project.retired.iter().map(|id| id.as_str()))
        .collect();
    for i in 1..10_000 {
        let candidate = format!("m3d{i}");
        if !existing.contains(candidate.as_str()) {
            return candidate;
        }
    }
    "m3d_fit".to_owned()
}

/// Plan a zero-model drag-box 4D rigid fit on `project` (with relative media paths resolved
/// against `dir`). If `spec.clip` is already a `gen=mesh` clip, refits that clip directly;
/// otherwise spawns a fresh `gen=mesh@1` proxy clip on `V_3d` spanning the clip and solves its
/// 4D trajectory.
pub fn plan_fit_3d(
    project: &Project,
    dir: &Path,
    spec: &Fit3dSpec<'_>,
) -> Result<Fit3dPlan, String> {
    plan_fit_3d_in_sequence(project, dir, None, spec)
}

/// Multi-sequence variant of [`plan_fit_3d`] targeting `sequence` (or the first sequence when `None`).
pub fn plan_fit_3d_in_sequence(
    project: &Project,
    dir: &Path,
    sequence: Option<&str>,
    spec: &Fit3dSpec<'_>,
) -> Result<Fit3dPlan, String> {
    use kerf_engine::analysis::adjoint_fit::{
        fit_clip_rigid_4d, ClipRigid4dSpec, VideoTargetSource,
    };

    let Fit3dSpec {
        clip,
        bbox,
        mesh,
        keyframes,
        from,
        to,
    } = *spec;
    if bbox.iter().any(|v| !v.is_finite()) {
        return Err("fit_3d bounding box coordinates must be finite".to_owned());
    }
    let x0 = bbox[0].min(bbox[2]).clamp(0.0, 1.0);
    let y0 = bbox[1].min(bbox[3]).clamp(0.0, 1.0);
    let x1 = bbox[0].max(bbox[2]).clamp(0.0, 1.0);
    let y1 = bbox[1].max(bbox[3]).clamp(0.0, 1.0);
    if (x1 - x0) < 0.015 || (y1 - y0) < 0.015 {
        return Err("drag a larger box over the subject to fit 3D".to_owned());
    }
    let clean_box = [x0, y0, x1, y1];

    let catalog =
        kerf_model::look::load_project_catalog(dir).unwrap_or_else(|_| Catalog::bundled_arc());
    let mut resolved = project.clone();
    kerf_runtime::resolve_media_paths_with_catalog(&mut resolved, &catalog, dir);
    let seq = sequence
        .and_then(|sid| resolved.sequences.iter().find(|s| s.id.as_str() == sid))
        .or_else(|| resolved.sequences.first())
        .ok_or_else(|| "project has no sequence".to_owned())?;
    let seq_id = seq.id.as_str().to_owned();
    let is_non_first_seq = resolved
        .sequences
        .first()
        .is_some_and(|first| first.id.as_str() != seq_id);

    let found_clip = seq
        .tracks
        .iter()
        .filter(|t| t.kind == TrackKind::Video)
        .flat_map(|t| &t.clips)
        .find(|c| c.id.as_str() == clip)
        .ok_or_else(|| format!("clip `{clip}` not found on a video track"))?;

    let clip_start = found_clip.start.seconds();
    let clip_end = (found_clip.start + found_clip.duration).seconds();
    if clip_end <= clip_start {
        return Err(format!("clip `{clip}` has zero duration"));
    }
    let from_s = from
        .filter(|v| v.is_finite())
        .unwrap_or(clip_start)
        .clamp(clip_start, (clip_end - 0.02).max(clip_start));
    let default_to = (from_s + 1.5).min(clip_end);
    let to_s = to
        .filter(|v| v.is_finite())
        .unwrap_or(default_to)
        .clamp(from_s, clip_end);
    let span = (to_s - from_s).max(0.0);
    let kfs = keyframes
        .unwrap_or(if span > 0.15 { 5 } else { 1 })
        .clamp(1, 9);

    let is_mesh =
        matches!(&found_clip.content, Content::Generator { fx, .. } if fx.as_str() == "mesh");

    let (mesh_clip_id, prepend_script, working_project) = if is_mesh {
        let prefix = if is_non_first_seq {
            format!("use {seq_id}")
        } else {
            String::new()
        };
        (clip.to_owned(), prefix, resolved)
    } else {
        let new_id = next_mesh_clip_id(&resolved);
        let track_id = "V_3d";
        let kind = sanitize_mesh_kind(mesh);
        let mut lines = Vec::new();
        if is_non_first_seq {
            lines.push(format!("use {seq_id}"));
        }
        if !seq.tracks.iter().any(|t| t.id.as_str() == track_id) {
            lines.push(format!("track add {track_id} video"));
        }
        let dur_s = (clip_end - clip_start).max(0.1);
        lines.push(format!(
            "overwrite gen=mesh@1 at={clip_start:.4}s dur={dur_s:.4}s on={track_id} as={new_id}"
        ));
        lines.push(format!(
            "set {new_id} kind={kind} width=0.55 height=0.55 length=0.55 z=2.5"
        ));
        let spawn_script = lines.join("\n");
        let applied =
            kerf_lang::apply_script(&resolved, &catalog, &spawn_script).map_err(|diags| {
                diags
                    .into_iter()
                    .map(|d| d.message)
                    .collect::<Vec<_>>()
                    .join("; ")
            })?;
        let mut next_proj = applied.project;
        kerf_runtime::resolve_media_paths_with_catalog(&mut next_proj, &catalog, dir);
        (new_id, spawn_script, next_proj)
    };
    let working_project =
        kerf_model::look::expand(&working_project, &catalog).unwrap_or(working_project);

    let res = fit_clip_rigid_4d(
        &working_project,
        Some(&seq_id),
        &ClipRigid4dSpec {
            clip_id: &mesh_clip_id,
            source: VideoTargetSource::DirectBox {
                bbox: clean_box,
                inside: &[],
                outside: &[],
            },
            from: Time::from_seconds(from_s).unwrap_or(Time::ZERO),
            to: Time::from_seconds(to_s).unwrap_or(Time::ZERO),
            keyframes: kfs,
            allow_tilt_roll: true,
            iterations: 40,
        },
    )
    .map_err(|err| err.to_string())?;

    let full_script = if prepend_script.is_empty() {
        res.script
    } else {
        format!("{prepend_script}\n{}", res.script)
    };

    Ok(Fit3dPlan {
        mesh_clip: mesh_clip_id,
        full_script,
        mean_iou: res.mean_after_iou,
        homography_stabilized: res.homography_stabilized,
        interior_flow_active: res.interior_flow_active,
        elapsed_ms: res.elapsed_ms as f64,
    })
}
