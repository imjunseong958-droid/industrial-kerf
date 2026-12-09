//! A render model's server, spoken to in Posterior v2 as Kerf speaks to it: found by its
//! protocol in the generation file, refused with a key it did not make, and with its key run
//! through capabilities, slabs, a session with a cut, and a file in batch.

use kerf_generate::posterior::{client, probe, PosteriorClient, ProbeOptions};
use kerf_generate::settings::{Protocol, Settings};
use kerf_generate::Generator;
use kerf_oracle::{OracleContext, PosteriorOracle};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

#[test]
fn a_render_models_server_is_set_up_by_its_protocol() {
    let settings = Settings::parse(
        r#"{"providers": {
            "pod": {"url": "https://a.dev"},
            "live": {"url": "https://b.dev/", "protocol": "posterior-v2"},
            "same": {"url": "https://c.dev", "protocol": "generation-v1"}
        }}"#,
    )
    .unwrap();
    assert_eq!(settings.protocol("pod"), Protocol::Generation);
    assert_eq!(settings.protocol("same"), Protocol::Generation);
    assert_eq!(settings.protocol("live"), Protocol::PosteriorV2);
    assert_eq!(
        settings.posterior_providers().collect::<Vec<_>>(),
        [("live", "https://b.dev")]
    );
    for (written, why) in [
        (
            r#"{"providers": {"live": {"url": "https://b.dev", "protocol": "posterior-v3"}}}"#,
            "this Kerf speaks",
        ),
        (
            r#"{"providers": {"live": {"run": ["a", "{out}"], "protocol": "posterior-v2"}}}"#,
            "a `protocol` is said of a server",
        ),
    ] {
        let said = Settings::parse(written).unwrap_err();
        assert!(
            said.contains("provider `live`") && said.contains(why),
            "{said}"
        );
    }
    // A render model's server is not asked for the generation API's models: a file of one
    // alone has none, and nothing it could not reach.
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("generation.json");
    std::fs::write(
        &file,
        r#"{"providers": {"live": {"url": "http://127.0.0.1:9", "protocol": "posterior-v2"}}}"#,
    )
    .unwrap();
    let generator = Generator::read(&file).unwrap();
    assert!(generator.unreached().is_empty());
    assert_eq!(
        kerf_generate_api::Generator::catalog(&generator)
            .models
            .len(),
        0
    );
}

/// Kerf's generation server, `services/kerf-gen`, on a free port of this machine, with a key it
/// takes; stopped when it is dropped. `None` where there is no Python.
struct Server {
    child: std::process::Child,
    url: String,
    key: String,
}

impl Server {
    #[expect(
        clippy::disallowed_methods,
        reason = "a test starts the server it speaks to, and kills it when it is done with it"
    )]
    fn start(data: &Path) -> Option<Self> {
        use std::io::BufRead;
        let script =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../services/kerf-gen/kerf-gen");
        let python = |words: &[&str]| {
            let mut command = Command::new("python3");
            command.arg(&script).args(words).arg("--data").arg(data);
            command
        };
        let Ok(added) = python(&["key", "add"]).output() else {
            eprintln!("skipping: no python3 to run the generation server");
            return None;
        };
        assert!(added.status.success(), "{added:?}");
        let key = String::from_utf8(added.stdout).unwrap().trim().to_owned();
        let mut child = python(&["serve", "--listen", "127.0.0.1:0", "--model", "fake"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("the server starts");
        let mut first = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut first)
            .unwrap();
        let url = first
            .trim()
            .strip_prefix("listening on ")
            .unwrap_or_else(|| panic!("the server said {first:?}"))
            .to_owned();
        Some(Self { child, url, key })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A server of one session that refuses its `refuse`-th chunk (counting from 1), and keeps the
/// Stream C each frame it took came to, as it applies each merge patch over the last.
fn session_server(refuse: usize) -> (String, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
    use kerf_generate_api::kpb2::{self, Kind, RequestManifest, ResponseManifest};
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let kept = seen.clone();
    std::thread::spawn(move || {
        let mut state = Value::Null;
        let mut chunks = 0;
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut stream = stream;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let path = line.split(' ').nth(1).unwrap_or_default().to_owned();
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    if header.trim().is_empty() {
                        break;
                    }
                    if let Some((name, value)) = header.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let (status, kind, answer) = if path == "/v2/sessions" {
                    (
                        "201 Created",
                        "application/json",
                        br#"{"session_id": "s1", "chunk_frames": 4}"#.to_vec(),
                    )
                } else {
                    chunks += 1;
                    if chunks == refuse {
                        ("503 Busy", "text/plain", b"busy".to_vec())
                    } else {
                        let mut answer = Vec::new();
                        for frame in kpb2::split(&body, Kind::Request).unwrap() {
                            let manifest: RequestManifest = frame.manifest_as().unwrap();
                            kerf_generate_api::posterior::merge_patch(
                                &mut state,
                                &manifest.stream_c,
                            );
                            kept.lock().unwrap().push(state.clone());
                            let made = ResponseManifest {
                                elapsed_ms: 0.0,
                                observed_consistency_rms: None,
                                error: None,
                                surface_memory_delta: None,
                                tensors: Vec::new(),
                                extra: Default::default(),
                            };
                            kpb2::write(
                                &mut answer,
                                Kind::Response,
                                frame.header.seq_id,
                                frame.header.continuity,
                                kpb2::manifest_object(&made).unwrap(),
                                &[],
                                true,
                            )
                            .unwrap();
                        }
                        ("200 OK", "application/x-kerf-posterior-frames", answer)
                    }
                };
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\r\n",
                    answer.len()
                )
                .unwrap();
                stream.write_all(&answer).unwrap();
            }
        }
    });
    (url, seen)
}

/// A frame whose camera stands `x` metres along.
fn frame_at(seq_id: u64, x: f64) -> kerf_generate_api::kpb2::FrameRequest {
    kerf_generate_api::kpb2::FrameRequest {
        seq_id,
        stream_c: serde_json::from_value(serde_json::json!({
            "camera": {
                "intrinsics": {"fx": 2.0, "fy": 2.0, "cx": 2.0, "cy": 1.0, "width": 4, "height": 2},
                "world_from_camera": {"rotation_wxyz": [1.0, 0.0, 0.0, 0.0], "translation_m": [x, 0.0, 0.0]}
            },
            "clock": {
                "time_flicks": seq_id * 29_400_000, "dt_flicks": 29_400_000, "speed_ratio": 1.0,
                "shot_id": "s1", "continuity": "continuous"
            },
            "policy": {"mode": "forward"}
        }))
        .unwrap(),
        tensors: Vec::new(),
    }
}

/// A chunk the server did not take, sent again, reaches it as it was meant: the Stream C it was
/// to carry is not taken as sent already.
#[test]
fn a_chunk_sent_again_after_a_refusal_carries_its_own_camera() {
    let (url, seen) = session_server(2);
    let live = PosteriorClient::new("live", &url, "kg_test");
    let mut session = live
        .open(&kerf_generate_api::posterior::SessionOpen {
            model: "m".into(),
            size: [4, 2],
            chunk_frames: 4,
            prompt: None,
            paired_refs: Vec::new(),
            extra: Default::default(),
        })
        .unwrap();
    session.step(&[frame_at(0, 1.0)]).unwrap();
    assert!(session.step(&[frame_at(1, 2.0)]).is_err());
    session.step(&[frame_at(1, 2.0)]).unwrap();
    let at: Vec<Value> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|stream_c| stream_c["camera"]["world_from_camera"]["translation_m"][0].clone())
        .collect();
    assert_eq!(at, [1.0, 2.0]);
}

#[test]
fn a_render_model_is_spoken_to_with_its_key_through_a_session_and_a_file() {
    let folder = tempfile::tempdir().unwrap();
    let Some(server) = Server::start(&folder.path().join("server")) else {
        return;
    };

    // A key it did not make is refused on every route, with where to set the key, and the
    // key said nowhere.
    let wrong = "kg_not-the-servers-key-0123456789";
    let refused = PosteriorClient::new("live", &server.url, wrong);
    let plate = b"a plate";
    let session = kerf_generate_api::posterior::SessionOpen {
        model: "kerf-reference".into(),
        size: [4, 2],
        chunk_frames: 1,
        prompt: None,
        paired_refs: Vec::new(),
        extra: Default::default(),
    };
    let said = [
        refused.capabilities().map(|_| ()).unwrap_err(),
        refused
            .has_slab(&kerf_generate_api::kpb2::sha256(plate))
            .map(|_| ())
            .unwrap_err(),
        refused.put_slab(plate).map(|_| ()).unwrap_err(),
        refused.open(&session).map(|_| ()).unwrap_err(),
        refused.posterior(b"KPB2", None).map(|_| ()).unwrap_err(),
    ];
    for said in said {
        assert!(
            said.contains("did not take the key: set it in Settings ▸ Generation"),
            "{said}"
        );
        assert!(!said.contains(wrong), "{said}");
    }

    // The provider found by its protocol in the person's file, and its key the one the host
    // gave.
    let file = folder.path().join("generation.json");
    std::fs::write(
        &file,
        format!(
            r#"{{"providers": {{"pod": {{"url": "{0}"}}, "live": {{"url": "{0}", "protocol": "posterior-v2"}}}}}}"#,
            server.url
        ),
    )
    .unwrap();
    Generator::use_file(&file);
    kerf_generate::give_key("live", Some(&server.key));
    let live = client(None).unwrap();
    assert_eq!(live.provider(), "live");
    assert!(client(Some("pod"))
        .unwrap_err()
        .contains("no Posterior v2 server"));
    assert!(!format!("{live:?}").contains(&server.key));

    let oracle: &dyn PosteriorOracle = &live;
    let ctx = OracleContext::default();
    let capabilities = oracle.capabilities(&ctx).unwrap();
    assert_eq!(capabilities.posterior, 2);
    assert!(
        capabilities.disagreements().is_empty(),
        "{:?}",
        capabilities.disagreements()
    );
    let first = oracle.put_slab(plate, &ctx).unwrap();
    let again = oracle.put_slab(plate, &ctx).unwrap();
    assert!(first.sent && !again.sent);
    assert_eq!(live.get_slab(&first.sha256).unwrap(), plate);

    let report = probe(
        &live,
        &ProbeOptions {
            frames: 6,
            cut_at: Some(3),
            ..Default::default()
        },
    )
    .unwrap();
    let report = serde_json::to_value(&report).unwrap();
    assert!(!report.to_string().contains(&server.key));
    assert_eq!(report["slabs"][1]["sent"], false);
    let frames = report["session"]["frames"].as_array().unwrap();
    assert_eq!(frames.len(), 6);
    let flushed: Vec<bool> = frames
        .iter()
        .map(|frame| {
            frame["model_says"]["reference"]["flushed"]
                .as_bool()
                .unwrap()
        })
        .collect();
    assert_eq!(flushed, [false, false, false, true, false, false]);
    let short: Vec<u64> = frames
        .iter()
        .map(|frame| {
            frame["model_says"]["reference"]["short_term_frames"]
                .as_u64()
                .unwrap()
        })
        .collect();
    assert_eq!(short, [1, 2, 3, 1, 2, 3]);
    for frame in frames {
        assert_eq!(frame["observed_pixels_kept"], 32);
        assert_eq!(frame["observed_consistency_rms"], 0.0);
    }
    assert_eq!(report["session"]["closed"]["frames"], 6);
    assert_eq!(report["batch"]["observed_pixels_kept"], 6 * 32);
}
