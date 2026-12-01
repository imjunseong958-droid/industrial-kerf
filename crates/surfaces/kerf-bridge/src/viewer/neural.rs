//! Live Neural Viewport previews: renders a fast `320×192` 3D proxy guide (`Pass::Clay` or the
//! shot's configured guide pass) directly from Kerf's compositor, submits it synchronously to
//! `kerf-gen`'s `POST /v1/preview` (with boundary/reference VAE caching and Continuation Homotopy
//! warm-start), and swaps the resulting preview video live into the stage viewer slot.

use crate::event::{NeuralPreview, NeuralPreviewStatus};
use crate::viewer::preview::{discard_preview, install_project, rendered_video_only_preview};
use crate::wake::Outbox;
use crate::{emit, Event, MediaProject, Shared};
use kerf_compose::{ComposeOptions, Compositor, Pass};
use kerf_engine::recipe::model::Generation;
use kerf_engine::CancellationToken;
use kerf_generate::api::{GenerateRequest, REQUEST_VERSION};
use kerf_model::making::{Source, Step};
use kerf_model::{Catalog, Project, Time};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const PREVIEW_WIDTH: u32 = 320;
const PREVIEW_HEIGHT: u32 = 192;
const PREVIEW_FPS: u32 = 16;
const DEFAULT_SECONDS: f64 = 0.5;
const DEFAULT_PROMPT: &str =
    "photorealistic cinema scene faithful to the first frame lighting and 3D proxy layout";

#[derive(Clone, Debug)]
struct NeuralConfig {
    decode: String,
    prompt: Option<String>,
    model: Option<String>,
    seconds: f64,
}

impl Default for NeuralConfig {
    fn default() -> Self {
        Self {
            decode: "vae".to_owned(),
            prompt: None,
            model: None,
            seconds: DEFAULT_SECONDS,
        }
    }
}

/// Shared neural-viewport state on the bridge.
#[derive(Default)]
pub(crate) struct Neural {
    pub(crate) active: AtomicBool,
    seq: AtomicU64,
    config: Mutex<NeuralConfig>,
    cancel: Mutex<Option<CancellationToken>>,
}

impl Neural {
    pub(crate) fn cancel_current(&self) {
        if let Ok(mut guard) = self.cancel.lock()
            && let Some(token) = guard.take()
        {
            token.cancel();
        }
    }
}

/// Turn off Live Neural Preview without swapping the viewer slot (used when `preview_exit`
/// already restores the native project).
pub(crate) fn deactivate(shared: &Shared, tx: &Outbox) {
    if !shared.neural.active.swap(false, Ordering::SeqCst) {
        return;
    }
    shared.neural.seq.fetch_add(1, Ordering::SeqCst);
    shared.neural.cancel_current();
    let decode_mode = shared.neural.config.lock().ok().map(|c| c.decode.clone());
    emit(
        tx,
        Event::NeuralPreview(NeuralPreview {
            active: false,
            status: NeuralPreviewStatus::Off,
            elapsed_ms: None,
            warm_started: false,
            decode_mode,
            model: None,
            message: None,
        }),
    );
}

/// Parameters for toggling or reconfiguring Live Neural Preview.
#[derive(Clone, Debug, Default)]
pub(crate) struct NeuralRequest {
    pub(crate) enabled: bool,
    pub(crate) decode: Option<String>,
    pub(crate) prompt: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) seconds: Option<f64>,
}

/// Enable, disable, or reconfigure Live Neural Preview.
pub(crate) fn set(shared: &Arc<Shared>, tx: &Outbox, req: NeuralRequest) {
    if let Ok(mut cfg) = shared.neural.config.lock() {
        if let Some(d) = req.decode {
            let norm = d.trim().to_ascii_lowercase();
            cfg.decode = if norm == "surrogate" || norm == "fast" {
                "surrogate".to_owned()
            } else {
                "vae".to_owned()
            };
        }
        if req.prompt.is_some() {
            cfg.prompt = req.prompt.filter(|s| !s.trim().is_empty());
        }
        if req.model.is_some() {
            cfg.model = req.model.filter(|s| !s.trim().is_empty());
        }
        if let Some(sec) = req.seconds
            && sec.is_finite()
            && sec > 0.0
        {
            cfg.seconds = sec.clamp(0.25, 2.0);
        }
    }
    if !req.enabled {
        shared.neural.active.store(false, Ordering::SeqCst);
        shared.neural.seq.fetch_add(1, Ordering::SeqCst);
        shared.neural.cancel_current();
        restore_native(shared);
        let decode_mode = shared.neural.config.lock().ok().map(|c| c.decode.clone());
        emit(
            tx,
            Event::NeuralPreview(NeuralPreview {
                active: false,
                status: NeuralPreviewStatus::Off,
                elapsed_ms: None,
                warm_started: false,
                decode_mode,
                model: None,
                message: None,
            }),
        );
        return;
    }

    shared.neural.active.store(true, Ordering::SeqCst);
    trigger(shared, tx);
}

/// Re-run a live neural preview automatically when the project changes while Neural Preview is ON.
pub(crate) fn refresh_if_active(shared: &Arc<Shared>, tx: &Outbox) {
    if shared.neural.active.load(Ordering::SeqCst) && !shared.closed.load(Ordering::Relaxed) {
        trigger(shared, tx);
    }
}

/// Restore the native Kerf compositor in the viewer slot when leaving neural preview.
fn restore_native(shared: &Shared) {
    let model = shared.model.lock().ok().and_then(|m| m.clone());
    if let (Some(project), Ok(mut slot)) = (model, shared.viewer.project.lock()) {
        let showing = shared
            .preview
            .shown
            .lock()
            .is_ok_and(|shown| shown.is_some());
        let waiting = matches!(*slot, Some(MediaProject::Rendered(..)));
        if showing || waiting {
            shared.revision.fetch_add(1, Ordering::SeqCst);
            install_project(shared, &mut slot, MediaProject::Native(project));
        }
    }
}

fn trigger(shared: &Arc<Shared>, tx: &Outbox) {
    let my_seq = shared.neural.seq.fetch_add(1, Ordering::SeqCst) + 1;
    shared.neural.cancel_current();
    let token = CancellationToken::new();
    if let Ok(mut guard) = shared.neural.cancel.lock() {
        *guard = Some(token.clone());
    }
    let cfg = shared
        .neural
        .config
        .lock()
        .map(|c| c.clone())
        .unwrap_or_default();

    emit(
        tx,
        Event::NeuralPreview(NeuralPreview {
            active: true,
            status: NeuralPreviewStatus::Rendering,
            elapsed_ms: None,
            warm_started: false,
            decode_mode: Some(cfg.decode.clone()),
            model: cfg.model.clone(),
            message: None,
        }),
    );

    let shared = shared.clone();
    let tx = tx.clone();
    shared.workers.clone().spawn("bridge:neural", move || {
        match run_once(&shared, &cfg, &token) {
            Ok(done) => {
                let current = shared.neural.seq.load(Ordering::SeqCst) == my_seq
                    && shared.neural.active.load(Ordering::SeqCst)
                    && !shared.closed.load(Ordering::Relaxed);
                if !current {
                    discard_preview(&shared, done.out_file);
                    return;
                }
                if let Ok(mut slot) = shared.viewer.project.lock() {
                    install_project(
                        &shared,
                        &mut slot,
                        MediaProject::Rendered(done.project, done.out_file, None),
                    );
                } else {
                    discard_preview(&shared, done.out_file);
                    return;
                }
                emit(
                    &tx,
                    Event::NeuralPreview(NeuralPreview {
                        active: true,
                        status: NeuralPreviewStatus::Ready,
                        elapsed_ms: Some(done.elapsed_ms),
                        warm_started: done.warm_started,
                        decode_mode: Some(done.decode_mode),
                        model: Some(done.model),
                        message: None,
                    }),
                );
            }
            Err(why) => {
                // Superseded or turned off while running: stay quiet.
                if token.is_cancelled()
                    || shared.neural.seq.load(Ordering::SeqCst) != my_seq
                    || !shared.neural.active.load(Ordering::SeqCst)
                    || shared.closed.load(Ordering::Relaxed)
                {
                    return;
                }
                shared.neural.active.store(false, Ordering::SeqCst);
                restore_native(&shared);
                emit(
                    &tx,
                    Event::NeuralPreview(NeuralPreview {
                        active: false,
                        status: NeuralPreviewStatus::Error,
                        elapsed_ms: None,
                        warm_started: false,
                        decode_mode: Some(cfg.decode),
                        model: cfg.model,
                        message: Some(why),
                    }),
                );
            }
        }
    });
}

struct NeuralDone {
    project: Project,
    out_file: PathBuf,
    elapsed_ms: f64,
    warm_started: bool,
    decode_mode: String,
    model: String,
}

struct ShotSpec {
    sequence: Option<String>,
    pass: Pass,
    model: Option<String>,
    prompt: Option<String>,
    first: Option<Source>,
    references: Vec<Source>,
    guides: Vec<(String, Source)>,
    seed: Option<u64>,
    trust_mode: Option<String>,
}

/// Inspect the project for an existing `generate` shot so neural preview automatically picks up its
/// prompt, model, first/reference frames, and guide pass when available.
fn shot_spec_from_project(project: &Project) -> ShotSpec {
    for media in &project.media {
        for step in &media.steps {
            if let Step::Generate(ask) = step {
                let mut guide_seq = None;
                let mut guide_pass = Pass::Clay;
                if let Some(guide_name) = ask.guide.as_ref().and_then(Source::made) {
                    for earlier in &media.steps {
                        if let Step::Render {
                            sequence, to, pass, ..
                        } = earlier
                            && to == guide_name
                        {
                            guide_seq = Some(sequence.clone());
                            guide_pass = *pass;
                        }
                    }
                }
                return ShotSpec {
                    sequence: guide_seq,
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
    ShotSpec {
        sequence: None,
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

fn resolve_source_file(dir: &Path, src: &Source, work_dir: &Path, tag: &str) -> Option<String> {
    let raw = src.file()?;
    let path = {
        let p = Path::new(raw);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            dir.join(p)
        }
    };
    if !path.is_file() {
        return None;
    }
    match src.anchor() {
        None => Some(path.to_string_lossy().into_owned()),
        Some(anchor) => {
            let out_png = work_dir.join(format!("{tag}.png"));
            kerf_engine::render::still::extract_anchor_frame(&path, anchor, &out_png).ok()?;
            Some(out_png.to_string_lossy().into_owned())
        }
    }
}

fn run_once(
    shared: &Shared,
    cfg: &NeuralConfig,
    token: &CancellationToken,
) -> Result<NeuralDone, String> {
    let _drawing = shared
        .drawers
        .begin()
        .ok_or_else(|| "bridge is closing".to_owned())?;
    let project = shared
        .model
        .lock()
        .map_err(|_| "project lock poisoned".to_owned())?
        .clone()
        .ok_or_else(|| "no project loaded yet".to_owned())?;
    let generator = kerf_generate::Generator::load().map_err(|e| e.to_string())?;
    let spec = shot_spec_from_project(&project);
    let model = cfg
        .model
        .clone()
        .or(spec.model)
        .or_else(|| generator.neural_preview_model())
        .ok_or_else(|| {
            "No neural preview model configured. Set up a generation server in Settings ▸ Generation."
                .to_owned()
        })?;

    let seq = project
        .sequences
        .iter()
        .find(|s| spec.sequence.as_deref() == Some(s.id.as_str()))
        .or_else(|| project.sequences.first())
        .ok_or_else(|| "project has no sequence to preview".to_owned())?;
    let seq_id = seq.id.as_str();
    let seconds = cfg
        .seconds
        .min(seq.duration().seconds().max(0.25))
        .clamp(0.25, 2.0);
    // Wan frames are 4k + 1 (0.5s @ 16fps -> 9 frames).
    let frames = (((seconds * f64::from(PREVIEW_FPS) / 4.0).round() as usize) * 4 + 1).clamp(5, 33);

    let stamp = format!(
        "kerf-neural-{}-{}",
        std::process::id(),
        shared.neural.seq.load(Ordering::Relaxed)
    );
    let work_dir = std::env::temp_dir().join(&stamp);
    std::fs::create_dir_all(&work_dir).map_err(|e| e.to_string())?;
    let guide_mp4 = work_dir.join("guide.mp4");
    let out_mp4 = std::env::temp_dir().join(format!("{stamp}-out.mp4"));

    // 1. Render lightweight 320×192 3D clay/guide clip directly from Kerf's compositor (~25 ms).
    kerf_engine::render::still::write_guide_mp4(
        &project,
        Some(seq_id),
        spec.pass,
        (PREVIEW_WIDTH, PREVIEW_HEIGHT),
        PREVIEW_FPS,
        frames,
        &guide_mp4,
    )
    .map_err(|e| {
        let _ = std::fs::remove_dir_all(&work_dir);
        e.to_string()
    })?;

    if token.is_cancelled() {
        let _ = std::fs::remove_dir_all(&work_dir);
        return Err("cancelled".to_owned());
    }

    // 2. Resolve Frame 0 anchor (`first`), references, and optional trust guide.
    // Only synthesize a Frame 0 `Pass::Picture` fallback when the sequence actually displays
    // real photographic `Content::Media` at frame 0; feeding untextured flat-colored 3D proxy
    // blocks as `first` would force the diffusion model to preserve cartoon proxy shading instead
    // of rendering photorealistic materials from the `Pass::Clay` guide + prompt.
    let has_media_at_zero = seq.tracks.iter().any(|track| {
        track.clips.iter().any(|clip| {
            matches!(clip.content, kerf_model::Content::Media { .. })
                && clip.start == Time::ZERO
                && clip.duration > Time::ZERO
        })
    });
    let first = spec
        .first
        .as_ref()
        .and_then(|s| resolve_source_file(&shared.directory, s, &work_dir, "first"))
        .or_else(|| {
            if !has_media_at_zero {
                return None;
            }
            let png = work_dir.join("first.png");
            let comp = Compositor::new(
                &project,
                Catalog::builtin(),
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
            kerf_engine::render::still::write_png(&frame0, &png).ok()?;
            Some(png.to_string_lossy().into_owned())
        });
    let references: Vec<String> = spec
        .references
        .iter()
        .enumerate()
        .filter_map(|(i, s)| {
            resolve_source_file(&shared.directory, s, &work_dir, &format!("ref_{i}"))
        })
        .collect();
    let guides: Vec<(String, String)> = spec
        .guides
        .iter()
        .filter_map(|(name, s)| {
            resolve_source_file(&shared.directory, s, &work_dir, &format!("guide_{name}"))
                .map(|p| (name.clone(), p))
        })
        .collect();

    let session_tag = format!("{}:{seq_id}", shared.directory.display());
    let mut more = BTreeMap::new();
    more.insert("preview".to_owned(), "true".to_owned());
    more.insert("warm_start".to_owned(), "true".to_owned());
    more.insert("steps".to_owned(), "4".to_owned());
    more.insert("warm_steps".to_owned(), "2".to_owned());
    more.insert("decode".to_owned(), cfg.decode.clone());
    more.insert("session".to_owned(), session_tag);
    if let Some(tm) = spec.trust_mode {
        more.insert("trust_mode".to_owned(), tm);
    }

    let request = GenerateRequest {
        version: REQUEST_VERSION,
        model: model.clone(),
        prompt: cfg
            .prompt
            .clone()
            .or(spec.prompt)
            .unwrap_or_else(|| DEFAULT_PROMPT.to_owned()),
        guide: Some(guide_mp4.to_string_lossy().into_owned()),
        guides,
        first,
        last: None,
        references,
        seconds: Some(seconds),
        size: Some([PREVIEW_WIDTH, PREVIEW_HEIGHT]),
        seed: Some(spec.seed.unwrap_or(7)),
        signals: Vec::new(),
        moves: Vec::new(),
        regions: Vec::new(),
        more,
        out: out_mp4.to_string_lossy().into_owned(),
        from: None,
    };

    let request_file = work_dir.join("request.json");
    let generation = Generation {
        request: &request,
        file: &request_file,
        directory: &shared.directory,
        cancellation: token,
    };
    let preview_res = generator.preview(&generation, &mut |_| {});
    let _ = std::fs::remove_dir_all(&work_dir);
    let preview_res = preview_res.map_err(|e| {
        let _ = std::fs::remove_file(&out_mp4);
        e.to_string()
    })?;

    let preview_dur = Time::from_seconds(seconds).unwrap_or(seq.duration());
    let wrapped = rendered_video_only_preview(
        &project,
        &out_mp4.to_string_lossy(),
        PREVIEW_WIDTH,
        PREVIEW_HEIGHT,
        preview_dur,
    )
    .ok_or_else(|| {
        let _ = std::fs::remove_file(&out_mp4);
        "could not build neural preview playback wrapper".to_owned()
    })?;

    let warm_started = preview_res
        .stats
        .as_ref()
        .and_then(|s| s.get("warm_started"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let decode_mode = preview_res
        .stats
        .as_ref()
        .and_then(|s| s.get("decode_mode"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or(&cfg.decode)
        .to_owned();

    Ok(NeuralDone {
        project: wrapped,
        out_file: out_mp4,
        elapsed_ms: preview_res.elapsed_ms,
        warm_started,
        decode_mode,
        model,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    fn read_http_request(stream: &mut std::net::TcpStream) -> (String, String, Vec<u8>) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let mut header_end = None;
        let mut content_len = 0usize;
        loop {
            let n = stream.read(&mut chunk).unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if header_end.is_none()
                && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
            {
                header_end = Some(pos + 4);
                let head = String::from_utf8_lossy(&buf[..pos]);
                for line in head.lines() {
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            if let Some(end) = header_end
                && buf.len() >= end + content_len
            {
                break;
            }
        }
        let end = header_end.unwrap_or(buf.len());
        let head = String::from_utf8_lossy(&buf[..end]);
        let first = head.lines().next().unwrap_or_default();
        let mut parts = first.split_whitespace();
        let method = parts.next().unwrap_or_default().to_owned();
        let path = parts.next().unwrap_or_default().to_owned();
        let body = buf[end..].to_vec();
        (method, path, body)
    }

    fn write_http(stream: &mut std::net::TcpStream, status: &str, ct: &str, body: &[u8]) {
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body);
        let _ = stream.flush();
    }

    #[test]
    fn neural_preview_sends_guide_to_v1_preview_installs_rendered_and_restores_native() {
        // Build a minimal real project with a 3D proxy clip.
        let dir = tempfile::tempdir().unwrap();
        let doc = "kerf 1\n\
            project name=\"NeuralTest\"\n\
            sequence s1 rate=16 size=320x192 audio=48000\n  \
              track V1 video\n    \
                clip car gen=mesh@1 at=0f dur=16f\n      \
                  set kind=car width=0.85 height=0.45 length=1.55 color=#d93829 z=2.4\n";
        let project = kerf_runtime::parse_document(doc).unwrap();

        // Pre-make a tiny real valid MP4 payload that our mock /v1/preview server returns.
        let sample_mp4 = dir.path().join("mock_preview.mp4");
        if kerf_engine::render::still::write_guide_mp4(
            &project,
            Some("s1"),
            Pass::Clay,
            (320, 192),
            16,
            5,
            &sample_mp4,
        )
        .is_err()
        {
            // Skip cleanly when ffmpeg is absent from PATH.
            return;
        }
        let sample_bytes = std::fs::read(&sample_mp4).unwrap();
        let sample_sha = {
            use sha2::Digest as _;
            hex::encode(sha2::Sha256::digest(&sample_bytes))
        };

        // Start mock kerf-gen server implementing /v1/models, /v1/files/<sha>, and /v1/preview.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_preview_body = Arc::new(Mutex::new(None::<serde_json::Value>));
        let seen_clone = seen_preview_body.clone();
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_clone = stop_srv.clone();
        let sample_bytes_srv = sample_bytes.clone();
        let sample_sha_srv = sample_sha.clone();
        listener.set_nonblocking(true).unwrap();

        let srv_thread = std::thread::spawn(move || {
            let mut files: std::collections::HashMap<String, Vec<u8>> = Default::default();
            files.insert(sample_sha_srv.clone(), sample_bytes_srv);
            while !stop_clone.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let (method, path, body) = read_http_request(&mut stream);
                        if method == "GET" && path == "/v1/models" {
                            let json = serde_json::json!({
                                "models": [{
                                    "name": "wan-vace",
                                    "reads": ["guide", "first", "ref"],
                                    "size": [832, 480],
                                    "rate": 16,
                                    "seconds": 5.0
                                }]
                            })
                            .to_string();
                            write_http(&mut stream, "200 OK", "application/json", json.as_bytes());
                        } else if let Some(sha) = path.strip_prefix("/v1/files/") {
                            match method.as_str() {
                                "HEAD" => {
                                    if files.contains_key(sha) {
                                        write_http(
                                            &mut stream,
                                            "200 OK",
                                            "application/octet-stream",
                                            b"",
                                        );
                                    } else {
                                        write_http(
                                            &mut stream,
                                            "404 Not Found",
                                            "application/json",
                                            b"{}",
                                        );
                                    }
                                }
                                "PUT" => {
                                    files.insert(sha.to_owned(), body);
                                    let resp = serde_json::json!({"sha256": sha}).to_string();
                                    write_http(
                                        &mut stream,
                                        "201 Created",
                                        "application/json",
                                        resp.as_bytes(),
                                    );
                                }
                                "GET" => {
                                    if let Some(bytes) = files.get(sha) {
                                        write_http(
                                            &mut stream,
                                            "200 OK",
                                            "application/octet-stream",
                                            bytes,
                                        );
                                    } else {
                                        write_http(
                                            &mut stream,
                                            "404 Not Found",
                                            "application/json",
                                            b"{}",
                                        );
                                    }
                                }
                                _ => write_http(
                                    &mut stream,
                                    "405 Method Not Allowed",
                                    "text/plain",
                                    b"",
                                ),
                            }
                        } else if method == "POST" && path == "/v1/preview" {
                            let val: serde_json::Value =
                                serde_json::from_slice(&body).unwrap_or_default();
                            *seen_clone.lock().unwrap() = Some(val);
                            let resp = serde_json::json!({
                                "out": sample_sha_srv,
                                "elapsed_ms": 612.5,
                                "stats": {"warm_started": true, "decode_mode": "surrogate"}
                            })
                            .to_string();
                            write_http(&mut stream, "200 OK", "application/json", resp.as_bytes());
                        } else {
                            write_http(&mut stream, "404 Not Found", "application/json", b"{}");
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let gen_file = dir.path().join("generation.json");
        std::fs::write(
            &gen_file,
            serde_json::json!({
                "providers": {
                    "mock": { "url": format!("http://{addr}") }
                }
            })
            .to_string(),
        )
        .unwrap();
        kerf_generate::Generator::use_file(&gen_file);
        kerf_generate::give_key("mock", Some("test-token"));

        let shared = Arc::new(crate::tests_support::shared(dir.path()));
        *shared.model.lock().unwrap() = Some(project);
        let (tx, rx) = crate::wake::outbox(16);

        // Turn ON Live Neural Preview in fast surrogate mode.
        set(
            &shared,
            &tx,
            NeuralRequest {
                enabled: true,
                decode: Some("surrogate".to_owned()),
                prompt: Some("sunlit sports car".to_owned()),
                model: None,
                seconds: Some(0.5),
            },
        );

        // First event: Rendering.
        let ev1 = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            matches!(ev1, Event::NeuralPreview(ref n) if n.active && n.status == NeuralPreviewStatus::Rendering),
            "expected Rendering event, got {ev1:?}"
        );
        // Second event: Ready with server telemetry.
        let ev2 = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        match ev2 {
            Event::NeuralPreview(n) => {
                assert!(n.active);
                assert_eq!(n.status, NeuralPreviewStatus::Ready);
                assert_eq!(n.elapsed_ms, Some(612.5));
                assert!(n.warm_started);
                assert_eq!(n.decode_mode.as_deref(), Some("surrogate"));
                assert_eq!(n.model.as_deref(), Some("wan-vace"));
            }
            other => panic!("expected Ready NeuralPreview event, got {other:?}"),
        }

        // Verify /v1/preview received guide, omitted flat proxy `first`, and sent preview flags.
        let req_val = seen_preview_body
            .lock()
            .unwrap()
            .clone()
            .expect("/v1/preview called");
        assert!(req_val["guide"].as_str().is_some());
        assert!(
            req_val["first"].is_null(),
            "pure 3D proxy sequence without real media must not pass flat proxy Frame 0 as `first`"
        );
        assert_eq!(req_val["more"]["preview"], "true");
        assert_eq!(req_val["more"]["warm_start"], "true");
        assert_eq!(req_val["more"]["decode"], "surrogate");

        // Viewer slot must hold Rendered neural preview video.
        assert!(matches!(
            *shared.viewer.project.lock().unwrap(),
            Some(MediaProject::Rendered(..))
        ));

        // Turn OFF -> restores Native project and emits Off.
        set(
            &shared,
            &tx,
            NeuralRequest {
                enabled: false,
                ..NeuralRequest::default()
            },
        );
        let ev3 = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            matches!(ev3, Event::NeuralPreview(ref n) if !n.active && n.status == NeuralPreviewStatus::Off),
            "expected Off event, got {ev3:?}"
        );
        assert!(matches!(
            *shared.viewer.project.lock().unwrap(),
            Some(MediaProject::Native(..))
        ));

        stop_srv.store(true, Ordering::Relaxed);
        let _ = srv_thread.join();
        kerf_generate::give_key("mock", None);
    }
}
