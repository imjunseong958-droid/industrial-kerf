//! The API as a server is sent and answers it, written once from these types to a file the
//! generation server's own tests read (`services/kerf-gen/tests/contract.json`): one side
//! changed alone fails one test or the other. After a change made on purpose:
//! `KERF_BLESS=1 cargo test -p kerf-generate-api --test contract`, and review the diff.

use kerf_generate_api::{
    path, reads, serves, ApiError, ApiInfo, Created, GenerateRequest, GenerationState, ModelList, ModelSpec,
    Moves, NamedModel, PreviewResponse, Region, Sha256, Signal,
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

#[test]
fn what_a_server_is_sent_and_answers_is_the_file_its_tests_read() {
    let file = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../services/kerf-gen/tests/contract.json");
    let written =
        serde_json::to_string_pretty(&kerf_protocol::canonical_json(&samples())).unwrap() + "\n";
    if std::env::var_os("KERF_BLESS").is_some() {
        std::fs::write(&file, &written).unwrap();
        return;
    }
    let kept = std::fs::read_to_string(&file).expect("contract.json (bless with KERF_BLESS=1)");
    assert_eq!(
        kept, written,
        "the API changed: bless it with KERF_BLESS=1 and change the server to it"
    );
}
