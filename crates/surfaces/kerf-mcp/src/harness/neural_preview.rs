//! Synchronous low-latency neural lookdev preview (`POST /v1/preview`, `auto` permissions)
//! for `make(preview=...)`.

use super::tools::PreviewInput;
use super::{
    cannot_said, inline_image, no_model_said, program, program_position,
    resolve_project_source_path,
};
use crate::{engine_error, KerfMcpRouter, McpCode, McpError};
use kerf_compose::{ComposeOptions, Compositor, Pass};
use kerf_engine::recipe::model::{Generation, Generator as _};
use kerf_engine::render::still::{
    extract_anchor_frame, write_guide_mp4_with_catalog, write_multipass_bundle_with_catalog,
    write_png, MultipassBundleSpec,
};
use kerf_engine::CancellationToken;
use kerf_generate::api::{GenerateRequest, REQUEST_VERSION};
use kerf_model::making::{FrameAnchor, Source, Step};
use kerf_model::{Content, Project, Sequence, Time, TrackKind};
use serde_json::{json, Value};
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

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0 + 0.0
}

impl KerfMcpRouter {
    /// Handle `make(preview=...)`: synchronous low-latency neural lookdev preview (`POST /v1/preview`).
    pub(crate) fn make_preview(
        &self,
        sequence: Option<&str>,
        proposal: Option<&str>,
        pv: &PreviewInput,
    ) -> Result<Value, McpError> {
        let catalog = self.catalog();
        let (revision, project) = self.project_at(proposal)?;
        let mut resolved = project.clone();
        kerf_runtime::resolve_media_paths_with_catalog(&mut resolved, &catalog, &self.dir);
        if let Ok(expanded) = kerf_model::look::expand(&resolved, &catalog) {
            resolved = expanded;
        }
        let seq = program(&resolved, sequence)?;
        let seq_id = seq.id.as_str();
        let preview = self.run_neural_preview(&resolved, seq, pv)?;
        let mut out = json!({
            "sequence": seq_id,
            "revision": revision,
            "preview": preview,
        });
        if let Some(id) = proposal {
            out["proposal"] = json!(id);
        }
        Ok(out)
    }

    fn run_neural_preview(
        &self,
        resolved: &Project,
        seq: &Sequence,
        pv: &PreviewInput,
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
                format!("`make.preview.decode` must be \"vae\" or \"surrogate\", got `{decode}`"),
            ));
        }
        let bg_preserve = pv.bg_preserve.unwrap_or(true);
        let clean_plate_req = pv.clean_plate.unwrap_or(false);
        let seconds_req = pv.seconds.unwrap_or(DEFAULT_PREVIEW_SECONDS);
        if !seconds_req.is_finite() || seconds_req <= 0.0 {
            return Err(McpError::new(
                McpCode::InvalidArguments,
                "`make.preview.seconds` must be a positive finite number",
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
                    format!("`make.preview.at` is outside sequence `{seq_id}`"),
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
                            "`make.preview.out` must be a project-relative `{expected_ext}` path"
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
            .filter_map(|(name, src)| {
                let path =
                    resolve_step_source(&self.dir, src, &work_dir, &format!("shot_guide_{name}"))?;
                Some((name.clone(), path))
            })
            .collect();
        let mut bundle_report = None;

        let (guide_path, req_seconds) = if use_bundle {
            let bundle_path = work_dir.join("passes.kpb");
            let mut pass_list: Vec<(&str, Pass)> = vec![
                ("clay", Pass::Clay),
                ("depth", Pass::Depth),
                ("normals", Pass::Normals),
                ("ids", Pass::Ids),
            ];
            if !still {
                pass_list.push(("motion", Pass::Motion));
            }
            let catalog = self.catalog();
            let rep = write_multipass_bundle_with_catalog(
                resolved,
                &catalog,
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
            let catalog = self.catalog();
            let comp = Compositor::new(
                resolved,
                &catalog,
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
            let catalog = self.catalog();
            write_guide_mp4_with_catalog(
                resolved,
                &catalog,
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
                    let catalog = self.catalog();
                    let comp = Compositor::new(
                        resolved,
                        &catalog,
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
            let catalog = self.catalog();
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
                        &catalog,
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
                    if write_guide_mp4_with_catalog(
                        resolved,
                        &catalog,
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
                    "`make.preview.editLambda` must be in 0.0..=1.0",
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
                    "`make.preview.memoryBank` must match `[A-Za-z0-9][A-Za-z0-9._-]{0,63}`",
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
                    "`make.preview.memoryStrength` must be in 0.0..=1.0",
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
                McpError::new(
                    McpCode::HandlerFailed,
                    cannot_said(error.into(), Some(&generator)),
                )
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
