//! Built-in `synth` tool: zero-model procedural 3D / Smooth-CSG SDF / articulated humanoid rig
//! `.glb` synthesis, gauge-invariant projective placement, and Reynolds-Transport boundary-integral
//! adjoint fitting (7-DoF rigid + 20-DoF articulated humanoid pose).

use super::tools::{input, strip_top_level_nulls, SynthInput};
use super::{program, program_position, resolve_project_source_path};
use crate::{engine_error, KerfMcpRouter, McpCode, McpError};
use kerf_engine::analysis::adjoint_fit::{
    fit_clip_rigid_4d, fit_humanoid_pose_4d, fit_skeleton_pose_4d, ClipRigid4dSpec,
    VideoPose4dSpec, VideoSkeleton4dSpec, VideoTargetSource,
};
use kerf_engine::analysis::camera_track::{track_sequence_camera, CameraTrackSpec};
use kerf_engine::analysis::proxy::{estimate_sequence_horizon, MaskScore};
use kerf_engine::analysis::synth::{
    gauge_place_from_bbox, write_synth_glb, SkeletonBoneSpec, SynthSceneSpec,
};
use kerf_engine::render::still::{write_multipass_bundle, MultipassBundleSpec};
use kerf_model::{Content, Project, Time};
use serde_json::{json, Value};
use std::path::{Component, Path, PathBuf};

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
        if !has_build && !has_fit && !has_fit_pose && !has_bundle && !has_track_camera {
            return Err(McpError::new(
                McpCode::InvalidArguments,
                "`synth` needs `parts` (with `out`), `fit` (7-DoF rigid / 4D adjoint), `fitPose` (20-DoF humanoid / 4D animated adjoint), `bundle` (single-pass lossless `.kpb` G-buffers), or `trackCamera` (zero-model camera visual odometry)",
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
            let anim_part = if report.animation_seconds > 0.0 {
                " animation=\"Action\""
            } else {
                ""
            };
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
                    .unwrap_or(39.597_75);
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
            let res =
                track_sequence_camera(&resolved, Some(seq_id), &spec).map_err(engine_error)?;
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
                "keyframes": kfs,
                "trackedPoints": res.tracked_points,
                "inlierPoints": res.inlier_points,
                "meanReprojPx": round4(res.mean_reproj_px),
                "gricHomography": round2(res.gric_homography),
                "gricEssential": round2(res.gric_essential),
                "elapsedMs": res.elapsed_ms,
                "script": res.script,
            });
        }

        Ok(out)
    }
}
