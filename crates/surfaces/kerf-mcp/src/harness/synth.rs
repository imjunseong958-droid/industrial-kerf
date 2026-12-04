//! Built-in `synth` tool: zero-model procedural 3D / Smooth-CSG SDF / articulated humanoid rig
//! `.glb` synthesis, gauge-invariant projective placement, and Reynolds-Transport boundary-integral
//! adjoint fitting (7-DoF rigid + 20-DoF articulated humanoid pose).

use super::tools::{input, strip_top_level_nulls, SynthInput, SynthPreviewInput};
use super::{
    cannot_said, catalog, inline_image, no_model_said, program, program_position,
    resolve_project_source_path,
};
use crate::{engine_error, KerfMcpRouter, McpCode, McpError};
use kerf_compose::{ComposeOptions, Compositor, Pass};
use kerf_engine::analysis::adjoint_fit::{
    fit_clip_rigid_4d, fit_humanoid_pose_4d, fit_skeleton_pose_4d, ClipRigid4dSpec,
    VideoPose4dSpec, VideoSkeleton4dSpec, VideoTargetSource,
};
use kerf_engine::analysis::camera_track::{track_sequence_camera, CameraTrackSpec};
use kerf_engine::analysis::proxy::{estimate_sequence_horizon, MaskScore};
use kerf_engine::analysis::synth::{
    gauge_place_from_bbox, write_synth_glb, SkeletonBoneSpec, SynthSceneSpec,
};
use kerf_engine::recipe::model::{Generation, Generator as _};
use kerf_engine::render::still::{
    extract_anchor_frame, write_guide_mp4, write_multipass_bundle, write_png, MultipassBundleSpec,
};
use kerf_engine::CancellationToken;
use kerf_generate::api::{GenerateRequest, REQUEST_VERSION};
use kerf_model::making::{FrameAnchor, Source, Step};
use kerf_model::{Content, Project, Sequence, Time, TrackKind};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const PREVIEW_WIDTH: u32 = 320;
const PREVIEW_HEIGHT: u32 = 192;
const PREVIEW_FPS: u32 = 16;
const DEFAULT_PREVIEW_SECONDS: f64 = 0.5;
const DEFAULT_PREVIEW_PROMPT: &str =
    "photorealistic cinema scene faithful to the first frame lighting and 3D proxy layout";
static PREVIEW_RUN_ID: AtomicU64 = AtomicU64::new(0);

/// RAII cleanup for per-call temporary preview work folders.
struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct PreviewShotSpec {
    pass: Pass,
    model: Option<String>,
    prompt: Option<String>,
    first: Option<Source>,
    references: Vec<Source>,
    guides: Vec<(String, Source)>,
    seed: Option<u64>,
    trust_mode: Option<String>,
}

fn preview_shot_spec(project: &Project) -> PreviewShotSpec {
    for media in &project.media {
        for step in &media.steps {
            if let Step::Generate(ask) = step {
                let mut guide_pass = Pass::Clay;
                if let Some(guide_name) = ask.guide.as_ref().and_then(Source::made) {
                    for earlier in &media.steps {
                        if let Step::Render { to, pass, .. } = earlier
                            && to == guide_name
                        {
                            guide_pass = *pass;
                        }
                    }
                }
                return PreviewShotSpec {
                    pass: guide_pass,
                    model: (!ask.model.is_empty()).then(|| ask.model.clone()),
                    prompt: (!ask.prompt.trim().is_empty()).then(|| ask.prompt.clone()),
                    first: ask.first.clone(),
                    references: ask.references.clone(),
                    guides: ask.guides.clone(),
                    seed: ask.seed,
                    trust_mode: ask.more.get("trust_mode").cloned(),
                };
            }
        }
    }
    PreviewShotSpec {
        pass: Pass::Clay,
        model: None,
        prompt: None,
        first: None,
        references: Vec::new(),
        guides: Vec::new(),
        seed: None,
        trust_mode: None,
    }
}

fn resolve_step_source(dir: &Path, src: &Source, work_dir: &Path, tag: &str) -> Option<String> {
    let raw = src.file()?;
    let path = resolve_project_source_path(dir, raw);
    if !path.is_file() {
        return None;
    }
    match src.anchor() {
        None => Some(path.to_string_lossy().into_owned()),
        Some(anchor) => {
            let out_png = work_dir.join(format!("{tag}.png"));
            extract_anchor_frame(&path, anchor, &out_png).ok()?;
            Some(out_png.to_string_lossy().into_owned())
        }
    }
}

fn resolve_preview_source(
    project: &Project,
    dir: &Path,
    field: &str,
    raw: &str,
    work_dir: &Path,
    tag: &str,
) -> Result<String, McpError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(McpError::new(
            McpCode::InvalidArguments,
            format!("`{field}` must not be empty"),
        ));
    }
    let (file_part, anchor) = match trimmed.rsplit_once('@') {
        Some((head, tail)) if !head.is_empty() => match FrameAnchor::parse(tail) {
            Some(a) => (head, Some(a)),
            None => (trimmed, None),
        },
        _ => (trimmed, None),
    };
    let path = if let Some(media) = project.media(file_part) {
        resolve_project_source_path(dir, &media.path)
    } else {
        safe_project_output(dir, field, file_part)?
    };
    if !path.is_file() {
        return Err(McpError::new(
            McpCode::InvalidArguments,
            format!(
                "`{field}` source `{raw}` was not found at `{}`",
                path.display()
            ),
        ));
    }
    match anchor {
        None => Ok(path.to_string_lossy().into_owned()),
        Some(a) => {
            let out_png = work_dir.join(format!("{tag}.png"));
            extract_anchor_frame(&path, a, &out_png).map_err(engine_error)?;
            Ok(out_png.to_string_lossy().into_owned())
        }
    }
}

fn safe_project_output(dir: &Path, field: &str, rel: &str) -> Result<PathBuf, McpError> {
    let path = Path::new(rel);
    if path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::Prefix(_)))
    {
        return Err(McpError::new(
            McpCode::InvalidArguments,
            format!("`{field}` must be a relative path inside the project folder: `{rel}`"),
        ));
    }
    Ok(dir.join(path))
}

fn resolve_matte_path(project: &Project, dir: &Path, matte: &str) -> Result<PathBuf, McpError> {
    let path = if let Some(media) = project.media(matte) {
        resolve_project_source_path(dir, &media.path)
    } else {
        resolve_project_source_path(dir, matte)
    };
    if !path.is_file() {
        return Err(McpError::new(
            McpCode::InvalidArguments,
            format!("matte `{matte}` was not found at `{}`", path.display()),
        ));
    }
    Ok(path)
}

fn mask_score_json(s: &MaskScore) -> Value {
    json!({
        "iou": (s.iou * 10_000.0).round() / 10_000.0,
        "precision": (s.precision * 10_000.0).round() / 10_000.0,
        "recall": (s.recall * 10_000.0).round() / 10_000.0,
        "chamfer": (s.chamfer * 10_000.0).round() / 10_000.0,
        "centroidOff": (s.centroid_off * 10_000.0).round() / 10_000.0,
    })
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0 + 0.0
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0 + 0.0
}

impl KerfMcpRouter {
    /// Built-in `synth` tool handler.
    pub(crate) fn synth(&self, arguments: Value) -> Result<Value, McpError> {
        let req: SynthInput = input(strip_top_level_nulls(arguments))?;
        let has_build = !req.parts.is_empty();
        let has_fit = req.fit.is_some();
        let has_fit_pose = req.fit_pose.is_some();
        let has_bundle = req.bundle.is_some();
        let has_track_camera = req.track_camera.is_some();
        let has_preview = req.preview.is_some();
        if !has_build
            && !has_fit
            && !has_fit_pose
            && !has_bundle
            && !has_track_camera
            && !has_preview
        {
            return Err(McpError::new(
                McpCode::InvalidArguments,
                "`synth` needs `parts` (with `out`), `fit` (7-DoF rigid / 4D adjoint), `fitPose` (20-DoF humanoid / 4D animated adjoint), `bundle` (single-pass lossless `.kpb` G-buffers), `trackCamera` (zero-model camera visual odometry), or `preview` (synchronous neural lookdev preview)",
            ));
        }

        let (revision, project) = self.project_at(req.proposal.as_deref())?;
        let mut resolved = project.clone();
        kerf_runtime::resolve_media_paths(&mut resolved, &self.dir);
        let seq = program(&resolved, req.sequence.as_deref())?;
        let seq_id = seq.id.as_str();

        let mut out = json!({
            "sequence": seq_id,
            "revision": revision,
        });

        // 1. Procedural 3D / Smooth-CSG SDF / Articulated Humanoid Rig compilation -> `.glb`.
        if has_build {
            let rel = req.out.as_deref().unwrap_or("assets/synth.glb").trim();
            if rel.is_empty() || !rel.to_ascii_lowercase().ends_with(".glb") {
                return Err(McpError::new(
                    McpCode::InvalidArguments,
                    "`synth.out` must be a project-relative `.glb` path (e.g. \"assets/chair.glb\")",
                ));
            }
            let out_path = safe_project_output(&self.dir, "out", rel)?;
            let parsed_parts: Vec<kerf_engine::analysis::synth::SynthPartSpec> = req
                .parts
                .iter()
                .map(|v| {
                    serde_json::from_value(v.clone()).map_err(|e| {
                        McpError::new(
                            McpCode::InvalidArguments,
                            format!("invalid synth part: {e}"),
                        )
                    })
                })
                .collect::<Result<_, _>>()?;
            let spec = SynthSceneSpec {
                parts: parsed_parts,
                ground_base: req.ground_base.unwrap_or(true),
                center_xz: req.center_xz.unwrap_or(false),
            };
            let (_scene, report) = write_synth_glb(&spec, &out_path, rel).map_err(engine_error)?;

            // Build ready-to-run Kerf edit script with optional gauge-fixed projective placement.
            let clip_id = req.clip.as_deref().unwrap_or("s3d1");
            let track_id = req.track.as_deref().unwrap_or("V_3d");
            let clip_height = req.height.unwrap_or(0.55).clamp(0.05, 20.0);
            let at_str = req.at.as_deref().unwrap_or("0f");
            let dur_str = req.dur.as_deref().unwrap_or("5s");
            let anim_part = report
                .animations
                .first()
                .map(|name| format!(" animation=\"{name}\""))
                .unwrap_or_default();
            let mut script_lines = Vec::new();
            if !seq.tracks.iter().any(|t| t.id.as_str() == track_id) {
                script_lines.push(format!("track add {track_id} video"));
            }
            script_lines.push(format!(
                "overwrite gen=mesh@1 at={at_str} dur={dur_str} on={track_id} as={clip_id}"
            ));
            script_lines.push(format!(
                "set {clip_id} file=\"{rel}\" height={}{anim_part}",
                round4(clip_height)
            ));

            let mut placed_json = None;
            if let Some(ref place) = req.place {
                let fov = seq
                    .tracks
                    .iter()
                    .flat_map(|t| &t.clips)
                    .find(|c| matches!(&c.content, Content::Generator { fx, .. } if fx == "camera"))
                    .and_then(|c| {
                        if let Content::Generator { params, .. } = &c.content {
                            params.get("fov")?.value_at(Time::ZERO).as_number()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(kerf_geom::place::Camera::RESTING_FOV);
                let ground_y = match place.ground_y {
                    Some(gy) => gy,
                    None => estimate_sequence_horizon(&resolved, Some(seq_id), Time::ZERO)
                        .map_or(0.45, |h| h.suggested_ground_y),
                };
                let aspect = f64::from(seq.width.max(1)) / f64::from(seq.height.max(1));
                let (px, py, pz, pscale) =
                    gauge_place_from_bbox(place.bbox, aspect, fov, ground_y, clip_height)
                        .map_err(engine_error)?;
                let rot_y = place.rotate_y.unwrap_or(0.0);
                script_lines.push(format!(
                    "set {clip_id} x={} y={} z={} scale={} rotate_y={}",
                    round4(px),
                    round4(py),
                    round4(pz),
                    round4(pscale),
                    round2(rot_y),
                ));
                placed_json = Some(json!({
                    "x": round4(px),
                    "y": round4(py),
                    "z": round4(pz),
                    "scale": round4(pscale),
                    "rotateY": round2(rot_y),
                    "groundY": round4(ground_y),
                }));
            } else {
                // Kerf's camera sits at z=0 looking toward +Z; default to a visible +Z distance
                // so a synthesized asset never spawns clipped inside the camera lens at z=0.
                script_lines.push(format!("set {clip_id} z=2.5"));
            }

            let mut synth_obj = json!({
                "path": report.path,
                "parts": report.parts,
                "vertices": report.vertices,
                "triangles": report.triangles,
                "joints": report.joints,
                "closed": report.closed,
                "size": report.size.map(round4),
                "animationSeconds": round4(report.animation_seconds),
                "animations": report.animations,
                "bytes": report.bytes,
                "clip": clip_id,
                "script": script_lines.join("\n"),
            });
            if let Some(pl) = placed_json {
                synth_obj["placed"] = pl;
            }
            out["synth"] = synth_obj;
        }

        // 2. Reynolds-Transport 7-DoF Rigid Adjoint Fit (single-frame or 4D Euler-Lagrange trajectory,
        //    from either a matte file OR direct zero-model raw-video `box` tracking).
        if let Some(ref fit) = req.fit {
            let matte_buf = fit
                .matte
                .as_deref()
                .map(|m| resolve_matte_path(&project, &self.dir, m))
                .transpose()?;
            let source = match (&matte_buf, fit.bbox) {
                (Some(mp), _) => VideoTargetSource::Matte(mp.as_path()),
                (None, Some(bbox)) => VideoTargetSource::DirectBox {
                    bbox,
                    inside: &fit.inside,
                    outside: &fit.outside,
                },
                (None, None) => {
                    return Err(McpError::new(
                        McpCode::InvalidArguments,
                        "`synth.fit` requires either `matte` or direct raw-video `box: [x0, y0, x1, y1]`",
                    ));
                }
            };
            let from = match fit.from.as_deref().or(fit.at.as_deref()) {
                Some(text) => program_position(&project, seq, text)?,
                None => Time::ZERO,
            };
            let to = match fit.to.as_deref() {
                Some(text) => program_position(&project, seq, text)?,
                None => from,
            };
            let keyframes = fit
                .keyframes
                .unwrap_or_else(|| if to > from { 5 } else { 1 });
            let res = fit_clip_rigid_4d(
                &resolved,
                Some(seq_id),
                &ClipRigid4dSpec {
                    clip_id: &fit.clip,
                    source,
                    from,
                    to,
                    keyframes,
                    allow_tilt_roll: fit.allow_tilt_roll.unwrap_or(true),
                    iterations: fit.iterations.unwrap_or(45),
                },
            )
            .map_err(engine_error)?;
            let first_kf = &res.keyframes[0];
            let kfs_json: Vec<Value> = res
                .keyframes
                .iter()
                .map(|k| {
                    json!({
                        "atSecs": round4(k.at_secs),
                        "before": mask_score_json(&k.before),
                        "after": mask_score_json(&k.after),
                        "pose": {
                            "x": round4(k.pose.x),
                            "y": round4(k.pose.y),
                            "z": round4(k.pose.z),
                            "scale": round4(k.pose.scale),
                            "rotateX": round2(k.pose.rotate_x),
                            "rotateY": round2(k.pose.rotate_y),
                            "rotation": round2(k.pose.rotation),
                        },
                    })
                })
                .collect();
            out["fit"] = json!({
                "clip": fit.clip,
                "before": mask_score_json(&first_kf.before),
                "after": mask_score_json(&first_kf.after),
                "meanBeforeIou": round4(res.mean_before_iou),
                "meanAfterIou": round4(res.mean_after_iou),
                "meanAfterChamfer": round4(res.mean_after_chamfer),
                "motionCarved": res.motion_carved,
                "homographyStabilized": res.homography_stabilized,
                "interiorFlowActive": res.interior_flow_active,
                "recoveries": res.recoveries,
                "pose": {
                    "x": round4(first_kf.pose.x),
                    "y": round4(first_kf.pose.y),
                    "z": round4(first_kf.pose.z),
                    "scale": round4(first_kf.pose.scale),
                    "rotateX": round2(first_kf.pose.rotate_x),
                    "rotateY": round2(first_kf.pose.rotate_y),
                    "rotation": round2(first_kf.pose.rotation),
                },
                "keyframes": kfs_json,
                "elapsedMs": res.elapsed_ms,
                "script": res.script,
            });
        }

        // 3. Reynolds-Transport 20-DoF Articulated Humanoid Pose Adjoint Fit -> static or 4D
        //    animated rigged `.glb` (from either `matte` OR direct zero-model raw-video `box`).
        if let Some(ref fp) = req.fit_pose {
            let matte_buf = fp
                .matte
                .as_deref()
                .map(|m| resolve_matte_path(&project, &self.dir, m))
                .transpose()?;
            let source = match (&matte_buf, fp.bbox) {
                (Some(mp), _) => VideoTargetSource::Matte(mp.as_path()),
                (None, Some(bbox)) => VideoTargetSource::DirectBox {
                    bbox,
                    inside: &fp.inside,
                    outside: &fp.outside,
                },
                (None, None) => {
                    return Err(McpError::new(
                        McpCode::InvalidArguments,
                        "`synth.fitPose` requires either `matte` or direct raw-video `box: [x0, y0, x1, y1]`",
                    ));
                }
            };
            let from = match fp.from.as_deref().or(fp.at.as_deref()) {
                Some(text) => program_position(&project, seq, text)?,
                None => Time::ZERO,
            };
            let to = match fp.to.as_deref() {
                Some(text) => program_position(&project, seq, text)?,
                None => from,
            };
            let keyframes = fp
                .keyframes
                .unwrap_or_else(|| if to > from { 5 } else { 1 });
            let out_rel = fp.out.as_deref().unwrap_or("assets/actor_posed.glb").trim();
            if out_rel.is_empty() || !out_rel.to_ascii_lowercase().ends_with(".glb") {
                return Err(McpError::new(
                    McpCode::InvalidArguments,
                    "`synth.fitPose.out` must be a project-relative `.glb` path",
                ));
            }
            let out_path = safe_project_output(&self.dir, "fitPose.out", out_rel)?;
            let ground_y = match fp.ground_y {
                Some(gy) => gy,
                None => estimate_sequence_horizon(&resolved, Some(seq_id), from)
                    .map_or(0.45, |h| h.suggested_ground_y),
            };
            let clip_id = fp.clip.as_deref().unwrap_or("actor1");
            let use_skeleton = !fp.bones.is_empty()
                || fp.template.as_deref().is_some_and(|t| {
                    !t.trim().is_empty() && !t.trim().eq_ignore_ascii_case("humanoid")
                });
            let res = if use_skeleton {
                let custom_bones: Vec<SkeletonBoneSpec> = if fp.bones.is_empty() {
                    Vec::new()
                } else {
                    serde_json::from_value(Value::Array(fp.bones.clone())).map_err(|e| {
                        McpError::new(
                            McpCode::InvalidArguments,
                            format!("invalid `synth.fitPose.bones` specification: {e}"),
                        )
                    })?
                };
                fit_skeleton_pose_4d(
                    &resolved,
                    Some(seq_id),
                    &VideoSkeleton4dSpec {
                        clip_id,
                        template: fp.template.as_deref(),
                        custom_bones: &custom_bones,
                        size: fp.size.unwrap_or(1.0),
                        build: fp.build.unwrap_or(1.0),
                        source,
                        from,
                        to,
                        keyframes,
                        ground_y,
                        init_preset: fp.preset.as_deref(),
                        init_rotate_y: fp.rotate_y,
                        iterations: fp.iterations.unwrap_or(55),
                        out_glb: (&out_path, out_rel),
                    },
                )
                .map_err(engine_error)?
            } else {
                fit_humanoid_pose_4d(
                    &resolved,
                    Some(seq_id),
                    &VideoPose4dSpec {
                        clip_id,
                        source,
                        from,
                        to,
                        keyframes,
                        ground_y,
                        init_preset: fp.preset.as_deref(),
                        init_rotate_y: fp.rotate_y.unwrap_or(0.0),
                        iterations: fp.iterations.unwrap_or(55),
                        out_glb: (&out_path, out_rel),
                    },
                )
                .map_err(engine_error)?
            };
            let first_kf = &res.keyframes[0];
            let kfs_json: Vec<Value> = res
                .keyframes
                .iter()
                .map(|k| {
                    json!({
                        "atSecs": round4(k.at_secs),
                        "before": mask_score_json(&k.before),
                        "after": mask_score_json(&k.after),
                        "x": round4(k.x),
                        "y": round4(k.y),
                        "z": round4(k.z),
                        "scale": round4(k.scale),
                        "rotateY": round2(k.rotate_y),
                        "pose": k.pose,
                    })
                })
                .collect();
            out["fitPose"] = json!({
                "clip": clip_id,
                "path": res.path,
                "animated": res.animated,
                "bottomCropped": res.bottom_cropped,
                "motionCarved": res.motion_carved,
                "homographyStabilized": res.homography_stabilized,
                "interiorFlowActive": res.interior_flow_active,
                "recoveries": res.recoveries,
                "before": mask_score_json(&first_kf.before),
                "after": mask_score_json(&first_kf.after),
                "meanBeforeIou": round4(res.mean_before_iou),
                "meanAfterIou": round4(res.mean_after_iou),
                "meanAfterChamfer": round4(res.mean_after_chamfer),
                "x": round4(first_kf.x),
                "y": round4(first_kf.y),
                "z": round4(first_kf.z),
                "scale": round4(first_kf.scale),
                "rotateY": round2(first_kf.rotate_y),
                "pose": first_kf.pose,
                "keyframes": kfs_json,
                "elapsedMs": res.elapsed_ms,
                "script": res.script,
            });
        }

        // 4. Single-pass multi-output lossless `.kpb` G-buffer bundle export (zero FFmpeg).
        if let Some(ref b) = req.bundle {
            let rel = b.out.trim();
            if rel.is_empty() || !rel.to_ascii_lowercase().ends_with(".kpb") {
                return Err(McpError::new(
                    McpCode::InvalidArguments,
                    "`synth.bundle.out` must be a project-relative `.kpb` path",
                ));
            }
            let out_path = safe_project_output(&self.dir, "bundle.out", rel)?;
            let still_at =
                b.at.as_deref()
                    .map(|text| program_position(&project, seq, text))
                    .transpose()?;
            let names: Vec<String> = if b.passes.is_empty() {
                if still_at.is_some() {
                    vec![
                        "clay".to_owned(),
                        "depth".to_owned(),
                        "normals".to_owned(),
                        "ids".to_owned(),
                    ]
                } else {
                    vec![
                        "clay".to_owned(),
                        "depth".to_owned(),
                        "normals".to_owned(),
                        "ids".to_owned(),
                        "motion".to_owned(),
                    ]
                }
            } else {
                b.passes.clone()
            };
            let mut pass_specs: Vec<(&str, kerf_compose::Pass)> = Vec::with_capacity(names.len());
            for name in &names {
                let p = match name.trim().to_ascii_lowercase().as_str() {
                    "clay" => kerf_compose::Pass::Clay,
                    "picture" => kerf_compose::Pass::Picture,
                    "depth" => kerf_compose::Pass::Depth,
                    "relative" => kerf_compose::Pass::Relative,
                    "normals" => kerf_compose::Pass::Normals,
                    "ids" => kerf_compose::Pass::Ids,
                    "motion" => kerf_compose::Pass::Motion,
                    other => {
                        return Err(McpError::new(
                            McpCode::InvalidArguments,
                            format!("unknown bundle pass `{other}`"),
                        ));
                    }
                };
                pass_specs.push((name.as_str(), p));
            }
            let rep = write_multipass_bundle(
                &resolved,
                &MultipassBundleSpec {
                    sequence: Some(seq_id),
                    passes: &pass_specs,
                    size: (b.width.unwrap_or(320), b.height.unwrap_or(192)),
                    fps: b.fps.unwrap_or(16),
                    frame_count: b.frames.unwrap_or(9),
                    still_at,
                    include_clean_bg: b.include_bg.unwrap_or(false),
                    clean_plate: b.clean_plate.unwrap_or(false),
                },
                &out_path,
            )
            .map_err(engine_error)?;
            let mut bundle_json = json!({
                "path": rel,
                "width": rep.width,
                "height": rep.height,
                "frames": rep.frames,
                "fps": rep.fps,
                "passes": rep.passes,
                "bytes": rep.bytes,
                "elapsedMs": rep.elapsed_ms,
            });
            if let Some(gr) = rep.clean_plate_ghost_reduction {
                bundle_json["cleanPlateGhostReduction"] = json!(gr);
            }
            if let Some(ip) = rep.clean_plate_inpainted_fraction {
                bundle_json["cleanPlateInpaintedFraction"] = json!(ip);
            }
            out["bundle"] = bundle_json;
        }

        // 5. Zero-model Camera Visual Odometry & Epipolar SO(3)/SE(3) Camera Tracking.
        if let Some(ref tc) = req.track_camera {
            let from = tc
                .from
                .as_deref()
                .map(|raw| program_position(&resolved, seq, raw))
                .transpose()?;
            let to = tc
                .to
                .as_deref()
                .map(|raw| program_position(&resolved, seq, raw))
                .transpose()?;
            let mut spec = CameraTrackSpec {
                from,
                to,
                fov: tc.fov,
                exclude_bbox: tc.exclude_box,
                ..CameraTrackSpec::default()
            };
            if let Some(m) = tc.max_frames {
                spec.max_frames = m;
            }
            if let Some(ref tr) = tc.track {
                spec.track_id = tr.clone();
            }
            if let Some(ref cl) = tc.clip {
                spec.clip_id = cl.clone();
            }
            if let Some(ww) = tc.work_width {
                spec.work_width = ww;
            }
            // Strip existing `gen=mesh` / `gen=camera` overlays on real-footage sequences so
            // camera visual odometry tracks the untouched background plate (matching the editor's
            // Track Cam button), while preserving synthetic pure-3D sequences by default.
            let has_video_media = seq.tracks.iter().any(|track| {
                track.kind == TrackKind::Video
                    && track.clips.iter().any(|clip| {
                        matches!(&clip.content, Content::Media { media, .. }
                            if resolved.media(media.as_str()).is_some_and(|m| m.video.is_some()))
                    })
            });
            let bg_only = tc.background_only.unwrap_or(has_video_media);
            let track_project: Cow<'_, Project> = if bg_only {
                let mut stripped = resolved.clone();
                if let Some(s) = stripped
                    .sequences
                    .iter_mut()
                    .find(|s| s.id.as_str() == seq_id)
                {
                    for track in &mut s.tracks {
                        track.clips.retain(|c| {
                            !matches!(&c.content, Content::Generator { fx, .. }
                                if fx == "mesh" || fx == "camera")
                        });
                    }
                }
                Cow::Owned(stripped)
            } else {
                Cow::Borrowed(&resolved)
            };
            let res =
                track_sequence_camera(&track_project, Some(seq_id), &spec).map_err(engine_error)?;
            let kfs: Vec<Value> = res
                .keyframes
                .iter()
                .map(|k| {
                    json!({
                        "atSecs": round4(k.at_secs),
                        "x": round4(k.x),
                        "y": round4(k.y),
                        "z": round4(k.z),
                        "pan": round2(k.pan),
                        "tilt": round2(k.tilt),
                        "roll": round2(k.roll),
                        "fov": round2(k.fov),
                    })
                })
                .collect();
            out["trackCamera"] = json!({
                "regime": res.regime,
                "fovDeg": round2(res.fov_deg),
                "backgroundOnly": bg_only,
                "keyframes": kfs,
                "trackedPoints": res.tracked_points,
                "inlierPoints": res.inlier_points,
                "meanReprojPx": round4(res.mean_reproj_px),
                "gricHomography": round2(res.gric_homography),
                "gricEssential": round2(res.gric_essential),
                "cutsDetected": res.cuts_detected,
                "elapsedMs": res.elapsed_ms,
                "script": res.script,
            });
        }

        // 6. Synchronous low-latency neural lookdev preview (`POST /v1/preview`, `auto` mode only).
        if let Some(ref pv) = req.preview {
            out["preview"] = self.synth_preview(&resolved, seq, pv)?;
        }

        Ok(out)
    }

    fn synth_preview(
        &self,
        resolved: &Project,
        seq: &Sequence,
        pv: &SynthPreviewInput,
    ) -> Result<Value, McpError> {
        let seq_id = seq.id.as_str();
        let still = pv.still.unwrap_or(true);
        let decode = pv
            .decode
            .as_deref()
            .unwrap_or("vae")
            .trim()
            .to_ascii_lowercase();
        if decode != "vae" && decode != "surrogate" {
            return Err(McpError::new(
                McpCode::InvalidArguments,
                format!("`synth.preview.decode` must be \"vae\" or \"surrogate\", got `{decode}`"),
            ));
        }
        let bg_preserve = pv.bg_preserve.unwrap_or(true);
        let clean_plate_req = pv.clean_plate.unwrap_or(false);
        let seconds_req = pv.seconds.unwrap_or(DEFAULT_PREVIEW_SECONDS);
        if !seconds_req.is_finite() || seconds_req <= 0.0 {
            return Err(McpError::new(
                McpCode::InvalidArguments,
                "`synth.preview.seconds` must be a positive finite number",
            ));
        }
        let seconds = seconds_req
            .min(seq.duration().seconds().max(0.25))
            .clamp(0.25, 2.0);
        // Wan frames are 4k + 1 (0.5s @ 16fps -> 9 frames).
        let frames =
            (((seconds * f64::from(PREVIEW_FPS) / 4.0).round() as usize) * 4 + 1).clamp(5, 33);
        let still_at = if still {
            let at = match pv.at.as_deref() {
                Some(raw) => program_position(resolved, seq, raw)?,
                None => Time::ZERO,
            };
            let dur = seq.duration();
            if at.is_negative() || (dur > Time::ZERO && at >= dur) {
                return Err(McpError::new(
                    McpCode::InvalidArguments,
                    format!("`synth.preview.at` is outside sequence `{seq_id}`"),
                ));
            }
            Some(at)
        } else {
            None
        };

        let saved_rel: Option<String> = match pv.out.as_deref() {
            Some(raw) => {
                let rel = raw.trim();
                let expected_ext = if still { ".png" } else { ".mp4" };
                if rel.is_empty() || !rel.to_ascii_lowercase().ends_with(expected_ext) {
                    return Err(McpError::new(
                        McpCode::InvalidArguments,
                        format!(
                            "`synth.preview.out` must be a project-relative `{expected_ext}` path"
                        ),
                    ));
                }
                let _ = safe_project_output(&self.dir, "preview.out", rel)?;
                Some(rel.to_owned())
            }
            None => None,
        };

        // Fail fast before loading models or rendering G-buffers if session permissions disallow
        // autonomous generation calls.
        self.authorize_preview(false)?;

        let generator = kerf_generate::Generator::load()
            .map_err(|error| McpError::new(McpCode::HandlerFailed, error.to_string()))?;
        let spec = preview_shot_spec(resolved);
        let model = pv
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or(spec.model)
            .or_else(|| generator.neural_preview_model())
            .ok_or_else(|| {
                McpError::new(
                    McpCode::HandlerFailed,
                    "no neural preview model is set up; a person sets one up in Settings ▸ Generation",
                )
            })?;
        if generator.catalog().find(&model).is_err() {
            return Err(McpError::new(
                McpCode::InvalidArguments,
                no_model_said(&model, &generator),
            ));
        }

        let run_id = PREVIEW_RUN_ID.fetch_add(1, Ordering::Relaxed);
        let stamp = format!("kerf-mcp-preview-{}-{run_id}", std::process::id());
        let work_dir = std::env::temp_dir().join(&stamp);
        std::fs::create_dir_all(&work_dir)
            .map_err(|error| McpError::new(McpCode::HandlerFailed, error.to_string()))?;
        let _work_guard = TempDirGuard(work_dir.clone());

        let cache_dir = self.dir.join(".kerf").join("cache").join("neural-preview");
        std::fs::create_dir_all(&cache_dir)
            .map_err(|error| McpError::new(McpCode::HandlerFailed, error.to_string()))?;
        let out_path = match saved_rel.as_deref() {
            Some(rel) => {
                let p = safe_project_output(&self.dir, "preview.out", rel)?;
                if let Some(parent) = p.parent() {
                    std::fs::create_dir_all(parent).map_err(|error| {
                        McpError::new(McpCode::HandlerFailed, error.to_string())
                    })?;
                }
                p
            }
            None => cache_dir.join(format!("{stamp}.{}", if still { "png" } else { "mp4" })),
        };

        let model_reads = generator.model_reads(&model);
        let use_bundle = model_reads.iter().any(|r| r == "guide_bundle");
        let clean_plate_active = clean_plate_req && !still && frames >= 3 && use_bundle;

        let mut guides: Vec<(String, String)> = spec
            .guides
            .iter()
            .filter_map(|(name, s)| {
                resolve_step_source(&self.dir, s, &work_dir, &format!("guide_{name}"))
                    .map(|p| (name.clone(), p))
            })
            .collect();

        let mut bundle_report = None;
        let (guide_path, req_seconds) = if use_bundle {
            let bundle_path = work_dir.join("bundle.kpb");
            let mut pass_list: Vec<(&str, Pass)> = vec![("clay", spec.pass)];
            let aux_candidates: [(&str, &str, Pass, bool); 4] = [
                ("guide_depth", "depth", Pass::Depth, true),
                ("guide_normals", "normals", Pass::Normals, true),
                ("guide_ids", "ids", Pass::Ids, true),
                ("guide_motion", "motion", Pass::Motion, false),
            ];
            for (read_key, guide_name, aux_pass, allow_still) in aux_candidates {
                if model_reads.iter().any(|r| r == read_key)
                    && !guides.iter().any(|(existing, _)| existing == guide_name)
                    && aux_pass != spec.pass
                    && (!still || allow_still)
                {
                    pass_list.push((guide_name, aux_pass));
                }
            }
            let rep = write_multipass_bundle(
                resolved,
                &MultipassBundleSpec {
                    sequence: Some(seq_id),
                    passes: &pass_list,
                    size: (PREVIEW_WIDTH, PREVIEW_HEIGHT),
                    fps: PREVIEW_FPS,
                    frame_count: frames,
                    still_at,
                    include_clean_bg: bg_preserve && model_reads.iter().any(|r| r == "guide_bg"),
                    clean_plate: clean_plate_active,
                },
                &bundle_path,
            )
            .map_err(engine_error)?;
            bundle_report = Some(rep);
            guides.push((
                "bundle".to_owned(),
                bundle_path.to_string_lossy().into_owned(),
            ));
            (bundle_path, (!still).then_some(seconds))
        } else if still {
            let guide_png = work_dir.join("guide.png");
            let comp = Compositor::new(
                resolved,
                catalog(),
                &ComposeOptions {
                    sequence: Some(seq_id.to_owned()),
                    pass: spec.pass,
                    captions: false,
                    ..ComposeOptions::default()
                },
            )
            .map_err(|error| McpError::new(McpCode::HandlerFailed, error.to_string()))?;
            let scale = (f64::from(PREVIEW_WIDTH) / f64::from(seq.width.max(1)))
                .max(f64::from(PREVIEW_HEIGHT) / f64::from(seq.height.max(1)))
                .min(1.0);
            let frame = comp.frame(still_at.unwrap_or(Time::ZERO), scale);
            write_png(&frame, &guide_png).map_err(engine_error)?;
            (guide_png, None)
        } else {
            let guide_mp4 = work_dir.join("guide.mp4");
            write_guide_mp4(
                resolved,
                Some(seq_id),
                spec.pass,
                (PREVIEW_WIDTH, PREVIEW_HEIGHT),
                PREVIEW_FPS,
                frames,
                &guide_mp4,
            )
            .map_err(engine_error)?;
            (guide_mp4, Some(seconds))
        };

        // Resolve Frame 0 anchor (`first`), references, and legacy auxiliary passes.
        let has_media_at_zero = seq.tracks.iter().any(|track| {
            track.kind == TrackKind::Video
                && track.clips.iter().any(|clip| {
                    matches!(clip.content, Content::Media { .. })
                        && clip.start == Time::ZERO
                        && clip.duration > Time::ZERO
                })
        });
        let first = if let Some(ref raw_first) = pv.first {
            Some(resolve_preview_source(
                resolved,
                &self.dir,
                "preview.first",
                raw_first,
                &work_dir,
                "first",
            )?)
        } else {
            spec.first
                .as_ref()
                .and_then(|s| resolve_step_source(&self.dir, s, &work_dir, "first"))
                .or_else(|| {
                    if !has_media_at_zero {
                        return None;
                    }
                    let png = work_dir.join("first.png");
                    let comp = Compositor::new(
                        resolved,
                        catalog(),
                        &ComposeOptions {
                            sequence: Some(seq_id.to_owned()),
                            pass: Pass::Picture,
                            captions: false,
                            ..ComposeOptions::default()
                        },
                    )
                    .ok()?;
                    let scale = (f64::from(PREVIEW_WIDTH) / f64::from(seq.width.max(1)))
                        .max(f64::from(PREVIEW_HEIGHT) / f64::from(seq.height.max(1)))
                        .min(1.0);
                    let frame0 = comp.frame(Time::ZERO, scale);
                    write_png(&frame0, &png).ok()?;
                    Some(png.to_string_lossy().into_owned())
                })
        };

        let mut references: Vec<String> = Vec::new();
        for (i, raw_ref) in pv.refs.iter().enumerate() {
            let resolved_ref = resolve_preview_source(
                resolved,
                &self.dir,
                "preview.refs",
                raw_ref,
                &work_dir,
                &format!("arg_ref_{i}"),
            )?;
            if !references.iter().any(|existing| existing == &resolved_ref) {
                references.push(resolved_ref);
            }
        }
        for (i, s) in spec.references.iter().enumerate() {
            if let Some(resolved_ref) =
                resolve_step_source(&self.dir, s, &work_dir, &format!("shot_ref_{i}"))
                && !references.iter().any(|existing| existing == &resolved_ref)
            {
                references.push(resolved_ref);
            }
        }

        if !use_bundle {
            let aux_passes: [(&str, &str, Pass, bool); 4] = [
                ("guide_depth", "depth", Pass::Depth, true),
                ("guide_normals", "normals", Pass::Normals, true),
                ("guide_ids", "ids", Pass::Ids, true),
                ("guide_motion", "motion", Pass::Motion, false),
            ];
            for (read_key, guide_name, aux_pass, allow_still) in aux_passes {
                if !model_reads.iter().any(|r| r == read_key)
                    || guides.iter().any(|(existing, _)| existing == guide_name)
                    || aux_pass == spec.pass
                    || (still && !allow_still)
                {
                    continue;
                }
                if still {
                    let aux_png = work_dir.join(format!("guide_{guide_name}.png"));
                    if let Ok(comp) = Compositor::new(
                        resolved,
                        catalog(),
                        &ComposeOptions {
                            sequence: Some(seq_id.to_owned()),
                            pass: aux_pass,
                            hard_edges: aux_pass == Pass::Ids,
                            captions: false,
                            ..ComposeOptions::default()
                        },
                    ) {
                        let scale = (f64::from(PREVIEW_WIDTH) / f64::from(seq.width.max(1)))
                            .max(f64::from(PREVIEW_HEIGHT) / f64::from(seq.height.max(1)))
                            .min(1.0);
                        let fr = comp.frame(still_at.unwrap_or(Time::ZERO), scale);
                        if write_png(&fr, &aux_png).is_ok() {
                            guides.push((
                                guide_name.to_owned(),
                                aux_png.to_string_lossy().into_owned(),
                            ));
                        }
                    }
                } else {
                    let aux_mp4 = work_dir.join(format!("guide_{guide_name}.mp4"));
                    if write_guide_mp4(
                        resolved,
                        Some(seq_id),
                        aux_pass,
                        (PREVIEW_WIDTH, PREVIEW_HEIGHT),
                        PREVIEW_FPS,
                        frames,
                        &aux_mp4,
                    )
                    .is_ok()
                    {
                        guides.push((
                            guide_name.to_owned(),
                            aux_mp4.to_string_lossy().into_owned(),
                        ));
                    }
                }
            }
        }

        let session_tag = format!("{}:{seq_id}", self.dir.display());
        let mut more = BTreeMap::new();
        more.insert("preview".to_owned(), "true".to_owned());
        more.insert("warm_start".to_owned(), "true".to_owned());
        more.insert("steps".to_owned(), "4".to_owned());
        more.insert("warm_steps".to_owned(), "2".to_owned());
        more.insert("decode".to_owned(), decode.clone());
        more.insert("bg_preserve".to_owned(), bg_preserve.to_string());
        more.insert("session".to_owned(), session_tag);
        if let Some(tm) = spec.trust_mode {
            more.insert("trust_mode".to_owned(), tm);
        }
        if let Some(lam) = pv.edit_lambda {
            if !lam.is_finite() || !(0.0..=1.0).contains(&lam) {
                return Err(McpError::new(
                    McpCode::InvalidArguments,
                    "`synth.preview.editLambda` must be in 0.0..=1.0",
                ));
            }
            more.insert("edit_lambda".to_owned(), format!("{lam:.4}"));
        }
        if let Some(ref rl) = pv.region_lambdas
            && !rl.trim().is_empty()
        {
            more.insert("region_lambdas".to_owned(), rl.trim().to_owned());
        }
        if let Some(ref cs) = pv.checkpoint_steps
            && !cs.trim().is_empty()
        {
            more.insert("checkpoint_steps".to_owned(), cs.trim().to_owned());
        }
        if let Some(ref fb) = pv.fork_branch
            && !fb.trim().is_empty()
        {
            more.insert("fork_branch".to_owned(), fb.trim().to_owned());
        }
        if let Some(rs) = pv.reentry_step {
            more.insert("reentry_step".to_owned(), rs.to_string());
        }
        if pv.code_only.unwrap_or(false) {
            more.insert("code_only".to_owned(), "true".to_owned());
        }
        if let Some(ref mb) = pv.memory_bank
            && !mb.trim().is_empty()
        {
            let bank = mb.trim();
            let valid_bank = !bank.is_empty()
                && bank.len() <= 64
                && bank != "."
                && bank != ".."
                && bank
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && bank
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
            if !valid_bank {
                return Err(McpError::new(
                    McpCode::InvalidArguments,
                    "`synth.preview.memoryBank` must match `[A-Za-z0-9][A-Za-z0-9._-]{0,63}`",
                ));
            }
            more.insert("memory_bank".to_owned(), bank.to_owned());
        }
        if let Some(mw) = pv.memory_write {
            more.insert("memory_write".to_owned(), mw.to_string());
        }
        if let Some(ms) = pv.memory_strength {
            if !ms.is_finite() || !(0.0..=1.0).contains(&ms) {
                return Err(McpError::new(
                    McpCode::InvalidArguments,
                    "`synth.preview.memoryStrength` must be in 0.0..=1.0",
                ));
            }
            more.insert("memory_strength".to_owned(), format!("{ms:.4}"));
        }

        let prompt = pv
            .prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or(spec.prompt)
            .unwrap_or_else(|| DEFAULT_PREVIEW_PROMPT.to_owned());

        let request = GenerateRequest {
            version: REQUEST_VERSION,
            model: model.clone(),
            prompt,
            guide: Some(guide_path.to_string_lossy().into_owned()),
            guides,
            first,
            last: None,
            references,
            seconds: req_seconds,
            size: Some([PREVIEW_WIDTH, PREVIEW_HEIGHT]),
            seed: Some(pv.seed.or(spec.seed).unwrap_or(7)),
            signals: Vec::new(),
            moves: Vec::new(),
            regions: Vec::new(),
            more,
            out: out_path.to_string_lossy().into_owned(),
            from: None,
        };

        // Reserve one generation slot right before invoking the external/local preview model.
        self.authorize_preview(true)?;

        let request_file = work_dir.join("request.json");
        let token = CancellationToken::new();
        let generation = Generation {
            request: &request,
            file: &request_file,
            directory: &self.dir,
            cancellation: &token,
        };
        let preview_res = generator
            .preview(&generation, &mut |_| {})
            .map_err(|error| {
                McpError::new(McpCode::HandlerFailed, cannot_said(error, Some(&generator)))
            })?;

        let warm_started = preview_res
            .stats
            .as_ref()
            .and_then(|s| s.get("warm_started"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let decode_mode = preview_res
            .stats
            .as_ref()
            .and_then(|s| s.get("decode_mode"))
            .and_then(Value::as_str)
            .unwrap_or(&decode)
            .to_owned();

        let mut preview_json = json!({
            "model": model,
            "still": still,
            "decode": decode_mode,
            "bgPreserve": bg_preserve,
            "cleanPlate": clean_plate_active,
            "elapsedMs": round2(preview_res.elapsed_ms),
            "warmStarted": warm_started,
        });
        if let Some(rel) = saved_rel {
            preview_json["savedTo"] = json!(rel);
        }
        if let Some(ref rep) = bundle_report {
            preview_json["bundlePasses"] = json!(rep.passes);
            if let Some(gr) = rep.clean_plate_ghost_reduction {
                preview_json["cleanPlateGhostReduction"] = json!(gr);
            }
            if let Some(ip) = rep.clean_plate_inpainted_fraction {
                preview_json["cleanPlateInpaintedFraction"] = json!(ip);
            }
        }
        if let Some(stats) = preview_res.stats {
            preview_json["stats"] = stats;
        }

        if still {
            preview_json["path"] = json!(out_path.to_string_lossy());
            inline_image(&mut preview_json)?;
        } else {
            preview_json["videoPath"] = json!(out_path.to_string_lossy());
            let mid_time = Time::from_seconds(seconds * 0.5).unwrap_or(Time::ZERO);
            let anchors = [
                ("first", FrameAnchor::First),
                ("middle", FrameAnchor::Time(mid_time)),
                ("last", FrameAnchor::Last),
            ];
            let mut extracted = Vec::new();
            for (label, anchor) in anchors {
                let frame_png = cache_dir.join(format!("{stamp}-{label}.png"));
                if extract_anchor_frame(&out_path, anchor, &frame_png).is_ok() {
                    let mut entry = json!({
                        "at": label,
                        "path": frame_png.to_string_lossy(),
                    });
                    if inline_image(&mut entry).is_ok() {
                        extracted.push(entry);
                    }
                }
            }
            if !extracted.is_empty() {
                preview_json["frames"] = json!(extracted);
            }
        }

        Ok(preview_json)
    }
}
