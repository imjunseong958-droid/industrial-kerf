//! The API as a server is sent and answers it, written once from these types to a file the
//! generation server's own tests read (`services/kerf-gen/tests/contract.json`): one side
//! changed alone fails one test or the other. After a change made on purpose:
//! `KERF_BLESS=1 cargo test -p kerf-generate-api --test contract`, and review the diff.

use kerf_generate_api::{
    path, reads, serves, ApiError, ApiInfo, Created, GenerateRequest, GenerationState, ModelList,
    ModelSpec, Moves, NamedModel, PreviewResponse, Region, Sha256, Signal,
};
use kerf_model::making::Pass;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;

fn sha(digit: char) -> Sha256 {
    Sha256::parse(&digit.to_string().repeat(64)).unwrap()
}

/// A path of the API, with the method it is asked by.
fn asked(method: &str, path: &str) -> Value {
    json!({"method": method, "path": path})
}

/// One of everything a server is sent and answers.
fn samples() -> Value {
    let request = GenerateRequest {
        version: kerf_generate_api::REQUEST_VERSION,
        model: "fake".into(),
        prompt: "a red car on a wet street".into(),
        guide: Some(sha('a')),
        guides: vec![("depth".into(), sha('b'))],
        first: Some(sha('c')),
        last: None,
        references: vec![sha('d')],
        seconds: Some(4.0),
        size: Some([832, 480]),
        seed: Some(7),
        signals: vec![Signal {
            name: "swell".into(),
            rate: 16.0,
            values: vec![0.0, 0.5, 1.0],
        }],
        moves: vec![Moves {
            name: "car".into(),
            rate: 16.0,
            frame: (832, 480),
            places: vec![Some([0.5, 0.5, 0.25, 0.125]), None],
        }],
        regions: vec![Region {
            prompt: "a red car".into(),
            mask: sha('e'),
        }],
        more: BTreeMap::from([("steps".into(), "30".into())]),
        out: "out.mp4".into(),
        from: Some(4.0),
    };
    let spec = ModelSpec::parse(&json!({
        "about": "a shot that follows its guide",
        "size": [832, 480],
        "rate": 16,
        "seconds": 5,
        "reads": ["guide", "first", "ref", "regions"],
        "more": {"steps": 30}
    }))
    .unwrap();
    let states = [
        GenerationState::Queued,
        GenerationState::Running {
            progress: Some(0.5),
            line: Some("step 15 of 30".into()),
        },
        GenerationState::Done {
            out: sha('f'),
            prompt_id: None,
            prompt_meta: None,
        },
        GenerationState::Failed {
            message: "it broke".into(),
        },
        GenerationState::Cancelled,
    ];
    let preview = PreviewResponse {
        out: sha('f'),
        elapsed_ms: 42.5,
        stats: Some(json!({"warm_started": true})),
        prompt_id: None,
        prompt_meta: None,
    };
    json!({
        "request": request,
        "info": ApiInfo {
            api: kerf_generate_api::API_VERSION,
            serves: [serves::PREVIEW, serves::CHECKPOINTS, serves::MEMORY].map(String::from).to_vec(),
        },
        "created": Created { id: "0123abcd".into() },
        "preview": preview,
        "states": states,
        "models": ModelList { models: vec![NamedModel { name: "fake".into(), spec }] },
        "error": ApiError { error: "no such request".into() },
        // What a model can say it reads, in the words a `generate` line hands it by: a guide
        // beside the first is `guide_` and a pass Kerf draws or one of `guides`, which are none.
        "reads": {
            "files": reads::FILES,
            "others": reads::OTHERS,
            "guide": format!("^{}[a-z0-9]+$", reads::GUIDE_PREFIX),
            "passes": Pass::ALL.map(Pass::name),
            "guides": reads::GUIDES,
        },
        // Every path a server answers, and how it is asked: one that answers 404 at `/v1`
        // reads as a server from before the version was asked, so a path it mistypes is no
        // louder than that.
        "paths": [
            asked("GET", path::INFO),
            asked("GET", path::MODELS),
            asked("POST", path::GENERATIONS),
            asked("POST", path::PREVIEW),
            asked("GET", path::CHECKPOINTS),
            asked("GET", path::MEMORY),
        ],
        // The paths that name something, each with a name no server has: it answers that it
        // has no such thing, which is not that it has no such path.
        "paths_named": [
            asked("GET", &path::file(&sha('a'))),
            asked("GET", &path::generation("0123abcd")),
            asked("POST", &path::cancel("0123abcd")),
            asked("GET", &path::checkpoint("main")),
            asked("GET", &path::memory_bank("cast")),
            asked("POST", &path::memory_bank("cast")),
            asked("DELETE", &path::memory_bank("cast")),
        ],
    })
}

/// `samples` as the file `name` beside the server's tests holds them, or written there with
/// `KERF_BLESS=1`.
fn is_the_file_its_tests_read(name: &str, samples: Value) {
    let file = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../services/kerf-gen/tests")
        .join(name);
    let written =
        serde_json::to_string_pretty(&kerf_protocol::canonical_json(&samples)).unwrap() + "\n";
    if std::env::var_os("KERF_BLESS").is_some() {
        std::fs::write(&file, &written).unwrap();
        return;
    }
    let kept = std::fs::read_to_string(&file)
        .unwrap_or_else(|_| panic!("{name} (bless with KERF_BLESS=1)"));
    assert_eq!(
        kept, written,
        "the API changed: bless it with KERF_BLESS=1 and change the server to it"
    );
}

#[test]
fn what_a_server_is_sent_and_answers_is_the_file_its_tests_read() {
    is_the_file_its_tests_read("contract.json", samples());
}

/// Posterior v2 as a render model's server is sent and answers it, and the bytes of a file
/// and of frames Kerf writes, which the server's tests read and write again.
mod posterior_v2 {
    use super::{asked, sha};
    use kerf_generate_api::kpb2::{
        self, Container, CrossTimeHoldout, Data, HoldoutTarget, Kind, Kpb2Manifest,
        PartialExposure, RequestManifest, ResponseManifest, TensorOut,
    };
    use kerf_generate_api::posterior::{
        self, f16_from_f32, merge_diff, path, transport, AudioSource, AudioWindow, Camera,
        Capabilities, Clock, Continuity, Dtype, Intrinsics, Light, LightKind, Lighting, Mode,
        ModelCapabilities, PairedRef, Pose, PosteriorPolicy, SessionClosed, SessionOpen,
        SessionOpened, SlabStored, StreamC, TensorDecl, Twist, VisibleEntity, CATALOG,
    };
    use serde_json::{json, Map, Value};

    fn stream_c(frame: u32, continuity: Continuity) -> StreamC {
        StreamC {
            camera: Camera {
                intrinsics: Intrinsics {
                    fx: 4.5,
                    fy: 4.5,
                    cx: 2.0,
                    cy: 1.0,
                    width: 4,
                    height: 2,
                },
                world_from_camera: Pose {
                    rotation_wxyz: [1.0, 0.0, 0.0, 0.0],
                    translation_m: [0.25 * f64::from(frame), 0.0, -3.0],
                },
                focus_distance_m: Some(3.0),
                f_stop: Some(2.8),
                shutter_s: Some(0.02),
            },
            clock: Clock {
                time_flicks: i64::from(frame) * 29_400_000,
                dt_flicks: 29_400_000,
                speed_ratio: 1.0,
                shot_id: if continuity == Continuity::Cut || frame > 2 {
                    "s2".into()
                } else {
                    "s1".into()
                },
                continuity,
                transition_alpha: None,
            },
            lighting: Lighting {
                lights: vec![Light {
                    kind: LightKind::Directional,
                    radiance: [3.0, 2.5, 2.0],
                    position_m: None,
                    direction: Some([0.0, 1.0, 0.0]),
                    cone_deg: None,
                    size_m: None,
                    inst_id: None,
                }],
                sh: Some([[0.5, 0.5, 0.5]; 9]),
            },
            entities: vec![VisibleEntity {
                inst_id: 7,
                velocity: Twist {
                    angular: [0.0, 0.5, 0.0],
                    linear: [0.25, 0.0, 0.0],
                },
                dirty: frame == 0,
                ref_hash: None,
            }],
            audio_window: Some(AudioWindow {
                start_flicks: i64::from(frame) * 29_400_000,
                duration_flicks: 29_400_000,
                sample_rate: 48_000,
                channels: 2,
                pcm: None,
                features: None,
                sources: vec![AudioSource {
                    inst_id: Some(7),
                    position_m: [0.0, 0.0, 0.0],
                }],
            }),
            paired_refs: vec![PairedRef {
                ref_rgb: sha('1'),
                ref_canonical_xyz: sha('2'),
                ref_mask: None,
                entity_id: Some(7),
                size: [4, 2],
            }],
            policy: PosteriorPolicy {
                mode: Mode::Forward,
                preserve_observed_min_precision: Some(4.0),
                use_metric_nyquist_gating: true,
                structure_switch_ratio: Some(0.5),
                extra: Map::from_iter([("guidance".to_owned(), json!(2.5))]),
            },
            extra: Map::new(),
        }
    }

    fn halves(values: impl IntoIterator<Item = f32>) -> Vec<u8> {
        values
            .into_iter()
            .flat_map(|value| f16_from_f32(value).to_le_bytes())
            .collect()
    }

    /// A training file of two 4×2 frames, frame 1 held out from frame 0.
    fn file() -> (Vec<u8>, Value) {
        let radiance: Vec<f32> = (0..24).map(|i| i as f32 / 8.0).collect();
        let depth: Vec<f32> = (0..16).map(|i| 1.0 + i as f32 / 4.0).collect();
        let ids: Vec<u32> = (0..16).map(|i| if i % 2 == 0 { 7 } else { 0 }).collect();
        let source: Vec<i32> = [vec![-1; 8], vec![0, 0, -1, 0, 0, -1, 0, 0]].concat();
        let mask: Vec<u8> = [vec![255; 8], vec![255, 255, 255, 255, 255, 0, 255, 255]].concat();
        let target: Vec<f32> = (0..48).map(|i| i as f32 / 16.0).collect();
        let radiance_bytes = halves(radiance.iter().copied().chain(radiance.iter().copied()));
        let depth_bytes: Vec<u8> = depth.iter().flat_map(|v| v.to_le_bytes()).collect();
        let id_bytes: Vec<u8> = ids.iter().flat_map(|v| v.to_le_bytes()).collect();
        let source_bytes: Vec<u8> = source.iter().flat_map(|v| v.to_le_bytes()).collect();
        let target_bytes = halves(target.iter().copied());
        let manifest = Kpb2Manifest {
            frames: 2,
            size: [4, 2],
            tensors: Vec::new(),
            stream_c: vec![
                stream_c(0, Continuity::Continuous),
                stream_c(1, Continuity::Continuous),
            ],
            cross_time_holdout: Some(CrossTimeHoldout {
                targets: vec![HoldoutTarget {
                    frame: 1,
                    anchors: vec![0],
                }],
                target_tensor: "target_rgb".into(),
                source_tensor: "obs_source_frame".into(),
                exposure: PartialExposure {
                    method: "patches".into(),
                    keep_ratio: 0.75,
                    seed: 7,
                    mask_tensor: Some("exposure_mask".into()),
                },
            }),
            extra: Map::new(),
        };
        let tensor = |name, dtype, channels, data| TensorOut {
            name,
            dtype,
            shape: [2, 2, 4, channels],
            data: Data::Inline(data),
        };
        let bytes = kpb2::encode(
            Kind::File,
            0,
            Continuity::Continuous,
            kpb2::manifest_object(&manifest).unwrap(),
            &[
                tensor("direct_radiance", Dtype::F16, 3, &radiance_bytes),
                tensor("depth", Dtype::F32, 1, &depth_bytes),
                tensor("entity_id", Dtype::U32, 1, &id_bytes),
                tensor("target_rgb", Dtype::F16, 3, &target_bytes),
                tensor("obs_source_frame", Dtype::I32, 1, &source_bytes),
                tensor("exposure_mask", Dtype::U8, 1, &mask),
            ],
            true,
        )
        .unwrap();
        let report =
            kpb2::verify_cross_time_holdout(&Container::parse(&bytes, Kind::File).unwrap())
                .unwrap();
        let values = json!({
            "direct_radiance": radiance.iter().chain(&radiance).collect::<Vec<_>>(),
            "depth": depth,
            "entity_id": ids,
            "obs_source_frame": source,
            "exposure_mask": mask,
            "target_rgb": target,
            "holdout_report": report,
        });
        (bytes, values)
    }

    /// Three request frames of a session, the second a cut, each Stream C a delta, and a
    /// response frame.
    fn frames() -> (Vec<u8>, Vec<StreamC>, Vec<u8>) {
        let mut body = Vec::new();
        let mut last = Value::Null;
        let mut whole = Vec::new();
        let plate = sha('3');
        for (seq_id, continuity) in [
            (0u64, Continuity::Continuous),
            (1, Continuity::Cut),
            (2, Continuity::Continuous),
        ] {
            let now_c = stream_c(seq_id as u32 + 2, continuity);
            let now = serde_json::to_value(&now_c).unwrap();
            let manifest = RequestManifest {
                stream_c: merge_diff(&last, &now),
                tensors: Vec::new(),
                extra: Map::new(),
            };
            last = now;
            whole.push(now_c);
            let radiance = halves((0..24).map(|i| (i as f32 + seq_id as f32) / 8.0));
            kpb2::write(
                &mut body,
                Kind::Request,
                seq_id,
                continuity,
                kpb2::manifest_object(&manifest).unwrap(),
                &[
                    TensorOut {
                        name: "direct_radiance",
                        dtype: Dtype::F16,
                        shape: [1, 2, 4, 3],
                        data: Data::Inline(&radiance),
                    },
                    TensorOut {
                        name: "footage_rgb",
                        dtype: Dtype::F16,
                        shape: [1, 2, 4, 3],
                        data: Data::Slab(&plate),
                    },
                ],
                false,
            )
            .unwrap();
        }
        let response = ResponseManifest {
            elapsed_ms: 1.5,
            observed_consistency_rms: Some(0.0),
            error: None,
            surface_memory_delta: None,
            tensors: Vec::new(),
            extra: Map::new(),
        };
        let rgb = halves((0..24).map(|i| i as f32 / 4.0));
        let confidence = halves((0..8).map(|i| i as f32 / 8.0));
        let answer = kpb2::encode(
            Kind::Response,
            1,
            Continuity::Continuous,
            kpb2::manifest_object(&response).unwrap(),
            &[
                TensorOut {
                    name: "hdr_linear_rgb",
                    dtype: Dtype::F16,
                    shape: [1, 2, 4, 3],
                    data: Data::Inline(&rgb),
                },
                TensorOut {
                    name: "confidence",
                    dtype: Dtype::F16,
                    shape: [1, 2, 4, 1],
                    data: Data::Inline(&confidence),
                },
            ],
            true,
        )
        .unwrap();
        (body, whole, answer)
    }

    pub fn samples() -> Value {
        let capabilities = Capabilities {
            posterior: posterior::POSTERIOR_VERSION,
            models: vec![ModelCapabilities {
                name: "kerf-reference".into(),
                about: Some("footage over what the engine drew".into()),
                modes: vec![Mode::Forward, Mode::Complete],
                supported_chunk_frames: vec![1, 4, 8],
                supports_two_stage_switch: false,
                max_size: Some([1024, 1024]),
                required: vec!["direct_radiance".into()],
                optional: vec![
                    "footage_rgb".into(),
                    "footage_alpha".into(),
                    "precision".into(),
                    "entity_id".into(),
                ],
                outputs: vec!["hdr_linear_rgb".into(), "confidence".into()],
                extra: Map::from_iter([("state".to_owned(), json!("reference"))]),
            }],
            tensors: CATALOG.iter().map(TensorDecl::from).collect(),
            dtypes: Dtype::ALL.to_vec(),
            transports: vec![
                transport::HTTP_SLAB.into(),
                transport::HTTP_FRAMES.into(),
                transport::HTTP_BUNDLE.into(),
            ],
            output_formats: vec!["kpb2_tensor".into()],
            max_request_bytes: Some(512 << 20),
            extra: Map::new(),
        };
        let (file, values) = file();
        let (request_frames, stream_cs, response_frame) = frames();
        let f16: Vec<Value> = [0.0f32, -0.0, 1.0, 0.1, 65504.0, 1e-7, 70000.0, -2.5]
            .into_iter()
            .map(|value| json!([value, f16_from_f32(value)]))
            .collect();
        json!({
            "posterior": posterior::POSTERIOR_VERSION,
            "version_header": posterior::VERSION_HEADER,
            "provider_protocol": posterior::PROVIDER_PROTOCOL,
            "content_types": {
                "frames": posterior::FRAMES_CONTENT_TYPE,
                "kpb2": posterior::KPB2_CONTENT_TYPE,
            },
            "catalog": CATALOG,
            "dtypes": Dtype::ALL.map(|dtype| json!([dtype, dtype.size()])),
            "continuity": Continuity::ALL.map(|continuity| json!([continuity, continuity.code()])),
            "modes": [Mode::Forward, Mode::Inverse, Mode::Relight, Mode::Harmonize, Mode::Complete, Mode::Compose4d],
            "container": {
                "format_version": kpb2::FORMAT_VERSION,
                "header_len": kpb2::HEADER_LEN,
                "align": kpb2::ALIGN,
                "magic": {
                    "file": String::from_utf8_lossy(&Kind::File.magic()),
                    "request": String::from_utf8_lossy(&Kind::Request.magic()),
                    "response": String::from_utf8_lossy(&Kind::Response.magic()),
                },
            },
            "paths": [
                asked("GET", path::CAPABILITIES),
                asked("POST", path::SESSIONS),
                asked("POST", path::POSTERIOR),
            ],
            "paths_named": [
                asked("HEAD", &path::slab(&sha('a'))),
                asked("GET", &path::slab(&sha('a'))),
                asked("PUT", &path::slab(&sha('a'))),
                asked("POST", &path::stream("0123abcd")),
                asked("DELETE", &path::session("0123abcd")),
            ],
            "capabilities": capabilities,
            "session_open": SessionOpen {
                model: "kerf-reference".into(),
                size: [4, 2],
                chunk_frames: 4,
                prompt: Some("a wet street at night".into()),
                paired_refs: stream_c(0, Continuity::Continuous).paired_refs,
                extra: Map::new(),
            },
            "session_opened": SessionOpened {
                session_id: "0123abcd".into(),
                chunk_frames: 4,
                extra: Map::new(),
            },
            "session_closed": SessionClosed { closed: "0123abcd".into(), frames: 3 },
            "slab_stored": SlabStored { sha256: sha('a') },
            "stream_c": stream_c(0, Continuity::Continuous),
            "f16": f16,
            "kpb2_file": hex::encode(&file),
            "kpb2_file_values": values,
            "request_frames": hex::encode(&request_frames),
            "request_stream_c": stream_cs,
            "response_frame": hex::encode(&response_frame),
        })
    }
}

#[test]
fn what_a_render_model_is_sent_and_answers_is_the_file_its_tests_read() {
    is_the_file_its_tests_read("contract_v2.json", posterior_v2::samples());
}
