//! Scratch: one chat turn on Codex through the bridge, printing its events. Deleted after use.
use kerf_bridge::{Bridge, Command};
use serde_json::json;
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn main() {
    let mut args = std::env::args().skip(1);
    let project = PathBuf::from(args.next().unwrap());
    let kerfd = PathBuf::from(args.next().unwrap());
    let permissions = args.next().unwrap();
    let text = args.next().unwrap();
    let mut bridge = Bridge::open(&project, &kerfd);
    let command: Command = serde_json::from_value(json!({"type": "agent", "text": text,
        "provider": "codex", "permissions": permissions}))
    .unwrap();
    assert!(bridge.send(command));
    let deadline = Instant::now() + Duration::from_secs(120);
    while Instant::now() < deadline {
        match bridge.poll() {
            Some(event) => {
                let event = serde_json::to_value(event).unwrap();
                let kind = event["type"].as_str().unwrap_or_default().to_owned();
                if matches!(kind.as_str(), "agent" | "agent_next" | "error" | "agent_state") {
                    println!("{}", event.to_string().chars().take(300).collect::<String>());
                }
                if kind == "agent_busy" && event["busy"] == false {
                    return;
                }
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    println!("timed out");
}
