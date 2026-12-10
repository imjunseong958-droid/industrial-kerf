//! kerf-mcp as an MCP host runs it: JSON-RPC on stdin and stdout.

use serde_json::Value;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// What kerf-mcp warns of goes to stderr, which the host keeps, at the level it logs at when
/// RUST_LOG says nothing; stdout carries MCP and nothing else. The warning here is of a clip's
/// media that cannot be indexed for the cuts asked about.
#[test]
fn a_warning_goes_to_stderr_and_stdout_carries_only_mcp() {
    let directory = tempfile::TempDir::new().unwrap();
    std::fs::write(directory.path().join("shot.mp4"), "not a video").unwrap();
    // The clip plays the first half of its media: a cut into its sound.
    std::fs::write(
        directory.path().join("project.kerf"),
        "kerf 1
project name=\"Stdio\"
media m1 path=\"shot.mp4\" rate=30 dur=00:00:04:00 video=320x180 audio=1ch@48000
sequence s1 rate=30 size=320x180
  track A1 audio
    clip a1 media=m1 at=00:00:00:00 dur=00:00:02:00
",
    )
    .unwrap();
    let kerfd = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/kerfd");
    #[expect(
        clippy::disallowed_methods,
        reason = "kerf-mcp under test, talked to over its pipes and waited on"
    )]
    let mut mcp = Command::new(env!("CARGO_BIN_EXE_kerf-mcp"))
        .arg("--dir")
        .arg(directory.path())
        .env("KERFD_BIN", &kerfd)
        .env_remove("RUST_LOG")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = mcp.stdin.take().unwrap();
    for message in [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"stdio-test","version":"0"}}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"observe","arguments":{"op":"measure","cuts":true}}}"#,
    ] {
        writeln!(input, "{message}").unwrap();
    }
    // The host is done: kerf-mcp answers what it was asked, and ends.
    drop(input);
    let output = mcp.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("WARN"), "{stderr}");
    assert!(stderr.contains("was not indexed for its cuts"), "{stderr}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    let answers: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|_| panic!("not MCP: {line}")))
        .collect();
    let ids: Vec<&Value> = answers.iter().map(|answer| &answer["id"]).collect();
    assert_eq!(ids, [1, 2], "{stdout}");
    assert!(answers[1]["result"].is_object(), "{stdout}");
}

/// A script the agent runs is started without the provider keys kerf-mcp was given, and with
/// the keychain off for the `kerf` it calls, so a script that prints its environment puts no
/// key in the tool's answer; the rest of its environment it keeps.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "Python looked for, and kerf-mcp under test talked to over its pipes and waited on"
)]
fn a_script_the_agent_runs_is_given_no_provider_key() {
    let python = ["python3", "python"]
        .into_iter()
        .find(|python| Command::new(python).arg("--version").output().is_ok());
    assert!(
        python.is_some(),
        "a script is run with Python 3: install it, as `python3` on the PATH"
    );
    let directory = tempfile::TempDir::new().unwrap();
    std::fs::write(
        directory.path().join("project.kerf"),
        "kerf 1\nproject name=\"Keys\"\nsequence s1 rate=30 size=320x180\n",
    )
    .unwrap();
    let kerfd = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/kerfd");
    let keys = [
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "OPENAI_API_KEY",
        "KERF_GENERATION_KEY",
    ];
    let mut mcp = Command::new(env!("CARGO_BIN_EXE_kerf-mcp"));
    mcp.arg("--dir")
        .arg(directory.path())
        .env("KERFD_BIN", &kerfd)
        .env("KERF_AGENT", directory.path().join("no-agent.json"))
        .env("KERF_AGENT_PERMISSIONS", "auto")
        .env("KERF_AGENT_RUN_SCRIPTS", "true")
        .env("KERF_TEST_PLAIN", "kept")
        .env_remove("KERF_SECRETS");
    for key in keys {
        mcp.env(key, format!("secret-{key}"));
    }
    let mut mcp = mcp
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // What a script that prints its environment would show of these, and every name whose
    // value is one of the keys.
    let script = "import json, os\n\
        said = {name: os.environ.get(name) for name in \
            ['KERF_SECRETS', 'KERF_TEST_PLAIN', 'KERF_ACTING_AS']}\n\
        said['keys'] = sorted(k for k, v in os.environ.items() if v.startswith('secret-'))\n\
        print(json.dumps(said))\n";
    let call = serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "script", "arguments": {"script": script, "name": "environment"}}});
    let mut input = mcp.stdin.take().unwrap();
    for message in [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"stdio-test","version":"0"}}}"#.to_owned(),
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_owned(),
        call.to_string(),
    ] {
        writeln!(input, "{message}").unwrap();
    }
    drop(input);
    let output = mcp.wait_with_output().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let answer: Value = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|answer| answer["id"] == 2)
        .unwrap_or_else(|| panic!("no answer: {stdout}"));
    let text = answer["result"]["content"][0]["text"].as_str().unwrap();
    for key in keys {
        assert!(!text.contains(&format!("secret-{key}")), "{key}: {text}");
    }
    let body: Value = serde_json::from_str(text).unwrap();
    let ran = &body["result"];
    assert_eq!(ran["status"], "ran", "{text}");
    let environment: Value = serde_json::from_str(ran["stdout"].as_str().unwrap().trim())
        .unwrap_or_else(|error| panic!("{error}: {text}"));
    assert_eq!(environment["keys"], serde_json::json!([]), "{environment}");
    assert_eq!(environment["KERF_SECRETS"], "off", "{environment}");
    assert_eq!(environment["KERF_TEST_PLAIN"], "kept", "{environment}");
    assert!(environment["KERF_ACTING_AS"].is_string(), "{environment}");
}
