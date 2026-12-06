//! 3D viewport interactivity over Kerf's deterministic compositor & zero-model 4D engine:
//! - O(1) `Pass::Ids` pixel picking (`pick_clip_at`) matching exact non-antialiased clip ID colors
//!   from [`kerf_compose::Compositor::ids`] so clicking any 3D mesh or occluded layer selects it.
//! - Where a skinned mesh clip's cage joints are (`Command::MeshHandles`), posed as its
//!   `handles` have them, for the handles the stage draws over the picture and drags.
//! - Zero-model drag-box 4D rigid fitting (`plan_fit_3d`) invoking
//!   [`kerf_engine::analysis::adjoint_fit::fit_clip_rigid_4d`] directly from a normalized viewport
//!   bounding box `[x0, y0, x1, y1]`, either refitting an existing `gen=mesh` clip or spawning a
//!   fitted `gen=mesh@1` proxy clip on `V_3d` over a video clip.

use crate::event::{
    Event, Fit3dEvent, Fit3dStatus, MeshHandle, TrackCameraEvent, TrackCameraStatus,
};
use crate::wake::Outbox;
use crate::{emit, Shared};
use kerf_compose::{Accel, ComposeOptions, Compositor, Pass};
use kerf_engine::analysis::adjoint_fit::{fit_clip_rigid_4d, ClipRigid4dSpec, VideoTargetSource};
use kerf_engine::analysis::camera_track::{
    track_sequence_camera, CameraTrackRegime, CameraTrackSpec,
};
use kerf_model::{Catalog, Content, Project, Time, TrackKind};
use std::path::Path;
use std::sync::Arc;

/// Maximum pick buffer width in pixels; fast enough for interactive clicks (<15 ms) while
/// preserving crisp hard-edge silhouettes for 3D meshes.
const PICK_MAX_WIDTH: f64 = 320.0;

/// Maximum per-channel sum RGB distance when matching a sampled `Pass::Ids` pixel to a clip ID
/// color (`ID_COLORS` are widely separated in RGB space, so `<= 6` prevents false hits).
const ID_MATCH_TOLERANCE: i32 = 6;

/// O(1) pixel picking in the active sequence at `at` seconds using Kerf's hard-edged `Pass::Ids`
/// pass. `x_norm` and `y_norm` are normalized `[0.0, 1.0]` canvas coordinates (top-left origin).
pub fn pick_clip_at(
    project: &Project,
    at: f64,
    x_norm: f64,
    y_norm: f64,
) -> Result<Option<String>, String> {
    pick_clip_at_sequence(project, None, at, x_norm, y_norm)
}

/// [`pick_clip_at`] targeting a specific `sequence` (or the first sequence when `None`).
pub fn pick_clip_at_sequence(
    project: &Project,
    sequence: Option<&str>,
    at: f64,
    x_norm: f64,
    y_norm: f64,
) -> Result<Option<String>, String> {
    pick_clip_at_sequence_with_catalog(project, Catalog::bundled(), sequence, at, x_norm, y_norm)
}

/// [`pick_clip_at_sequence`] using an explicit project-scoped `catalog`.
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

/// Spawn a non-blocking `Pass::Ids` pixel pick on a bridge worker thread and emit
/// [`Event::PickedClip`].
pub(crate) fn spawn_pick_clip(shared: Arc<Shared>, tx: Outbox, x: f64, y: f64, at: f64) {
    shared.workers.clone().spawn("bridge:pick3d", move || {
        let project = shared.model.lock().ok().and_then(|m| m.clone());
        let catalog = shared.catalog();
        let seq = shared.active_sequence();
        let clip = project.as_ref().and_then(|proj| {
            pick_clip_at_sequence_with_catalog(proj, &catalog, seq.as_deref(), at, x, y)
                .ok()
                .flatten()
        });
        emit(&tx, Event::PickedClip { clip, x, y, at });
    });
}

/// Where the joints of the skin of the file of the `gen=mesh` clip `clip` are at `at` seconds in
/// `sequence` of `project` (its first with none), as the clip's `animation` and its `handles`
/// have them then: what its `handles` move ([`kerf_compose::Compositor::mesh_handles`]). None
/// for a clip that is no mesh of a file, for a file with no skin, and outside the clip.
fn mesh_handles_at(
    project: &Project,
    catalog: &Catalog,
    sequence: Option<&str>,
    clip: &str,
    at: f64,
) -> Result<Vec<MeshHandle>, String> {
    let Some(at) = Some(at)
        .filter(|at| at.is_finite() && *at >= 0.0)
        .and_then(Time::from_seconds)
    else {
        return Err("a time must be finite and no earlier than 0".to_owned());
    };
    let Some(seq) = sequence
        .and_then(|id| project.sequence(id))
        .or_else(|| project.sequences.first())
    else {
        return Ok(Vec::new());
    };
    // Nothing is drawn for it: it is asked of the plan a frame would be drawn from.
    let options = ComposeOptions {
        sequence: Some(seq.id.as_str().to_owned()),
        accel: Accel::Never,
        ..ComposeOptions::default()
    };
    let compositor = Compositor::new(project, catalog, &options).map_err(|err| err.to_string())?;
    Ok(compositor
        .mesh_handles(clip, at)
        .into_iter()
        .map(|handle| MeshHandle {
            index: handle.index,
            name: handle.name,
            world: handle.world,
            axes: handle.axes,
        })
        .collect())
}

/// Answer [`Command::MeshHandles`](crate::Command::MeshHandles) from a worker thread, of the
/// project as the bridge has it: [`Event::MeshHandles`], with none where it cannot be asked.
pub(crate) fn spawn_mesh_handles(
    shared: Arc<Shared>,
    tx: Outbox,
    clip: String,
    at: f64,
    revision: Option<u64>,
) {
    shared.workers.clone().spawn("bridge:cage3d", move || {
        let project = shared.model.lock().ok().and_then(|m| m.clone());
        let catalog = shared.catalog();
        let seq = shared.active_sequence();
        let handles = project
            .as_ref()
            .and_then(|project| mesh_handles_at(project, &catalog, seq.as_deref(), &clip, at).ok())
            .unwrap_or_default();
        emit(
            &tx,
            Event::MeshHandles {
                clip,
                at,
                revision,
                handles,
            },
        );
    });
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
    let existing: std::collections::HashSet<&str> = project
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

/// Plan a zero-model drag-box 4D fit on `project` (with relative media paths resolved against
/// `dir`). If `spec.clip` is already a `gen=mesh` clip, refits that clip directly; otherwise
/// spawns a fresh `gen=mesh@1` proxy clip on `V_3d` spanning `[from, to]` and solves its 4D
/// trajectory.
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

/// Emit a [`Fit3dStatus::Running`] notification before starting a fit on the runtime worker.
pub(crate) fn emit_running(tx: &Outbox, clip: &str) {
    emit(
        tx,
        Event::Fit3d(Fit3dEvent {
            status: Fit3dStatus::Running,
            clip: clip.to_owned(),
            ..Fit3dEvent::default()
        }),
    );
}

/// Request parameters for [`plan_track_camera`].
#[derive(Clone, Copy, Debug, Default)]
pub struct TrackCameraRequest {
    pub from: Option<f64>,
    pub to: Option<f64>,
    pub max_frames: Option<usize>,
    pub fov: Option<f64>,
    pub exclude_bbox: Option<[f64; 4]>,
}

/// Result of planning a zero-model camera track before applying its edit script to `kerfd`.
#[derive(Clone, Debug)]
pub struct TrackCameraPlan {
    /// The shot camera clips the script makes, by id, in chronological order.
    pub camera_clips: Vec<String>,
    pub shots: usize,
    pub shot_groups: usize,
    pub cuts_detected: usize,
    pub full_script: String,
    pub regime: CameraTrackRegime,
    pub fov_deg: f64,
    pub keyframes: usize,
    pub mean_reproj_px: f64,
    pub elapsed_ms: f64,
}

impl TrackCameraPlan {
    /// Convert this solved plan into its `TrackCameraStatus::Ready` bridge event payload.
    pub fn to_ready_event(&self) -> TrackCameraEvent {
        let regime_str = match self.regime {
            CameraTrackRegime::Static => "static",
            CameraTrackRegime::PureRotation => "pure_rotation",
            CameraTrackRegime::ParallaxSe3 => "parallax_se3",
        };
        TrackCameraEvent {
            status: TrackCameraStatus::Ready,
            camera_clips: self.camera_clips.clone(),
            regime: Some(regime_str.to_owned()),
            fov_deg: Some((self.fov_deg * 100.0).round() / 100.0),
            keyframes: Some(self.keyframes),
            mean_reproj_px: Some((self.mean_reproj_px * 1000.0).round() / 1000.0),
            shots: Some(self.shots),
            shot_groups: Some(self.shot_groups),
            cuts_detected: Some(self.cuts_detected),
            elapsed_ms: Some((self.elapsed_ms * 10.0).round() / 10.0),
            message: None,
        }
    }
}

fn summarize_shots(
    shots: &[kerf_engine::analysis::camera_track::CameraShotResult],
) -> (Vec<String>, usize) {
    let mut ordered: Vec<&kerf_engine::analysis::camera_track::CameraShotResult> =
        shots.iter().collect();
    ordered.sort_by(|a, b| {
        a.start_secs
            .total_cmp(&b.start_secs)
            .then_with(|| a.index.cmp(&b.index))
    });
    let camera_clips = ordered.iter().map(|s| s.clip_id.clone()).collect();
    let shot_groups = ordered
        .iter()
        .map(|s| s.shot_group)
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    (camera_clips, shot_groups)
}

fn next_camera_clip_id(project: &Project) -> String {
    let taken: std::collections::HashSet<&str> = project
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

/// Plan a zero-model visual odometry camera track on the first sequence, producing an atomic
/// `.kerf` edit script adding a keyframed `gen=camera@1` clip on `V_cam`.
pub fn plan_track_camera(
    project: &Project,
    dir: &Path,
    req: &TrackCameraRequest,
) -> Result<TrackCameraPlan, String> {
    plan_track_camera_in_sequence(project, dir, None, req)
}

/// Multi-sequence variant of [`plan_track_camera`] targeting `sequence` (or first when `None`).
pub fn plan_track_camera_in_sequence(
    project: &Project,
    dir: &Path,
    sequence: Option<&str>,
    req: &TrackCameraRequest,
) -> Result<TrackCameraPlan, String> {
    let catalog =
        kerf_model::look::load_project_catalog(dir).unwrap_or_else(|_| Catalog::bundled_arc());
    let mut resolved = project.clone();
    kerf_runtime::resolve_media_paths_with_catalog(&mut resolved, &catalog, dir);
    let seq = sequence
        .and_then(|sid| resolved.sequences.iter().find(|s| s.id.as_str() == sid))
        .or_else(|| resolved.sequences.first())
        .ok_or_else(|| "project has no sequence".to_owned())?;
    let seq_id = seq.id.as_str().to_owned();

    // Reuse an existing camera track if present, but ALWAYS allocate a fresh non-retired clip id
    // so `overwrite gen=camera@1 ... as=<id>` cleanly replaces any prior camera clip without
    // colliding on `id.taken` / `id.retired` on re-track.
    let existing_cam = seq
        .tracks
        .iter()
        .flat_map(|t| t.clips.iter().map(move |c| (t.id.as_str(), c)))
        .find(
            |(_, c)| matches!(&c.content, Content::Generator { fx, .. } if fx.as_str() == "camera"),
        );
    let track_id = existing_cam
        .map(|(tid, _)| tid.to_owned())
        .unwrap_or_else(|| "V_cam".to_owned());
    let clip_id = next_camera_clip_id(&resolved);
    let reserved_ids: Vec<String> = resolved
        .ids()
        .map(|id| id.as_str().to_owned())
        .chain(resolved.retired.iter().map(|id| id.as_str().to_owned()))
        .collect();

    let mut spec = CameraTrackSpec {
        from: req
            .from
            .filter(|v| v.is_finite() && *v >= 0.0)
            .and_then(Time::from_seconds),
        to: req
            .to
            .filter(|v| v.is_finite() && *v >= 0.0)
            .and_then(Time::from_seconds),
        fov: req.fov.filter(|v| v.is_finite()),
        exclude_bbox: req.exclude_bbox,
        track_id,
        clip_id,
        project_dir: Some(dir.to_path_buf()),
        catalog: Some(catalog),
        reserved_ids,
        ..CameraTrackSpec::default()
    };
    if let Some(m) = req.max_frames {
        spec.max_frames = m.clamp(3, 240);
    }

    // Track the raw background footage without existing 3D mesh/camera overlays, except on pure-3D
    // scenes (no video media/shape/solid background) where only `camera` is stripped.
    let has_non_mesh_visual = seq.tracks.iter().any(|t| {
        t.kind == TrackKind::Video
            && t.clips.iter().any(|c| {
                !matches!(&c.content, Content::Generator { fx, .. } if fx == "mesh" || fx == "camera" || fx == "light")
            })
    });
    let mut bg_only = resolved.clone();
    if let Some(s) = bg_only
        .sequences
        .iter_mut()
        .find(|s| s.id.as_str() == seq_id)
    {
        for track in &mut s.tracks {
            track.clips.retain(|c| {
                !matches!(&c.content, Content::Generator { fx, .. } if fx == "camera" || (has_non_mesh_visual && fx == "mesh"))
            });
        }
    }
    let res = track_sequence_camera(&bg_only, Some(&seq_id), &spec).map_err(|e| e.to_string())?;
    let (camera_clips, shot_groups) = summarize_shots(&res.shots);
    Ok(TrackCameraPlan {
        camera_clips,
        shots: res.shots.len(),
        shot_groups,
        cuts_detected: res.cuts_detected,
        full_script: res.script,
        regime: res.regime,
        fov_deg: res.fov_deg,
        keyframes: res.keyframes.len(),
        mean_reproj_px: res.mean_reproj_px,
        elapsed_ms: res.elapsed_ms as f64,
    })
}

/// Emit a [`TrackCameraStatus::Running`] notification before starting camera tracking.
pub(crate) fn emit_track_camera_running(tx: &Outbox) {
    emit(
        tx,
        Event::TrackCamera(TrackCameraEvent {
            status: TrackCameraStatus::Running,
            ..TrackCameraEvent::default()
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use kerf_model::Catalog;

    #[test]
    fn track_camera_rerun_and_multi_sequence_target_never_collide_on_retired_ids() {
        let dir = tempfile::tempdir().expect("tempdir");
        let doc = concat!(
            "kerf 1\n",
            "project name=\"cam_rerun\"\n",
            "sequence s1 rate=24 size=320x180 audio=48000\n",
            "  track V1 video\n",
            "    clip c1 gen=title@1 at=0f dur=12f\n",
            "      set text=\"SEQ ONE 12345\\nGRID CORNER ABCD\" size=0.14 x={0f:-0.04 11f:0.04} color=#f0e0c0\n",
            "sequence s2 rate=24 size=320x180 audio=48000\n",
            "  track V2 video\n",
            "    clip c2 gen=title@1 at=0f dur=12f\n",
            "      set text=\"SEQ TWO 67890\\nFEATURE POINTS XYZ\\nTRACK CAMERA OK\" size=0.12 x={0f:0.04 11f:-0.04} color=#e0f0ff\n",
        );
        let project = kerf_lang::parse_document(doc, Catalog::builtin())
            .expect("valid doc")
            .project;

        // First Track Cam on secondary sequence `s2` must prepend `use s2` and apply cleanly.
        let req = TrackCameraRequest {
            max_frames: Some(5),
            ..TrackCameraRequest::default()
        };
        let plan1 = plan_track_camera_in_sequence(&project, dir.path(), Some("s2"), &req)
            .expect("first Track Cam plan");
        assert!(
            plan1.full_script.starts_with("use s2\n"),
            "non-first sequence must prepend `use s2`, got: {}",
            plan1.full_script
        );
        let after1 = kerf_lang::apply_script(&project, Catalog::builtin(), &plan1.full_script)
            .expect("first Track Cam script applies")
            .project;

        // Second Track Cam re-run on `s2` must allocate a fresh non-retired clip ID and apply cleanly!
        let plan2 = plan_track_camera_in_sequence(&after1, dir.path(), Some("s2"), &req)
            .expect("second Track Cam plan");
        assert_ne!(
            plan1.camera_clips[0], plan2.camera_clips[0],
            "re-running Track Cam must allocate a fresh non-retired clip ID"
        );
        let after2 = kerf_lang::apply_script(&after1, Catalog::builtin(), &plan2.full_script)
            .expect("second Track Cam script applies without id.taken/id.retired");
        let s2 = after2
            .project
            .sequences
            .iter()
            .find(|s| s.id.as_str() == "s2")
            .unwrap();
        assert!(
            s2.tracks
                .iter()
                .flat_map(|t| &t.clips)
                .any(|c| c.id.as_str() == plan2.camera_clips[0]),
            "new camera clip `{}` must exist on `s2`",
            plan2.camera_clips[0]
        );
    }

    #[test]
    fn multishot_track_camera_splits_cuts_solves_independently_and_reruns_cleanly() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Two editorial shots back-to-back on `V_bg` (0..16f and 16..32f) going opposite ways
        // on distinct palettes: the camera of shot 1 goes right (+x), that of shot 2 left (-x).
        let mut doc = String::from(concat!(
            "kerf 1\n",
            "project name=\"multishot_cam\"\n",
            "sequence s1 rate=24 size=320x180 audio=48000\n",
            "  track V_bg video\n",
            "    clip bg1 gen=solid@1 at=0f dur=16f\n",
            "      set color=#162638\n",
            "    clip bg2 gen=solid@1 at=16f dur=16f\n",
            "      set color=#3a1c18\n",
        ));
        let cols_a = ["#e05544", "#44cc77", "#eeaa33", "#5588ee"];
        let cols_b = ["#44ddee", "#dd55bb", "#bbdd44", "#ff8844"];
        for idx in 0..8usize {
            let gx = (idx % 4) as f64;
            let gy = (idx / 4) as f64;
            let x0 = -0.34 + gx * 0.22;
            let y0 = -0.22 + gy * 0.44;
            // Shot 1 (0..16f): scene shifts left => camera goes right (+x).
            let x1_a = x0 - 0.08;
            // Shot 2 (16..32f): scene shifts right => camera goes left (-x).
            let x1_b = x0 + 0.08;
            doc.push_str(&format!(
                "  track V{idx} video\n\
                 \x20   clip a{idx} gen=shape@1 at=0f dur=16f\n\
                 \x20     set kind=rect width=0.09 height=0.12 fill={} x={{0f:{x0:.3} 15f:{x1_a:.3}}} y={y0:.3}\n\
                 \x20   clip b{idx} gen=shape@1 at=16f dur=16f\n\
                 \x20     set kind=rect width=0.09 height=0.12 fill={} x={{0f:{x0:.3} 15f:{x1_b:.3}}} y={y0:.3}\n",
                cols_a[idx % cols_a.len()],
                cols_b[idx % cols_b.len()],
            ));
        }

        let project = kerf_lang::parse_document(&doc, Catalog::builtin())
            .expect("valid multishot doc")
            .project;
        let req = TrackCameraRequest {
            max_frames: Some(8),
            fov: Some(40.0),
            ..TrackCameraRequest::default()
        };

        let plan1 = plan_track_camera(&project, dir.path(), &req).expect("plan1 succeeds");
        assert_eq!(plan1.shots, 2, "expected 2 independent shots: {plan1:?}");
        assert_eq!(plan1.cuts_detected, 1, "{plan1:?}");
        assert_eq!(plan1.camera_clips.len(), 2, "{plan1:?}");
        assert!(
            (1..=plan1.shots).contains(&plan1.shot_groups),
            "expected distinct shot_groups in 1..={}, got {}",
            plan1.shots,
            plan1.shot_groups
        );
        let ready_ev = plan1.to_ready_event();
        assert_eq!(ready_ev.camera_clips, plan1.camera_clips);
        assert_eq!(ready_ev.shots, Some(2));
        assert_eq!(ready_ev.shot_groups, Some(plan1.shot_groups));

        let after1 = kerf_lang::apply_script(&project, Catalog::builtin(), &plan1.full_script)
            .expect("multishot script applies cleanly")
            .project;
        let mut cams1: Vec<&kerf_model::Clip> = after1.sequences[0]
            .tracks
            .iter()
            .flat_map(|t| &t.clips)
            .filter(|c| matches!(&c.content, Content::Generator { fx, .. } if fx == "camera"))
            .collect();
        cams1.sort_by_key(|c| c.start);
        assert_eq!(cams1.len(), 2);
        // Contiguous, strictly non-overlapping coverage: [0f, 16f) and [16f, 32f).
        assert_eq!(cams1[0].start, Time::ZERO);
        assert_eq!(cams1[0].end(), cams1[1].start);
        assert_eq!(cams1[0].duration, after1.sequences[0].rate.time_of(16));
        assert_eq!(cams1[1].duration, after1.sequences[0].rate.time_of(16));

        // How far a camera's `name` went over its shot: where it is, among the clip's own
        // properties, or how it is turned, among the camera's.
        let went = |clip: &kerf_model::Clip, name: &str| -> f64 {
            let Content::Generator { params, .. } = &clip.content else {
                return 0.0;
            };
            let rate = after1.sequences[0].rate;
            let at = |frame: i64| {
                clip.props
                    .get(name)
                    .or_else(|| params.get(name))
                    .and_then(|p| p.value_at(rate.time_of(frame)).as_number())
                    .unwrap_or(0.0)
            };
            at(14) - at(0)
        };
        // Flat shapes that slide as one, through a lens that is named: a camera going
        // sideways past them, not one that turns, which would bend their spacing.
        let (x1, x2) = (went(cams1[0], "x"), went(cams1[1], "x"));
        assert!(x1 > 0.02, "shot 1 should go right, got {x1}");
        assert!(x2 < -0.02, "shot 2 should go left, got {x2}");
        for (shot, cam) in cams1.iter().enumerate() {
            let pan = went(cam, "pan");
            assert!(
                pan.abs() < 0.5,
                "shot {} should not turn, got {pan}",
                shot + 1
            );
        }

        // Re-running Track Cam on the already-tracked multi-shot sequence must allocate fresh
        // non-retired clip ids for ALL shots and apply cleanly.
        let plan2 = plan_track_camera(&after1, dir.path(), &req).expect("plan2 succeeds");
        assert_eq!(plan2.shots, 2);
        for id in &plan2.camera_clips {
            assert!(
                !plan1.camera_clips.contains(id),
                "re-run reused prior camera id {id}"
            );
        }
        let after2 = kerf_lang::apply_script(&after1, Catalog::builtin(), &plan2.full_script)
            .expect("second multishot track applies without id collision")
            .project;
        let cams2: Vec<_> = after2.sequences[0]
            .tracks
            .iter()
            .flat_map(|t| &t.clips)
            .filter(|c| matches!(&c.content, Content::Generator { fx, .. } if fx == "camera"))
            .collect();
        assert_eq!(cams2.len(), 2);

        // Regression: a long continuous fast pan (96f @ 24fps) sampled with coarse `max_frames=10`
        // must stay 1 coherent shot rather than shattering at stride-10 working-res boundaries.
        let mut fast_doc = String::from(concat!(
            "kerf 1\n",
            "project name=\"fast_pan_long\"\n",
            "sequence s1 rate=24 size=320x180 audio=48000\n",
            "  track V_bg video\n",
            "    clip bg gen=solid@1 at=0f dur=96f\n",
            "      set color=#182432\n",
        ));
        for idx in 0..8usize {
            let gx = (idx % 4) as f64;
            let gy = (idx / 4) as f64;
            let x0 = -0.25 + gx * 0.20;
            let x1 = x0 - 0.35;
            let y0 = -0.22 + gy * 0.44;
            fast_doc.push_str(&format!(
                "  track V{idx} video\n\
                 \x20   clip sh{idx} gen=shape@1 at=0f dur=96f\n\
                 \x20     set kind=rect width=0.09 height=0.12 fill={} x={{0f:{x0:.3} 95f:{x1:.3}}} y={y0:.3}\n",
                cols_a[idx % cols_a.len()],
            ));
        }
        let fast_proj = kerf_lang::parse_document(&fast_doc, Catalog::builtin())
            .expect("valid fast pan doc")
            .project;
        let fast_plan = plan_track_camera(
            &fast_proj,
            dir.path(),
            &TrackCameraRequest {
                max_frames: Some(10),
                fov: Some(40.0),
                ..TrackCameraRequest::default()
            },
        )
        .expect("fast pan tracks cleanly");
        assert_eq!(
            fast_plan.shots, 1,
            "continuous fast pan must not shatter into multiple shots: {fast_plan:?}"
        );
        assert_eq!(fast_plan.cuts_detected, 0, "{fast_plan:?}");
        assert_eq!(fast_plan.camera_clips.len(), 1, "{fast_plan:?}");
        assert_eq!(fast_plan.shot_groups, 1);
    }

    #[test]
    fn summarize_shots_orders_chronologically_and_counts_distinct_groups() {
        use kerf_engine::analysis::camera_track::CameraShotResult;

        let mk =
            |index: usize, clip_id: &str, start_secs: f64, shot_group: usize| CameraShotResult {
                index,
                clip_id: clip_id.to_owned(),
                start_secs,
                end_secs: start_secs + 1.0,
                regime: CameraTrackRegime::ParallaxSe3,
                fov_deg: 40.0,
                keyframes: Vec::new(),
                tracked_points: 16,
                inlier_points: 14,
                mean_reproj_px: 0.25,
                gric_homography: 120.0,
                gric_essential: 80.0,
                points_count: 14,
                shot_group,
                aligned_to_shot: (shot_group == 0 && index > 0).then_some(0),
                alignment_inliers: if shot_group == 0 && index > 0 { 12 } else { 0 },
            };
        // A-B-A cutback supplied out of order: 3 shots sharing 2 distinct visual-location groups.
        let shots = vec![
            mk(2, "cam3", 2.0, 0),
            mk(0, "cam1", 0.0, 0),
            mk(1, "cam2", 1.0, 1),
        ];
        let (clips, groups) = summarize_shots(&shots);
        assert_eq!(clips, vec!["cam1", "cam2", "cam3"]);
        assert_eq!(groups, 2);

        let plan = TrackCameraPlan {
            camera_clips: clips.clone(),
            shots: shots.len(),
            shot_groups: groups,
            cuts_detected: 2,
            full_script: String::new(),
            regime: CameraTrackRegime::ParallaxSe3,
            fov_deg: 41.236,
            keyframes: 15,
            mean_reproj_px: 0.2468,
            elapsed_ms: 42.34,
        };
        let ev = plan.to_ready_event();
        assert_eq!(ev.status, TrackCameraStatus::Ready);
        assert_eq!(ev.camera_clips, vec!["cam1", "cam2", "cam3"]);
        assert_eq!(ev.shots, Some(3));
        assert_eq!(ev.shot_groups, Some(2));
        assert_eq!(ev.cuts_detected, Some(2));
        assert_eq!(ev.regime.as_deref(), Some("parallax_se3"));
        assert_eq!(ev.fov_deg, Some(41.24));
        assert_eq!(ev.mean_reproj_px, Some(0.247));
        assert_eq!(ev.elapsed_ms, Some(42.3));

        let wire = serde_json::to_value(Event::TrackCamera(ev.clone())).unwrap();
        assert_eq!(
            wire["cameraClips"],
            serde_json::json!(["cam1", "cam2", "cam3"])
        );
        assert_eq!(wire["shotGroups"], 2);
        let decoded: Event = serde_json::from_value(wire).unwrap();
        assert_eq!(decoded, Event::TrackCamera(ev));

        // Running event omits empty `cameraClips` and `None` `shotGroups`.
        let running_wire = serde_json::to_value(Event::TrackCamera(TrackCameraEvent {
            status: TrackCameraStatus::Running,
            ..TrackCameraEvent::default()
        }))
        .unwrap();
        assert!(running_wire.get("cameraClips").is_none());
        assert!(running_wire.get("shotGroups").is_none());
    }
}
