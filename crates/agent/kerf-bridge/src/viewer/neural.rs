//! Live Neural Viewport previews: renders a fast `320×192` 3D proxy guide (`Pass::Clay` or the
//! shot's configured guide pass) directly from Kerf's compositor — either as a 1-frame still PNG
//! (`still = true`, zero FFmpeg, ultra-fast lookdev) or a short clip (`still = false`) — submits
//! it synchronously to `kerf-gen`'s `POST /v1/preview` (with boundary/reference VAE caching and
//! Continuation Homotopy warm-start), and swaps the resulting preview live into the stage viewer.

use crate::event::{NeuralPreview, NeuralPreviewStatus};
use crate::viewer::preview::{discard_preview, install_project, rendered_video_only_preview};
use crate::wake::Outbox;
use crate::{emit, Event, MediaProject, Shared};
use kerf_engine::recipe::model::Generation;
use kerf_engine::CancellationToken;
use kerf_generate::api::reads;
use kerf_model::{Project, Time};
use kerf_tools::neural_preview::{
    DEFAULT_PREVIEW_SECONDS as DEFAULT_SECONDS, PREVIEW_FPS, PREVIEW_HEIGHT, PREVIEW_WIDTH,
};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const EDIT_DEBOUNCE: Duration = Duration::from_millis(150);
const DEBOUNCE_SLICE: Duration = Duration::from_millis(15);

#[derive(Clone, Debug)]
struct NeuralConfig {
    decode: String,
    still: bool,
    bg_preserve: bool,
    prompt: Option<String>,
    reference: Option<String>,
    model: Option<String>,
    seconds: f64,
}

impl Default for NeuralConfig {
    fn default() -> Self {
        Self {
            decode: "vae".to_owned(),
            still: false,
            bg_preserve: true,
            prompt: None,
            reference: None,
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
    playhead_us: AtomicI64,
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

    pub(crate) fn set_playhead(&self, seconds: f64) {
        if seconds.is_finite() && seconds >= 0.0 {
            let us = (seconds * 1_000_000.0).round().clamp(0.0, i64::MAX as f64) as i64;
            self.playhead_us.store(us, Ordering::Relaxed);
        }
    }

    pub(crate) fn playhead(&self) -> f64 {
        (self.playhead_us.load(Ordering::Relaxed).max(0) as f64) / 1_000_000.0
    }
}

fn config_snapshot(shared: &Shared) -> NeuralConfig {
    shared
        .neural
        .config
        .lock()
        .map(|c| c.clone())
        .unwrap_or_default()
}

/// Turn off Live Neural Preview without swapping the viewer slot (used when `preview_exit`
/// already restores the native project).
pub(crate) fn deactivate(shared: &Shared, tx: &Outbox) {
    if !shared.neural.active.swap(false, Ordering::SeqCst) {
        return;
    }
    shared.neural.seq.fetch_add(1, Ordering::SeqCst);
    shared.neural.cancel_current();
    let cfg = config_snapshot(shared);
    // Said without waiting on the events queue: a proposal previewed live turns it off where
    // the editor sends it.
    crate::emit_unwaiting(
        shared,
        tx,
        Event::NeuralPreview(NeuralPreview {
            active: false,
            status: NeuralPreviewStatus::Off,
            elapsed_ms: None,
            warm_started: false,
            decode_mode: Some(cfg.decode),
            still: cfg.still,
            bg_preserve: cfg.bg_preserve,
            prompt: cfg.prompt,
            reference: cfg.reference,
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
    pub(crate) still: Option<bool>,
    pub(crate) prompt: Option<String>,
    pub(crate) reference: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) seconds: Option<f64>,
    pub(crate) playhead: Option<f64>,
    pub(crate) bg_preserve: Option<bool>,
}

/// Enable, disable, or reconfigure Live Neural Preview.
pub(crate) fn set(shared: &Arc<Shared>, tx: &Outbox, req: NeuralRequest) {
    if let Some(at) = req.playhead {
        shared.neural.set_playhead(at);
    }
    if let Ok(mut cfg) = shared.neural.config.lock() {
        if let Some(d) = req.decode {
            let norm = d.trim().to_ascii_lowercase();
            cfg.decode = if norm == "surrogate" || norm == "fast" {
                "surrogate".to_owned()
            } else {
                "vae".to_owned()
            };
        }
        if let Some(still) = req.still {
            cfg.still = still;
        }
        if let Some(bg_preserve) = req.bg_preserve {
            cfg.bg_preserve = bg_preserve;
        }
        if req.prompt.is_some() {
            cfg.prompt = req
                .prompt
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
        }
        if req.reference.is_some() {
            cfg.reference = req
                .reference
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
        }
        if req.model.is_some() {
            cfg.model = req
                .model
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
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
        let cfg = config_snapshot(shared);
        emit(
            tx,
            Event::NeuralPreview(NeuralPreview {
                active: false,
                status: NeuralPreviewStatus::Off,
                elapsed_ms: None,
                warm_started: false,
                decode_mode: Some(cfg.decode),
                still: cfg.still,
                bg_preserve: cfg.bg_preserve,
                prompt: cfg.prompt,
                reference: cfg.reference,
                model: None,
                message: None,
            }),
        );
        return;
    }

    shared.neural.active.store(true, Ordering::SeqCst);
    trigger(shared, tx, None);
}

/// Re-run a live neural preview automatically (debounced by 150 ms so continuous 3D slider
/// drags coalesce into one GPU call) when the project changes while Neural Preview is ON.
pub(crate) fn refresh_if_active(shared: &Arc<Shared>, tx: &Outbox) {
    if shared.neural.active.load(Ordering::SeqCst) && !shared.closed.load(Ordering::Relaxed) {
        trigger(shared, tx, Some(EDIT_DEBOUNCE));
    }
}

/// Re-run 1-frame Still Lookdev (debounced) when the user moves the playhead to another frame.
pub(crate) fn refresh_if_still_seek(shared: &Arc<Shared>, tx: &Outbox) {
    if shared.neural.active.load(Ordering::SeqCst)
        && !shared.closed.load(Ordering::Relaxed)
        && config_snapshot(shared).still
    {
        trigger(shared, tx, Some(EDIT_DEBOUNCE));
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

fn emit_rendering(tx: &Outbox, cfg: &NeuralConfig) {
    emit(
        tx,
        Event::NeuralPreview(NeuralPreview {
            active: true,
            status: NeuralPreviewStatus::Rendering,
            elapsed_ms: None,
            warm_started: false,
            decode_mode: Some(cfg.decode.clone()),
            still: cfg.still,
            bg_preserve: cfg.bg_preserve,
            prompt: cfg.prompt.clone(),
            reference: cfg.reference.clone(),
            model: cfg.model.clone(),
            message: None,
        }),
    );
}

fn trigger(shared: &Arc<Shared>, tx: &Outbox, delay: Option<Duration>) {
    let my_seq = shared.neural.seq.fetch_add(1, Ordering::SeqCst) + 1;
    shared.neural.cancel_current();
    let token = CancellationToken::new();
    if let Ok(mut guard) = shared.neural.cancel.lock() {
        *guard = Some(token.clone());
    }
    let cfg = config_snapshot(shared);

    if delay.is_none() {
        emit_rendering(tx, &cfg);
    }

    let shared = shared.clone();
    let tx = tx.clone();
    shared.workers.clone().spawn("bridge:neural", move || {
        if let Some(wait) = delay {
            let deadline = Instant::now() + wait;
            while Instant::now() < deadline {
                if token.is_cancelled()
                    || shared.neural.seq.load(Ordering::SeqCst) != my_seq
                    || !shared.neural.active.load(Ordering::SeqCst)
                    || shared.closed.load(Ordering::Relaxed)
                {
                    return;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                std::thread::sleep(remaining.min(DEBOUNCE_SLICE));
            }
            if token.is_cancelled()
                || shared.neural.seq.load(Ordering::SeqCst) != my_seq
                || !shared.neural.active.load(Ordering::SeqCst)
                || shared.closed.load(Ordering::Relaxed)
            {
                return;
            }
            emit_rendering(&tx, &cfg);
        }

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
                        decode_mode: done.decode_mode,
                        still: cfg.still,
                        bg_preserve: cfg.bg_preserve,
                        prompt: cfg.prompt,
                        reference: cfg.reference,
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
                        still: cfg.still,
                        bg_preserve: cfg.bg_preserve,
                        prompt: cfg.prompt,
                        reference: cfg.reference,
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
    /// How it decoded, as the server says, else as it was asked: none where the model takes
    /// no `decode`, so was never asked one.
    decode_mode: Option<String>,
    model: String,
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
    let active_seq = shared.active_sequence();
    let spec =
        kerf_tools::neural_preview::preview_shot_spec(&project, active_seq.as_deref(), None)?;
    let model = cfg
        .model
        .clone()
        .or_else(|| spec.model.clone())
        .or_else(|| generator.neural_preview_model())
        .ok_or_else(|| {
            "No neural preview model configured. Set up a generation server in Settings ▸ Generation."
                .to_owned()
        })?;

    let seq = active_seq
        .as_deref()
        .and_then(|sid| project.sequences.iter().find(|s| s.id.as_str() == sid))
        .or_else(|| {
            project
                .sequences
                .iter()
                .find(|s| spec.sequence.as_deref() == Some(s.id.as_str()))
        })
        .or_else(|| project.sequences.first())
        .ok_or_else(|| "project has no sequence to preview".to_owned())?;
    let seconds = cfg
        .seconds
        .min(seq.duration().seconds().max(0.25))
        .clamp(0.25, 2.0);
    // Wan frames are 4k + 1 (0.5s @ 16fps -> 9 frames).
    let frames = (((seconds * f64::from(PREVIEW_FPS) / 4.0).round() as usize) * 4 + 1).clamp(5, 33);

    static RUN_ID: AtomicU64 = AtomicU64::new(0);
    let stamp = format!(
        "kerf-neural-{}-{}",
        std::process::id(),
        RUN_ID.fetch_add(1, Ordering::Relaxed)
    );
    let work_dir = std::env::temp_dir().join(&stamp);
    std::fs::create_dir_all(&work_dir).map_err(|e| e.to_string())?;
    let _work_guard = kerf_tools::neural_preview::TempDirGuard(work_dir.clone());

    let seq_dur = seq.duration().seconds().max(0.0);
    let frame_step = (1.0 / seq.rate.fps().max(1.0)).min(seq_dur);
    let max_at = (seq_dur - frame_step).max(0.0);
    let still_at = cfg.still.then(|| {
        let at_secs = shared.neural.playhead().clamp(0.0, max_at);
        Time::from_seconds(at_secs).unwrap_or(Time::ZERO)
    });

    let (out_path, preview_dur) = if cfg.still {
        let out_png = std::env::temp_dir().join(format!("{stamp}-out.png"));
        let hold_dur = seq
            .duration()
            .max(Time::from_seconds(DEFAULT_SECONDS).unwrap_or(Time::ZERO));
        (out_png, hold_dur)
    } else {
        let out_mp4 = std::env::temp_dir().join(format!("{stamp}-out.mp4"));
        let clip_dur = Time::from_seconds(seconds).unwrap_or(seq.duration());
        (out_mp4, clip_dur)
    };

    let mut extra_references = Vec::new();
    if let Some(ref_raw) = cfg.reference.as_deref() {
        let resolved = kerf_tools::neural_preview::resolve_source_path(&shared.directory, ref_raw);
        if !resolved.is_file() {
            return Err(format!("Reference image not found: {}", resolved.display()));
        }
        extra_references.push(resolved.to_string_lossy().into_owned());
    }

    let model_reads = generator.model_reads(&model);
    let model_more = generator.model_more(&model);
    let catalog = shared.catalog();
    let prepared = kerf_tools::neural_preview::prepare_preview_request(
        kerf_tools::neural_preview::PreviewPrepareArgs {
            project: &project,
            catalog: &catalog,
            dir: &shared.directory,
            seq,
            spec: &spec,
            model: &model,
            model_reads: &model_reads,
            model_more: &model_more,
            still: cfg.still,
            still_at,
            seconds,
            frames,
            decode: &cfg.decode,
            bg_preserve: cfg.bg_preserve,
            clean_plate: cfg.bg_preserve && reads::has_guide(&model_reads, reads::BG),
            prompt_override: cfg.prompt.clone(),
            first_override: None,
            extra_references,
            seed_override: None,
            extra_more: BTreeMap::new(),
            work_dir: &work_dir,
            out_path: &out_path,
            cancellation: Some(token),
        },
    )
    .map_err(|e| e.to_string())?;

    let generation = Generation {
        request: &prepared.request,
        file: &prepared.request_file,
        directory: &shared.directory,
        cancellation: token,
    };
    let preview_res = generator.preview(&generation, &mut |_| {}).map_err(|e| {
        let _ = std::fs::remove_file(&out_path);
        e.to_string()
    })?;

    let wrapped = rendered_video_only_preview(
        &project,
        &out_path.to_string_lossy(),
        PREVIEW_WIDTH,
        PREVIEW_HEIGHT,
        preview_dur,
    )
    .ok_or_else(|| {
        let _ = std::fs::remove_file(&out_path);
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
        .map(str::to_owned)
        .or_else(|| prepared.request.more.get("decode").cloned());

    Ok(NeuralDone {
        project: wrapped,
        out_file: out_path,
        elapsed_ms: preview_res.elapsed_ms,
        warm_started,
        decode_mode,
        model,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use kerf_compose::{ComposeOptions, Compositor, Pass};
    use kerf_playback::{PlaybackConfig, PlaybackEvent, PlaybackSession};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::Path;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    static TEST_GEN_LOCK: Mutex<()> = Mutex::new(());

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

    struct MockServer {
        addr: std::net::SocketAddr,
        seen: Arc<Mutex<Vec<serde_json::Value>>>,
        uploaded: Arc<Mutex<std::collections::HashMap<String, Vec<u8>>>>,
        preview_calls: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl MockServer {
        fn start(sample_bytes: Vec<u8>, elapsed_ms: f64, decode_mode: &str) -> Self {
            Self::start_with_reads(
                sample_bytes,
                elapsed_ms,
                decode_mode,
                &["guide", "first", "ref"],
            )
        }

        fn start_with_reads(
            sample_bytes: Vec<u8>,
            elapsed_ms: f64,
            decode_mode: &str,
            reads: &[&str],
        ) -> Self {
            let sample_sha = {
                use sha2::Digest as _;
                hex::encode(sha2::Sha256::digest(&sample_bytes))
            };
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            listener.set_nonblocking(true).unwrap();

            let seen = Arc::new(Mutex::new(Vec::new()));
            let seen_c = seen.clone();
            let uploaded = Arc::new(Mutex::new({
                let mut m = std::collections::HashMap::new();
                m.insert(sample_sha.clone(), sample_bytes);
                m
            }));
            let uploaded_c = uploaded.clone();
            let preview_calls = Arc::new(AtomicUsize::new(0));
            let calls_c = preview_calls.clone();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_c = stop.clone();
            // A model that takes no `decode` (`decode_mode` empty) neither says it does nor
            // says how it decoded.
            let (more_owned, stats_owned) = if decode_mode.is_empty() {
                (
                    serde_json::json!({"warm_start": true}),
                    serde_json::json!({"warm_started": true}),
                )
            } else {
                (
                    serde_json::json!({"warm_start": true, "decode": "vae"}),
                    serde_json::json!({"warm_started": true, "decode_mode": decode_mode}),
                )
            };
            let reads_owned: Vec<String> = reads.iter().map(|s| (*s).to_owned()).collect();

            let thread = std::thread::spawn(move || {
                while !stop_c.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let (method, path, body) = read_http_request(&mut stream);
                            if method == "GET" && path == "/v1/models" {
                                let json = serde_json::json!({
                                    "models": [{
                                        "name": "wan-vace",
                                        "reads": reads_owned,
                                        "size": [832, 480],
                                        "rate": 16,
                                        "seconds": 5.0,
                                        "more": more_owned
                                    }]
                                })
                                .to_string();
                                write_http(
                                    &mut stream,
                                    "200 OK",
                                    "application/json",
                                    json.as_bytes(),
                                );
                            } else if let Some(sha) = path.strip_prefix("/v1/files/") {
                                match method.as_str() {
                                    "HEAD" => {
                                        let has = uploaded_c.lock().unwrap().contains_key(sha);
                                        if has {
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
                                        uploaded_c.lock().unwrap().insert(sha.to_owned(), body);
                                        let resp = serde_json::json!({"sha256": sha}).to_string();
                                        write_http(
                                            &mut stream,
                                            "201 Created",
                                            "application/json",
                                            resp.as_bytes(),
                                        );
                                    }
                                    "GET" => {
                                        let data = uploaded_c.lock().unwrap().get(sha).cloned();
                                        if let Some(bytes) = data {
                                            write_http(
                                                &mut stream,
                                                "200 OK",
                                                "application/octet-stream",
                                                &bytes,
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
                                seen_c.lock().unwrap().push(val);
                                calls_c.fetch_add(1, Ordering::SeqCst);
                                let resp = serde_json::json!({
                                    "out": sample_sha,
                                    "elapsed_ms": elapsed_ms,
                                    "stats": stats_owned
                                })
                                .to_string();
                                write_http(
                                    &mut stream,
                                    "200 OK",
                                    "application/json",
                                    resp.as_bytes(),
                                );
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

            Self {
                addr,
                seen,
                uploaded,
                preview_calls,
                stop,
                thread: Some(thread),
            }
        }

        fn configure_generator(&self, dir: &Path) {
            let gen_file = dir.join("generation.json");
            std::fs::write(
                &gen_file,
                serde_json::json!({
                    "providers": {
                        "mock": { "url": format!("http://{}", self.addr) }
                    }
                })
                .to_string(),
            )
            .unwrap();
            kerf_generate::Generator::use_file(&gen_file);
            kerf_generate::give_key("mock", Some("test-token"));
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
            kerf_generate::give_key("mock", None);
        }
    }

    fn proxy_project() -> Project {
        let doc = "kerf 1\n\
            project name=\"NeuralTest\"\n\
            sequence s1 rate=16 size=320x192 audio=48000\n  \
              track V1 video\n    \
                clip car gen=mesh@1 at=0f dur=24f\n      \
                  set kind=car width=0.85 height=0.45 length=1.55 color=#d93829 z=2.4\n";
        kerf_runtime::parse_document(doc).unwrap()
    }

    fn sample_png_bytes(project: &Project, dir: &Path) -> Vec<u8> {
        let png = dir.join("mock_still.png");
        let comp = Compositor::new(
            project,
            kerf_model::Catalog::builtin(),
            &ComposeOptions {
                sequence: Some("s1".to_owned()),
                pass: Pass::Picture,
                captions: false,
                ..ComposeOptions::default()
            },
        )
        .unwrap();
        let frame = comp.frame(Time::ZERO, 1.0);
        kerf_engine::render::still::write_png(&frame, &png).unwrap();
        std::fs::read(&png).unwrap()
    }

    #[test]
    fn neural_preview_sends_guide_to_v1_preview_installs_rendered_and_restores_native() {
        let _guard = TEST_GEN_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let project = proxy_project();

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
            return;
        }
        let srv = MockServer::start(std::fs::read(&sample_mp4).unwrap(), 612.5, "surrogate");
        srv.configure_generator(dir.path());

        let shared = Arc::new(crate::tests_support::shared(dir.path()));
        *shared.model.lock().unwrap() = Some(project);
        let (tx, rx) = crate::wake::outbox(16);

        set(
            &shared,
            &tx,
            NeuralRequest {
                enabled: true,
                decode: Some("surrogate".to_owned()),
                still: Some(false),
                prompt: Some("sunlit sports car".to_owned()),
                reference: None,
                model: None,
                seconds: Some(0.5),
                playhead: None,
                bg_preserve: None,
            },
        );

        let ev1 = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            matches!(ev1, Event::NeuralPreview(ref n) if n.active && !n.still && n.status == NeuralPreviewStatus::Rendering),
            "expected Rendering event, got {ev1:?}"
        );
        let ev2 = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        match ev2 {
            Event::NeuralPreview(n) => {
                assert!(n.active);
                assert!(!n.still);
                assert_eq!(n.status, NeuralPreviewStatus::Ready);
                assert_eq!(n.elapsed_ms, Some(612.5));
                assert!(n.warm_started);
                assert_eq!(n.decode_mode.as_deref(), Some("surrogate"));
                assert_eq!(n.model.as_deref(), Some("wan-vace"));
                assert_eq!(n.prompt.as_deref(), Some("sunlit sports car"));
            }
            other => panic!("expected Ready NeuralPreview event, got {other:?}"),
        }

        let req_val = srv
            .seen
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("/v1/preview called");
        assert!(req_val["guide"].as_str().is_some());
        assert!(
            req_val["first"].is_null(),
            "pure 3D proxy sequence without real media must not pass flat proxy Frame 0 as `first`"
        );
        assert_eq!(req_val["more"]["preview"], "true");
        assert_eq!(req_val["more"]["warm_start"], "true");
        assert_eq!(req_val["more"]["decode"], "surrogate");
        // Asked for speed only in what the model says it takes.
        assert!(req_val["more"].get("steps").is_none(), "{req_val}");

        assert!(matches!(
            *shared.viewer.project.lock().unwrap(),
            Some(MediaProject::Rendered(..))
        ));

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
    }

    #[test]
    fn still_lookdev_sends_png_guide_custom_ref_and_playback_survives_seeks() {
        let _guard = TEST_GEN_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let project = proxy_project();
        let png_bytes = sample_png_bytes(&project, dir.path());

        // Write a project-relative reference image for live lookdev override.
        let ref_rel = "refs/mood.png";
        let ref_abs = dir.path().join(ref_rel);
        std::fs::create_dir_all(ref_abs.parent().unwrap()).unwrap();
        std::fs::write(&ref_abs, &png_bytes).unwrap();

        let srv = MockServer::start(png_bytes, 240.0, "vae");
        srv.configure_generator(dir.path());

        let shared = Arc::new(crate::tests_support::shared(dir.path()));
        *shared.model.lock().unwrap() = Some(project);
        let (tx, rx) = crate::wake::outbox(16);

        set(
            &shared,
            &tx,
            NeuralRequest {
                enabled: true,
                decode: Some("vae".to_owned()),
                still: Some(true),
                prompt: Some("cyberpunk neon Tokyo rain street".to_owned()),
                reference: Some(ref_rel.to_owned()),
                model: None,
                seconds: None,
                playhead: Some(0.5),
                bg_preserve: Some(false),
            },
        );

        let ev1 = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            matches!(ev1, Event::NeuralPreview(ref n) if n.active && n.still && n.status == NeuralPreviewStatus::Rendering),
            "expected still Rendering event, got {ev1:?}"
        );
        let ev2 = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        match ev2 {
            Event::NeuralPreview(n) => {
                assert!(n.active && n.still);
                assert_eq!(n.status, NeuralPreviewStatus::Ready);
                assert_eq!(n.elapsed_ms, Some(240.0));
                assert_eq!(
                    n.prompt.as_deref(),
                    Some("cyberpunk neon Tokyo rain street")
                );
                assert_eq!(n.reference.as_deref(), Some(ref_rel));
            }
            other => panic!("expected still Ready event, got {other:?}"),
        }

        // Verify zero-FFmpeg PNG guide, `seconds: null`, `.png` output, and uploaded reference.
        let req_val = srv
            .seen
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("/v1/preview called");
        assert!(
            req_val["seconds"].is_null(),
            "still lookdev must omit `seconds` so wan_vace runs 1-frame still mode: {req_val}"
        );
        assert!(
            req_val["out"].as_str().is_some_and(|o| o.ends_with(".png")),
            "still lookdev output must be `.png`, got {}",
            req_val["out"]
        );
        let guide_sha = req_val["guide"].as_str().expect("guide sha256");
        let guide_blob = srv
            .uploaded
            .lock()
            .unwrap()
            .get(guide_sha)
            .cloned()
            .expect("guide uploaded");
        assert!(
            guide_blob.starts_with(b"\x89PNG\r\n\x1a\n"),
            "still lookdev guide must be a direct PNG (no ffmpeg)"
        );
        assert_eq!(
            req_val["references"].as_array().map(Vec::len),
            Some(1),
            "custom reference image must be attached"
        );

        // Open the installed rendered still project in a real PlaybackSession and verify it
        // decodes a non-empty frame at t=0.5s and survives repeated seeks without going blank.
        let wrapped = match shared.viewer.project.lock().unwrap().as_ref() {
            Some(MediaProject::Rendered(p, file, None)) => {
                assert!(file.exists());
                p.clone()
            }
            _ => panic!("expected MediaProject::Rendered in viewer slot"),
        };
        let session = PlaybackSession::open(
            wrapped,
            PlaybackConfig::default().with_frame_size(PREVIEW_WIDTH, PREVIEW_HEIGHT),
        )
        .expect("open still playback session");
        let wait_frame = |target: f64| {
            session.handle().seek(target).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                for ev in session.drain_events() {
                    if let PlaybackEvent::Frame(f) = ev
                        && (f.timeline_time - target).abs() < 0.15
                    {
                        return f;
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("no decoded frame arrived at target {target}s after seek");
        };
        let f1 = wait_frame(0.5);
        assert_eq!((f1.width, f1.height), (PREVIEW_WIDTH, PREVIEW_HEIGHT));
        let f2 = wait_frame(1.0);
        assert_eq!((f2.width, f2.height), (PREVIEW_WIDTH, PREVIEW_HEIGHT));
        let f3 = wait_frame(0.1);
        assert_eq!((f3.width, f3.height), (PREVIEW_WIDTH, PREVIEW_HEIGHT));
        drop(session);

        // Clean up temp still preview file.
        set(
            &shared,
            &tx,
            NeuralRequest {
                enabled: false,
                ..NeuralRequest::default()
            },
        );
    }

    #[test]
    fn edit_debounce_coalesces_rapid_refresh_burst_into_one_preview_call() {
        let _guard = TEST_GEN_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let project = proxy_project();
        let png_bytes = sample_png_bytes(&project, dir.path());

        let srv = MockServer::start(png_bytes, 220.0, "vae");
        srv.configure_generator(dir.path());

        let shared = Arc::new(crate::tests_support::shared(dir.path()));
        *shared.model.lock().unwrap() = Some(project);
        let (tx, rx) = crate::wake::outbox(32);

        // Configure Still mode active without firing an initial call yet, then send a burst
        // of 4 rapid edit refreshes 45ms apart (each < 150ms EDIT_DEBOUNCE, but long enough
        // that without debounce each would complete its HTTP call individually).
        {
            let mut cfg = shared.neural.config.lock().unwrap();
            cfg.still = true;
            cfg.decode = "vae".to_owned();
        }
        shared.neural.active.store(true, Ordering::SeqCst);

        for _ in 0..4 {
            refresh_if_active(&shared, &tx);
            std::thread::sleep(Duration::from_millis(45));
        }

        // Wait for the coalesced render to finish.
        let mut saw_ready = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(Event::NeuralPreview(n)) = rx.recv_timeout(Duration::from_millis(50))
                && n.status == NeuralPreviewStatus::Ready
            {
                saw_ready = true;
                break;
            }
        }
        assert!(saw_ready, "debounced neural refresh must emit Ready");
        // Give any stray worker a moment to show up if coalescing were broken.
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(
            srv.preview_calls.load(Ordering::SeqCst),
            1,
            "6 rapid edits within the 150ms debounce window must coalesce into exactly 1 /v1/preview call"
        );

        set(
            &shared,
            &tx,
            NeuralRequest {
                enabled: false,
                ..NeuralRequest::default()
            },
        );
    }

    #[test]
    fn live_neural_viewport_auto_renders_multipass_bundle_when_model_reads_them() {
        let _guard = TEST_GEN_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let project = proxy_project();
        let png_bytes = sample_png_bytes(&project, dir.path());

        let srv = MockServer::start_with_reads(
            png_bytes,
            180.0,
            "vae",
            &[
                "guide",
                "guide_depth",
                "guide_normals",
                "guide_ids",
                "guide_motion",
                "first",
                "ref",
            ],
        );
        srv.configure_generator(dir.path());

        let shared = Arc::new(crate::tests_support::shared(dir.path()));
        *shared.model.lock().unwrap() = Some(project);
        let (tx, rx) = crate::wake::outbox(32);

        set(
            &shared,
            &tx,
            NeuralRequest {
                enabled: true,
                still: Some(true),
                decode: Some("vae".to_owned()),
                ..NeuralRequest::default()
            },
        );

        let mut saw_ready = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(Event::NeuralPreview(n)) = rx.recv_timeout(Duration::from_millis(50))
                && n.status == NeuralPreviewStatus::Ready
            {
                saw_ready = true;
                break;
            }
        }
        assert!(saw_ready, "multipass neural still preview must emit Ready");

        let seen = srv.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let guides = seen[0]["guides"]
            .as_object()
            .expect("multipass guides object");
        assert!(
            guides.contains_key("depth"),
            "missing auto-rendered depth pass: {guides:?}"
        );
        assert!(
            guides.contains_key("normals"),
            "missing auto-rendered normals pass: {guides:?}"
        );
        assert!(
            guides.contains_key("ids"),
            "missing auto-rendered ids pass: {guides:?}"
        );
        assert!(
            !guides.contains_key("motion"),
            "1-frame still mode should omit inter-frame motion pass: {guides:?}"
        );

        // Verify every uploaded auxiliary pass SHA is a valid PNG in the server store.
        let uploaded = srv.uploaded.lock().unwrap();
        for key in ["depth", "normals", "ids"] {
            let sha = guides[key].as_str().unwrap();
            let bytes = uploaded.get(sha).expect("auxiliary pass uploaded");
            assert!(
                bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
                "{key} pass must be PNG"
            );
        }

        set(
            &shared,
            &tx,
            NeuralRequest {
                enabled: false,
                ..NeuralRequest::default()
            },
        );
    }

    #[test]
    fn a_preview_of_a_model_that_takes_no_decode_reports_none() {
        let _guard = TEST_GEN_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let project = proxy_project();
        let png_bytes = sample_png_bytes(&project, dir.path());
        let srv = MockServer::start(png_bytes, 90.0, "");
        srv.configure_generator(dir.path());

        let shared = Arc::new(crate::tests_support::shared(dir.path()));
        *shared.model.lock().unwrap() = Some(project);
        let (tx, rx) = crate::wake::outbox(32);
        set(
            &shared,
            &tx,
            NeuralRequest {
                enabled: true,
                still: Some(true),
                decode: Some("surrogate".to_owned()),
                ..NeuralRequest::default()
            },
        );

        let mut ready = None;
        let deadline = Instant::now() + Duration::from_secs(5);
        while ready.is_none() && Instant::now() < deadline {
            if let Ok(Event::NeuralPreview(n)) = rx.recv_timeout(Duration::from_millis(50))
                && n.status == NeuralPreviewStatus::Ready
            {
                ready = Some(n);
            }
        }
        let ready = ready.expect("the preview must come ready");
        let seen = srv.seen.lock().unwrap();
        assert!(seen[0]["more"].get("decode").is_none(), "{}", seen[0]);
        assert_eq!(
            ready.decode_mode, None,
            "a decode the model was never asked is not how it decoded"
        );
        drop(seen);

        set(
            &shared,
            &tx,
            NeuralRequest {
                enabled: false,
                ..NeuralRequest::default()
            },
        );
    }

    #[test]
    fn live_neural_viewport_uses_single_lossless_kpb_bundle_when_model_reads_it() {
        let _guard = TEST_GEN_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let project = proxy_project();
        let png_bytes = sample_png_bytes(&project, dir.path());

        let srv = MockServer::start_with_reads(
            png_bytes,
            150.0,
            "vae",
            &[
                "guide",
                "guide_bundle",
                "guide_depth",
                "guide_normals",
                "guide_ids",
                "guide_motion",
                "first",
                "ref",
            ],
        );
        srv.configure_generator(dir.path());

        let shared = Arc::new(crate::tests_support::shared(dir.path()));
        *shared.model.lock().unwrap() = Some(project);
        let (tx, rx) = crate::wake::outbox(32);

        set(
            &shared,
            &tx,
            NeuralRequest {
                enabled: true,
                still: Some(true),
                decode: Some("vae".to_owned()),
                ..NeuralRequest::default()
            },
        );

        let mut saw_ready = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(Event::NeuralPreview(n)) = rx.recv_timeout(Duration::from_millis(50))
                && n.status == NeuralPreviewStatus::Ready
            {
                saw_ready = true;
                break;
            }
        }
        assert!(saw_ready, "KPB1 bundle neural preview must emit Ready");

        let seen = srv.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let guides = seen[0]["guides"].as_object().expect("guides object");
        let bundle_sha = guides
            .get("bundle")
            .and_then(|v| v.as_str())
            .expect("must upload single KPB1 bundle when model reads guide_bundle");
        assert!(
            !guides.contains_key("depth") && !guides.contains_key("normals"),
            "should not duplicate individual auxiliary passes when KPB1 bundle is active: {guides:?}"
        );
        let uploaded = srv.uploaded.lock().unwrap();
        let bytes = uploaded.get(bundle_sha).expect("bundle bytes uploaded");
        assert!(
            bytes.starts_with(kerf_engine::render::still::KPB_MAGIC),
            "uploaded bundle must start with KPB1 magic"
        );

        set(
            &shared,
            &tx,
            NeuralRequest {
                enabled: false,
                ..NeuralRequest::default()
            },
        );
    }

    #[test]
    fn viewer_pass_command_switches_live_gbuffer_frames_in_media_worker() {
        let dir = tempfile::tempdir().unwrap();
        let project = proxy_project();
        let shared = Arc::new(crate::tests_support::shared(dir.path()));
        let (tx, rx) = crate::wake::outbox(64);
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();

        let worker_shared = Arc::clone(&shared);
        let worker_tx = tx.clone();
        let handle = std::thread::spawn(move || {
            crate::viewer::media_worker(cmd_rx, worker_tx, worker_shared);
        });

        *shared.viewer.project.lock().unwrap() = Some(MediaProject::Native(project));

        let wait_frame = |shared: &Shared| -> Vec<u8> {
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if let Ok(mut slot) = shared.viewer.frame.lock()
                    && let Some(frame) = slot.take()
                {
                    return frame.pixels.to_vec();
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("timed out waiting for live viewer frame");
        };

        let pic_px = wait_frame(&shared);
        assert!(!pic_px.is_empty());

        // Switch live viewport to Clay, then Normals, then Depth: each must emit Event::ViewerPass
        // and produce distinct live RGBA frame pixels without touching the project document.
        let switch_and_capture = |pass: &str| -> Vec<u8> {
            // Clear stale frame before sending pass command.
            let _ = shared.viewer.frame.lock().map(|mut f| f.take());
            cmd_tx
                .send(crate::Command::ViewerPass {
                    pass: pass.to_owned(),
                })
                .unwrap();
            let mut saw_event = false;
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if let Ok(Event::ViewerPass { pass: got }) =
                    rx.recv_timeout(Duration::from_millis(20))
                    && got == pass
                {
                    saw_event = true;
                    break;
                }
            }
            assert!(saw_event, "expected Event::ViewerPass for `{pass}`");
            // Wait for ViewerReset to clear any pre-switch frame, then grab the new pass frame.
            let mut saw_reset = false;
            let reset_deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < reset_deadline {
                match rx.recv_timeout(Duration::from_millis(20)) {
                    Ok(Event::ViewerReset) => {
                        saw_reset = true;
                        break;
                    }
                    Ok(_) => continue,
                    Err(_) => break,
                }
            }
            assert!(saw_reset, "switching pass `{pass}` must emit ViewerReset");
            wait_frame(&shared)
        };

        let clay_px = switch_and_capture("clay");
        let normals_px = switch_and_capture("normals");
        let depth_px = switch_and_capture("depth");
        assert_ne!(
            clay_px, normals_px,
            "Clay and Normals live frames must differ"
        );
        assert_ne!(clay_px, depth_px, "Clay and Depth live frames must differ");
        assert_ne!(
            normals_px, depth_px,
            "Normals and Depth live frames must differ"
        );

        shared.closed.store(true, Ordering::Relaxed);
        drop(cmd_tx);
        handle.join().unwrap();
    }
}
