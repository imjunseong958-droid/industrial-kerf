//! `look` with `proxy`: 4D proxy-scene verification (`silhouette_iou`, `novel_coverage`),
//! Bilevel continuous pose/scale fitting (`fit_proxy_video`), submodular multi-view reference
//! frame selection (`select_refs`), and epistemic precision trust video generation (`guide_trust`).

use super::tools::ProxyInput;
use super::{program, program_position, resolve_project_source_path};
use crate::{engine_error, KerfMcpRouter, McpCode, McpError};
use kerf_engine::analysis::proxy::{
    fit_proxy_track_video, fit_proxy_video, lift_ground_track, novel_coverage, select_refs,
    sequence_fps, silhouette_iou, write_epistemic_trust_video, SilhouetteReport, TrackObservation,
};
use kerf_model::{Project, Time};
use serde_json::{json, Value};
use std::path::{Component, Path, PathBuf};

fn silhouette_json(r: &SilhouetteReport) -> Value {
    json!({
        "frames": r.frames,
        "meanIou": r.mean_iou,
        "minIou": r.min_iou,
        "worstFrame": r.worst_frame,
        "precision": r.mean_precision,
        "recall": r.mean_recall,
        "chamfer": r.mean_chamfer,
        "centroidOff": r.mean_centroid_off,
    })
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

fn safe_project_output(dir: &Path, rel: &str) -> Result<PathBuf, McpError> {
    let path = Path::new(rel);
    if path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::Prefix(_)))
    {
        return Err(McpError::new(
            McpCode::InvalidArguments,
            format!("`trustOut` must be a relative path inside the project folder: `{rel}`"),
        ));
    }
    Ok(dir.join(path))
}

impl KerfMcpRouter {
    /// Handle `look` with `proxy`.
    pub(super) fn look_proxy(
        &self,
        project: &Project,
        sequence: Option<&str>,
        revision: u64,
        req: &ProxyInput,
    ) -> Result<Value, McpError> {
        if req.matte.is_none()
            && !req.coverage
            && req.fit.is_none()
            && req.fit_track.is_none()
            && req.lift.is_none()
            && req.refs.is_none()
            && req.trust_out.is_none()
        {
            return Err(McpError::new(
                McpCode::InvalidArguments,
                "`proxy` needs at least one of `matte`, `coverage`, `lift`, `fit`, `fitTrack`, `refs`, or `trustOut`",
            ));
        }

        let seq = program(project, sequence)?;
        let seq_id = seq.id.as_str();
        let fps = sequence_fps(seq.rate);
        let mut resolved = project.clone();
        kerf_runtime::resolve_media_paths(&mut resolved, &self.dir);

        let mut out = json!({
            "sequence": seq_id,
            "revision": revision,
        });

        if req.coverage {
            let at = match &req.at {
                Some(text) => program_position(project, seq, text)?,
                None => Time::ZERO,
            };
            let focus = req.focus_depth.unwrap_or(2.0);
            let cov = novel_coverage(&resolved, Some(seq_id), at, focus).map_err(engine_error)?;
            out["coverage"] = json!({
                "atFrame": cov.at_frame,
                "focusDepth": cov.focus_depth,
                "minCovered": cov.min_covered,
                "worstView": cov.worst_view,
                "views": cov.views.iter().map(|v| json!({
                    "name": v.name,
                    "covered": v.covered,
                    "empty": v.empty,
                })).collect::<Vec<_>>(),
            });
        }

        if let Some(matte) = &req.matte
            && req.fit.is_none()
            && req.fit_track.is_none()
        {
            let matte_path = resolve_matte_path(project, &self.dir, matte)?;
            let sil = silhouette_iou(&resolved, Some(seq_id), &req.clips, &matte_path, fps)
                .map_err(engine_error)?;
            out["silhouette"] = silhouette_json(&sil);
        }

        if let Some(lift_req) = &req.lift {
            let obs: Vec<TrackObservation> = lift_req
                .points
                .iter()
                .map(|p| TrackObservation {
                    frame: p.frame,
                    u: p.u,
                    v: p.v,
                    height_share: p.height_share,
                })
                .collect();
            let lifted = lift_ground_track(
                &resolved,
                Some(seq_id),
                &lift_req.clip,
                &obs,
                lift_req.ground_y.unwrap_or(0.55),
                lift_req.smooth.unwrap_or(6.0),
                lift_req.height.unwrap_or(0.5),
            )
            .map_err(engine_error)?;
            out["lift"] = json!({
                "clip": lifted.clip,
                "groundY": lifted.ground_y,
                "estimatedHeight": lifted.estimated_height,
                "rmsAccelRaw": lifted.rms_accel_raw,
                "rmsAccelSmoothed": lifted.rms_accel_smoothed,
                "meanReprojErr": lifted.mean_reproj_err,
                "points": lifted.points.iter().map(|p| json!({
                    "frame": p.frame,
                    "x": p.x,
                    "y": p.y,
                    "z": p.z,
                    "rotateY": p.rotate_y,
                    "fisherWeight": p.fisher_weight,
                })).collect::<Vec<_>>(),
                "script": lifted.script,
            });
        }

        if let Some(clip_id) = &req.fit_track {
            let Some(matte) = &req.matte else {
                return Err(McpError::new(
                    McpCode::InvalidArguments,
                    "`proxy.fitTrack` requires `matte` (media id or project-relative matte video path)",
                ));
            };
            let matte_path = resolve_matte_path(project, &self.dir, matte)?;
            let knots = req.knots.unwrap_or(3).clamp(2, 6);
            let frames = req.frames.unwrap_or(6).clamp(2, 24);
            let fit = fit_proxy_track_video(
                &resolved,
                Some(seq_id),
                clip_id,
                &matte_path,
                fps,
                knots,
                frames,
            )
            .map_err(engine_error)?;
            out["fitTrack"] = json!({
                "clip": fit.clip,
                "knots": fit.knots,
                "before": silhouette_json(&fit.before),
                "after": silhouette_json(&fit.after),
                "y": fit.y,
                "scale": fit.scale,
                "knotPoses": fit.knot_poses.iter().map(|&(f, x, z, r)| json!({
                    "frame": f, "x": x, "z": z, "rotateY": r
                })).collect::<Vec<_>>(),
                "evaluations": fit.evaluations,
                "elapsedMs": fit.elapsed_ms,
                "script": fit.script,
            });
        }

        if let Some(clip_id) = &req.fit {
            let Some(matte) = &req.matte else {
                return Err(McpError::new(
                    McpCode::InvalidArguments,
                    "`proxy.fit` requires `matte` (media id or project-relative matte video path)",
                ));
            };
            let matte_path = resolve_matte_path(project, &self.dir, matte)?;
            let frames = req.frames.unwrap_or(5).clamp(1, 24);
            let fit = fit_proxy_video(&resolved, Some(seq_id), clip_id, &matte_path, fps, frames)
                .map_err(engine_error)?;
            out["fit"] = json!({
                "clip": fit.clip,
                "before": silhouette_json(&fit.before),
                "after": silhouette_json(&fit.after),
                "x": fit.x,
                "y": fit.y,
                "z": fit.z,
                "scale": fit.scale,
                "rotateY": fit.rotate_y,
                "evaluations": fit.evaluations,
                "elapsedMs": fit.elapsed_ms,
                "script": fit.script,
            });
        }

        if let Some(k) = req.refs {
            let media_label = req.media.as_deref().map(|m| {
                project
                    .media(m)
                    .map_or_else(|| m.to_owned(), |entry| entry.path.clone())
            });
            let sel = select_refs(
                &resolved,
                Some(seq_id),
                &req.clips,
                k,
                media_label.as_deref(),
            )
            .map_err(engine_error)?;
            let mut refs_obj = json!({
                "frames": sel.frames,
                "frame0Coverage": sel.frame0_coverage,
                "selectedCoverage": sel.selected_coverage,
                "uniformCoverage": sel.uniform_coverage,
            });
            if let Some(args) = sel.recipe_args {
                refs_obj["recipeArgs"] = json!(args);
            }
            out["refs"] = refs_obj;
        }

        if let Some(trust_rel) = &req.trust_out {
            let Some(matte) = &req.matte else {
                return Err(McpError::new(
                    McpCode::InvalidArguments,
                    "`proxy.trustOut` requires `matte`",
                ));
            };
            let matte_path = resolve_matte_path(project, &self.dir, matte)?;
            let out_path = safe_project_output(&self.dir, trust_rel)?;
            let report = write_epistemic_trust_video(
                &resolved,
                Some(seq_id),
                &req.clips,
                &matte_path,
                &out_path,
            )
            .map_err(engine_error)?;
            out["trust"] = json!({
                "path": trust_rel,
                "frames": report.frames,
                "confirmedShare": report.confirmed_share,
                "boundaryShare": report.boundary_share,
                "bgShare": report.bg_share,
            });
        }

        Ok(out)
    }
}
