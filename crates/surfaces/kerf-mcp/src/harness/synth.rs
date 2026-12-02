//! Built-in `synth` tool: zero-model procedural 3D / Smooth-CSG SDF / articulated humanoid rig
//! `.glb` synthesis, gauge-invariant projective placement, and Reynolds-Transport boundary-integral
//! adjoint fitting (7-DoF rigid + 20-DoF articulated humanoid pose).

use super::tools::{input, strip_top_level_nulls, SynthInput};
use super::{program, program_position, resolve_project_source_path};
use crate::{engine_error, KerfMcpRouter, McpCode, McpError};
use kerf_engine::analysis::adjoint_fit::{
    fit_clip_rigid_adjoint_video, fit_humanoid_pose_adjoint_video, ClipRigidFitSpec,
    VideoPoseFitSpec,
};
use kerf_engine::analysis::proxy::{estimate_sequence_horizon, MaskScore};
use kerf_engine::analysis::synth::{gauge_place_from_bbox, write_synth_glb, SynthSceneSpec};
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
        if !has_build && !has_fit && !has_fit_pose {
            return Err(McpError::new(
                McpCode::InvalidArguments,
                "`synth` needs `parts` (with `out`), `fit` (7-DoF Reynolds adjoint), or `fitPose` (20-DoF humanoid pose adjoint)",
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

        // 2. Reynolds-Transport 7-DoF Rigid Adjoint Fit against matte.
        if let Some(ref fit) = req.fit {
            let matte_path = resolve_matte_path(&project, &self.dir, &fit.matte)?;
            let at = match &fit.at {
                Some(text) => program_position(&project, seq, text)?,
                None => Time::ZERO,
            };
            let res = fit_clip_rigid_adjoint_video(
                &resolved,
                Some(seq_id),
                &ClipRigidFitSpec {
                    clip_id: &fit.clip,
                    matte_path: &matte_path,
                    at,
                    allow_tilt_roll: fit.allow_tilt_roll.unwrap_or(true),
                    iterations: fit.iterations.unwrap_or(45),
                },
            )
            .map_err(engine_error)?;
            out["fit"] = json!({
                "clip": fit.clip,
                "before": mask_score_json(&res.before),
                "after": mask_score_json(&res.after),
                "pose": {
                    "x": round4(res.pose.x),
                    "y": round4(res.pose.y),
                    "z": round4(res.pose.z),
                    "scale": round4(res.pose.scale),
                    "rotateX": round2(res.pose.rotate_x),
                    "rotateY": round2(res.pose.rotate_y),
                    "rotation": round2(res.pose.rotation),
                },
                "iterations": res.iterations,
                "elapsedMs": res.elapsed_ms,
                "script": res.script,
            });
        }

        // 3. Reynolds-Transport 20-DoF Articulated Humanoid Pose Adjoint Fit -> rigged `.glb`.
        if let Some(ref fp) = req.fit_pose {
            let matte_path = resolve_matte_path(&project, &self.dir, &fp.matte)?;
            let at = match &fp.at {
                Some(text) => program_position(&project, seq, text)?,
                None => Time::ZERO,
            };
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
                None => estimate_sequence_horizon(&resolved, Some(seq_id), at)
                    .map_or(0.45, |h| h.suggested_ground_y),
            };
            let clip_id = fp.clip.as_deref().unwrap_or("actor1");
            let res = fit_humanoid_pose_adjoint_video(
                &resolved,
                Some(seq_id),
                &VideoPoseFitSpec {
                    clip_id,
                    matte_path: &matte_path,
                    at,
                    ground_y,
                    init_preset: fp.preset.as_deref(),
                    init_rotate_y: fp.rotate_y.unwrap_or(0.0),
                    iterations: fp.iterations.unwrap_or(55),
                    out_glb: Some((&out_path, out_rel)),
                },
            )
            .map_err(engine_error)?;
            out["fitPose"] = json!({
                "clip": clip_id,
                "path": res.path,
                "before": mask_score_json(&res.before),
                "after": mask_score_json(&res.after),
                "x": round4(res.x),
                "y": round4(res.y),
                "z": round4(res.z),
                "scale": round4(res.scale),
                "rotateY": round2(res.rotate_y),
                "pose": res.pose,
                "iterations": res.iterations,
                "elapsedMs": res.elapsed_ms,
                "script": res.script,
            });
        }

        Ok(out)
    }
}
