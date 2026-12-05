//! `look` with `proxy`: 4D proxy-scene verification (`silhouette_iou`, `novel_coverage`),
//! Bilevel continuous pose/scale fitting (`fit_proxy_video`), submodular multi-view reference
//! frame selection (`select_refs`), and epistemic precision trust video generation (`guide_trust`).

use super::tools::{AdjointFitInput, ProxyInput};
use super::{program, program_position, resolve_project_source_path};
use crate::{engine_error, KerfMcpRouter, McpCode, McpError};
use kerf_engine::analysis::adjoint_fit::{
    fit_clip_cage_4d, fit_clip_rigid_4d, ClipRigid4dSpec, VideoTargetSource,
};
use kerf_engine::analysis::cage_fit::handles_text;
use kerf_engine::analysis::proxy::{
    auto_block_proxy, estimate_sequence_horizon, fit_proxy_track_video, fit_proxy_video,
    lift_ground_track, novel_coverage, select_refs, sequence_fps, silhouette_iou,
    write_epistemic_trust_video, AutoBlockSpec, HorizonEstimate, MaskScore, SilhouetteReport,
    TrackObservation,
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

fn horizon_json(h: &HorizonEstimate) -> Value {
    json!({
        "v": h.v,
        "tiltDeg": h.tilt_deg,
        "confidence": h.confidence,
        "pairs": h.pairs,
        "suggestedGroundY": h.suggested_ground_y,
    })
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
            && !req.horizon
            && req.fit.is_none()
            && req.fit_track.is_none()
            && req.lift.is_none()
            && req.auto_block.is_none()
            && req.refs.is_none()
            && req.trust_out.is_none()
        {
            return Err(McpError::new(
                McpCode::InvalidArguments,
                "`proxy` needs at least one of `autoBlock`, `horizon`, `matte`, `coverage`, `lift`, `fit`, `fitTrack`, `refs`, or `trustOut`",
            ));
        }

        let seq = program(project, sequence)?;
        let seq_id = seq.id.as_str();
        let fps = sequence_fps(seq.rate);
        let catalog = self.catalog();
        let mut resolved = project.clone();
        kerf_runtime::resolve_media_paths_with_catalog(&mut resolved, &catalog, &self.dir);
        if let Ok(expanded) = kerf_model::look::expand(&resolved, &catalog) {
            resolved = expanded;
        }

        let mut out = json!({
            "sequence": seq_id,
            "revision": revision,
        });

        if req.horizon {
            let at = match &req.at {
                Some(text) => program_position(project, seq, text)?,
                None => Time::ZERO,
            };
            let h = estimate_sequence_horizon(&resolved, Some(seq_id), at).map_err(engine_error)?;
            out["horizon"] = horizon_json(&h);
        }

        if let Some(ab) = &req.auto_block {
            if ab.inside.is_empty() && ab.bbox.is_none() {
                return Err(McpError::new(
                    McpCode::InvalidArguments,
                    "`proxy.autoBlock` needs `box` or `inside` points in 0..=1 frame coordinates",
                ));
            }
            let within = |v: &f64| (0.0..=1.0).contains(v);
            if !ab
                .inside
                .iter()
                .chain(&ab.outside)
                .flatten()
                .chain(ab.bbox.iter().flatten())
                .all(within)
            {
                return Err(McpError::new(
                    McpCode::InvalidArguments,
                    "`autoBlock` coordinates (`box`, `inside`, `outside`) must lie in 0..=1",
                ));
            }
            let from = match &ab.from {
                Some(text) => program_position(project, seq, text)?,
                None => Time::ZERO,
            };
            let to = match &ab.to {
                Some(text) => program_position(project, seq, text)?,
                None => seq.duration(),
            };
            if from.is_negative() || to <= from {
                return Err(McpError::new(
                    McpCode::InvalidArguments,
                    "`autoBlock` requires `0 <= from < to`",
                ));
            }
            let matte_path = match &ab.matte_out {
                Some(rel) => Some(safe_project_output(&self.dir, "autoBlock.matteOut", rel)?),
                None => None,
            };
            let trust_path = match &ab.trust_out {
                Some(rel) => Some(safe_project_output(&self.dir, "autoBlock.trustOut", rel)?),
                None => None,
            };
            let kind = ab.kind.as_deref().unwrap_or("box");
            let clip_id = ab.clip.as_deref().unwrap_or("proxy1");
            let spec = AutoBlockSpec {
                kind,
                clip_id,
                hints: kerf_track::Hints {
                    inside: ab.inside.clone(),
                    outside: ab.outside.clone(),
                    bbox: ab.bbox,
                },
                from,
                to,
                ground_y: ab.ground_y,
                smooth: ab.smooth.unwrap_or(6.0),
                knots: ab.knots.unwrap_or(3).clamp(2, 6),
                refine: ab.refine.unwrap_or(true),
                add_room: ab.add_room,
                matte_out: matte_path.as_deref(),
                trust_out: trust_path.as_deref(),
            };
            let report = auto_block_proxy(&resolved, Some(seq_id), &spec).map_err(engine_error)?;
            let mut ab_json = json!({
                "clip": report.clip,
                "kind": report.kind,
                "trackedFrames": report.tracked_frames,
                "recoveries": report.recoveries,
                "lostAt": report.lost_at.map(|f| format!("{f}f")),
                "horizon": horizon_json(&report.horizon),
                "lift": {
                    "groundY": report.lift.ground_y,
                    "estimatedHeight": report.lift.estimated_height,
                    "rmsAccelRaw": report.lift.rms_accel_raw,
                    "rmsAccelSmoothed": report.lift.rms_accel_smoothed,
                    "meanReprojErr": report.lift.mean_reproj_err,
                },
                "elapsedMs": report.elapsed_ms,
                "script": report.script,
            });
            if let Some(ref rel) = ab.matte_out {
                ab_json["mattePath"] = json!(rel);
            }
            if let Some(ref f) = report.fit {
                ab_json["fit"] = json!({
                    "knots": f.knots,
                    "before": silhouette_json(&f.before),
                    "after": silhouette_json(&f.after),
                    "y": f.y,
                    "scale": f.scale,
                    "evaluations": f.evaluations,
                    "elapsedMs": f.elapsed_ms,
                });
            }
            if let Some(ref tr) = report.trust {
                ab_json["trust"] = json!({
                    "path": ab.trust_out,
                    "frames": tr.frames,
                    "confirmedShare": tr.confirmed_share,
                    "boundaryShare": tr.boundary_share,
                    "bgShare": tr.bg_share,
                });
            }
            out["autoBlock"] = ab_json;
        }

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
            let out_path = safe_project_output(&self.dir, "trustOut", trust_rel)?;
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

    /// Handle `look(fit=...)`: Reynolds-Transport 7-DoF rigid or 4D Euler-Lagrange trajectory adjoint fit.
    pub(super) fn look_fit(
        &self,
        project: &Project,
        sequence: Option<&str>,
        revision: u64,
        proposal: Option<&str>,
        fit: &AdjointFitInput,
    ) -> Result<Value, McpError> {
        let catalog = self.catalog();
        let mut resolved = project.clone();
        kerf_runtime::resolve_media_paths_with_catalog(&mut resolved, &catalog, &self.dir);
        if let Ok(expanded) = kerf_model::look::expand(&resolved, &catalog) {
            resolved = expanded;
        }
        let seq = program(&resolved, sequence)?;
        let seq_id = seq.id.as_str();

        let matte_buf = fit
            .matte
            .as_deref()
            .map(|m| resolve_matte_path(project, &self.dir, m))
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
                    "`look.fit` requires either `matte` or direct raw-video `box: [x0, y0, x1, y1]`",
                ));
            }
        };
        let from = match fit.from.as_deref().or(fit.at.as_deref()) {
            Some(text) => program_position(project, seq, text)?,
            None => Time::ZERO,
        };
        let to = match fit.to.as_deref() {
            Some(text) => program_position(project, seq, text)?,
            None => from,
        };
        let keyframes = fit
            .keyframes
            .unwrap_or_else(|| if to > from { 5 } else { 1 });
        let spec = ClipRigid4dSpec {
            clip_id: &fit.clip,
            source,
            from,
            to,
            keyframes,
            allow_tilt_roll: fit.allow_tilt_roll.unwrap_or(true),
            iterations: fit.iterations.unwrap_or(45),
        };
        // Asked for, a cage is fitted after the pose; unasked, the fit is the rigid one alone.
        let cage = fit
            .cage
            .unwrap_or(false)
            .then(|| fit_clip_cage_4d(&resolved, Some(seq_id), &spec))
            .transpose()
            .map_err(engine_error)?;
        let rigid;
        let res = match &cage {
            Some(cage) => &cage.fit,
            None => {
                rigid = fit_clip_rigid_4d(&resolved, Some(seq_id), &spec).map_err(engine_error)?;
                &rigid
            }
        };

        let r4 = |v: f64| (v * 10_000.0).round() / 10_000.0 + 0.0;
        let r2 = |v: f64| (v * 100.0).round() / 100.0 + 0.0;
        let mask_json = |s: &MaskScore| {
            json!({
                "iou": (s.iou * 10_000.0).round() / 10_000.0,
                "precision": (s.precision * 10_000.0).round() / 10_000.0,
                "recall": (s.recall * 10_000.0).round() / 10_000.0,
                "chamfer": (s.chamfer * 10_000.0).round() / 10_000.0,
                "centroidOff": (s.centroid_off * 10_000.0).round() / 10_000.0,
            })
        };
        let first_kf = &res.keyframes[0];
        let kfs_json: Vec<Value> = res
            .keyframes
            .iter()
            .map(|k| {
                json!({
                    "atSecs": r4(k.at_secs),
                    "before": mask_json(&k.before),
                    "after": mask_json(&k.after),
                    "pose": {
                        "x": r4(k.pose.x),
                        "y": r4(k.pose.y),
                        "z": r4(k.pose.z),
                        "scale": r4(k.pose.scale),
                        "rotateX": r2(k.pose.rotate_x),
                        "rotateY": r2(k.pose.rotate_y),
                        "rotation": r2(k.pose.rotation),
                    },
                })
            })
            .collect();

        let mut out = json!({
            "sequence": seq_id,
            "revision": revision,
            "fit": {
                "clip": fit.clip,
                "before": mask_json(&first_kf.before),
                "after": mask_json(&first_kf.after),
                "meanBeforeIou": r4(res.mean_before_iou),
                "meanAfterIou": r4(res.mean_after_iou),
                "meanAfterChamfer": r4(res.mean_after_chamfer),
                "motionCarved": res.motion_carved,
                "homographyStabilized": res.homography_stabilized,
                "interiorFlowActive": res.interior_flow_active,
                "recoveries": res.recoveries,
                "pose": {
                    "x": r4(first_kf.pose.x),
                    "y": r4(first_kf.pose.y),
                    "z": r4(first_kf.pose.z),
                    "scale": r4(first_kf.pose.scale),
                    "rotateX": r2(first_kf.pose.rotate_x),
                    "rotateY": r2(first_kf.pose.rotate_y),
                    "rotation": r2(first_kf.pose.rotation),
                },
                "keyframes": kfs_json,
                "elapsedMs": res.elapsed_ms,
                "script": res.script,
            },
        });
        if let Some(cage) = &cage {
            // A residual is how much rigid motion is left in a keyframe's bend, which the pose
            // is to hold: it says the fit kept its handles and pose apart.
            let e = |v: f64| format!("{v:.1e}").parse::<f64>().unwrap_or(v);
            out["fit"]["cage"] = match &cage.no_cage {
                Some(why) => json!({
                    "fitted": false,
                    "why": why,
                }),
                None => json!({
                    "fitted": true,
                    "handles": cage.handle_names,
                    "rigidMeanIou": r4(cage.rigid_mean_iou),
                    "iterations": cage.cage_iterations,
                    "residual": {
                        "moved": e(cage.gauge.iter().fold(0.0, |a, g| a.max(g.translation))),
                        "turned": e(cage.gauge.iter().fold(0.0, |a, g| a.max(g.rotation))),
                        "sized": e(cage.gauge.iter().fold(0.0, |a, g| a.max(g.dilation.abs()))),
                    },
                }),
            };
            if let Some(keys) = out["fit"]["keyframes"].as_array_mut() {
                for (key, handles) in keys.iter_mut().zip(&cage.handles) {
                    key["handles"] = json!(handles_text(handles));
                }
            }
        }
        if let Some(id) = proposal {
            out["proposal"] = json!(id);
        }
        Ok(out)
    }
}
