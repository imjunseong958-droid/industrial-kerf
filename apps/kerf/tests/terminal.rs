//! A project worked on from a terminal, with no editor: `kerf load` takes a
//! `project.kerf` changed by hand, and `kerf proposals`, `kerf accept` and
//! `kerf reject` answer what was proposed. Run against a real kerfd.

use kerf_runtime::{ProposalFreshness, RuntimeClient};
use std::path::{Path, PathBuf};
use std::process::Command;

const DOCUMENT: &str = "kerf 1
project name=\"terminal\"
sequence s1 rate=24 size=320x180 audio=48000
  track V1 video
    clip c1 gen=solid@1 at=0f dur=24f
";

/// The kerfd the workspace built, as `kerf-mcp`'s tests find it.
fn kerfd() -> Option<PathBuf> {
    let kerfd = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/debug")
        .join(format!("kerfd{}", std::env::consts::EXE_SUFFIX));
    if kerfd.is_file() {
        return Some(kerfd);
    }
    eprintln!(
        "skipping: no kerfd at {}; `cargo build -p kerfd` builds it",
        kerfd.display()
    );
    None
}

/// Run `kerf` on the project in `directory`, with no terminal to ask at: what it printed,
/// what it said, and whether it ended well. The models it reads are the project folder's
/// `generation.json`, and none where there is none: never those of whoever runs the tests.
#[expect(
    clippy::disallowed_methods,
    reason = "a test runs the programs it checks, and git or FFmpeg to set itself up, and waits on each"
)]
fn kerf(directory: &Path, kerfd: &Path, words: &[&str]) -> (String, String, bool) {
    let output = Command::new(env!("CARGO_BIN_EXE_kerf"))
        .env("KERF_GENERATION", directory.join("generation.json"))
        .arg("--dir")
        .arg(directory)
        .arg("--kerfd")
        .arg(kerfd)
        .args(words)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("kerf runs");
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        output.status.success(),
    )
}

/// What a program does where a person reads: proposals listed, shown and answered as JSON,
/// and a failure as one last line of stderr whose code says which failure it is.
#[test]
fn a_program_reads_proposals_and_failures_as_json() {
    let Some(kerfd) = kerfd() else {
        return;
    };
    let json = |text: &str| -> serde_json::Value {
        let last = text.trim_end().lines().last().unwrap_or_default();
        serde_json::from_str(last).unwrap_or_else(|error| panic!("{error}: {text}"))
    };

    // No kerfd to start: the code is kerfd's own for that, and it is said to be unreachable.
    let nowhere = tempfile::tempdir().unwrap();
    std::fs::write(nowhere.path().join("project.kerf"), DOCUMENT).unwrap();
    let (_, said, ok) = kerf(
        nowhere.path(),
        &nowhere.path().join("no-kerfd"),
        &["--errors", "json", "proposals"],
    );
    assert!(!ok);
    let error = &json(&said)["error"];
    assert_eq!(error["code"], "RUNTIME_UNAVAILABLE", "{said}");
    assert_eq!(error["unreachable"], true, "{said}");
    assert!(
        error["message"].as_str().unwrap().contains("no-kerfd"),
        "{said}"
    );

    let folder = tempfile::tempdir().unwrap();
    let directory = folder.path();
    std::fs::write(directory.join("project.kerf"), DOCUMENT).unwrap();
    let runtime = RuntimeClient::connect_or_spawn(directory, Some(&kerfd)).unwrap();
    let _held = runtime.hold();
    let run = |words: &[&str]| kerf(directory, &kerfd, words);

    let (listed, said, ok) = run(&["proposals", "--json"]);
    assert!(ok, "{said}");
    assert_eq!(
        json(&listed),
        serde_json::json!({"revision": 0, "proposals": []})
    );
    // A failure that is no refusal of kerfd's: said as a person is told it, under `FAILED`,
    // with nothing on stdout, and as text where JSON was not asked for.
    let (out, said, ok) = run(&["--errors", "json", "accept", "--json"]);
    assert!(!ok);
    assert_eq!(out, "");
    assert_eq!(
        json(&said),
        serde_json::json!({"error": {"code": "FAILED", "message": "no proposal is waiting"}})
    );
    let (_, said, ok) = run(&["accept", "--json"]);
    assert!(!ok);
    assert_eq!(said, "kerf: no proposal is waiting\n");
    // A command line that does not read is a failure too, said the same way.
    let (out, said, ok) = run(&["--errors", "json", "proposals", "--no-such-flag"]);
    assert!(!ok);
    assert_eq!(out, "");
    let unread = &json(&said)["error"];
    assert_eq!(unread["code"], "USAGE", "{said}");
    assert!(
        unread["message"]
            .as_str()
            .unwrap()
            .contains("--no-such-flag"),
        "{said}"
    );
    // A tool's refusal keeps the tool's own code.
    let (_, said, ok) = run(&["--errors", "json", "preset", "show", "not-a-preset.txt"]);
    assert!(!ok);
    assert_eq!(json(&said)["error"]["code"], "INVALID_PRESET", "{said}");

    let staged = runtime
        .stage_script_proposal("one", 0, "set c1 opacity=0.5", None)
        .unwrap();
    let first = staged.proposals[0].proposal_id.clone();
    let (listed, _, ok) = run(&["proposals", "--json"]);
    assert!(ok);
    let listed = json(&listed);
    assert_eq!(listed["proposals"].as_array().unwrap().len(), 1, "{listed}");
    let waiting = &listed["proposals"][0];
    assert_eq!(waiting["proposalId"], first.as_str());
    assert_eq!(waiting["script"], "set c1 opacity=0.5\n");
    assert_eq!(waiting["baseRevision"], 0);
    assert!(
        waiting["documentDiff"]
            .as_str()
            .unwrap()
            .contains("+      set opacity=0.5"),
        "{waiting}"
    );
    let (shown, _, ok) = run(&["proposals", &first, "--json"]);
    assert!(ok);
    assert_eq!(
        json(&shown),
        serde_json::json!({"revision": 0, "proposal": waiting})
    );

    let (rejected, said, ok) = run(&["reject", &first, "--json"]);
    assert!(ok, "{said}");
    assert_eq!(
        json(&rejected),
        serde_json::json!({"rejected": first, "revision": 0})
    );
    let staged = runtime
        .stage_script_proposal("two", 0, "set c1 opacity=0.25", None)
        .unwrap();
    let second = staged.proposals[0].proposal_id.clone();
    // Nobody is asked: a program that says `--json` has said yes.
    let (accepted, said, ok) = run(&["accept", "--json"]);
    assert!(ok, "{said}");
    assert_eq!(
        accepted.lines().count(),
        1,
        "only the answer is printed: {accepted}"
    );
    assert_eq!(
        json(&accepted),
        serde_json::json!({"accepted": second, "revision": 1})
    );
}

#[test]
fn proposals_are_listed_accepted_and_rejected_from_a_terminal() {
    let Some(kerfd) = kerfd() else {
        return;
    };
    let folder = tempfile::tempdir().unwrap();
    let directory = folder.path();
    std::fs::write(directory.join("project.kerf"), DOCUMENT).unwrap();
    let runtime = RuntimeClient::connect_or_spawn(directory, Some(&kerfd)).unwrap();
    let _held = runtime.hold();
    let run = |words: &[&str]| kerf(directory, &kerfd, words);

    let (listed, _, ok) = run(&["proposals"]);
    assert!(ok);
    assert_eq!(listed, "no proposal is waiting\n");
    let (_, said, ok) = run(&["accept", "--yes"]);
    assert!(!ok);
    assert!(said.contains("no proposal is waiting"), "{said}");

    // What an agent's `edit` stages.
    let staged = runtime
        .stage_script_proposal("one", 0, "set c1 opacity=0.5", None)
        .unwrap();
    let first = staged.proposals[0].proposal_id.clone();
    let (listed, _, ok) = run(&["proposals"]);
    assert!(ok);
    assert!(listed.starts_with(&format!("{first}  v1  by ")), "{listed}");
    let (shown, _, ok) = run(&["proposals", &first]);
    assert!(ok);
    assert!(shown.contains("set c1 opacity=0.5"), "{shown}");
    assert!(shown.contains("+      set opacity=0.5"), "{shown}");

    // With nobody at a terminal to say yes, it is shown and left as it was.
    let (shown, said, ok) = run(&["accept"]);
    assert!(!ok);
    assert!(shown.contains("+      set opacity=0.5"), "{shown}");
    assert!(
        said.contains(&format!("not accepted; `kerf accept {first} --yes`")),
        "{said}"
    );
    assert_eq!(runtime.get_state().unwrap().revision, 0);

    let (accepted, said, ok) = run(&["accept", "--yes"]);
    assert!(ok, "{said}");
    assert!(
        accepted.ends_with(&format!("accepted {first} (revision 1)\n")),
        "{accepted}"
    );
    let file = std::fs::read_to_string(directory.join("project.kerf")).unwrap();
    assert!(file.contains("      set opacity=0.5"), "{file}");
    assert_eq!(run(&["proposals"]).0, "no proposal is waiting\n");

    // Two wait: one is named, by its id or the end of it.
    runtime
        .stage_script_proposal("two", 1, "set c1 opacity=0.25", None)
        .unwrap();
    let staged = runtime
        .stage_script_proposal("three", 1, "set c1 scale=0.5", None)
        .unwrap();
    let (newer, older) = (
        staged.proposals[0].proposal_id.clone(),
        staged.proposals[1].proposal_id.clone(),
    );
    let (_, said, ok) = run(&["accept", "--yes"]);
    assert!(!ok);
    assert!(said.contains("2 proposals wait; name one"), "{said}");
    let (rejected, said, ok) = run(&["reject", &older]);
    assert!(ok, "{said}");
    assert_eq!(
        rejected,
        format!("rejected {older}; the project is as it was (revision 1)\n")
    );
    let end = &newer[newer.len() - 4..];
    let (accepted, said, ok) = run(&["accept", end, "--yes"]);
    assert!(ok, "{said}");
    assert!(
        accepted.ends_with(&format!("accepted {newer} (revision 2)\n")),
        "{accepted}"
    );
    let file = std::fs::read_to_string(directory.join("project.kerf")).unwrap();
    assert!(file.contains("scale=0.5"), "{file}");
    assert!(!file.contains("opacity=0.25"), "{file}");
}

#[test]
fn a_proposal_made_before_the_project_changed_is_rejected_from_a_terminal() {
    let Some(kerfd) = kerfd() else {
        return;
    };
    let folder = tempfile::tempdir().unwrap();
    let directory = folder.path();
    std::fs::write(directory.join("project.kerf"), DOCUMENT).unwrap();
    let runtime = RuntimeClient::connect_or_spawn(directory, Some(&kerfd)).unwrap();
    let _held = runtime.hold();

    let staged = runtime
        .stage_script_proposal("stale", 0, "set c1 opacity=0.5", None)
        .unwrap();
    let id = staged.proposals[0].proposal_id.clone();
    runtime
        .apply_script_request("ui", "later", "set c1 scale=0.5", 0)
        .unwrap();
    let before = runtime.get_state().unwrap();
    assert_eq!(before.revision, 1);
    assert_eq!(before.proposals[0].freshness, ProposalFreshness::Stale);

    let (rejected, said, ok) = kerf(directory, &kerfd, &["reject", &id]);
    assert!(ok, "{said}");
    assert_eq!(
        rejected,
        format!("rejected {id}; the project is as it was (revision 1)\n")
    );
    let after = runtime.get_state().unwrap();
    assert_eq!(after.revision, 1);
    assert_eq!(after.document, before.document);
    assert_eq!(after.proposals[0].status.as_str(), "rejected");
}

#[test]
fn a_project_changed_by_hand_is_loaded_before_anything_is_made_from_it() {
    let Some(kerfd) = kerfd() else {
        return;
    };
    let folder = tempfile::tempdir().unwrap();
    let directory = folder.path();
    std::fs::write(directory.join("project.kerf"), DOCUMENT).unwrap();
    let runtime = RuntimeClient::connect_or_spawn(directory, Some(&kerfd)).unwrap();
    let _held = runtime.hold();
    let run = |words: &[&str]| kerf(directory, &kerfd, words);
    runtime
        .stage_script_proposal("one", 0, "set c1 opacity=0.5", None)
        .unwrap();

    let (said, _, ok) = run(&["load"]);
    assert!(ok);
    assert_eq!(
        said,
        "project.kerf is the project as Kerf has it (revision 0); nothing to load\n"
    );

    // A media with a step under it and another clip, written by hand, as an agent with
    // only file tools would; its model is a program that is not there.
    std::fs::write(
        directory.join("generation.json"),
        r#"{"providers": {"absent": {"run": ["no-such-program-of-kerf", "{out}"]}}}"#,
    )
    .unwrap();
    let edited = DOCUMENT.replace(
        "sequence s1",
        "media m1 path=\"shots/a.mp4\" rate=24 dur=24f video=320x180\n  generate model=absent prompt=\"a boat\"\nsequence s1",
    ) + "    clip c2 gen=solid@1 at=24f dur=24f\n";
    std::fs::write(directory.join("project.kerf"), &edited).unwrap();

    // Kerf has the project as it was: nothing is made from it, or answered, until the file
    // is loaded, and that is said before anything runs.
    for words in [
        &["make", "m1", "--yes"][..],
        &["takes", "m1"],
        &["accept", "--yes"],
    ] {
        let (_, said, ok) = run(words);
        assert!(!ok, "{words:?}");
        assert!(
            said.contains("project.kerf was changed outside Kerf")
                && said.contains("`kerf load` takes the file as the project"),
            "{words:?}: {said}"
        );
    }

    // What loading would change is shown, and nothing is loaded with nobody to say yes.
    let (shown, said, ok) = run(&["load"]);
    assert!(!ok);
    assert!(shown.contains("+media m1 path=\"shots/a.mp4\""), "{shown}");
    assert!(shown.contains("+    clip c2 gen=solid@1"), "{shown}");
    assert!(
        shown.contains("and drops the proposal that waits"),
        "{shown}"
    );
    assert!(
        said.contains("not loaded; `kerf load --yes` loads it without asking"),
        "{said}"
    );
    assert_eq!(runtime.get_state().unwrap().revision, 0);

    let (loaded, said, ok) = run(&["load", "--yes"]);
    assert!(ok, "{said}");
    assert!(
        loaded.ends_with("loaded project.kerf (revision 1)\n"),
        "{loaded}"
    );
    let state = runtime.get_state().unwrap();
    assert_eq!(state.projection_status.as_str(), "current");
    assert!(state.document.contains("clip c2"), "{}", state.document);
    assert_eq!(run(&["proposals"]).0, "no proposal is waiting\n");

    // Now the steps are the file's: the making gets as far as its own step.
    let (_, said, ok) = run(&["make", "m1", "--yes"]);
    assert!(!ok);
    assert!(said.contains("could not start"), "{said}");
    assert_eq!(
        run(&["takes", "m1"]).0.trim_end(),
        "m1 has no takes yet; `kerf make m1` makes one"
    );

    // A file that does not read is refused with its line, and Kerf keeps what it has.
    std::fs::write(
        directory.join("project.kerf"),
        format!("{edited}    clip c3 gen=nothing@9 at=48f dur=24f\n"),
    )
    .unwrap();
    let (_, said, ok) = run(&["load", "--yes"]);
    assert!(!ok);
    assert!(said.contains("does not read"), "{said}");
    assert!(said.contains("unknown generator `nothing`"), "{said}");
    assert_eq!(runtime.get_state().unwrap().revision, 1);
}

/// A project written before steps were the document's: its media names a recipe file and
/// has no steps under its line.
const LEGACY: &str = "kerf 1
project name=\"legacy\"
media m1 path=\"shots/open.mp4\" rate=24 dur=24f video=160x90 recipe=\"shots/open.kerfrecipe\"
sequence s1 rate=24 size=160x90 audio=48000
  track V1 video
    clip c1 gen=solid@1 at=0f dur=24f
";

#[test]
fn a_media_whose_steps_are_in_a_recipe_file_is_made_once_they_are_carried() {
    let Some(kerfd) = kerfd() else {
        return;
    };
    let folder = tempfile::tempdir().unwrap();
    let directory = folder.path();
    std::fs::create_dir(directory.join("shots")).unwrap();
    std::fs::write(
        directory.join("shots/open.kerfrecipe"),
        "kerf-recipe 1\nrender s1 {out} size=160x90\n",
    )
    .unwrap();
    std::fs::write(directory.join("project.kerf"), LEGACY).unwrap();
    let runtime = RuntimeClient::connect_or_spawn(directory, Some(&kerfd)).unwrap();
    let _held = runtime.hold();
    let run = |words: &[&str]| kerf(directory, &kerfd, words);

    // Nothing is made from a recipe file: how its steps come into the document is said.
    let (_, said, ok) = run(&["make", "m1", "--yes"]);
    assert!(!ok);
    assert!(
        said.contains("the steps of media `m1` are in the recipe file `shots/open.kerfrecipe`")
            && said.contains("`kerf carry m1`"),
        "{said}"
    );
    assert!(!directory.join("shots/open.takes").exists());
    assert_eq!(runtime.get_state().unwrap().revision, 0);

    // Carried, the steps are under the media's line and its line names no recipe.
    let (carried, said, ok) = run(&["carry", "m1", "--yes"]);
    assert!(ok, "{said}");
    assert!(
        carried.contains("m1, from shots/open.kerfrecipe:"),
        "{carried}"
    );
    assert!(
        carried.contains("  step m1 add render s1 {out} size=160x90\n"),
        "{carried}"
    );
    assert!(carried.contains("carried m1 (revision 1)"), "{carried}");
    let document = runtime.get_state().unwrap().document;
    assert!(
        document.contains("\n  render s1 {out} size=160x90\n"),
        "{document}"
    );
    assert!(!document.contains("recipe="), "{document}");
    // The recipe file is left where it is.
    assert!(directory.join("shots/open.kerfrecipe").is_file());

    // And the media is made from them.
    let (made, said, ok) = run(&["make", "m1", "--yes"]);
    assert!(ok, "{said}");
    assert!(
        made.contains("steps   under `m1` in the document"),
        "{made}"
    );
    assert!(
        directory.join("shots/open.takes/001.mp4").is_file(),
        "{made}"
    );
}

#[test]
fn a_refusal_from_the_compositor_is_said_once() {
    let Some(kerfd) = kerfd() else {
        return;
    };
    let folder = tempfile::tempdir().unwrap();
    let directory = folder.path();
    // A camera draws nothing, so there is no matte of it.
    std::fs::write(
        directory.join("project.kerf"),
        "kerf 1
project name=\"matte\"
media m1 path=\"shots/open.mp4\" rate=24 dur=24f video=160x90
  render s1 {out} size=160x90 matte=cam
sequence s1 rate=24 size=160x90 audio=48000
  track V1 video
    clip c1 gen=solid@1 at=0f dur=24f
  track V2 video
    clip cam gen=camera@1 at=0f dur=24f
",
    )
    .unwrap();
    let runtime = RuntimeClient::connect_or_spawn(directory, Some(&kerfd)).unwrap();
    let _held = runtime.hold();

    let (_, said, ok) = kerf(directory, &kerfd, &["make", "m1", "--yes"]);
    assert!(!ok);
    let refusal = "a matte is of a clip that draws, and the sequence has no such clip `cam`";
    assert_eq!(said.matches(refusal).count(), 1, "{said}");
    assert!(said.ends_with(&format!("kerf: {refusal}\n")), "{said}");
}

/// Windows sets no `HOME`: a person's own skills (`~/.kerf/skills`) are found by their
/// `USERPROFILE` there, as `kerf --skills` lists them.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "a test runs the programs it checks, and git or FFmpeg to set itself up, and waits on each"
)]
fn a_persons_skills_are_found_where_only_the_user_profile_is_set() {
    let home = tempfile::tempdir().unwrap();
    let skill = home.path().join(".kerf/skills/house-style");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: house-style\ndescription: How this house cuts.\n---\n\nCut late.\n",
    )
    .unwrap();
    let project = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_kerf"))
        .env_remove("HOME")
        .env("USERPROFILE", home.path())
        .arg("--dir")
        .arg(project.path())
        .arg("--skills")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("kerf runs");
    let listed = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{output:?}");
    assert!(
        listed.contains("house-style · How this house cuts."),
        "{listed}"
    );
}

/// `kerf <URL>` fetches nothing, and says so, where it once downloaded the URL: it is not
/// taken for a file in the project that does not exist.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "a test runs the programs it checks, and git or FFmpeg to set itself up, and waits on each"
)]
fn a_url_to_import_is_refused_as_one() {
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("project.kerf"), DOCUMENT).unwrap();
    // Its settings are none of whoever runs the tests.
    let output = Command::new(env!("CARGO_BIN_EXE_kerf"))
        .env("HOME", project.path())
        .env("USERPROFILE", project.path())
        .env("KERF_GENERATION", project.path().join("generation.json"))
        .arg("--dir")
        .arg(project.path())
        .arg("https://example.com/a.mp4")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("kerf runs");
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{output:?}");
    assert!(
        said.contains(
            "URLs are not fetched; download https://example.com/a.mp4 first and pass the file's path"
        ),
        "{said}"
    );
}

/// Kerf's generation server, `services/kerf-gen`, serving its test model on a free port of this
/// machine, with a key it takes; stopped when it is dropped. `None` where there is no Python.
struct GenerationServer {
    child: std::process::Child,
    url: String,
    key: String,
}

impl GenerationServer {
    #[expect(
        clippy::disallowed_methods,
        reason = "a test starts the server it speaks to, and kills it when it is done with it"
    )]
    fn start(data: &Path) -> Option<Self> {
        use std::io::BufRead;
        let script =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../services/kerf-gen/kerf-gen");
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

impl Drop for GenerationServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A shot made by a server that speaks the Kerf generation API: the guide Kerf draws is sent
/// to it, its model answers with it, and the take is what it sent back. The key is the one the
/// server took; another is refused, and makes no take. Once the server is gone, its models are
/// still known, as Kerf's cache kept them.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "a test runs the programs it checks, and FFmpeg to read what they made, and waits on each"
)]
fn a_shot_is_made_by_a_generation_server() {
    let Some(kerfd) = kerfd() else {
        return;
    };
    let folder = tempfile::tempdir().unwrap();
    let directory = folder.path();
    let Some(server) = GenerationServer::start(&folder.path().join("server")) else {
        return;
    };
    std::fs::create_dir(directory.join("shots")).unwrap();
    std::fs::write(
        directory.join("project.kerf"),
        "kerf 1
project name=\"generated\"
media m1 path=\"shots/open.mp4\" rate=12 dur=24f video=160x90
  render s1 {guide.mp4} size=160x90 rate=12
  generate model=fake prompt=\"a red field\" guide={guide.mp4} seconds=1
sequence s1 rate=12 size=160x90
  track V1 video
    clip c1 gen=solid@1 at=0f dur=12f
      set color=#ff0000
",
    )
    .unwrap();
    std::fs::write(
        directory.join("generation.json"),
        format!(r#"{{"providers": {{"pod": {{"url": "{}"}}}}}}"#, server.url),
    )
    .unwrap();
    let runtime = RuntimeClient::connect_or_spawn(directory, Some(&kerfd)).unwrap();
    let _held = runtime.hold();
    // The key from the environment alone, and a cache of the test's own: no keychain, and no
    // cache of whoever runs the tests.
    let kerf_make = |key: &str, yes: bool| {
        let output = Command::new(env!("CARGO_BIN_EXE_kerf"))
            .env("KERF_GENERATION", directory.join("generation.json"))
            .env("KERF_GENERATION_KEY", key)
            .env("KERF_GENERATION_CACHE", directory.join("cache"))
            .env("KERF_SECRETS", "off")
            .arg("--dir")
            .arg(directory)
            .arg("--kerfd")
            .arg(&kerfd)
            .args(["make", "m1"])
            .args(yes.then_some("--yes"))
            .stdin(std::process::Stdio::null())
            .output()
            .expect("kerf runs");
        (
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
            output.status.success(),
        )
    };

    let make = |key: &str| kerf_make(key, true);
    let (_, said, ok) = make("kg_not-the-servers-key");
    assert!(!ok);
    assert!(said.contains("did not take the key"), "{said}");
    assert!(!directory.join("shots/open.takes/001.mp4").exists());

    let (shown, said, ok) = make(&server.key);
    assert!(ok, "{shown}\n{said}");
    assert!(
        shown.contains(&format!("{} is handed ", server.url))
            && shown.contains("asks model `fake` for prompt \"a red field\""),
        "{shown}"
    );
    // What the server sent back is the guide Kerf drew, at the model's size: red, not the test
    // picture it makes when it has none.
    let take = directory.join("shots/open.takes/001.mp4");
    let pixel = Command::new(kerf_engine::process::ffmpeg::resolve_ffmpeg_bin())
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(&take)
        .args([
            "-frames:v",
            "1",
            "-vf",
            "scale=1:1",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "-",
        ])
        .output()
        .expect("ffmpeg runs");
    assert!(pixel.status.success(), "{pixel:?}");
    assert!(
        pixel.stdout[0] > 200 && pixel.stdout[1] < 60 && pixel.stdout[2] < 60,
        "{:?}",
        pixel.stdout
    );
    let request =
        std::fs::read_to_string(directory.join("shots/open.takes/001.work/request.json")).unwrap();
    assert!(request.contains("\"model\": \"fake\""), "{request}");

    let key = server.key.clone();
    drop(server);
    let (shown, said, _) = kerf_make(&key, false);
    assert!(
        shown.contains("asks model `fake` for prompt"),
        "{shown}\n{said}"
    );
}

/// `kerf --terminal <media>` with no API key imports the file and ends well, saying no agent
/// session started, so a script can import with no editor and no key. With `-p` there is an
/// instruction no agent carried out, and that fails. The file is named as a shell in another
/// folder names it: a relative path is read from there, not from the project.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "a test runs the programs it checks, and git or FFmpeg to set itself up, and waits on each"
)]
fn a_media_is_imported_from_a_terminal_with_no_api_key() {
    let Some(kerfd) = kerfd() else {
        return;
    };
    let folder = tempfile::tempdir().unwrap();
    let directory = folder.path();
    std::fs::write(directory.join("project.kerf"), DOCUMENT).unwrap();
    // The project keeps its media in `media/`, so the file is copied there.
    std::fs::create_dir(directory.join("media")).unwrap();
    let downloads = tempfile::tempdir().unwrap();
    let shot = downloads.path().join("shot.mp4");
    let made = Command::new(kerf_engine::process::ffmpeg::resolve_ffmpeg_bin())
        .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i"])
        .arg("color=c=gray:s=64x36:r=24:d=1")
        .args(["-c:v", "mpeg4", "-pix_fmt", "yuv420p", "-y"])
        .arg(&shot)
        .output()
        .expect("ffmpeg runs");
    assert!(made.status.success(), "{made:?}");
    let runtime = RuntimeClient::connect_or_spawn(directory, Some(&kerfd)).unwrap();
    let _held = runtime.hold();
    // No key in the environment, and none in the settings of whoever runs the tests.
    let run = |words: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_kerf"))
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .env("HOME", directory)
            .env("USERPROFILE", directory)
            .env("KERF_GENERATION", directory.join("generation.json"))
            .current_dir(downloads.path())
            .arg("--terminal")
            .arg("--dir")
            .arg(directory)
            .arg("--kerfd")
            .arg(&kerfd)
            .args(words)
            .stdin(std::process::Stdio::null())
            .output()
            .expect("kerf runs");
        (
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
            output.status.success(),
        )
    };

    let (imported, said, ok) = run(&["shot.mp4"]);
    assert!(ok, "{said}");
    assert!(imported.starts_with("imported "), "{imported}");
    assert!(imported.contains("shot-"), "{imported}");
    assert!(said.contains("no agent session started"), "{said}");
    let document = runtime.get_state().unwrap().document;
    assert!(document.contains("path=\"media/shot-"), "{document}");

    let (_, said, ok) = run(&["shot.mp4", "-p", "trim the first clip to two seconds"]);
    assert!(!ok);
    assert!(said.contains("kerf: no API key configured"), "{said}");
}

/// A server `.kerf/mcp.json` configures runs as Kerf's sidecars do. A SIGTERM that ends `kerf`
/// while it waits on one ends the server too, and what its launcher started; and what the server
/// started in a session of its own, out of reach of that, does not hold `kerf`'s stderr open.
#[cfg(unix)]
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "a test runs the programs it checks, and git or FFmpeg to set itself up, and waits on each"
)]
fn a_terminated_kerf_ends_the_mcp_servers_it_runs() {
    use std::io::Read;
    use std::os::unix::process::ExitStatusExt;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let Some(kerfd) = kerfd() else {
        return;
    };
    let folder = tempfile::tempdir().unwrap();
    let directory = folder.path();
    std::fs::write(directory.join("project.kerf"), DOCUMENT).unwrap();
    let runtime = RuntimeClient::connect_or_spawn(directory, Some(&kerfd)).unwrap();
    let _held = runtime.hold();
    // A launcher, as npx is, whose server is its child and never answers, and which starts
    // something in a session of its own, holding only its stderr. Each writes its process id.
    let ids = tempfile::tempdir().unwrap();
    let apart = "import os, sys, time\n\
        os.setsid()\n\
        with open(sys.argv[1], 'w') as file: file.write(str(os.getpid()))\n\
        time.sleep(600)";
    let launcher = format!(
        "sleep 600 & echo $! > \"$0/server\"; \
         python3 -c \"{apart}\" \"$0/apart\" </dev/null >/dev/null & \
         echo $$ > \"$0/launcher\"; read line; sleep 600"
    );
    let config = serde_json::json!({"mcpServers": {"stalls": {
        "command": "sh",
        "args": ["-c", launcher, ids.path()],
    }}});
    std::fs::create_dir_all(directory.join(".kerf")).unwrap();
    std::fs::write(directory.join(".kerf/mcp.json"), config.to_string()).unwrap();
    let home = tempfile::tempdir().unwrap();
    /// What is killed as the test ends, however it ends, so that one that fails leaves
    /// nothing running: `kerf` if it still runs, and each process or `-group` named.
    struct Leftovers {
        kerf: std::process::Child,
        named: Vec<String>,
    }
    impl Drop for Leftovers {
        #[expect(
            clippy::disallowed_methods,
            reason = "a test runs the programs it checks, and git or FFmpeg to set itself up, and waits on each"
        )]
        fn drop(&mut self) {
            // Nothing is signalled once it has been waited for.
            let _ = self.kerf.kill();
            let _ = self.kerf.wait();
            for id in &self.named {
                let _ = Command::new("kill").args(["-KILL", "--", id]).status();
            }
        }
    }
    #[expect(
        clippy::disallowed_methods,
        reason = "kerf under test: the test signals it by its process id and waits on it"
    )]
    let kerf = Command::new(env!("CARGO_BIN_EXE_kerf"))
        // No one's own servers, and no timeout while the server is waited on.
        .env("HOME", home.path())
        .env("KERF_MCP_TIMEOUT_MS", "600000")
        .arg("--dir")
        .arg(directory)
        .arg("--kerfd")
        .arg(&kerfd)
        .arg("--mcp")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("kerf runs");
    let mut left_over = Leftovers {
        kerf,
        named: Vec::new(),
    };
    let mut stderr = left_over.kerf.stderr.take().unwrap();
    let id = |name: &str| {
        let started = Instant::now();
        loop {
            let written = std::fs::read_to_string(ids.path().join(name)).unwrap_or_default();
            if let Ok(id) = written.trim().parse::<u32>() {
                return id.to_string();
            }
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "the server's {name} never started"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let launcher = id("launcher");
    // It leads its group, which holds its server.
    left_over.named.push(format!("-{launcher}"));
    let server = id("server");
    let apart = id("apart");
    left_over.named.push(apart.clone());
    // A process left without its parent stays a zombie until something reaps it, which `kill -0`
    // cannot tell from one running. Only `ps` says which.
    let runs = |id: &str| {
        let state = Command::new("ps")
            .args(["-o", "stat=", "-p", id])
            .output()
            .unwrap()
            .stdout;
        let state = String::from_utf8_lossy(&state);
        let state = state.trim();
        !state.is_empty() && !state.starts_with('Z')
    };

    let sent = Command::new("kill")
        .args(["-TERM", &left_over.kerf.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success());
    let ended = left_over.kerf.wait().unwrap();
    // SIGTERM is 15 on every Unix.
    assert_eq!(ended.signal(), Some(15), "{ended:?}");
    let (said, heard) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = stderr.read_to_end(&mut text);
        let _ = said.send(text);
    });
    let closed = heard.recv_timeout(Duration::from_secs(5));
    let started = Instant::now();
    while (runs(&launcher) || runs(&server)) && started.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(20));
    }
    let left = [&launcher, &server].map(|id| runs(id));
    let apart_ran = runs(&apart);
    assert_eq!(
        left,
        [false, false],
        "the launcher {launcher} or its server {server} still runs"
    );
    assert!(
        apart_ran,
        "what left the server's group ended too: nothing held stderr"
    );
    assert!(closed.is_ok(), "kerf's stderr stayed open after it ended");
}

#[expect(
    clippy::disallowed_methods,
    reason = "integration test invokes the built kerf binary directly and waits on it"
)]
fn kerf_direct_in(cwd: Option<&Path>, words: &[&str]) -> (String, String, bool) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kerf"));
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let output = cmd
        .args(words)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("kerf runs");
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        output.status.success(),
    )
}

fn kerf_direct(words: &[&str]) -> (String, String, bool) {
    kerf_direct_in(None, words)
}

/// What a program asks before it relies on a `kerf`: its version and the versions of what
/// it speaks, on one line. The Python package the program carries is of that version and
/// written against that contract, so the two cannot drift apart unnoticed.
#[test]
fn kerf_says_what_it_speaks_and_the_python_package_is_written_against_it() {
    let (stdout, stderr, ok) = kerf_direct(&["contract"]);
    assert!(ok, "kerf contract failed: stderr={stderr} stdout={stdout}");
    assert_eq!(stdout.trim().lines().count(), 1, "{stdout}");
    let said: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(said["kerf"], env!("CARGO_PKG_VERSION"));
    assert_eq!(said["cli"], 1);
    assert_eq!(said["ipc"], 1);
    assert_eq!(said["mcp"], "2024-11-05");
    let schemas: Vec<&str> = said["schemas"]
        .as_array()
        .expect("schemas")
        .iter()
        .map(|schema| schema.as_str().expect("a name"))
        .collect();
    assert_eq!(
        schemas,
        [
            "kerf.world.v2",
            "kerf.world.object.v1",
            "kerf.world.sheet.v1"
        ]
    );

    let package = include_str!("../../../sdk/python/kerf/contract.py");
    let says = |line: String| assert!(package.contains(&line), "contract.py lacks `{line}`");
    says(format!("__version__ = \"{}\"", env!("CARGO_PKG_VERSION")));
    says(format!("CLI_CONTRACT = {}", said["cli"]));
    for schema in schemas {
        says(format!("\"{schema}\""));
    }
    // What the package relies on of this contract's additions, this `kerf` has.
    assert_eq!(
        said["features"],
        serde_json::json!([
            "errors-json",
            "proposals-json",
            "index",
            "world-build",
            "world-observe",
            "picture",
            "world-frames",
            "world-build-sizes",
            "world-cage",
            "scene",
            "worker",
            "view-written",
            "edit-view",
            "scene-png",
            "view-lines",
            "view-pose-keys",
            "look"
        ])
    );
    says("REQUIRES = (\"errors-json\", \"proposals-json\", \"index\", \"world-build\", \"world-observe\", \"picture\", \"world-frames\", \"world-build-sizes\", \"world-cage\", \"scene\", \"worker\", \"view-written\", \"edit-view\", \"scene-png\", \"view-lines\", \"view-pose-keys\", \"look\")".to_owned());
}

#[test]
fn direct_check_and_catalog_work_without_kerfd() {
    let dir = tempfile::tempdir().unwrap();
    let valid = dir.path().join("project.kerf");
    std::fs::write(&valid, DOCUMENT).unwrap();

    // Pass directory directly: should resolve `project.kerf` without kerfd.
    let (stdout, stderr, ok) = kerf_direct(&["check", dir.path().to_str().unwrap()]);
    assert!(ok, "kerf check failed: stderr={stderr} stdout={stdout}");
    let report: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(report["ok"], true);
    assert_eq!(report["sequences"][0]["clips"], 1);

    // A clip's kernel that reads depth gets none: the check says so rather than nothing.
    let depthless = dir.path().join("depthless.kerf");
    std::fs::write(
        &depthless,
        "kerf 1\nproject name=\"d\"\nsequence s1 rate=24 size=320x180 audio=48000\n  track V1 video\n    clip c1 gen=solid@1 at=0f dur=24f\n      fx kernel.fx@1 code=\"vec4(color.rgb * depth(uv), color.a)\"\n",
    )
    .unwrap();
    let (stdout, stderr, ok) = kerf_direct(&["check", depthless.to_str().unwrap()]);
    assert!(ok, "a warning must not fail kerf check: {stderr} {stdout}");
    let report: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert!(
        report["warnings"].as_array().unwrap().iter().any(
            |w| w.as_str().unwrap().contains("`c1`") && w.as_str().unwrap().contains("`depth`")
        ),
        "expected a depth warning: {report}"
    );

    // Invalid document: structured JSON error report and non-zero exit.
    let invalid = dir.path().join("broken.kerf");
    std::fs::write(
        &invalid,
        "kerf 1\nproject name=\"bad\"\nsequence s1 rate=24 size=320x180 audio=48000\n  track V1 video\n    clip c1 gen=solid@1 at=0f dur=24f\n      fx does.not.exist@1\n",
    )
    .unwrap();
    let (stdout, _stderr, ok) = kerf_direct(&["check", invalid.to_str().unwrap()]);
    assert!(!ok, "broken document must fail kerf check");
    let report: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(report["ok"], false);
    assert!(
        !report["errors"].as_array().unwrap().is_empty(),
        "expected structured errors: {report}"
    );

    // Catalog lookup by exact id and by property kind.
    let (stdout, stderr, ok) = kerf_direct(&["catalog", "kernel.fx", "--json"]);
    assert!(ok, "kerf catalog kernel.fx failed: {stderr}");
    let fx: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(fx["id"], "kernel.fx");
    assert!(
        fx["params"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "mix"),
        "expected mix param in kernel.fx: {fx}"
    );

    let (stdout, stderr, ok) = kerf_direct(&["catalog", "--kind", "prop", "--json"]);
    assert!(ok, "kerf catalog --kind prop failed: {stderr}");
    let props: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert!(
        props
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "scale"),
        "expected scale property in catalog"
    );
}

/// A clip's keyed pose numbers are told on each other's frames too: where one has no key of
/// its own and another has, the view says what its curve comes to there and how it eases
/// on from there, a held key its own value and a straight one the way between. A world that
/// counts frames at another rate is told them on its own.
#[test]
fn a_keyed_number_is_told_on_the_frames_of_its_clips_other_keys() {
    let dir = tempfile::tempdir().unwrap();
    let document = "kerf 1\nproject name=\"keys\"\n\n\
sequence s1 rate=30 size=320x180\n  track V1 video\n    \
clip c1 gen=solid@1 at=10f dur=90f\n      \
set x={0f:1:hold 60f:3} y={0f:0 30f:0.5 60f:0} opacity={0f:0 60f:1} \
z={0f:0:ease-in 60f:4} rotation={0f:0 716184000fl:9}\n";
    let (stdout, stderr, ok) = kerf_direct_reading(
        document,
        &[
            "check",
            "-",
            "--view",
            "--dir",
            dir.path().to_str().unwrap(),
        ],
    );
    assert!(ok, "stderr={stderr} stdout={stdout}");
    let report: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    // The sequence's own frames, where no other rate is asked for.
    assert!(report["view"]["sequences"][0].get("poseFps").is_none());
    assert_eq!(
        report["view"]["sequences"][0]["tracks"][0]["clips"][0]["poseKeys"],
        serde_json::json!({
            // A key the number did not have is where its curve was, and a held one holds on.
            "x": [[0, 1.0, "hold"], [30, 1.0, "hold"], [60, 3.0, "linear"]],
            "y": [[0, 0.0, "linear"], [30, 0.5, "linear"], [60, 0.0, "linear"]],
            // A key written a little past a frame is that frame's, and past its last key a
            // number stays.
            "rotation": [[0, 0.0, "linear"], [30, 9.0, "linear"], [60, 9.0, "linear"]],
            // An eased key leaves slowly, a quarter of the way at the half, and its curve is
            // cut there in two that draw it.
            "z": [
                [0, 0.0, "0.3333,0,0.6667,0.3333"],
                [30, 1.0, "0.3334,0.2222,0.6667,0.5555"],
                [60, 4.0, "linear"]
            ],
        })
    );
    // Cut more than once, a curve is still told where it was itself: each value is the
    // written curve's, however many keys the others add to it.
    let (stdout, stderr, ok) = kerf_direct_reading(
        &document.replace("opacity={0f:0 60f:1}", "rotate_x={15f:0 45f:1}"),
        &[
            "check",
            "-",
            "--view",
            "--dir",
            dir.path().to_str().unwrap(),
        ],
    );
    assert!(ok, "stderr={stderr} stdout={stdout}");
    let cut: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    let z: Vec<(i64, f64)> = cut["view"]["sequences"][0]["tracks"][0]["clips"][0]["poseKeys"]["z"]
        .as_array()
        .unwrap()
        .iter()
        .map(|key| (key[0].as_i64().unwrap(), key[1].as_f64().unwrap()))
        .collect();
    assert_eq!(z, [(0, 0.0), (15, 0.25), (30, 1.0), (45, 2.25), (60, 4.0)]);
    // A clip that ends before a key of its pose has one on its last frame too, where the
    // curve is by then: a world keeps an object's keys within its clip.
    let (stdout, stderr, ok) = kerf_direct_reading(
        &document.replace("dur=90f", "dur=45f"),
        &[
            "check",
            "-",
            "--view",
            "--dir",
            dir.path().to_str().unwrap(),
        ],
    );
    assert!(ok, "stderr={stderr} stdout={stdout}");
    let short: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(
        short["view"]["sequences"][0]["tracks"][0]["clips"][0]["poseKeys"]["y"],
        serde_json::json!([
            [0, 0.0, "linear"],
            [30, 0.5, "linear"],
            [44, 0.26666666666666666, "linear"],
            [60, 0.0, "linear"]
        ])
    );
    // On the frames of a world at another rate where it asks: 24 to the second for 30.
    let (stdout, stderr, ok) = kerf_direct_reading(
        document,
        &[
            "check",
            "-",
            "--view",
            "--view-fps",
            "24",
            "--dir",
            dir.path().to_str().unwrap(),
        ],
    );
    assert!(ok, "stderr={stderr} stdout={stdout}");
    let report: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    let sequence = &report["view"]["sequences"][0];
    assert_eq!(sequence["poseFps"], 24.0);
    assert_eq!(
        sequence["tracks"][0]["clips"][0]["poseKeys"]["y"],
        serde_json::json!([[0, 0.0, "linear"], [24, 0.5, "linear"], [48, 0.0, "linear"]])
    );
}

/// `kerf check - --view` reads a document from its input and says what it holds in whole
/// frames of each sequence, however the document writes a time: a timecode from the
/// sequence's origin, flicks, or frames, at a rate written as a fraction.
#[test]
fn a_document_on_the_input_is_read_into_its_view_in_frames() {
    let dir = tempfile::tempdir().unwrap();
    let document = "kerf 1\nproject name=\"view\" retired=old1\n\n\
sequence s1 rate=30000/1001 size=320x180 audio=48000 start=01:00:00:00\n  \
track V1 video\n    \
clip c1 gen=solid@1 at=01:00:01:00 dur=1412611200fl\n      \
set color=#ff0000 opacity={0f:0 706305600fl:1:ease}\n    \
clip c2 gen=solid@1 at=c1.start+60f dur=12f enabled=false\n      \
set color=#00ff00\n";
    let (stdout, stderr, ok) = kerf_direct_reading(
        document,
        &[
            "check",
            "-",
            "--view",
            "--dir",
            dir.path().to_str().unwrap(),
        ],
    );
    assert!(
        ok,
        "kerf check - --view failed: stderr={stderr} stdout={stdout}"
    );
    let report: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(report["ok"], true);
    let view = &report["view"];
    assert_eq!(view["retired"], serde_json::json!(["old1"]));
    let sequence = &view["sequences"][0];
    assert_eq!(sequence["id"], "s1");
    assert_eq!(sequence["rate"], "29.97");
    assert_eq!(
        (&sequence["width"], &sequence["height"]),
        (&320.into(), &180.into())
    );
    let clips = sequence["tracks"][0]["clips"].as_array().unwrap();
    let frames = |clip: &serde_json::Value| {
        (
            clip["startFrame"].as_i64().unwrap(),
            clip["durationFrames"].as_i64().unwrap(),
        )
    };
    assert_eq!(frames(&clips[0]), (30, 60), "{}", clips[0]);
    assert_eq!(frames(&clips[1]), (90, 12), "{}", clips[1]);
    assert_eq!(clips[1]["enabled"], false);
    assert_eq!(clips[0]["props"]["color"], "#ff0000");
    let keys = clips[0]["props"]["opacity"].as_array().unwrap();
    let said: Vec<_> = keys
        .iter()
        .map(|key| {
            (
                key["frame"].as_i64().unwrap(),
                key["value"].as_f64().unwrap(),
                key["interp"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(said, [(0, 0.0, "linear"), (30, 1.0, "ease")]);
    // The keys are there as the document writes them too, for a program that writes it back.
    assert_eq!(
        clips[0]["written"],
        serde_json::json!({"opacity": "{0f:0 706305600fl:1:ease}"})
    );
    assert!(clips[1].get("written").is_none(), "{}", clips[1]);
    // The opacity places nothing, so the clip has no pose keys.
    assert!(clips[0].get("poseKeys").is_none(), "{}", clips[0]);
    // And each line's words as the lexer takes them, a `{…}` group saying nothing, for what
    // the view leaves unsaid of a line.
    let lines = view["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 8, "{}", view["lines"]);
    assert_eq!(
        lines[1],
        serde_json::json!([[null, "project"], ["name", "view"], ["retired", "old1"]])
    );
    assert_eq!(
        lines[5],
        serde_json::json!([[null, "set"], ["color", "#ff0000"], ["opacity", null]])
    );

    // Nothing is written from the input. A document that says what cannot be fails the
    // check and is read all the same, beside why; one that is not written as a document
    // has no view.
    assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
    let (stdout, _stderr, ok) = kerf_direct_reading(
        "kerf 1\nproject name=\"view\"\nsequence s1 rate=24 size=320x180\n  track V1 video\n    clip c1 gen=nothing@1 at=0f dur=1f\n    clip c2 gen=solid@1 at=1f dur=2f\n      set opacity={0f:0   1f:1}  # as written\n",
        &["check", "-", "--view", "--dir", dir.path().to_str().unwrap()],
    );
    assert!(!ok, "a document that says what cannot be fails the check");
    let report: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(report["ok"], false);
    assert_eq!(report["errors"][0]["code"], "fx.unknown", "{report}");
    let clips = report["view"]["sequences"][0]["tracks"][0]["clips"]
        .as_array()
        .unwrap();
    assert_eq!(clips[0]["id"], "c1");
    assert_eq!(
        (&clips[1]["startFrame"], &clips[1]["durationFrames"]),
        (&1.into(), &2.into())
    );
    assert_eq!(clips[1]["written"]["opacity"], "{0f:0   1f:1}");
    // What is under a line that does not read belongs to nothing, not to the line before
    // it; and a media that does not read leaves the sequences as they are.
    let (stdout, _stderr, ok) = kerf_direct_reading(
        "kerf 1\nproject name=\"view\"\nmedia m1 path=\"a.mp4\" rate=24\nsequence s0 rate=none size=1x1\n  track V1 video\n    clip z gen=solid@1 at=0f dur=1f\nsequence s1 rate=24 size=320x180\n  track V1 video\n    clip c1 gen=solid@1 at=0f dur=2f\n      set opacity={0f:0 1f:1}\n    clip c2 gen=solid@1 at=2f\n      set opacity={0f:0.5 1f:0.25}\n  track V9 nothing\n    clip c3 gen=solid@1 at=0f dur=2f\n",
        &["check", "-", "--view", "--dir", dir.path().to_str().unwrap()],
    );
    assert!(!ok);
    let report: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    let sequences = report["view"]["sequences"].as_array().unwrap();
    assert_eq!(sequences.len(), 1, "{report}");
    assert_eq!(sequences[0]["id"], "s1");
    let tracks = sequences[0]["tracks"].as_array().unwrap();
    assert_eq!(tracks.len(), 1, "{report}");
    let clips = tracks[0]["clips"].as_array().unwrap();
    assert_eq!(clips.len(), 1, "{report}");
    assert_eq!(clips[0]["id"], "c1");
    assert_eq!(clips[0]["props"]["opacity"][1]["value"], 1.0);
    assert_eq!(clips[0]["written"]["opacity"], "{0f:0 1f:1}");
    let (stdout, _stderr, ok) = kerf_direct_reading(
        "kerf 1\nproject name=\"view\"\nsequence s1 rate=24 size=320x180\n  track V1 video\n     clip c1 gen=solid@1 at=0f dur=1f\n",
        &["check", "-", "--view", "--dir", dir.path().to_str().unwrap()],
    );
    assert!(
        !ok,
        "a text that is not written as a document fails the check"
    );
    let report: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(report["ok"], false);
    assert!(report.get("view").is_none(), "{report}");
}

#[test]
fn direct_frame_and_render_multipass_work_without_kerfd() {
    let dir = tempfile::tempdir().unwrap();
    let doc = dir.path().join("scene.kerf");
    std::fs::write(
        &doc,
        "kerf 1\nproject name=\"passes\"\nsequence s1 rate=24 size=160x90 audio=48000\n  track V1 video\n    clip c1 gen=solid@1 at=0f dur=6f\n      set color=#33aaee three_d=true rotate_y=28 depth=24 scale=0.5\n",
    )
    .unwrap();

    let mut bytes_by_pass = std::collections::HashMap::new();
    for pass in ["picture", "clay", "depth", "normals"] {
        let out = dir.path().join(format!("{pass}.png"));
        let (stdout, stderr, ok) = kerf_direct(&[
            "frame",
            doc.to_str().unwrap(),
            "--at",
            "0f",
            "--pass",
            pass,
            "--out",
            out.to_str().unwrap(),
        ]);
        assert!(ok, "kerf frame --pass {pass} failed: stderr={stderr}");
        let report: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
        assert_eq!(report["pass"], pass);
        let data = std::fs::read(&out).unwrap();
        assert!(
            data.starts_with(b"\x89PNG\r\n\x1a\n"),
            "{pass} is not a PNG"
        );
        bytes_by_pass.insert(pass, data);
    }
    assert_ne!(
        bytes_by_pass["picture"], bytes_by_pass["normals"],
        "normals pass must differ from picture pass"
    );
    assert_ne!(
        bytes_by_pass["depth"], bytes_by_pass["normals"],
        "depth pass must differ from normals pass"
    );

    // Matte extraction works directly.
    let matte_out = dir.path().join("matte.png");
    let (_stdout, stderr, ok) = kerf_direct(&[
        "frame",
        doc.to_str().unwrap(),
        "--at",
        "0f",
        "--matte",
        "c1",
        "--out",
        matte_out.to_str().unwrap(),
    ]);
    assert!(ok, "kerf frame --matte failed: {stderr}");
    assert!(std::fs::read(&matte_out)
        .unwrap()
        .starts_with(b"\x89PNG\r\n\x1a\n"));

    // Multi-pass direct video render without kerfd (passes are lossless, so not --draft).
    let mov = dir.path().join("depth.mov");
    let (stdout, stderr, ok) = kerf_direct(&[
        "render",
        doc.to_str().unwrap(),
        "--pass",
        "depth",
        "--no-sound",
        "--out",
        mov.to_str().unwrap(),
    ]);
    assert!(ok, "kerf render --pass depth failed: stderr={stderr}");
    let report: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(report["pass"], "depth");
    assert!(std::fs::metadata(&mov).unwrap().len() > 200);
}

/// Run `kerf` with `script` on its stdin, as `kerf edit <doc> --script -` reads one.
#[expect(
    clippy::disallowed_methods,
    reason = "integration test invokes the built kerf binary directly, writes its stdin and waits on it"
)]
fn kerf_direct_reading(script: &str, words: &[&str]) -> (String, String, bool) {
    use std::io::Write as _;
    let mut child = Command::new(env!("CARGO_BIN_EXE_kerf"))
        .args(words)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("kerf runs");
    child
        .stdin
        .take()
        .expect("kerf's stdin")
        .write_all(script.as_bytes())
        .expect("kerf reads its script");
    let output = child.wait_with_output().expect("kerf ends");
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        output.status.success(),
    )
}

/// A `.glb` of a sheet 2 across and 1 up hung on two bones at the middle of its foot: `left`
/// has its left corners and `right` its right ones.
fn write_hung_sheet(path: &Path) {
    let floats =
        |values: &[f32]| -> Vec<u8> { values.iter().flat_map(|v| v.to_le_bytes()).collect() };
    // Corners from the top left round by the top right.
    let places = floats(&[-1.0, 1.0, 0.0, 1.0, 1.0, 0.0, 1.0, 0.0, 0.0, -1.0, 0.0, 0.0]);
    let joints: [u8; 16] = [0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0];
    let weights = floats(&[1.0, 0.0, 0.0, 0.0].repeat(4));
    let indices: Vec<u8> = [0u16, 1, 2, 0, 2, 3]
        .iter()
        .flat_map(|i| i.to_le_bytes())
        .collect();
    let mut binary = Vec::new();
    let mut views = Vec::new();
    for bytes in [&places[..], &joints[..], &weights[..], &indices[..]] {
        views.push(
            serde_json::json!({"buffer": 0, "byteOffset": binary.len(), "byteLength": bytes.len()}),
        );
        binary.extend_from_slice(bytes);
        binary.resize(binary.len().next_multiple_of(4), 0);
    }
    let json = serde_json::json!({
        "asset": {"version": "2.0"},
        "scene": 0,
        "scenes": [{"nodes": [0, 1, 2]}],
        "nodes": [{"mesh": 0, "skin": 0}, {"name": "left"}, {"name": "right"}],
        "skins": [{"joints": [1, 2]}],
        "meshes": [{"primitives": [{
            "attributes": {"POSITION": 0, "JOINTS_0": 1, "WEIGHTS_0": 2},
            "indices": 3,
        }]}],
        "buffers": [{"byteLength": binary.len()}],
        "bufferViews": views,
        "accessors": [
            {"bufferView": 0, "componentType": 5126, "count": 4, "type": "VEC3"},
            {"bufferView": 1, "componentType": 5121, "count": 4, "type": "VEC4"},
            {"bufferView": 2, "componentType": 5126, "count": 4, "type": "VEC4"},
            {"bufferView": 3, "componentType": 5123, "count": 6, "type": "SCALAR"},
        ],
    });
    let mut json = serde_json::to_vec(&json).unwrap();
    json.resize(json.len().next_multiple_of(4), b' ');
    let total = 12 + 8 + json.len() + 8 + binary.len();
    let mut bytes = Vec::with_capacity(total);
    bytes.extend_from_slice(b"glTF");
    bytes.extend_from_slice(&2u32.to_le_bytes());
    bytes.extend_from_slice(&(total as u32).to_le_bytes());
    bytes.extend_from_slice(&(json.len() as u32).to_le_bytes());
    bytes.extend_from_slice(b"JSON");
    bytes.extend_from_slice(&json);
    bytes.extend_from_slice(&(binary.len() as u32).to_le_bytes());
    bytes.extend_from_slice(b"BIN\0");
    bytes.extend_from_slice(&binary);
    std::fs::write(path, bytes).unwrap();
}

#[test]
fn keyframed_handles_set_from_a_terminal_bend_a_mesh_frame_by_frame() {
    let dir = tempfile::tempdir().unwrap();
    write_hung_sheet(&dir.path().join("hung.glb"));
    let doc = dir.path().join("project.kerf");
    let still = "kerf 1\nproject name=\"cage\"\n\nsequence s1 name=\"\" rate=24 size=320x180 audio=48000 start=00:00:00:00\n  track V1 video\n    clip thing gen=mesh@1 at=00:00:00:00 dur=00:00:02:00\n      set height=0.5 file=\"hung.glb\" handles=\"right:0,0,0\"\n";
    std::fs::write(&doc, still).unwrap();
    let doc = doc.to_str().unwrap();
    let frame = |at: &str| {
        let out = dir.path().join(format!("{at}.png"));
        let (stdout, stderr, ok) =
            kerf_direct(&["frame", doc, "--at", at, "--out", out.to_str().unwrap()]);
        assert!(
            ok,
            "kerf frame --at {at} failed: stdout={stdout} stderr={stderr}"
        );
        std::fs::read(&out).unwrap()
    };
    // Held still, the mesh is one picture throughout.
    let rest = frame("0f");
    assert!(rest.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert_eq!(frame("12f"), rest);

    // A key that does not read is refused where it is written, and the file is as it was.
    let (stdout, stderr, ok) = kerf_direct_reading(
        "set thing handles={0f:right:0,0,0 24f:right:0,-0.2}\n",
        &["edit", doc, "--script", "-"],
    );
    assert!(!ok, "a key of two numbers was taken: {stdout}");
    assert!(
        format!("{stdout}{stderr}").contains("should read id:dx,dy,dz"),
        "stdout={stdout} stderr={stderr}"
    );
    assert_eq!(std::fs::read_to_string(doc).unwrap(), still);

    // Keyed, its right side rises and turns over a second, and then stays.
    let keys = "handles={0f:right:0,0,0 24f:right:0,-0.2,0,0,0,40:ease}";
    let (stdout, stderr, ok) = kerf_direct_reading(
        &format!("set thing {keys}\n"),
        &["edit", doc, "--script", "-"],
    );
    assert!(ok, "kerf edit failed: stdout={stdout} stderr={stderr}");
    let report: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(report["ok"], true, "{report}");
    assert_eq!(
        std::fs::read_to_string(doc).unwrap(),
        still.replace("handles=\"right:0,0,0\"", keys)
    );
    let (stdout, stderr, ok) = kerf_direct(&["check", doc]);
    assert!(ok, "kerf check failed: stdout={stdout} stderr={stderr}");
    let report: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(report["ok"], true, "{report}");
    let (start, middle, end) = (frame("0f"), frame("12f"), frame("24f"));
    assert_eq!(start, rest, "the first key leaves the mesh where it was");
    assert!(middle != start && middle != end && end != start);
    assert_eq!(frame("40f"), end, "past the last key the mesh stays");
}

#[test]
fn direct_export_and_missing_glyph_check_work_without_kerfd() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Legacy `kerf synth` subcommand has been removed (3D assets are authored via `sdk/python/kerf`).
    let (_, _, synth_ok) = kerf_direct(&["help", "synth"]);
    assert!(!synth_ok, "removed `kerf synth` subcommand must fail");

    // 2. `kerf check` warns on uncovered glyphs in static titles.
    let doc = dir.path().join("project.kerf");
    std::fs::write(
        &doc,
        "kerf 1\nproject name=\"direct_suite\"\nsequence s1 rate=24 size=320x180 audio=48000\n  track V1 video\n    clip t1 gen=title@1 at=0f dur=24f\n      set text=\"Hello \u{0378}\" size=0.1\n",
    )
    .unwrap();
    let (stdout, stderr, ok) = kerf_direct(&["check", dir.path().to_str().unwrap()]);
    assert!(ok, "kerf check failed: stderr={stderr}");
    let check: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    let warnings = check["warnings"].as_array().unwrap();
    assert!(
        warnings
            .iter()
            .any(|w| w.as_str().is_some_and(|s| s.contains("missing glyphs"))),
        "expected missing-glyph warning in check output: {check}"
    );

    // 3. `kerf export` writes OTIO directly from `project.kerf` without starting `kerfd`.
    let otio_path = dir.path().join("out/timeline.otio");
    let (stdout, stderr, ok) = kerf_direct(&[
        "--dir",
        dir.path().to_str().unwrap(),
        "export",
        otio_path.to_str().unwrap(),
    ]);
    assert!(ok, "kerf export failed without kerfd: stderr={stderr}");
    assert!(stdout.contains("wrote"), "{stdout}");
    assert!(otio_path.is_file());

    // 4. `kerf export <project.kerf> --out <file>` ergonomic form.
    let otio_out = dir.path().join("out/timeline_flag.otio");
    let (stdout, stderr, ok) = kerf_direct(&[
        "export",
        dir.path().join("project.kerf").to_str().unwrap(),
        "--out",
        otio_out.to_str().unwrap(),
    ]);
    assert!(ok, "kerf export --out failed: stderr={stderr}");
    assert!(stdout.contains("wrote"), "{stdout}");
    assert!(otio_out.is_file());

    // 5. `kerf frame --at 0f,6f` tiles contact sheets in a single invocation, and direct
    //    `loudness`/`render --no-cache`/`cache clean` work without kerfd.
    let direct_dir = tempfile::tempdir().unwrap();
    let wav_path = direct_dir.path().join("media/tone.wav");
    std::fs::create_dir_all(wav_path.parent().unwrap()).unwrap();
    // Write a tiny valid 0.5s 48kHz mono PCM WAV so `kerf loudness` works via relative path.
    let samples = 24_000u32;
    let data_bytes = samples * 2;
    let mut wav = Vec::with_capacity(44 + data_bytes as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // 1 ch
    wav.extend_from_slice(&48_000u32.to_le_bytes());
    wav.extend_from_slice(&(48_000u32 * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());
    for i in 0..samples {
        let s = ((i as f64 * 440.0 * std::f64::consts::TAU / 48_000.0).sin() * 4000.0) as i16;
        wav.extend_from_slice(&s.to_le_bytes());
    }
    std::fs::write(&wav_path, &wav).unwrap();
    let unified_doc = concat!(
        "kerf 1\nproject name=\"unified\"\n",
        "media bgm path=\"media/tone.wav\" rate=24 dur=12f audio=1ch@48000\n",
        "sequence s1 rate=24 size=160x160 audio=48000\n",
        "  track V1 video\n",
        "    clip bg gen=shape@1 at=0f dur=12f\n",
        "      set kind=rect width=1 height=1 fill=#ffd4e8 fill_2=#ff5ca8 fill_kind=dots fill_cell=0.16 fill_line=0.045\n",
        "  track V2 video\n",
        "    clip prop gen=mesh@1 at=0f dur=12f\n",
        "      set kind=box color=#f4d0e0 height=0.6 z=1.4 three_d=true cel_bands=3 ink=0.01\n",
        "  track A1 audio\n",
        "    clip music media=bgm src=0f at=0f dur=12f\n",
    );
    std::fs::write(direct_dir.path().join("project.kerf"), unified_doc).unwrap();

    // Multi-timestamp contact sheet (`--at 0f,6f`).
    let sheet_png = direct_dir.path().join("out/sheet.png");
    let (stdout, stderr, ok) = kerf_direct(&[
        "frame",
        direct_dir.path().join("project.kerf").to_str().unwrap(),
        "--at",
        "0f,6f",
        "--out",
        sheet_png.to_str().unwrap(),
    ]);
    assert!(ok, "kerf frame --at 0f,6f failed: stderr={stderr}");
    let sheet_info: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(sheet_info["sheet_count"], 2);
    assert_eq!(sheet_info["cols"], 2);
    assert_eq!(sheet_info["rows"], 1);
    assert!(sheet_png.is_file());

    // Relative-path `kerf loudness` regression check (running from parent dir with relative path).
    let rel_project = format!(
        "{}/project.kerf",
        direct_dir.path().file_name().unwrap().to_str().unwrap()
    );
    let (stdout, stderr, ok) = kerf_direct_in(
        Some(direct_dir.path().parent().unwrap()),
        &["loudness", &rel_project],
    );
    assert!(ok, "relative-path `kerf loudness` failed: stderr={stderr}");
    let loud_json: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("valid loudness JSON");
    assert!(loud_json["integrated"].is_number(), "{loud_json}");

    // `kerf index` reads a media file with no project: a tone with no picture has its length,
    // no cuts, and no flashes to look for; a file that is not there is said by its code.
    let (stdout, stderr, ok) = kerf_direct_in(
        Some(direct_dir.path()),
        &[
            "--dir",
            ".",
            "index",
            "media/tone.wav",
            "--flash-luma",
            "200",
        ],
    );
    assert!(ok, "`kerf index` failed: stderr={stderr}");
    let index: serde_json::Value = serde_json::from_str(stdout.trim()).expect("one line of JSON");
    assert_eq!(index["duration"], 0.5, "{index}");
    assert_eq!(index["cuts"], serde_json::json!([]), "{index}");
    assert_eq!(index["flashes"], serde_json::json!([]), "{index}");
    assert_eq!(index["rate"], serde_json::Value::Null, "{index}");
    for list in ["pauses", "peaks", "onsets", "beats", "kicks", "snares"] {
        assert!(index[list].is_array(), "{list}: {index}");
    }
    let (_, stderr, ok) = kerf_direct_in(
        Some(direct_dir.path()),
        &["--errors", "json", "index", "media/none.wav"],
    );
    assert!(!ok);
    assert!(stderr.contains("\"code\":\"MEDIA_NOT_FOUND\""), "{stderr}");

    // `kerf render --no-cache --no-sound` and `kerf cache clean`.
    let out_mp4 = direct_dir.path().join("out/no_cache.mp4");
    let (stdout, stderr, ok) = kerf_direct(&[
        "render",
        direct_dir.path().join("project.kerf").to_str().unwrap(),
        "--no-cache",
        "--no-sound",
        "--out",
        out_mp4.to_str().unwrap(),
    ]);
    assert!(ok, "kerf render --no-cache failed: stderr={stderr}");
    assert!(stdout.contains("no_cache.mp4"), "{stdout}");
    assert!(out_mp4.is_file());

    let (stdout, stderr, ok) = kerf_direct(&["cache", "clean"]);
    assert!(ok, "kerf cache clean failed: stderr={stderr}");
    let cache_json: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert!(cache_json["removed_files"].is_number(), "{cache_json}");
}

#[test]
fn agentic_dsl_inspect_framing_auto_handles_and_edit_macros() {
    let dir = tempfile::tempdir().unwrap();
    let doc_path = dir.path().join("project.kerf");

    // 1. Semantic pattern lint + `kerf check --fix` automatically resolves occluded dots.
    let doc_v1 = concat!(
        "kerf 1\nproject name=\"agent_e2e\"\n",
        "sequence s_char rate=24 size=320x180 audio=48000\n",
        "  track V1 video\n",
        "    clip bg gen=shape@1 at=0f dur=24f\n",
        "      set kind=rect width=2 height=1 fill=#ffd4e8 fill_2=#ff5ca8 fill_kind=dots fill_cell=0.16 fill_line=0.15\n",
        "  track V2 video\n",
        "    clip actor gen=mesh@1 at=0f dur=24f\n",
        "      set kind=human height=1.62 y=0.44 z=0.35 three_d=true cel_bands=3 ink=0.008\n",
        "  track V3 video\n",
        "    clip cam gen=camera@1 at=0f dur=24f\n",
        "      set fov=39\n",
        "  track V4 video\n",
        "    clip sub gen=title@1 at=0f dur=24f\n",
        "      set text=\"Hello!\" y=0.0 size=0.12 color=#ffffff\n",
        "sequence s_next rate=24 size=320x180 audio=48000\n",
        "  track V1 video\n",
        "    clip bg2 gen=shape@1 at=0f dur=24f\n",
        "      set kind=rect width=2 height=1 fill=#203050\n",
        "sequence main rate=24 size=320x180 audio=48000\n",
        "  track V1 video\n",
        "    clip sc1 seq=s_char src=0f at=0f dur=24f\n",
        "    clip sc2 seq=s_next src=0f at=24f dur=24f\n",
        "    transition t1 from=sc1 to=sc2 fx=kernel.transition@1 dur=6f align=center\n",
    );
    std::fs::write(&doc_path, doc_v1).unwrap();

    // Procedural nested sequences allow `transition dur=6f align=center` with `src=0f` (zero handle math!),
    // while `kerf check --fix` catches and auto-fixes `pattern.occluded` on `bg`.
    let (stdout, stderr, ok) = kerf_direct(&["check", doc_path.to_str().unwrap(), "--fix"]);
    assert!(
        ok,
        "kerf check --fix failed: stdout={stdout} stderr={stderr}"
    );
    let chk: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(chk["ok"], true);
    assert_eq!(chk["applied_fixes"].as_array().unwrap().len(), 1, "{chk}");

    // 2. `kerf inspect --at 12f` catches blind-framing overlap/clipping on `s_char` BEFORE Toric framing.
    let (stdout, stderr, ok) = kerf_direct(&[
        "inspect",
        doc_path.to_str().unwrap(),
        "--sequence",
        "s_char",
        "--at",
        "12f",
    ]);
    assert!(ok, "kerf inspect failed: stderr={stderr}");
    let insp_before: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert!(
        !insp_before["issues"].as_array().unwrap().is_empty(),
        "blind framing should flag clipping or overlap: {insp_before}"
    );

    // 3. Apply `kerf edit` with Toric `framing=full headroom=0.10` + `pills` macro + `for` loop.
    let script_path = dir.path().join("fix.kerfscript");
    std::fs::write(
        &script_path,
        concat!(
            "use s_char\n",
            "set cam look_at=\"actor\" framing=full headroom=0.10 frame_x=-0.12\n",
            "delete sub\n",
            "track add V5 video name=\"PillTxt\"\n",
            "pills on=V4,V5 prefix=cap y=0.38 bg=#181828 color=#ffffff size=0.048\n",
            "  0f..12f \"Line one\"\n",
            "  12f..24f \"Line two\"\n",
            "end\n",
        ),
    )
    .unwrap();
    let (stdout, stderr, ok) = kerf_direct(&[
        "edit",
        doc_path.to_str().unwrap(),
        "--script",
        script_path.to_str().unwrap(),
    ]);
    assert!(ok, "kerf edit failed: stdout={stdout} stderr={stderr}");
    let edit_res: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(edit_res["ok"], true);

    // Re-inspect after Toric framing + pills: head clipping and face collision must be gone!
    let (stdout, stderr, ok) = kerf_direct(&[
        "inspect",
        doc_path.to_str().unwrap(),
        "--sequence",
        "s_char",
        "--at",
        "6f",
    ]);
    assert!(ok, "kerf inspect after edit failed: stderr={stderr}");
    let insp_after: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    let bad: Vec<&serde_json::Value> = insp_after["issues"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["kind"] == "head_clipped" || i["kind"] == "text_overlaps_face")
        .collect();
    assert!(
        bad.is_empty(),
        "expected clean framing after Toric framing + pills, got: {insp_after}"
    );

    // Render transition midpoint (`24f` on `main`) to verify procedural sequence auto-handles draw cleanly.
    let trans_png = dir.path().join("out/transition_mid.png");
    let (_, stderr, ok) = kerf_direct(&[
        "frame",
        doc_path.to_str().unwrap(),
        "--sequence",
        "main",
        "--at",
        "24f",
        "--out",
        trans_png.to_str().unwrap(),
    ]);
    assert!(ok, "transition render failed: stderr={stderr}");
    assert!(trans_png.is_file());

    // 4. On-demand discovery: `kerf catalog --kind macro --json` works and removed `--kind pose` is rejected.
    let (_, _, pose_ok) = kerf_direct(&["catalog", "--kind", "pose", "--json"]);
    assert!(!pose_ok, "removed `catalog --kind pose` must be rejected");

    let (stdout, stderr, ok) = kerf_direct(&["catalog", "--kind", "macro", "--json"]);
    assert!(ok, "kerf catalog --kind macro failed: stderr={stderr}");
    let macro_cat: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(macro_cat.as_array().unwrap().len(), 4);

    // 5. Idempotent Lens re-execution of `pills` with the SAME prefix (`cap`) succeeds cleanly!
    std::fs::write(
        &script_path,
        concat!(
            "use s_char\n",
            "pills on=V4,V5 prefix=cap y=0.35 bg=#241838 color=#ffe066 size=0.050\n",
            "  0f..12f \"Updated line one\"\n",
            "  12f..24f \"Updated line two\"\n",
            "end\n",
        ),
    )
    .unwrap();
    let (stdout, stderr, ok) = kerf_direct(&[
        "edit",
        doc_path.to_str().unwrap(),
        "--script",
        script_path.to_str().unwrap(),
    ]);
    assert!(
        ok,
        "idempotent pills upsert failed: stdout={stdout} stderr={stderr}"
    );

    // 6. `shape.pillarbox` lint, procedural subsequence auto-extend beyond nominal duration,
    //    `--at <sec>s` parsing, and nested-sequence `mesh` propagation in `kerf inspect`.
    let w3_doc = dir.path().join("wave3.kerf");
    std::fs::write(
        &w3_doc,
        concat!(
            "kerf 1\n",
            "project name=\"Wave3Verify\"\n",
            "sequence s_shot rate=24 size=640x360\n",
            "  track V1 video\n",
            "    clip bg gen=shape@1 at=0f dur=24f\n",
            "      set kind=rect width=1.0 height=1.0 fill=#181c28\n",
            "  track V2 video\n",
            "    clip hero gen=mesh@1 at=0f dur=24f\n",
            "      set kind=human height=1.76 x=0 y=0 z=2.0\n",
            "  track V3 video\n",
            "    clip cam gen=camera@1 at=0f dur=24f\n",
            "      set look_at=hero framing=full headroom=0.08 avoid=bottom\n",
            "sequence main rate=24 size=640x360\n",
            "  track V1 video\n",
            "    clip nested seq=s_shot src=0f at=0f dur=48f\n",
            "  track V2 video\n",
            "    clip sub_txt gen=title@1 at=0f dur=48f\n",
            "      set text=\"WAVE 3\" y=0.41 size=0.055\n",
        ),
    )
    .unwrap();
    let (stdout, stderr, ok) = kerf_direct(&["check", w3_doc.to_str().unwrap()]);
    assert!(
        ok,
        "wave3 procedural auto-extend check failed: stdout={stdout} stderr={stderr}"
    );
    assert!(
        stdout.contains("shape.pillarbox"),
        "expected shape.pillarbox warning on 16:9 width=1.0 bg: {stdout}"
    );
    let (stdout, stderr, ok) = kerf_direct(&[
        "inspect",
        w3_doc.to_str().unwrap(),
        "--sequence",
        "main",
        "--at",
        "0.5s",
    ]);
    assert!(ok, "wave3 inspect --at 0.5s failed: stderr={stderr}");
    let w3_insp: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert!(
        w3_insp["clips"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["role"] == "mesh" && c["clip"] == "nested/hero"),
        "expected nested 3D mesh propagation in `inspect main`: {w3_insp}"
    );
    let w3_png = dir.path().join("wave3_frame.png");
    let (_stdout, stderr, ok) = kerf_direct(&[
        "frame",
        w3_doc.to_str().unwrap(),
        "--sequence",
        "main",
        "--at",
        "0.5s",
        "--out",
        w3_png.to_str().unwrap(),
    ]);
    assert!(ok, "wave3 frame --at 0.5s failed: stderr={stderr}");
    assert!(w3_png.is_file());
}

#[test]
fn kerf_run_executes_python_sdk_pbr_scene_and_video_relief_mold() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("build_scene.py");
    let out_png = dir.path().join("rendered.png");
    let mold_glb = dir.path().join("mold.glb");
    std::fs::write(
        &script,
        r##"import json, os, sys
import kerf

out_png = sys.argv[1]
mold_glb = sys.argv[2]
proj_dir = sys.argv[3]

try:
    import numpy as np
    from PIL import Image  # noqa: F401
    has_vision_deps = True
except ImportError:
    has_vision_deps = False

# 1. Build procedural PBR .glb (pure Python stdlib + optional procedural wood texture).
scene = kerf.Scene3D("demo")
floor_tex = kerf.tex_wood(128, 128, planks=6) if has_vision_deps else None
floor_mat = kerf.Material(color="#c99254" if floor_tex is None else "#ffffff", roughness=0.32, metallic=0.0, texture=floor_tex)
chrome = kerf.Material(color="#d8e4f0", roughness=0.12, metallic=0.95)
neon = kerf.Material(color="#101018", roughness=0.5, emissive="#00f0ff", emissive_strength=2.0)
scene.plane(width=3.0, depth=3.0, pos=(0.0, -0.5, 0.0), mat=floor_mat, name="floor")
scene.sphere(radius=0.35, pos=(0.0, -0.15, 0.0), mat=chrome, name="ball")
scene.beveled_box(size=(1.6, 0.08, 0.08), bevel=0.015, pos=(0.0, 0.55, -0.4), mat=neon, name="bar")
glb_path = scene.save(os.path.join(proj_dir, "scene.glb"))

# 2. When numpy+PIL are available, also test 1:1 textured 3D relief molding via exact EDT.
mold_tris = 0
if has_vision_deps:
    h, w = 64, 64
    frame = np.zeros((h, w, 3), dtype=np.uint8)
    yy, xx = np.ogrid[:h, :w]
    mask = (xx - 32) ** 2 + (yy - 32) ** 2 <= 22 ** 2
    frame[mask] = [230, 80, 120]
    mold_info = kerf.mold_frame_to_glb(frame, mold_glb, mask=mask, grid_w=16, grid_h=16, unlit=True)
    mold_tris = mold_info["triangles"]
    assert mold_tris > 20

# 3. Compile canonical .kerf project (including transition & light rig), check, and render.
proj = kerf.Project("PySdkTest", dir=proj_dir, rate=24, size=(320, 180))
seq = proj.sequence("main")
bg1 = seq.shape("bg1", width=2.2, height=1.1, fill="#161b2a", track="V1", at="0f", dur="12f")
bg2 = seq.shape("bg2", width=2.2, height=1.1, fill="#1e2438", track="V1", at="12f", dur="12f")
seq.transition(bg1, bg2, fx="kernel.transition@1", dur="6f")
hero = seq.mesh("hero", file=glb_path, height=1.2, z=1.4, track="V2", dur="24f")
if has_vision_deps:
    seq.mesh("mold", file=mold_glb, height=0.5, x=0.35, z=1.0, track="V3", dur="24f")
seq.camera("cam", look_at=hero, framing="full", headroom=0.10, fov=40, dur="24f")
seq.light_rig("studio", dur="24f")
chk = proj.check()
assert chk["ok"] is True, chk
proj.frame(out_png, at="0f")
print(json.dumps({"ok": True, "has_vision_deps": has_vision_deps, "mold_tris": mold_tris}))
"##,
    )
    .unwrap();

    let (stdout, stderr, ok) = kerf_direct(&[
        "run",
        script.to_str().unwrap(),
        "--",
        out_png.to_str().unwrap(),
        mold_glb.to_str().unwrap(),
        dir.path().to_str().unwrap(),
    ]);
    assert!(ok, "kerf run failed: stdout={stdout} stderr={stderr}");
    assert!(out_png.is_file(), "expected rendered PNG at {out_png:?}");
    let res: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(res["ok"], true);
    if res["has_vision_deps"] == true {
        assert!(mold_glb.is_file(), "expected mold GLB at {mold_glb:?}");
    }
}

#[test]
fn kerf_world_bake_and_sheet_cli_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let w = 24u32;
    let h = 24u32;
    // Build a 1x1 quad spanning the full unit frame at resting camera depth (z = 0 -> ahead = f_rest).
    let f_rest = 0.5 / (20.0f64.to_radians()).tan();
    let positions = vec![
        [-0.5, -0.5, 0.0],
        [0.5, -0.5, 0.0],
        [-0.5, 0.5, 0.0],
        [0.5, 0.5, 0.0],
    ];
    let uvs = vec![[0.0f32, 0.0], [1.0, 0.0], [0.0, 1.0], [1.0, 1.0]];
    let triangles = vec![[0u32, 2, 3], [0, 3, 1]];

    // Two observations: frame 0 masks out left half (filled with magenta), frame 1 masks out right half (cyan).
    let mut f0 = vec![0u8; (w * h * 3) as usize];
    let mut m0 = vec![255u8; (w * h) as usize];
    let mut f1 = vec![0u8; (w * h * 3) as usize];
    let mut m1 = vec![255u8; (w * h) as usize];
    for y in 0..h {
        for x in 0..w {
            let p = (y * w + x) as usize;
            let gt = [80u8, 170u8, 220u8];
            if x < w / 2 + 2 {
                m0[p] = 0;
                f0[p * 3..p * 3 + 3].copy_from_slice(&[255, 0, 255]);
            } else {
                f0[p * 3..p * 3 + 3].copy_from_slice(&gt);
            }
            if x + 2 >= w / 2 {
                m1[p] = 0;
                f1[p * 3..p * 3 + 3].copy_from_slice(&[0, 255, 255]);
            } else {
                f1[p * 3..p * 3 + 3].copy_from_slice(&gt);
            }
        }
    }

    let atlas_out = dir.path().join("baked.rgb");
    let spec_path = dir.path().join("bake_spec.json");
    let spec = serde_json::json!({
        "positions": positions,
        "uvs": uvs,
        "triangles": triangles,
        "atlas_width": w,
        "atlas_height": h,
        "k_handles": 4,
        "estimate_lighting": true,
        "observations": [
            {
                "width": w, "height": h,
                "rgb_u8": f0, "valid_mask": m0,
                "camera": { "x": 0.0, "y": 0.0, "z": 0.0, "pan": 0.0, "tilt": 0.0, "roll": 0.0, "fov": 40.0 }
            },
            {
                "width": w, "height": h,
                "rgb_u8": f1, "valid_mask": m1,
                "camera": { "x": 0.0, "y": 0.0, "z": 0.0, "pan": 0.0, "tilt": 0.0, "roll": 0.0, "fov": 40.0 }
            }
        ]
    });
    std::fs::write(&spec_path, serde_json::to_string(&spec).unwrap()).unwrap();

    let (stdout, stderr, ok) = kerf_direct(&[
        "world",
        "bake",
        spec_path.to_str().unwrap(),
        "--out-atlas",
        atlas_out.to_str().unwrap(),
    ]);
    assert!(
        ok,
        "kerf world bake failed: stdout={stdout} stderr={stderr}"
    );
    let rep: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(rep["vertex_count"], 4);
    assert_eq!(rep["triangle_count"], 2);
    assert!(rep["observed_ratio"].as_f64().unwrap() > 0.75, "rep={rep}");
    assert_eq!(rep["handles"].as_array().unwrap().len(), 4);
    assert!(rep["light_probe"]["sample_count"].as_u64().unwrap() > 0);
    assert!((f_rest - 1.3737387).abs() < 1e-4);

    let baked = std::fs::read(&atlas_out).unwrap();
    assert_eq!(baked.len(), (w * h * 3) as usize);
    // Every pixel must match the clean plate `[80, 170, 220]` with zero magenta/cyan bleed!
    for px in baked.as_chunks::<3>().0 {
        assert!((px[0] as i32 - 80).abs() <= 4, "red bleed: {px:?}");
        assert!((px[1] as i32 - 170).abs() <= 4, "green bleed: {px:?}");
        assert!((px[2] as i32 - 220).abs() <= 4, "blue bleed: {px:?}");
    }

    // Verify `kerf world sheet` reads a saved world directory and stays compact (< 4 KB).
    let world_dir = dir.path().join("w_saved");
    std::fs::create_dir_all(&world_dir).unwrap();
    write_world(&world_dir);
    let (sh_out, sh_err, sh_ok) = kerf_direct(&["world", "sheet", world_dir.to_str().unwrap()]);
    assert!(
        sh_ok,
        "kerf world sheet failed: stdout={sh_out} stderr={sh_err}"
    );
    assert!(
        sh_out.len() < 4096,
        "matrix sheet exceeded 4 KB: {}",
        sh_out.len()
    );
    let sheet: serde_json::Value = serde_json::from_str(sh_out.trim()).unwrap();
    assert_eq!(sheet, world_sheet());
}

/// Write a `.glb` holding `json` and a dummy binary chunk, as `World.save()` writes one less
/// its geometry: 12 bytes of header, the JSON chunk, the BIN chunk.
fn write_glb(path: &Path, json: &serde_json::Value) {
    let mut json = serde_json::to_vec(json).unwrap();
    json.resize(json.len().next_multiple_of(4), b' ');
    let binary = [0xABu8; 64];
    let total = 12 + 8 + json.len() + 8 + binary.len();
    let mut bytes = Vec::with_capacity(total);
    bytes.extend_from_slice(b"glTF");
    bytes.extend_from_slice(&2u32.to_le_bytes());
    bytes.extend_from_slice(&(total as u32).to_le_bytes());
    bytes.extend_from_slice(&(json.len() as u32).to_le_bytes());
    bytes.extend_from_slice(b"JSON");
    bytes.extend_from_slice(&json);
    bytes.extend_from_slice(&(binary.len() as u32).to_le_bytes());
    bytes.extend_from_slice(b"BIN\0");
    bytes.extend_from_slice(&binary);
    std::fs::write(path, bytes).unwrap();
}

/// A saved 4D World as `World.save()` leaves one, written by hand: `project.kerf` and the
/// `.glb` files its clips name, each fact in one place. A 16:9 world of two seconds with a
/// camera moved off its base keys, an SH light and a point light, a baked shell with one
/// handle moved by the clip, a baked layer moved off its track with one handle animated in its
/// file, a hidden layer still on its track, a child in the layer's frame, a 3D title moved off
/// the track the anchor keeps for it, a `Scene3D` cube whose file says nothing of Kerf's, and
/// a mesh whose file is gone. Positions are what Python prints for the world x of the comment
/// beside each (`x / aspect` to five decimals).
fn write_world(dir: &Path) {
    let assets = dir.join("assets");
    std::fs::create_dir_all(&assets).unwrap();
    let pose = |t: [f64; 3]| serde_json::json!({"t": t, "euler_deg": [0, 0, 0], "q": [0, 0, 0, 1]});
    let handle = |index: u32, name: &str, at: [f64; 3]| {
        serde_json::json!({"name": name, "extras": {"kerf": {"handle": {
            "index": index, "name": name, "vertex_index": index * 7, "anchor_world": at,
        }}}})
    };
    write_glb(
        &assets.join("bg_shell_0123456789ab.glb"),
        &serde_json::json!({
            "asset": {"version": "2.0", "extras": {"kerf": {
                "schema": "kerf.world.object.v1", "kind": "video_shell",
                "mid_world": [0, 0, 0.5], "tall_world": 1.35,
                "bbox_min": [-1.2, -0.675, 0.4], "bbox_max": [1.2, 0.675, 0.9],
                "base_track": [[0.0, pose([0.0, 0.0, 0.5])]],
                "atlas_stats": {"observed_ratio": 0.93},
            }}},
            "nodes": [
                {"name": "bg_shell", "mesh": 0, "skin": 0},
                handle(0, "handle_0_top", [0.0, -0.6, 0.5]),
                handle(1, "handle_1_left", [-1.1, 0.0, 0.52345]),
            ],
        }),
    );
    write_glb(
        &assets.join("hero_0123456789ab.glb"),
        &serde_json::json!({
            "asset": {"version": "2.0", "extras": {"kerf": {
                "schema": "kerf.world.object.v1", "kind": "video_layer",
                "mid_world": [0.3, -0.1, 2.2], "tall_world": 0.6543,
                "base_track": [[0.0, pose([0.3, -0.1, 2.2])], [1.0, pose([0.4, -0.1, 2.2])]],
                "handle_tracks": {"0": [[0.0, pose([0.0, 0.0, 0.0])], [1.0, pose([0.0, 0.02, 0.0])]]},
            }}},
            "nodes": [
                {"name": "hero"},
                handle(0, "handle_0_head", [0.3, -0.4, 2.2]),
                handle(1, "handle_1_feet", [0.3, 0.2, 2.2]),
            ],
        }),
    );
    write_glb(
        &assets.join("prop_0123456789ab.glb"),
        &serde_json::json!({
            "asset": {"version": "2.0", "extras": {"kerf": {
                "schema": "kerf.world.object.v1", "kind": "video_layer",
                "mid_world": [0.35, 0.1, 1.5], "tall_world": 0.3,
                "base_track": [[0.0, pose([0.35, 0.1, 1.5])]],
            }}},
            "nodes": [{"name": "prop"}],
        }),
    );
    // As `add_scene3d` writes a `Scene3D`: a glTF with nothing of Kerf's in its extras.
    write_glb(
        &assets.join("cube_0123456789ab.glb"),
        &serde_json::json!({
            "asset": {"version": "2.0", "generator": "Scene3D"},
            "nodes": [{"name": "cube", "mesh": 0}],
        }),
    );
    write_glb(
        &assets.join("world_0123456789ab.glb"),
        &serde_json::json!({
            "asset": {"version": "2.0", "extras": {"kerf": {
                "schema": "kerf.world.v2",
                "camera_base_keys": [
                    {"t": 0.0, "x": 0.0, "y": 0.0, "z": 0.0, "pan": 0.0, "tilt": 0.0, "roll": 0.0, "fov": 40.0},
                    {"t": 1.0, "x": 0.05, "y": 0.0, "z": 0.0, "pan": 5.0, "tilt": 0.0, "roll": 0.0, "fov": 40.0},
                ],
                "sh_probe": {
                    "ambient_rgb": [0.4, 0.5, 0.6],
                    "key_shine_dir": [0.1, 0.7, 0.7],
                    "key_intensity": 1.3,
                },
                "objects": {"ttl": {"base_track": [[0.0, {
                    "t": [0.1, -0.25, 0.2], "euler_deg": [0, 15, 0], "q": [0, 0.1305262, 0, 0.9914449],
                }]]}},
            }}},
        }),
    );
    std::fs::write(
        dir.join("project.kerf"),
        concat!(
            "kerf 1\n",
            "project name=\"world\"\n",
            "sequence main rate=30 size=1280x720 audio=48000\n",
            "  track CAM video\n",
            "    clip cam gen=camera@1 at=0f dur=61f\n",
            "      set x={0s:0.05625 1s:0.1} y=0 z=0 pan={0s:3 1s:8} tilt=0 roll=0 fov=40 geodesic=true\n",
            "  track L1 video\n",
            "    clip sh_probe gen=light@1 at=0f dur=61f\n",
            "      set kind=sh color=#ffffff intensity=1 sh_coeffs=\"0,0.1,0.2,0.3,0.4,0.5,0.6,0.7,0.8,0,0.1,0.2,0.3,0.4,0.5,0.6,0.7,0.8,0,0.1,0.2,0.3,0.4,0.5,0.6,0.7,0.8\"\n",
            "  track L2 video\n",
            // World x -0.6.
            "    clip key gen=light@1 at=0f dur=61f\n",
            "      set kind=point color=#fff6eb intensity=1.2 x=-0.3375 y=-0.5 z=-0.5 shadow=0.3\n",
            "  track V1 video\n",
            "    clip bg_shell gen=mesh@1 at=0f dur=61f\n",
            "      set file=\"assets/bg_shell_0123456789ab.glb\" height=1.35 x=0 y=0 z=0.5 rotate_x=0 rotate_y=0 rotation=0 three_d=true unlit=true handles=\"1:0.01,0,0,0,0,0\"\n",
            "  track V2 video\n",
            // World x 0.35 and then 0.45: its track's 0.3 and 0.4, moved 0.05 and turned 5.
            "    clip hero gen=mesh@1 at=0f dur=61f\n",
            "      set file=\"assets/hero_0123456789ab.glb\" height=0.6543 x={0s:0.19687 1s:0.25313} y={0s:-0.1 1s:-0.1} z={0s:2.2 1s:2.2} rotate_x={0s:0 1s:0} rotate_y={0s:5 1s:5} rotation={0s:0 1s:0} three_d=true unlit=false geodesic=true animation=cage past_end=hold physics=dynamic\n",
            "  track V3 video\n",
            // World x 0.35, where its track has it: five decimals put it 9e-6 off, which is no edit.
            "    clip prop gen=mesh@1 at=0f dur=61f enabled=false\n",
            "      set file=\"assets/prop_0123456789ab.glb\" height=0.3 x=0.19687 y=0.1 z=1.5 three_d=true unlit=true\n",
            "  track V4 video\n",
            // In hero's frame: 0.1 right of it, 0.2 above, 0.3 behind, turned 45.
            "    clip child gen=mesh@1 at=0f dur=61f parent=hero\n",
            "      set file=\"assets/cube_0123456789ab.glb\" height=0.2 x=0.05625 y=-0.2 z=0.3 rotate_y=45 three_d=true unlit=false\n",
            "  track V5 video\n",
            // World x 0.1.
            "    clip ttl gen=title@1 at=0f dur=61f\n",
            "      set text=\"Hello\" three_d=true x=0.05625 y=-0.3 z=0.2 rotate_y=15 size=0.075\n",
            "  track V6 video\n",
            // World x 0.3; a y that rounds as Python rounds a half, to the even digit.
            "    clip cube gen=mesh@1 at=0f dur=61f\n",
            "      set file=\"assets/cube_0123456789ab.glb\" height=0.4 x=0.16875 y=-0.0625 z=0.5 rotate_x=10 rotate_y=20 rotation=30 three_d=true unlit=false\n",
            "  track V7 video\n",
            "    clip ghost gen=mesh@1 at=0f dur=61f\n",
            "      set file=\"assets/ghost_0123456789ab.glb\" height=0.25 z=1 three_d=true unlit=true\n",
            "  track META video\n",
            "    clip world_meta gen=mesh@1 at=0f dur=61f enabled=false\n",
            "      set file=\"assets/world_0123456789ab.glb\"\n",
        ),
    )
    .unwrap();
}

/// The sheet of [`write_world`]'s world: the numbers `World.matrix_sheet()` gives for it.
fn world_sheet() -> serde_json::Value {
    serde_json::json!({
        "schema": "kerf.world.sheet.v1",
        "size": [1280, 720],
        "fps": 30.0,
        "duration_s": 2.0,
        "camera": {
            "keys": 2,
            "delta_applied": true,
            "t0": {"x": 0.056, "y": 0.0, "z": 0.0, "pan": 3.0, "tilt": 0.0, "roll": 0.0, "fov": 40.0},
        },
        "lights": [
            {"id": "sh_probe", "kind": "sh", "pos": [0.0, 0.0, 0.0], "color": "#ffffff", "intensity": 1.0, "shadow": 0.0, "sh_order": 2},
            {"id": "key", "kind": "point", "pos": [-0.6, -0.5, -0.5], "color": "#fff6eb", "intensity": 1.2, "shadow": 0.3},
        ],
        "objects": [
            {
                "id": "bg_shell", "kind": "video_shell", "visible": true,
                "origin": [0.0, 0.0, 0.5], "rot_deg": [0.0, 0.0, 0.0], "height": 1.35,
                "material": "unlit_footage", "physics": "none",
                "handles": [
                    {"i": 0, "name": "handle_0_top", "at": [0.0, -0.6, 0.5]},
                    {"i": 1, "name": "handle_1_left", "at": [-1.1, 0.0, 0.523], "edited": true},
                ],
            },
            {
                "id": "hero", "kind": "video_layer", "visible": true,
                "origin": [0.35, -0.1, 2.2], "rot_deg": [0.0, 5.0, 0.0], "height": 0.654,
                "material": "relightable_pbr", "physics": "dynamic",
                "se3_delta": [0.05, 0.0, 0.0],
                "handles": [
                    {"i": 0, "name": "handle_0_head", "at": [0.3, -0.4, 2.2], "edited": true},
                    {"i": 1, "name": "handle_1_feet", "at": [0.3, 0.2, 2.2]},
                ],
            },
            {
                "id": "prop", "kind": "video_layer", "visible": false,
                "origin": [0.35, 0.1, 1.5], "rot_deg": [0.0, 0.0, 0.0], "height": 0.3,
                "material": "unlit_footage", "physics": "none",
            },
            {
                "id": "child", "kind": "python_3d", "visible": true, "parent": "hero",
                "origin": [0.476, -0.3, 2.49], "rot_deg": [0.0, 50.0, 0.0], "height": 0.2,
                "material": "relightable_pbr", "physics": "none",
            },
            {
                "id": "ttl", "kind": "title_3d", "visible": true,
                "origin": [0.1, -0.3, 0.2], "rot_deg": [0.0, 15.0, 0.0], "height": 0.075,
                "material": "unlit_footage", "physics": "none",
                "se3_delta": [0.0, -0.05, 0.0],
            },
            {
                "id": "cube", "kind": "python_3d", "visible": true,
                "origin": [0.3, -0.062, 0.5], "rot_deg": [10.0, 20.0, 30.0], "height": 0.4,
                "material": "relightable_pbr", "physics": "none",
            },
            {
                "id": "ghost", "kind": "python_3d", "visible": true, "missing": true,
                "origin": [0.0, 0.0, 1.0], "rot_deg": [0.0, 0.0, 0.0], "height": 0.25,
                "material": "unlit_footage", "physics": "none",
            },
        ],
        "sh_probe": {"ambient_rgb": [0.4, 0.5, 0.6], "key_shine_dir": [0.1, 0.7, 0.7], "key_intensity": 1.3},
    })
}

/// `kerf world sheet <path>`: the sheet it printed, or what it said as it failed.
fn kerf_world_sheet(path: &Path) -> Result<serde_json::Value, String> {
    let (stdout, stderr, ok) = kerf_direct(&["world", "sheet", path.to_str().unwrap()]);
    if !ok {
        return Err(stderr);
    }
    assert!(
        stdout.len() < 4096,
        "matrix sheet exceeded 4 KB: {}",
        stdout.len()
    );
    Ok(serde_json::from_str(stdout.trim()).unwrap())
}

#[test]
fn kerf_world_sheet_is_computed_from_project_kerf_and_glb_extras() {
    let dir = tempfile::tempdir().unwrap();
    write_world(dir.path());
    // A manifest left from before the document held the world is not read beside one that does.
    std::fs::write(
        dir.path().join("world.json"),
        r#"{"schema":"kerf.world.v1","matrix_sheet":{"schema":"kerf.world.sheet.v1","objects":[{"id":"stale"}]}}"#,
    )
    .unwrap();

    let sheet = kerf_world_sheet(dir.path()).unwrap();
    assert_eq!(sheet, world_sheet());
    // The document itself names the same world as its folder does.
    let by_document = kerf_world_sheet(&dir.path().join("project.kerf")).unwrap();
    assert_eq!(by_document, sheet);
}

#[test]
fn kerf_world_sheet_marks_a_missing_glb_and_refuses_a_malformed_one() {
    let dir = tempfile::tempdir().unwrap();
    write_world(dir.path());
    let assets = dir.path().join("assets");

    // Without its anchor the world is still read, less what only the anchor says: the camera's
    // base keys, the probe, and the track the title is held to.
    std::fs::remove_file(assets.join("world_0123456789ab.glb")).unwrap();
    let sheet = kerf_world_sheet(dir.path()).unwrap();
    let mut expected = world_sheet();
    expected["anchor_missing"] = serde_json::json!(true);
    expected["camera"]["delta_applied"] = serde_json::json!(false);
    expected.as_object_mut().unwrap().remove("sh_probe");
    let title = expected["objects"][4].as_object_mut().unwrap();
    assert_eq!(title["id"], "ttl");
    title.remove("se3_delta");
    assert_eq!(sheet, expected);

    // An object's file that is gone leaves the object in the sheet, from its clip alone.
    std::fs::remove_file(assets.join("hero_0123456789ab.glb")).unwrap();
    let sheet = kerf_world_sheet(dir.path()).unwrap();
    assert_eq!(
        sheet["objects"][1],
        serde_json::json!({
            "id": "hero", "kind": "python_3d", "visible": true, "missing": true,
            "origin": [0.35, -0.1, 2.2], "rot_deg": [0.0, 5.0, 0.0], "height": 0.654,
            "material": "relightable_pbr", "physics": "dynamic",
        })
    );

    // A file cut off in its geometry is no `.glb`: the sheet is refused, and says which file.
    let shell = assets.join("bg_shell_0123456789ab.glb");
    let whole = std::fs::read(&shell).unwrap();
    std::fs::write(&shell, &whole[..whole.len() - 8]).unwrap();
    let refused = kerf_world_sheet(dir.path()).expect_err("a cut-off .glb was read");
    assert!(
        refused.contains("bg_shell_0123456789ab.glb") && refused.contains("cut short"),
        "{refused}"
    );
    // And so is one that is not a `.glb` at all.
    std::fs::write(
        &shell,
        b"<html>not found</html>, as a failed download leaves",
    )
    .unwrap();
    let refused = kerf_world_sheet(dir.path()).expect_err("a web page was read as a .glb");
    assert!(
        refused.contains("bg_shell_0123456789ab.glb") && refused.contains("glTF"),
        "{refused}"
    );
}

/// A `world.json` manifest, which a world was saved as before its document held it, is not
/// read: a folder whose world is one has no world, and is told what to do with it.
#[test]
fn kerf_world_sheet_reads_no_world_json_and_says_what_to_do_with_one() {
    let manifest = r#"{"schema":"kerf.world.v1","size":[640,360],"objects":[{"id":"bg_shell","mid_world":[0.1,0.2,0.3]}]}"#;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("project.kerf"), DOCUMENT).unwrap();
    let manifest_path = dir.path().join("world.json");
    std::fs::write(&manifest_path, manifest).unwrap();
    for asked in [
        dir.path().to_path_buf(),
        dir.path().join("project.kerf"),
        manifest_path.clone(),
    ] {
        let refused = kerf_world_sheet(&asked).expect_err("a manifest of before gave a sheet");
        assert!(
            refused.contains("no 4D world")
                && refused.contains("world.json")
                && refused.contains("no longer read"),
            "{refused}"
        );
    }

    // A document with the world's clips is the world, whatever manifest is beside it.
    let both = tempfile::tempdir().unwrap();
    write_world(both.path());
    std::fs::write(both.path().join("world.json"), manifest).unwrap();
    assert_eq!(kerf_world_sheet(both.path()).unwrap(), world_sheet());
    // And a path that is not there says nothing of the manifest beside it.
    let refused = kerf_world_sheet(&both.path().join("typo")).expect_err("no such path");
    assert!(!refused.contains("world.json"), "{refused}");

    // A folder with neither is refused with no word of a manifest.
    std::fs::remove_file(&manifest_path).unwrap();
    let refused = kerf_world_sheet(dir.path()).expect_err("a folder with no world gave a sheet");
    assert!(
        refused.contains("project.kerf") && !refused.contains("world.json"),
        "{refused}"
    );
    let nowhere = dir.path().join("no_such_world");
    let refused = kerf_world_sheet(&nowhere).expect_err("a path that is not there gave a sheet");
    assert!(refused.contains("no_such_world"), "{refused}");
}

#[test]
fn kerf_world_sheet_and_mcp_look_world_give_the_same_sheet() {
    let Some(kerfd) = kerfd() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    write_world(dir.path());
    let router = kerf_mcp::KerfMcpRouter::new(dir.path(), Some(&kerfd)).unwrap();
    let looked = router.call("look", serde_json::json!({"world": true}));
    assert_eq!(looked["ok"], true, "{looked}");
    let printed = kerf_world_sheet(dir.path()).unwrap();
    assert_eq!(looked["result"], printed);
    assert_eq!(printed, world_sheet());

    // A folder whose world is still a manifest of before holds no world for either.
    let before = tempfile::tempdir().unwrap();
    std::fs::write(before.path().join("project.kerf"), DOCUMENT).unwrap();
    std::fs::write(
        before.path().join("world.json"),
        r#"{"schema":"kerf.world.v1","size":[640,360],"objects":[{"id":"bg","mid_world":[0.1,0.2,0.3]}]}"#,
    )
    .unwrap();
    let router = kerf_mcp::KerfMcpRouter::new(before.path(), Some(&kerfd)).unwrap();
    let looked = router.call("look", serde_json::json!({"world": true}));
    assert_eq!(looked["ok"], true, "{looked}");
    assert_eq!(looked["result"], serde_json::json!({"exists": false}));
    kerf_world_sheet(before.path()).expect_err("a manifest of before gave a sheet");
}

#[test]
fn kerf_run_sovereign_4d_world_zero_edit_and_edits() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("sovereign_4d.py");
    std::fs::write(
        &script,
        r##"import json, math, os, sys
from pathlib import Path
import kerf

out_dir = Path(sys.argv[1])

# 1. Pure-Python SE(3) Lie group + CameraKey exact inverse + World persistence checks.
pose = kerf.SE3.from_kerf_euler_deg(12.5, -24.0, 8.0, (0.3, -0.2, 0.45))
omega, vel = pose.log()
rebuilt = kerf.SE3.exp(omega, vel)
for r in range(3):
    for c in range(3):
        assert abs(pose.R[r][c] - rebuilt.R[r][c]) < 1e-9
for a in range(3):
    assert abs(pose.t[a] - rebuilt.t[a]) < 1e-9

cam = kerf.CameraKey(x=0.1, y=-0.05, z=0.2, pan=15.0, tilt=-8.0, roll=4.0, fov=46.0)
p_w = cam.unproject(0.73, 0.29, 1.8, 16.0 / 9.0)
u2, v2, d2 = cam.project(p_w, 16.0 / 9.0)
assert abs(u2 - 0.73) < 1e-9 and abs(v2 - 0.29) < 1e-9 and abs(d2 - 1.8) < 1e-9

# Verify off-origin `set_pose` matches `effective_pose_at` algebraically (no translation drift).
off_obj = kerf.WorldObject(id="off_box", kind="python_3d", mid_world=(0.25, -0.1, 1.5))
off_obj.set_pose(0.0, 0.0, 1.5, ry=90.0)
eff_p = off_obj.effective_pose_at(0.0)
assert max(abs(eff_p.t[0] - 0.0), abs(eff_p.t[1] - 0.0), abs(eff_p.t[2] - 1.5)) < 1e-9, eff_p.t
rx_e, ry_e, rz_e = eff_p.to_kerf_euler_deg()
assert abs(ry_e - 90.0) < 1e-6, (rx_e, ry_e, rz_e)

# Verify unsafe path-traversal object IDs are rejected.
try:
    kerf.WorldObject(id="../escape", kind="python_3d")
    raise AssertionError("expected ValueError for traversal id")
except ValueError:
    pass

try:
    import numpy as np
    from PIL import Image
    has_np = True
except ImportError:
    has_np = False

metrics = {"ok": True, "has_np": has_np}
if has_np:
    def psnr(a, b):
        mse = float(np.mean((a.astype(np.float64) - b.astype(np.float64)) ** 2))
        return 99.0 if mse < 1e-9 else 10.0 * math.log10((255.0 ** 2) / mse)

    W, H = 320, 180
    yy = (np.arange(H, dtype=np.float64) + 0.5) / H
    xx = (np.arange(W, dtype=np.float64) + 0.5) / W
    gx, gy = np.meshgrid(xx, yy)
    bg_gt = np.zeros((H, W, 3), dtype=np.uint8)
    bg_gt[..., 0] = np.clip(50 + 140 * gx, 0, 255).astype(np.uint8)
    bg_gt[..., 1] = np.clip(60 + 130 * gy, 0, 255).astype(np.uint8)
    bg_gt[..., 2] = np.clip(120 + 80 * (1.0 - gx), 0, 255).astype(np.uint8)

    centers = [0.35, 0.50, 0.65]
    frames, depths, masks, cams = [], [], [], []
    for fi, cu in enumerate(centers):
        cams.append(kerf.CameraKey(t=fi * 0.5))
        m = (np.abs((gx - cu) / 0.11) <= 1.0) & (np.abs((gy - 0.52) / 0.22) <= 1.0)
        fg = np.full((H, W, 3), [225, 140, 45], dtype=np.uint8)
        frames.append(np.where(m[..., None], fg, bg_gt))
        depths.append(np.where(m, 1.25, 1.85).astype(np.float32))
        masks.append(m)

    world = kerf.World.from_frames(
        frames, depths=depths, camera_keys=cams, masks=masks,
        fps=30.0, duration_s=1.0, out_dir=out_dir / "w",
        bg_grid=(24, 16), fg_grid=(18, 18), atlas_size=(256, 256), k_handles=6,
    )
    proj0 = world.to_project("ZeroEdit")
    assert proj0.check()["ok"] is True
    p0_png = out_dir / "z0.png"
    p2_png = out_dir / "z2.png"
    proj0.frame(p0_png, at="0s")
    proj0.frame(p2_png, at="1s")
    r0 = np.asarray(Image.open(p0_png).convert("RGB"))
    r2 = np.asarray(Image.open(p2_png).convert("RGB"))
    zero_psnr_0 = psnr(r0, frames[0])
    zero_psnr_2 = psnr(r2, frames[2])
    assert zero_psnr_0 >= 36.0, f"Zero-Edit Frame0 PSNR too low: {zero_psnr_0:.2f}"
    assert zero_psnr_2 >= 36.0, f"Zero-Edit Frame2 PSNR too low: {zero_psnr_2:.2f}"

    # Move foreground object and verify hidden clean plate matches true background.
    world.obj("fg_0").offset_se3(dx=0.45, ry=20.0)
    proj_m = world.to_project("Moved")
    assert proj_m.check()["ok"] is True
    pm_png = out_dir / "moved.png"
    proj_m.frame(pm_png, at="0s")
    rm = np.asarray(Image.open(pm_png).convert("RGB"))
    vac = (np.abs((gx - centers[0]) / 0.07) <= 1.0) & (np.abs((gy - 0.52) / 0.14) <= 1.0)
    clean_psnr = psnr(rm[vac], bg_gt[vac])
    assert clean_psnr >= 42.0, f"Disoccluded clean-plate PSNR too low: {clean_psnr:.2f}"

    # Non-rigid Harmonic Cage Dual-Quaternion Skinning handle deformation.
    world.obj("fg_0").reset_edits()
    world.obj("fg_0").handle(0).rotate_deg(rz=35.0).translate(dx=-0.12, dy=-0.12)
    proj_b = world.to_project("Bent")
    assert proj_b.check()["ok"] is True
    pb_png = out_dir / "bent.png"
    proj_b.frame(pb_png, at="0s")
    rb = np.asarray(Image.open(pb_png).convert("RGB"))
    bend_changed = int((np.abs(rb.astype(np.int32) - r0.astype(np.int32)).max(axis=-1) > 20).sum())
    assert bend_changed >= 150, f"Harmonic cage bend changed too few pixels: {bend_changed}"

    # Unified Scene3D + Orbit + PBR Relight + Save/Load + <4KB Matrix Sheet.
    prop = kerf.Scene3D("prop")
    prop.box(size=(0.3, 0.6, 0.3), mat=kerf.Material(color="#dde6f2", roughness=0.3, metallic=0.5))
    world.add_scene3d("prop_0", prop, pos=(-0.4, 0.0, 0.0), height=0.45)
    world.camera.compose_delta(orbit_yaw=12.0, dolly=-0.1)
    world.relight("neon", shadow=0.4)
    world.save(out_dir / "saved")
    sheet_bytes = len(json.dumps(world.matrix_sheet(), separators=(",", ":")).encode("utf-8"))
    assert sheet_bytes < 4096, f"matrix_sheet too large: {sheet_bytes}"
    reloaded = kerf.World.load(out_dir / "saved")
    assert reloaded.to_project("Reloaded").check()["ok"] is True
    metrics.update({
        "zero_psnr_0": round(zero_psnr_0, 2),
        "zero_psnr_2": round(zero_psnr_2, 2),
        "clean_psnr": round(clean_psnr, 2),
        "bend_changed": bend_changed,
        "sheet_bytes": sheet_bytes,
    })

print(json.dumps(metrics))
"##,
    )
    .unwrap();

    let (stdout, stderr, ok) = kerf_direct(&[
        "run",
        script.to_str().unwrap(),
        "--",
        dir.path().to_str().unwrap(),
    ]);
    assert!(
        ok,
        "kerf run sovereign_4d failed: stdout={stdout} stderr={stderr}"
    );
    let res: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(res["ok"], true, "res={res}");
}

#[test]
fn kerf_frame_gpu_flag_settles_gpu_on_single_frame() {
    let dir = tempfile::tempdir().unwrap();
    let doc = dir.path().join("project.kerf");
    std::fs::write(
        &doc,
        concat!(
            "kerf 1\n",
            "project name=\"frame_gpu_cli\"\n",
            "sequence s1 rate=24 size=640x360 audio=48000\n",
            "  track V1 video\n",
            "    clip c1 gen=solid@1 at=0f dur=24f\n",
            "      set color=#336699\n",
        ),
    )
    .unwrap();

    let cpu_out = dir.path().join("cpu.png");
    let (stdout, stderr, ok) = kerf_direct(&[
        "frame",
        doc.to_str().unwrap(),
        "--at",
        "0f",
        "--out",
        cpu_out.to_str().unwrap(),
    ]);
    assert!(ok, "kerf frame failed: stderr={stderr}");
    let cpu_report: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(
        cpu_report["gpu"], false,
        "single frame without --gpu stays on CPU"
    );

    let gpu_out = dir.path().join("gpu.png");
    let (stdout, stderr, ok) = kerf_direct(&[
        "frame",
        doc.to_str().unwrap(),
        "--at",
        "0f",
        "--gpu",
        "--out",
        gpu_out.to_str().unwrap(),
    ]);
    assert!(ok, "kerf frame --gpu failed: stderr={stderr}");
    let gpu_report: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    let (project, _) = kerf_engine::render::still::load_project_document(&doc).unwrap();
    let settled = kerf_engine::render::still::drawer_settled(&project, None).unwrap();
    let has_gpu = settled.draws_on_gpu(settled.rate().time_of(0), 1.0);
    assert_eq!(
        gpu_report["gpu"], has_gpu,
        "fresh `kerf frame --gpu` subprocess must settle GPU on frame 0 (report={gpu_report})"
    );
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "end-to-end CLI test runs `kerf run` and `kerf accept` and waits for completion"
)]
fn python_sdk_stages_non_destructive_proposals_and_reconciles_live_clips_in_place() {
    let Some(kerfd) = kerfd() else {
        eprintln!("skipping: kerfd is not built");
        return;
    };
    let dir = tempfile::TempDir::new().unwrap();
    let project_kerf = dir.path().join("project.kerf");
    std::fs::write(
        &project_kerf,
        "kerf 1\nproject name=\"UserEdit\"\nsequence s1 rate=24 size=320x180\n  track V1 video\n    clip user_bg gen=solid@1 at=0f dur=48f\n      set color=#112233\n      fx kernel.fx@1 p0=0.25\n  track V_title video\n    clip user_title gen=title@1 at=0f dur=24f\n      set text=\"Keep Me\"\n",
    )
    .unwrap();

    let script = dir.path().join("stage_e2e.py");
    std::fs::write(
        &script,
        r##"
import json, os, sys
from pathlib import Path
import kerf

proj_dir = Path(sys.argv[1])
assert os.environ.get("KERFD_BIN"), "kerf run --kerfd must forward KERFD_BIN"

scene = kerf.Scene3D("cube")
scene.box(size=(0.6, 0.6, 0.6), mat=kerf.Material(color="#e05030"))
glb_path = proj_dir / "assets" / "cube.glb"
scene.save(glb_path)

proj = kerf.Project("UserEdit", dir=proj_dir, rate=24, size=(320, 180))
seq = proj.sequence("s1", rate=24, size=(320, 180))
cube = seq.mesh("cube1", file="assets/cube.glb", track="V_3d", at="0f", dur="48f", y=0.1, z=2.0)
cube.fx("kernel.fx@1", mix=0.8)
seq.camera("cam1", at="0f", dur="48f", track="CAM", look_at=cube)

# 1. Dry-run stages nothing.
dry = proj.stage_proposal(dry_run=True)
assert dry["ok"] is True and dry["mode"] == "proposal_dry_run"

# 2. Stage v1 proposal.
p1 = proj.stage_proposal(author="python-sdk")
assert p1["ok"] is True and p1["mode"] == "proposal"
assert p1["status"] == "awaiting_review" and p1["author"] == "python-sdk"
assert p1["version"] == 1 and p1["proposalId"]

# 3. Accept v1 via kerf CLI and confirm untouched user clips survive.
proj._run_kerf(["--dir", str(proj_dir), "--kerfd", os.environ["KERFD_BIN"], "accept", "--yes"])
doc_after_v1 = (proj_dir / "project.kerf").read_text(encoding="utf-8")
assert "clip user_bg" in doc_after_v1 and "p0=0.25" in doc_after_v1
assert "clip user_title" in doc_after_v1 and "Keep Me" in doc_after_v1
assert "clip cube1" in doc_after_v1 and "clip cam1" in doc_after_v1

# 4. Mutate ALREADY-ACCEPTED clip and re-stage -> must reconcile in-place without id.retired or dup fx!
cube.set(y=0.35)
cube._node.effects[0] = ("kernel.fx@1", {"mix": 0.65})
p2 = proj.stage_proposal(author="python-sdk")
assert p2["ok"] is True and p2["version"] == 1

# 5. Revise pending p2 to v2, then accept and validate.
cube.set(y=0.15)
p2_v2 = proj.stage_proposal(author="python-sdk", revise=p2["proposalId"])
assert p2_v2["ok"] is True and p2_v2["version"] == 2 and p2_v2["supersedes"] == p2["proposalId"]
proj._run_kerf(["--dir", str(proj_dir), "--kerfd", os.environ["KERFD_BIN"], "accept", "--yes"])
doc_after_v2 = (proj_dir / "project.kerf").read_text(encoding="utf-8")
assert doc_after_v2.count("clip cube1 ") == 1
assert doc_after_v2.count("mix=0.65") == 1
assert "y=0.15" in doc_after_v2
assert "clip user_bg" in doc_after_v2 and "Keep Me" in doc_after_v2

# 6. 4D World.stage_proposal() onto existing sequence preserves user V1 via W* tracks.
world = kerf.World(size=(320, 180), fps=24.0, duration_s=1.0, out_dir=proj_dir)
world.add_scene3d("wprop", scene, pos=(0.2, 0.0, 2.2), height=0.4)
pw = world.stage_proposal(proj_dir, sequence="s1", author="python-world")
assert pw["ok"] is True and pw["author"] == "python-world"
proj._run_kerf(["--dir", str(proj_dir), "--kerfd", os.environ["KERFD_BIN"], "accept", "--yes"])
final_doc = (proj_dir / "project.kerf").read_text(encoding="utf-8")
assert "clip user_bg" in final_doc and "clip wprop" in final_doc
chk = json.loads(proj._run_kerf(["check", str(proj_dir)]).stdout)
assert chk["ok"] is True, chk
print(json.dumps({"ok": True, "p1": p1["proposalId"], "p2_v2": p2_v2["proposalId"], "pw": pw["proposalId"]}))
"##,
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_kerf"))
        .arg("--dir")
        .arg(dir.path())
        .arg("--kerfd")
        .arg(&kerfd)
        .args([
            "run",
            script.to_str().unwrap(),
            "--",
            dir.path().to_str().unwrap(),
        ])
        .output()
        .expect("kerf run executes");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "python proposal bridge E2E failed:\nstdout={stdout}\nstderr={stderr}"
    );
    let res: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(res["ok"], true, "res={res}");
}

/// `kerf world cage`: a world object's vertices come out about its middle with `y` up and
/// `z` towards the viewer, its cage's joints rest where its handles are, bound so that a
/// vertex at rest stays where it is, and a handle moved after the start is animated from
/// rest to there.
#[test]
fn kerf_world_cage_puts_an_object_and_its_handles_in_its_files_frame() {
    let dir = tempfile::tempdir().unwrap();
    let mid = [0.5f64, -0.25, 2.0];
    let world = [[0.5f64, -0.25, 2.0], [1.5, 0.75, 1.0], [-0.25, 0.0, 2.5]];
    let raw: Vec<u8> = world
        .iter()
        .flatten()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    std::fs::write(dir.path().join("p.f64"), raw).unwrap();
    // A quarter turn about the axis away from the viewer, with a shift, half a second in.
    let spec = serde_json::json!({
        "mid_world": mid, "positions_f64_path": "p.f64",
        "anchors_world": [[1.5, 0.75, 1.0], [0.5, -0.25, 2.0]],
        "tracks": [{ "handle": 1, "keys": [{
            "at": 0.5, "r": [[0.0, -1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]],
            "t": [0.1, 0.2, 0.3],
        }]}],
        "duration": 2.0, "out_dir": "out",
    });
    let spec_path = dir.path().join("cage.json");
    std::fs::write(&spec_path, spec.to_string()).unwrap();
    let (stdout, stderr, ok) = kerf_direct(&["world", "cage", spec_path.to_str().unwrap()]);
    assert!(
        ok,
        "kerf world cage failed: stdout={stdout} stderr={stderr}"
    );
    let said: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();

    let floats = |key: &str| -> Vec<f32> {
        std::fs::read(said[key].as_str().unwrap())
            .unwrap()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect()
    };
    assert_eq!(said["vertex_count"], 3);
    assert_eq!(
        floats("positions_path"),
        [0.0, 0.0, 0.0, 1.0, -1.0, 1.0, -0.75, -0.25, -0.5]
    );
    assert_eq!(
        said["anchors"],
        serde_json::json!([[1.0, -1.0, 1.0], [0.0, 0.0, 0.0]])
    );
    // Bound to a joint and carried by it at rest, a vertex is where it was.
    let bind = floats("inverse_bind_path");
    assert_eq!(bind.len(), 2 * 16);
    let vertex = [0.25f32, 0.5, -0.75];
    for joint in 0..2 {
        let m = &bind[joint * 16..joint * 16 + 16];
        for row in 0..3 {
            let bound: f32 = (0..3)
                .map(|col| m[col * 4 + row] * vertex[col])
                .sum::<f32>()
                + m[12 + row];
            let anchor = said["anchors"][joint][row].as_f64().unwrap() as f32;
            assert_eq!(bound + anchor, vertex[row], "joint {joint} row {row}");
        }
    }
    // Only the handle that moves is animated: from rest, to its key, held to the end.
    let channels = said["channels"].as_array().unwrap();
    assert_eq!(channels.len(), 1, "{said}");
    let c = &channels[0];
    assert_eq!(c["handle"], 1);
    assert_eq!(c["times"], serde_json::json!([0.0, 0.5, 2.0]));
    assert_eq!(c["translations"][0], serde_json::json!([0.0, 0.0, 0.0]));
    assert_eq!(c["translations"][1], serde_json::json!([0.1, -0.2, -0.3]));
    assert_eq!(c["translations"][2], c["translations"][1]);
    let q = |key: usize, i: usize| c["rotations"][key][i].as_f64().unwrap();
    assert!(
        q(0, 3) == 1.0 && (0..3).all(|i| q(0, i) == 0.0),
        "at rest: {c}"
    );
    // The world's turn about `z` is the file's turn the other way about its own `z`.
    let half = std::f64::consts::FRAC_1_SQRT_2;
    assert!(q(1, 0).abs() < 1e-12 && q(1, 1).abs() < 1e-12, "{c}");
    assert!(
        (q(1, 2) + half).abs() < 1e-12 && (q(1, 3) - half).abs() < 1e-12,
        "{c}"
    );

    // A track of a handle there is no anchor for is refused.
    let mut wrong = spec.clone();
    wrong["tracks"][0]["handle"] = 2.into();
    std::fs::write(&spec_path, wrong.to_string()).unwrap();
    let (_, stderr, ok) = kerf_direct(&["world", "cage", spec_path.to_str().unwrap()]);
    assert!(!ok && stderr.contains("2 anchors"), "{stderr}");
}

/// `kerf scene`, asked to build: a box in a group, a triangle given as numbers and a
/// keyframed slide come out as one `.glb` that holds them as they were described.
#[test]
fn kerf_scene_builds_the_glb_a_script_described() {
    const EXTRAS: &str = r#"{"a":2,"big":123456789012345678901234567890}"#;
    let dir = tempfile::tempdir().unwrap();
    let bytes_of =
        |values: &[f64]| -> Vec<u8> { values.iter().flat_map(|v| v.to_le_bytes()).collect() };
    std::fs::write(
        dir.path().join("p.bin"),
        bytes_of(&[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]),
    )
    .unwrap();
    let corners: Vec<u8> = [0u32, 1, 2].iter().flat_map(|v| v.to_le_bytes()).collect();
    std::fs::write(dir.path().join("i.bin"), corners).unwrap();
    let node = |name: &str, pos: [f64; 3]| serde_json::json!({ "name": name, "pos": pos });
    let material = |color: serde_json::Value| {
        serde_json::json!({
            "color": color, "roughness": 0.4, "metallic": 0.0, "emissive_strength": 1.0,
            "double_sided": false, "unlit": false,
        })
    };
    let mut crate_node = node("crate", [0.0, 0.0, 0.0]);
    crate_node["parent"] = 0.into();
    let spec = serde_json::json!({
        "op": "build", "name": "yard", "out": "yard.glb",
        // Extras are JSON text, which goes in the file to the letter.
        "asset_extras": EXTRAS,
        "ops": [
            { "op": "group", "node": node("g", [1.0, 2.0, 3.0]) },
            { "op": "shape", "shape": { "kind": "box", "size": [2.0, 1.0, 4.0], "uv_scale": [1.0, 1.0] },
              "node": crate_node, "material": material(serde_json::json!({ "hex": [255, 0, 0, 255] })) },
            { "op": "mesh", "positions": "p.bin", "indices": "i.bin", "indices_u32": false,
              "node": node("tri", [0.0, 0.0, 0.0]),
              "material": material(serde_json::json!({ "numbers": [0.25, 0.5, 0.75] })) },
            { "op": "animate", "node": 1, "times": [0.0, 1.0], "name": "slide",
              "translations": [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0]] },
        ],
    });
    let spec_path = dir.path().join("scene.json");
    std::fs::write(&spec_path, spec.to_string()).unwrap();
    let (stdout, stderr, ok) = kerf_direct(&["scene", spec_path.to_str().unwrap()]);
    assert!(ok, "kerf scene failed: stdout={stdout} stderr={stderr}");
    let said: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(
        (&said["nodes"], &said["meshes"]),
        (&3.into(), &2.into()),
        "{said}"
    );

    // The file: a header, the description as JSON, then the numbers.
    let glb = std::fs::read(said["out"].as_str().unwrap()).unwrap();
    assert_eq!(said["bytes"], glb.len());
    let word = |at: usize| u32::from_le_bytes(glb[at..at + 4].try_into().unwrap()) as usize;
    assert_eq!((&glb[..4], word(4), word(8)), (&b"glTF"[..], 2, glb.len()));
    assert_eq!(&glb[16..20], b"JSON");
    let gltf: serde_json::Value = serde_json::from_slice(&glb[20..20 + word(12)]).unwrap();
    let bin = &glb[20 + word(12) + 8..];
    let json = std::str::from_utf8(&glb[20..20 + word(12)]).unwrap();
    assert!(json.contains(&format!("\"extras\":{EXTRAS}")), "{json}");
    let floats = |accessor: &serde_json::Value| -> Vec<f32> {
        let a = &gltf["accessors"][accessor.as_u64().unwrap() as usize];
        let view = &gltf["bufferViews"][a["bufferView"].as_u64().unwrap() as usize];
        let from = view["byteOffset"].as_u64().unwrap_or(0) as usize;
        let per = match a["type"].as_str().unwrap() {
            "SCALAR" => 1,
            "VEC3" => 3,
            other => panic!("{other}"),
        };
        let many = a["count"].as_u64().unwrap() as usize * per;
        bin[from..from + many * 4]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect()
    };

    let names: Vec<&str> = gltf["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["g", "crate", "tri"]);
    assert_eq!(
        gltf["nodes"][0]["translation"],
        serde_json::json!([1.0, 2.0, 3.0])
    );
    assert_eq!(gltf["nodes"][0]["children"], serde_json::json!([1]));
    assert_eq!(gltf["scenes"][0]["nodes"], serde_json::json!([0, 2]));

    // The box: four corners to a face, as wide, tall and deep as asked, about its middle.
    let crate_mesh = &gltf["meshes"][gltf["nodes"][1]["mesh"].as_u64().unwrap() as usize];
    let part = &crate_mesh["primitives"][0];
    let at = &gltf["accessors"][part["attributes"]["POSITION"].as_u64().unwrap() as usize];
    assert_eq!(at["count"], 24);
    assert_eq!(at["min"], serde_json::json!([-1.0, -0.5, -2.0]));
    assert_eq!(at["max"], serde_json::json!([1.0, 0.5, 2.0]));
    assert_eq!(
        gltf["accessors"][part["indices"].as_u64().unwrap() as usize]["count"],
        36
    );
    let red = &gltf["materials"][part["material"].as_u64().unwrap() as usize];
    assert_eq!(
        red["pbrMetallicRoughness"]["baseColorFactor"],
        serde_json::json!([1.0, 0.0, 0.0, 1.0])
    );
    assert_eq!(red["pbrMetallicRoughness"]["roughnessFactor"], 0.4);

    // The triangle came without normals: it is given the one its face has.
    let tri = &gltf["meshes"][gltf["nodes"][2]["mesh"].as_u64().unwrap() as usize]["primitives"][0];
    assert_eq!(
        floats(&tri["attributes"]["POSITION"]),
        [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]
    );
    assert_eq!(
        floats(&tri["attributes"]["NORMAL"]),
        [0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0]
    );
    // A colour given as numbers is what the eye sees; the file holds the light it stands for.
    let grey = gltf["materials"][tri["material"].as_u64().unwrap() as usize]
        ["pbrMetallicRoughness"]["baseColorFactor"][1]
        .as_f64()
        .unwrap();
    assert!((grey - 0.214_041_14).abs() < 1e-6, "{grey}");

    // The slide moves the box, from where it is to a unit along `x`, over a second.
    let slide = &gltf["animations"][0];
    assert_eq!(slide["name"], "slide");
    assert_eq!(
        slide["channels"][0]["target"],
        serde_json::json!({ "node": 1, "path": "translation" })
    );
    let sampler = &slide["samplers"][0];
    assert_eq!(floats(&sampler["input"]), [0.0, 1.0]);
    assert_eq!(floats(&sampler["output"]), [0.0, 0.0, 0.0, 1.0, 0.0, 0.0]);

    // A triangle with a corner there is no vertex for is refused, and no file is left half made.
    std::fs::write(
        dir.path().join("i.bin"),
        [0u32, 1, 3]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect::<Vec<u8>>(),
    )
    .unwrap();
    std::fs::remove_file(dir.path().join("yard.glb")).unwrap();
    let (_, stderr, ok) = kerf_direct(&["scene", spec_path.to_str().unwrap()]);
    assert!(!ok && stderr.contains("3 vertices"), "{stderr}");
    assert!(!dir.path().join("yard.glb").exists());

    // So is a shape cut finer than any file could hold, before anything is laid out for it.
    let mut fine = spec.clone();
    fine["ops"] = serde_json::json!([{
        "op": "shape", "node": {}, "material": material(serde_json::json!({ "hex": [0, 0, 0, 255] })),
        "shape": { "kind": "sphere", "radius": 1.0, "rings": 100_000, "segments": 100_000 },
    }]);
    std::fs::write(&spec_path, fine.to_string()).unwrap();
    let (_, stderr, ok) = kerf_direct(&["scene", spec_path.to_str().unwrap()]);
    assert!(!ok && stderr.contains("100000 by 100000"), "{stderr}");

    // And a texture that is not a PNG.
    std::fs::write(dir.path().join("t.png"), b"not a png").unwrap();
    fine["ops"] = serde_json::json!([{ "op": "texture", "path": "t.png" }]);
    std::fs::write(&spec_path, fine.to_string()).unwrap();
    let (_, stderr, ok) = kerf_direct(&["scene", spec_path.to_str().unwrap()]);
    assert!(!ok && stderr.contains("not a PNG"), "{stderr}");
    assert!(!dir.path().join("yard.glb").exists());
}

/// `kerf scene`, asked for a texture: a checkerboard of the two colours is written as a PNG
/// of the size asked, its cells the size the count makes them; one with grain is the same
/// picture for the same seed and another for another.
#[test]
fn kerf_scene_makes_a_texture_from_its_numbers() {
    let dir = tempfile::tempdir().unwrap();
    let made = |spec: serde_json::Value| -> (u32, u32, Vec<u8>) {
        let spec_path = dir.path().join("texture.json");
        std::fs::write(&spec_path, spec.to_string()).unwrap();
        let (stdout, stderr, ok) = kerf_direct(&["scene", spec_path.to_str().unwrap()]);
        assert!(ok, "kerf scene failed: stdout={stdout} stderr={stderr}");
        let said: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
        let file = std::fs::File::open(said["out"].as_str().unwrap()).unwrap();
        let mut reader = png::Decoder::new(std::io::BufReader::new(file))
            .read_info()
            .unwrap();
        let mut pixels = vec![0u8; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut pixels).unwrap();
        assert_eq!(info.color_type, png::ColorType::Rgb);
        assert_eq!(
            (&said["width"], &said["height"]),
            (&info.width.into(), &info.height.into())
        );
        pixels.truncate(info.buffer_size());
        (info.width, info.height, pixels)
    };

    let (a, b) = ([232u8, 234, 240], [44u8, 49, 64]);
    let (w, h, pixels) = made(serde_json::json!({
        "op": "texture", "kind": "checker", "width": 8, "height": 4, "out": "c.png",
        "a": a, "b": b, "cells": 2,
    }));
    assert_eq!((w, h), (8, 4));
    for y in 0..4 {
        for x in 0..8 {
            let at = (y * 8 + x) * 3;
            let wanted = if (x / 4 + y / 2) % 2 == 0 { a } else { b };
            assert_eq!(pixels[at..at + 3], wanted, "pixel {x},{y}");
        }
    }

    let wood = |seed: u64| {
        made(serde_json::json!({
            "op": "texture", "kind": "wood", "width": 32, "height": 32, "out": "w.png",
            "base": [150, 110, 70], "grain": [90, 60, 35], "planks": 4, "seed": seed,
        }))
        .2
    };
    let first = wood(7);
    assert_eq!(first, wood(7));
    assert_ne!(first, wood(8));

    // A texture with no pixels is refused.
    let spec_path = dir.path().join("texture.json");
    let none = serde_json::json!({
        "op": "texture", "kind": "checker", "width": 0, "height": 4, "out": "n.png",
        "a": a, "b": b, "cells": 2,
    });
    std::fs::write(&spec_path, none.to_string()).unwrap();
    let (_, stderr, ok) = kerf_direct(&["scene", spec_path.to_str().unwrap()]);
    assert!(!ok && stderr.contains("0 by 4"), "{stderr}");
    assert!(!dir.path().join("n.png").exists());

    // So is one of more cells than it could have pixels to show them with.
    let mut many = none.clone();
    many["width"] = 8.into();
    many["cells"] = i64::MAX.into();
    std::fs::write(&spec_path, many.to_string()).unwrap();
    let (_, stderr, ok) = kerf_direct(&["scene", spec_path.to_str().unwrap()]);
    assert!(!ok && stderr.contains("cells"), "{stderr}");
}

/// `kerf scene` with `op: "png"` writes a picture's raw bytes as a PNG that reads back as
/// those bytes, and refuses a file that is not of the size said.
#[test]
fn kerf_scene_writes_a_pictures_bytes_as_a_png_that_reads_back_as_them() {
    let dir = tempfile::tempdir().unwrap();
    for (width, height) in [(1u32, 1u32), (7, 3), (64, 33)] {
        // Every byte value, in no order a filter would flatten.
        let rgb: Vec<u8> = (0..width * height * 3)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        std::fs::write(dir.path().join("rgb.bin"), &rgb).unwrap();
        let spec = serde_json::json!({
            "op": "png", "rgb_path": "rgb.bin", "width": width, "height": height, "out": "out.png",
        });
        let spec_path = dir.path().join("png.json");
        std::fs::write(&spec_path, spec.to_string()).unwrap();
        let (stdout, stderr, ok) = kerf_direct(&["scene", spec_path.to_str().unwrap()]);
        assert!(ok, "kerf scene failed: stdout={stdout} stderr={stderr}");
        let file = std::fs::File::open(dir.path().join("out.png")).unwrap();
        let mut reader = png::Decoder::new(std::io::BufReader::new(file))
            .read_info()
            .unwrap();
        let mut pixels = vec![0u8; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut pixels).unwrap();
        pixels.truncate(info.buffer_size());
        assert_eq!(
            (info.width, info.height, info.color_type),
            (width, height, png::ColorType::Rgb)
        );
        assert_eq!(pixels, rgb);
    }
    let spec = serde_json::json!({
        "op": "png", "rgb_path": "rgb.bin", "width": 64, "height": 34, "out": "wrong.png",
    });
    let spec_path = dir.path().join("wrong.json");
    std::fs::write(&spec_path, spec.to_string()).unwrap();
    let (_, stderr, ok) = kerf_direct(&["scene", spec_path.to_str().unwrap()]);
    assert!(!ok && stderr.contains("6528"), "{stderr}");
    assert!(!dir.path().join("wrong.png").exists());
}

/// `kerf edit --dry-run --view` says what a script set and what the document then holds,
/// and writes nothing: each clip it set something of with the names of what it set and the
/// keyed values as the script writes them, and each clip it put there as whole.
#[test]
fn an_edit_script_is_run_and_what_it_set_is_said_beside_the_document_it_leaves() {
    let dir = tempfile::tempdir().unwrap();
    let document = "kerf 1\nproject name=\"p\"\n\nsequence main rate=24 size=320x180\n  track CAM video\n    clip cam gen=camera@1 at=0f dur=24f\n      set x={0f:0 12f:2}\n  track V1 video\n    clip m gen=mesh@1 at=0f dur=24f\n";
    let path = dir.path().join("project.kerf");
    std::fs::write(&path, document).unwrap();
    // A value keyed and then said outright is as it was last said, and one set in a loop's
    // body is as that line writes it.
    let script = "use main\nlet far = 4\nset cam pan=3 x={0f:1   0.5s:${far}:ease}\nset cam x=7\nfor c in [cam]\n  set ${c} z={0f:-2 1s:-3}\nend\nset cam reset=pan\nset m enabled=false\noverwrite gen=solid@1 at=30f dur=10f on=V1 as=sol color=#ff0000\n";
    let (stdout, stderr, ok) = kerf_direct_reading(
        script,
        &[
            "edit",
            path.to_str().unwrap(),
            "--script",
            "-",
            "--dry-run",
            "--view",
        ],
    );
    assert!(ok, "stderr={stderr} stdout={stdout}");
    let said: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        said["sets"],
        serde_json::json!([
            {"clip": "cam", "params": ["pan", "x"], "cleared": [], "written": {"x": "{0f:1   0.5s:4:ease}"}},
            {"clip": "cam", "params": ["x"], "cleared": [], "written": {}},
            {"clip": "cam", "params": ["z"], "cleared": [], "written": {"z": "{0f:-2 1s:-3}"}},
            {"clip": "cam", "params": ["pan"], "cleared": ["pan"], "written": {}},
            {"clip": "m", "params": ["enabled"], "cleared": [], "written": {}},
            {"clip": "sol", "whole": true},
        ])
    );
    let tracks = said["view"]["sequences"][0]["tracks"].as_array().unwrap();
    let cam = &tracks[0]["clips"][0];
    assert!(cam["props"].get("pan").is_none(), "{cam}");
    assert_eq!(cam["props"]["x"], 7.0);
    let keys: Vec<_> = cam["props"]["z"]
        .as_array()
        .unwrap()
        .iter()
        .map(|key| {
            (
                key["frame"].as_i64().unwrap(),
                key["value"].as_f64().unwrap(),
            )
        })
        .collect();
    assert_eq!(keys, [(0, -2.0), (24, -3.0)]);
    let on_v1 = tracks[1]["clips"].as_array().unwrap();
    assert_eq!(on_v1[0]["enabled"], false);
    assert_eq!(
        (&on_v1[1]["id"], &on_v1[1]["startFrame"]),
        (&"sol".into(), &30.into())
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), document);
}

/// `kerf worker` answers the commands written to it one after another as each would have
/// answered run by itself, a failure among them does not stop it, a command it does not
/// run it says so of, and it ends when its input does.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "a test starts the worker it speaks to, and waits for it to end"
)]
fn kerf_worker_answers_commands_as_they_answer_by_themselves() {
    use std::io::{BufRead, Write};
    let dir = tempfile::tempdir().unwrap();
    let texture = |out: &str, width: u32| {
        serde_json::json!({
            "op": "texture", "kind": "checker", "width": width, "height": 4, "out": out,
            "a": [1, 2, 3], "b": [4, 5, 6], "cells": 2,
        })
        .to_string()
    };
    std::fs::write(dir.path().join("good.json"), texture("by_worker.png", 8)).unwrap();
    std::fs::write(dir.path().join("alone.json"), texture("alone.png", 8)).unwrap();
    std::fs::write(dir.path().join("bad.json"), texture("bad.png", 0)).unwrap();
    let path = |name: &str| dir.path().join(name).to_str().unwrap().to_owned();

    let mut worker = Command::new(env!("CARGO_BIN_EXE_kerf"))
        .args(["--errors", "json", "worker"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("kerf runs");
    let mut to_worker = worker.stdin.take().unwrap();
    let mut from_worker = std::io::BufReader::new(worker.stdout.take().unwrap());
    let mut ask = |args: &[&str], cwd: Option<&Path>| -> serde_json::Value {
        let mut request = serde_json::json!({ "args": args });
        if let Some(cwd) = cwd {
            request["cwd"] = cwd.to_str().unwrap().into();
        }
        writeln!(to_worker, "{request}").unwrap();
        to_worker.flush().unwrap();
        let mut line = String::new();
        from_worker.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line}"))
    };

    let (alone, _, ok) = kerf_direct(&["scene", &path("alone.json")]);
    assert!(ok);
    let good = ask(&["scene", &path("good.json")], None);
    assert_eq!(good["code"], 0, "{good}");
    assert_eq!(
        good["stdout"]
            .as_str()
            .unwrap()
            .replace("by_worker.png", "alone.png"),
        alone
    );
    assert_eq!(
        std::fs::read(dir.path().join("by_worker.png")).unwrap(),
        std::fs::read(dir.path().join("alone.png")).unwrap()
    );

    // A failure is the failure the command has by itself, and the worker goes on.
    let (_, alone_stderr, ok) = kerf_direct(&["--errors", "json", "scene", &path("bad.json")]);
    assert!(!ok);
    let bad = ask(&["scene", &path("bad.json")], None);
    assert_eq!(bad["code"], 1, "{bad}");
    assert_eq!(bad["stderr"].as_str().unwrap(), alone_stderr.trim());
    let unread = ask(&["scene"], None);
    assert_eq!(unread["code"], 2, "{unread}");
    assert!(
        unread["stderr"].as_str().unwrap().contains("USAGE"),
        "{unread}"
    );

    // A command that reads its input, or is not one of the engine's own, is left to be
    // started by itself.
    for words in [&["check", "-"][..], &["contract"], &["world", "bake", "-"]] {
        assert_eq!(ask(words, None), serde_json::json!({ "unsupported": true }));
    }

    // A path that is not whole is from the folder the request names.
    let again = ask(&["scene", "good.json"], Some(dir.path()));
    assert_eq!(again["code"], 0, "{again}");
    let (alone_there, _, ok) = kerf_direct_in(Some(dir.path()), &["scene", "good.json"]);
    assert!(ok);
    assert_eq!(again["stdout"].as_str().unwrap(), alone_there);

    // And one that names no folder is from the folder the worker was started in, not from
    // the last one named.
    let nowhere = ask(&["scene", "good.json"], None);
    assert_eq!(nowhere["code"], 1, "{nowhere}");

    drop(to_worker);
    assert!(worker.wait().unwrap().success());
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "a test starts the worker it speaks to, and waits for it to end"
)]
fn kerf_worker_handles_check_catalog_inspect_edit_and_isolates_project_fonts() {
    use std::io::{BufRead, Write};
    let dir = tempfile::tempdir().unwrap();
    let doc = dir.path().join("project.kerf");
    std::fs::write(
        &doc,
        "kerf 1\nproject name=\"WorkerCheck\"\nsequence s1 name=\"Main\" rate=24 size=320x180 audio=48000 start=00:00:00:00\n  track V1 video\n    clip c1 gen=solid@1 at=00:00:00:00 dur=00:00:02:00\n      set color=#112233\n",
    )
    .unwrap();
    let script = dir.path().join("edit.kerf");
    std::fs::write(&script, "set c1 color=#445566\n").unwrap();

    let mut worker = Command::new(env!("CARGO_BIN_EXE_kerf"))
        .args(["--errors", "json", "worker"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("kerf runs");
    let mut to_worker = worker.stdin.take().unwrap();
    let mut from_worker = std::io::BufReader::new(worker.stdout.take().unwrap());
    let mut ask = |args: &[&str], cwd: Option<&Path>| -> serde_json::Value {
        let mut request = serde_json::json!({ "args": args });
        if let Some(cwd) = cwd {
            request["cwd"] = cwd.to_str().unwrap().into();
        }
        writeln!(to_worker, "{request}").unwrap();
        to_worker.flush().unwrap();
        let mut line = String::new();
        from_worker.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line}"))
    };

    // catalog --kind macro --json matches standalone output.
    let (alone_cat, _, ok) = kerf_direct(&["catalog", "--kind", "macro", "--json"]);
    assert!(ok);
    let worker_cat = ask(&["catalog", "--kind", "macro", "--json"], None);
    assert_eq!(worker_cat["code"], 0, "{worker_cat}");
    assert_eq!(worker_cat["stdout"].as_str().unwrap(), alone_cat);

    // check --view matches standalone output.
    let (alone_check, _, ok) = kerf_direct_in(Some(dir.path()), &["check", "--view"]);
    assert!(ok);
    let worker_check = ask(&["check", "--view"], Some(dir.path()));
    assert_eq!(worker_check["code"], 0, "{worker_check}");
    assert_eq!(worker_check["stdout"].as_str().unwrap(), alone_check);

    // inspect --at 0f matches standalone output.
    let (alone_inspect, _, ok) = kerf_direct_in(Some(dir.path()), &["inspect", "--at", "0f"]);
    assert!(ok);
    let worker_inspect = ask(&["inspect", "--at", "0f"], Some(dir.path()));
    assert_eq!(worker_inspect["code"], 0, "{worker_inspect}");
    assert_eq!(worker_inspect["stdout"].as_str().unwrap(), alone_inspect);

    // direct file-based edit runs in-process; --propose and stdin `-` stay unsupported.
    let worker_edit = ask(
        &["edit", "--script", "edit.kerf", "--view"],
        Some(dir.path()),
    );
    assert_eq!(worker_edit["code"], 0, "{worker_edit}");
    assert!(std::fs::read_to_string(&doc).unwrap().contains("#445566"));
    for words in [
        &["edit", "--script", "-"][..],
        &["edit", "--script", "edit.kerf", "--propose"][..],
    ] {
        assert_eq!(
            ask(words, Some(dir.path())),
            serde_json::json!({ "unsupported": true })
        );
    }

    // Projects with custom font dirs fall back to standalone so fonts never leak across projects.
    std::fs::create_dir_all(dir.path().join("fonts")).unwrap();
    for words in [&["check", "--view"][..], &["inspect", "--at", "0f"][..]] {
        assert_eq!(
            ask(words, Some(dir.path())),
            serde_json::json!({ "unsupported": true })
        );
    }

    drop(to_worker);
    assert!(worker.wait().unwrap().success());
}

/// `kerf world build`: a disc that slides right over a flat background, with no depth
/// measured, comes out as the background's shell and the disc as a body in front of it that
/// moves right; the files it names hold the meshes it counts.
#[test]
fn kerf_world_build_makes_a_shell_and_a_moving_layer_in_front_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let (w, h) = (64usize, 48usize);
    let mut observations = Vec::new();
    let mut mask_paths = Vec::new();
    for (frame, centre) in [20.0f64, 40.0].into_iter().enumerate() {
        let mut rgb = vec![0u8; w * h * 3];
        let mut mask = vec![0u8; w * h];
        for y in 0..h {
            for x in 0..w {
                let p = y * w + x;
                let on = (x as f64 - centre).powi(2) + (y as f64 - 24.0).powi(2) < 64.0;
                let colour = if on { [220, 40, 30] } else { [30, 60, 160] };
                rgb[p * 3..p * 3 + 3].copy_from_slice(&colour);
                mask[p] = u8::from(on) * 255;
            }
        }
        std::fs::write(dir.path().join(format!("f{frame}.rgb")), rgb).unwrap();
        std::fs::write(dir.path().join(format!("m{frame}.u8")), mask).unwrap();
        observations.push(serde_json::json!({
            "width": w, "height": h, "rgb_path": format!("f{frame}.rgb"),
            "camera": {}, "at": frame as f64 * 0.5,
        }));
        mask_paths.push(format!("m{frame}.u8"));
    }
    let spec = serde_json::json!({
        "observations": observations,
        "layers": [
            { "id": "disc", "mask_paths": mask_paths },
            { "id": "never_seen", "mask_paths": ["empty.u8", "empty.u8"] },
        ],
        "default_depth": 1.4, "fg_relief": 0.06,
        "bg_grid": [12, 8], "fg_grid": [8, 8], "atlas": [32, 32], "k_handles": 2,
        "out_dir": "out",
    });
    std::fs::write(dir.path().join("empty.u8"), vec![0u8; w * h]).unwrap();
    let spec_path = dir.path().join("build.json");
    std::fs::write(&spec_path, spec.to_string()).unwrap();

    let (stdout, stderr, ok) = kerf_direct(&["world", "build", spec_path.to_str().unwrap()]);
    assert!(
        ok,
        "kerf world build failed: stdout={stdout} stderr={stderr}"
    );
    let report: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    let objects = report["objects"].as_array().expect("objects");
    let ids: Vec<&str> = objects
        .iter()
        .map(|o| o["bake"]["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        ["bg_shell", "disc"],
        "a layer no frame shows is left out"
    );
    for object in objects {
        let count = |key: &str, each: u64| {
            std::fs::metadata(object[key].as_str().unwrap())
                .unwrap()
                .len()
                / each
        };
        let vertices = object["bake"]["vertex_count"].as_u64().unwrap();
        assert_eq!(count("positions_f64_path", 24), vertices);
        assert_eq!(count("uvs_f32_path", 8), vertices);
        assert_eq!(
            count("triangles_u32_path", 12),
            object["bake"]["triangle_count"].as_u64().unwrap()
        );
    }
    let (shell, disc) = (&objects[0], &objects[1]);
    assert!(shell["track"].as_array().unwrap().is_empty());
    assert_eq!(shell["bake"]["vertex_count"], 13 * 9);
    // The disc: twenty pixels right in half a second, at the same height and depth.
    let keys = disc["track"].as_array().unwrap();
    assert_eq!(keys.len(), 2, "{disc}");
    assert_eq!(keys[1]["at"], 0.5);
    let at = |key: usize, axis: usize| keys[key]["pose"]["t"][axis].as_f64().unwrap();
    assert!(at(1, 0) - at(0, 0) > 0.2, "it moves right: {keys:?}");
    assert!((at(1, 1) - at(0, 1)).abs() < 1e-6 && (at(1, 2) - at(0, 2)).abs() < 1e-6);
    // In front of the background it covers, back and all.
    let far = |o: &serde_json::Value, bound: &str| o["bake"][bound][2].as_f64().unwrap();
    assert!(far(disc, "bbox_max") < far(shell, "bbox_min"), "{report}");
    assert_eq!(disc["bake"]["handles"].as_array().unwrap().len(), 2);
    assert_eq!(
        std::fs::metadata(disc["cage_joints_path"].as_str().unwrap())
            .unwrap()
            .len(),
        disc["bake"]["vertex_count"].as_u64().unwrap() * 8
    );

    // A frame twice the size of the first, with its mask at that size and a depth smaller
    // than either, is read at the world's size: the world the same pictures make at one
    // size, the disc where it was.
    let twice = |plane: &[u8], each: usize| -> Vec<u8> {
        let mut out = Vec::with_capacity(plane.len() * 4);
        for y in 0..h * 2 {
            for x in 0..w * 2 {
                let p = ((y / 2) * w + x / 2) * each;
                out.extend_from_slice(&plane[p..p + each]);
            }
        }
        out
    };
    let read = |name: &str| std::fs::read(dir.path().join(name)).unwrap();
    std::fs::write(dir.path().join("f1_twice.rgb"), twice(&read("f1.rgb"), 3)).unwrap();
    std::fs::write(dir.path().join("m1_twice.u8"), twice(&read("m1.u8"), 1)).unwrap();
    let flat =
        |cells: usize| -> Vec<u8> { (0..cells).flat_map(|_| 1.4f32.to_le_bytes()).collect() };
    std::fs::write(dir.path().join("flat.f32"), flat(w * h)).unwrap();
    std::fs::write(dir.path().join("flat_small.f32"), flat(8 * 6)).unwrap();
    let built = |spec: &serde_json::Value| -> serde_json::Value {
        std::fs::write(&spec_path, spec.to_string()).unwrap();
        let (stdout, stderr, ok) = kerf_direct(&["world", "build", spec_path.to_str().unwrap()]);
        assert!(
            ok,
            "kerf world build failed: stdout={stdout} stderr={stderr}"
        );
        serde_json::from_str(stdout.trim()).unwrap()
    };
    let mut one_size = spec.clone();
    one_size["layers"] = serde_json::json!([{ "id": "disc", "mask_paths": ["m0.u8", "m1.u8"] }]);
    for frame in 0..2 {
        one_size["observations"][frame]["depth_f32_path"] = "flat.f32".into();
    }
    let mut mixed = one_size.clone();
    mixed["observations"][1]["width"] = (w * 2).into();
    mixed["observations"][1]["height"] = (h * 2).into();
    mixed["observations"][1]["rgb_path"] = "f1_twice.rgb".into();
    for frame in 0..2 {
        mixed["observations"][frame]["depth_f32_path"] = "flat_small.f32".into();
        mixed["observations"][frame]["depth_size"] = serde_json::json!([8, 6]);
    }
    mixed["layers"][0]["mask_paths"][1] = "m1_twice.u8".into();
    mixed["layers"][0]["mask_sizes"] = serde_json::json!([[w, h], [w * 2, h * 2]]);
    let (same, resized) = (built(&one_size), built(&mixed));
    for (a, b) in [(&same, &resized)] {
        assert_eq!(a["objects"][1]["bake"]["id"], "disc", "{a}");
        assert_eq!(b["objects"][1]["bake"]["id"], "disc", "{b}");
        assert_eq!(
            a["objects"][0]["bake"]["vertex_count"],
            b["objects"][0]["bake"]["vertex_count"]
        );
        for (key, axis) in [(0, 0), (0, 1), (0, 2), (1, 0), (1, 1), (1, 2)] {
            let t = |r: &serde_json::Value| {
                r["objects"][1]["track"][key]["pose"]["t"][axis]
                    .as_f64()
                    .unwrap()
            };
            assert!(
                (t(a) - t(b)).abs() < 0.02,
                "{key} {axis}: {} {}",
                t(a),
                t(b)
            );
        }
    }
    // Without its size said, a mask of another size is not the frame's.
    mixed["layers"][0]
        .as_object_mut()
        .unwrap()
        .remove("mask_sizes");
    std::fs::write(&spec_path, mixed.to_string()).unwrap();
    let (_, stderr, ok) = kerf_direct(&["world", "build", spec_path.to_str().unwrap()]);
    assert!(!ok && stderr.contains("bytes"), "{stderr}");

    // Two layers of one name, or a grid no picture has cells for, are refused and not built.
    for (key, value) in [
        (
            "layers",
            serde_json::json!([spec["layers"][0], spec["layers"][0]]),
        ),
        ("fg_grid", serde_json::json!([4294967296u64, 4294967296u64])),
    ] {
        let mut bad = spec.clone();
        bad[key] = value;
        std::fs::write(&spec_path, bad.to_string()).unwrap();
        let (_, stderr, ok) = kerf_direct(&["world", "build", spec_path.to_str().unwrap()]);
        assert!(!ok && !stderr.contains("panicked"), "{key}: {stderr}");
    }
}

/// `kerf picture` finds what in a picture is not its border's colour, and with only the
/// largest piece asked for leaves a speck out; guesses what the mask covers nearer than the
/// rest; and molds it into a closed relief no wider than the mask, as high as was asked.
#[test]
fn kerf_picture_masks_a_disc_puts_it_in_front_and_molds_it() {
    let dir = tempfile::tempdir().unwrap();
    let (w, h) = (64usize, 48usize);
    // Off the middle, so a picture read mirrored or upside down is not the same one.
    let from_disc = |x: f64, y: f64| ((x - 24.0).powi(2) + (y - 20.0).powi(2)).sqrt();
    let disc = |x: usize, y: usize| from_disc(x as f64, y as f64) < 12.0;
    let speck = |x: usize, y: usize| (4..8).contains(&x) && (38..42).contains(&y);
    let mut rgb = vec![0u8; w * h * 3];
    for y in 0..h {
        for x in 0..w {
            let colour = if disc(x, y) || speck(x, y) {
                [220, 40, 30]
            } else {
                [30, 60, 160]
            };
            rgb[(y * w + x) * 3..(y * w + x) * 3 + 3].copy_from_slice(&colour);
        }
    }
    std::fs::write(dir.path().join("p.rgb"), rgb).unwrap();
    let spec_path = dir.path().join("picture.json");
    let asked = |spec: serde_json::Value| -> serde_json::Value {
        std::fs::write(&spec_path, spec.to_string()).unwrap();
        let (stdout, stderr, ok) = kerf_direct(&["picture", spec_path.to_str().unwrap()]);
        assert!(ok, "kerf picture failed: stdout={stdout} stderr={stderr}");
        serde_json::from_str(stdout.trim()).unwrap()
    };
    let mask_of = |keep_largest: bool| -> Vec<u8> {
        asked(serde_json::json!({
            "op": "mask", "rgb_path": "p.rgb", "width": w, "height": h,
            "border_frac": 0.06, "threshold": 34.0, "keep_largest": keep_largest,
            "out": "mask.u8",
        }));
        std::fs::read(dir.path().join("mask.u8")).unwrap()
    };
    let every = mask_of(false);
    let largest = mask_of(true);
    assert_eq!(largest.len(), w * h);
    for p in 0..w * h {
        let (x, y) = (p % w, p / w);
        // The mask is smoothed, so the outermost pixel of a shape may fall either way.
        let well_inside = from_disc(x as f64, y as f64) < 10.0;
        let well_outside = from_disc(x as f64, y as f64) > 14.0;
        if well_inside {
            assert!(largest[p] != 0 && every[p] != 0, "the disc at {x},{y}");
        }
        if well_outside {
            assert_eq!(largest[p], 0, "nothing but the disc at {x},{y}");
            let by_the_speck = (3..9).contains(&x) && (37..43).contains(&y);
            assert!(
                every[p] == 0 || by_the_speck,
                "only disc and speck at {x},{y}"
            );
        }
    }
    assert!(
        (5..7).all(|x| (39..41).all(|y| every[y * w + x] != 0)),
        "the speck is in the mask of every piece"
    );

    asked(serde_json::json!({
        "op": "nearness", "rgb_path": "p.rgb", "width": w, "height": h,
        "mask": { "path": "mask.u8", "width": w, "height": h }, "out": "near.f32",
    }));
    let near: Vec<f32> = std::fs::read(dir.path().join("near.f32"))
        .unwrap()
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect();
    assert_eq!(near.len(), w * h);
    let nearest_behind = (0..w * h)
        .filter(|p| largest[*p] == 0)
        .map(|p| near[p])
        .fold(0.0f32, f32::max);
    let farthest_in_front = (0..w * h)
        .filter(|p| largest[*p] != 0)
        .map(|p| near[p])
        .fold(1.0f32, f32::min);
    assert!(
        nearest_behind < farthest_in_front && near.iter().all(|v| (0.0..=1.0).contains(v)),
        "{nearest_behind} {farthest_in_front}"
    );

    let mold = |mask: &str| {
        asked(serde_json::json!({
            "op": "mold", "rgb_path": "p.rgb", "width": w, "height": h,
            "mask": { "path": mask, "width": w, "height": h },
            "relief": 0.2, "grid": [32, 24], "solid_back": true,
            "out_positions": "pos.f64", "out_uvs": "uv.f64", "out_indices": "tri.u32",
        }))
    };
    let report = mold("mask.u8");
    let floats = |name: &str| -> Vec<f64> {
        std::fs::read(dir.path().join(name))
            .unwrap()
            .as_chunks::<8>()
            .0
            .iter()
            .map(|b| f64::from_le_bytes(*b))
            .collect()
    };
    let (positions, uvs) = (floats("pos.f64"), floats("uv.f64"));
    let indices: Vec<u32> = std::fs::read(dir.path().join("tri.u32"))
        .unwrap()
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| u32::from_le_bytes(*b))
        .collect();
    let vertices = report["vertices"].as_u64().unwrap() as usize;
    assert_eq!(report["closed"], true, "{report}");
    assert_eq!(positions.len(), vertices * 3);
    assert_eq!(uvs.len(), vertices * 2);
    assert_eq!(
        indices.len() as u64,
        report["triangles"].as_u64().unwrap() * 3
    );
    assert!(!indices.is_empty() && indices.iter().all(|i| (*i as usize) < vertices));
    // Every corner is where its place in the picture says, and none is off the disc by more
    // than a cell of the grid, two pixels wide.
    let mut highest = f64::MIN;
    for (corner, uv) in positions.chunks(3).zip(uvs.chunks(2)) {
        assert!(
            from_disc(uv[0] * 64.0, uv[1] * 48.0) < 12.0 + 3.0,
            "{corner:?} {uv:?}"
        );
        assert!((corner[0] - (uv[0] - 0.5) * 64.0 / 48.0).abs() < 1e-12);
        assert!((corner[1] - (0.5 - uv[1])).abs() < 1e-12);
        highest = highest.max(corner[2]);
    }
    assert!((highest - 0.2).abs() < 1e-6, "{highest}");
    let lowest = positions.chunks(3).map(|c| c[2]).fold(f64::MAX, f64::min);
    assert!(
        lowest < -0.02 && lowest > -0.2,
        "the back is behind the picture, and shallower than the front: {lowest}"
    );

    // A mask with nothing in it leaves no triangle.
    std::fs::write(dir.path().join("none.u8"), vec![0u8; w * h]).unwrap();
    assert_eq!(mold("none.u8")["triangles"], 0);

    // A picture file not of the size said is refused.
    std::fs::write(
        &spec_path,
        serde_json::json!({
            "op": "mask", "rgb_path": "p.rgb", "width": w + 1, "height": h,
            "border_frac": 0.06, "threshold": 34.0, "out": "mask.u8",
        })
        .to_string(),
    )
    .unwrap();
    let (_, stderr, ok) = kerf_direct(&["picture", spec_path.to_str().unwrap()]);
    assert!(!ok && stderr.contains("bytes"), "{stderr}");
}

/// `kerf picture` resizes a mask, a depth and a picture each as it is read, and cuts what a
/// mask covers into the middle of a square whose ground is the colour around the cut.
#[test]
fn kerf_picture_resizes_and_crops() {
    let dir = tempfile::tempdir().unwrap();
    let spec_path = dir.path().join("picture.json");
    let asked = |spec: serde_json::Value| {
        std::fs::write(&spec_path, spec.to_string()).unwrap();
        let (stdout, stderr, ok) = kerf_direct(&["picture", spec_path.to_str().unwrap()]);
        assert!(ok, "kerf picture failed: stdout={stdout} stderr={stderr}");
    };
    let resized_at = |what: &str,
                      src: Vec<u8>,
                      from: (usize, usize),
                      to: (usize, usize),
                      covered: Option<f64>| {
        std::fs::write(dir.path().join("src.bin"), src).unwrap();
        let mut spec = serde_json::json!({
            "op": "resize", "what": what,
            "src": { "path": "src.bin", "width": from.0, "height": from.1 },
            "width": to.0, "height": to.1, "out": "out.bin",
        });
        if let Some(covered) = covered {
            spec["covered"] = covered.into();
        }
        asked(spec);
        std::fs::read(dir.path().join("out.bin")).unwrap()
    };
    let resized = |what: &str, src: Vec<u8>, from: (usize, usize), to: (usize, usize)| {
        resized_at(what, src, from, to, None)
    };

    // A mask on over its left half is on over its left half at twice the size.
    let mask: Vec<u8> = (0..16).map(|p| if p % 4 < 2 { 1 } else { 0 }).collect();
    let larger = resized("mask", mask.clone(), (4, 4), (8, 8));
    assert_eq!(larger.len(), 64);
    for (p, on) in larger.iter().enumerate() {
        assert_eq!(*on, if p % 8 < 4 { 255 } else { 0 }, "at {p}");
    }
    // The fourth column is five sevenths under the mask: off, where four fifths is asked.
    let stricter = resized_at("mask", mask, (4, 4), (8, 8), Some(0.8));
    for (p, on) in stricter.iter().enumerate() {
        assert_eq!(*on, if p % 8 < 3 { 255 } else { 0 }, "at {p}");
    }

    // A depth is read between its values, end to end.
    let depth: Vec<u8> = [0f32, 1.0].iter().flat_map(|v| v.to_le_bytes()).collect();
    let longer: Vec<f32> = resized("depth", depth, (2, 1), (5, 1))
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect();
    assert_eq!(longer, [0.0, 0.25, 0.5, 0.75, 1.0]);

    // A picture of two colours keeps each at its own side, at half the size.
    let (red, blue) = ([220u8, 40, 30], [30u8, 60, 160]);
    let halves: Vec<u8> = (0..64)
        .flat_map(|p| if p % 8 < 4 { red } else { blue })
        .collect();
    let smaller = resized("rgb", halves, (8, 8), (4, 4));
    assert_eq!(smaller.len(), 4 * 4 * 3);
    let near =
        |pixel: &[u8], colour: [u8; 3]| pixel.iter().zip(colour).all(|(a, b)| a.abs_diff(b) <= 12);
    for row in smaller.chunks(12) {
        assert!(near(&row[0..3], red) && near(&row[9..12], blue), "{row:?}");
    }

    // An edge stays sharp in a picture made larger: it overshoots a little each side, which
    // no mean of the pixels around a place does.
    let edge: Vec<u8> = (0..8)
        .flat_map(|x| if x < 4 { [100u8; 3] } else { [150u8; 3] })
        .collect();
    let sharp = resized("rgb", edge, (8, 1), (32, 1));
    assert!(
        sharp.iter().any(|v| *v < 100) && sharp.iter().any(|v| *v > 150),
        "{sharp:?}"
    );
    assert_eq!((sharp[0], sharp[31 * 3]), (100, 150));

    // A red upright bar on blue, cut with half its size around it: the square's ground is
    // the blue around the bar, and the bar is in its middle, off the picture's own middle.
    let (w, h) = (40usize, 30usize);
    let bar = |x: usize, y: usize| (10..20).contains(&x) && (5..25).contains(&y);
    let mut rgb = Vec::new();
    let mut mask = Vec::new();
    for p in 0..w * h {
        rgb.extend_from_slice(if bar(p % w, p / w) { &red } else { &blue });
        mask.push(u8::from(bar(p % w, p / w)) * 255);
    }
    std::fs::write(dir.path().join("p.rgb"), rgb).unwrap();
    std::fs::write(dir.path().join("m.u8"), mask).unwrap();
    asked(serde_json::json!({
        "op": "crop", "rgb_path": "p.rgb", "width": w, "height": h,
        "mask": { "path": "m.u8", "width": w, "height": h },
        "size": 32, "pad_frac": 0.5, "out": "crop.u8",
    }));
    let square = std::fs::read(dir.path().join("crop.u8")).unwrap();
    assert_eq!(square.len(), 32 * 32 * 3);
    let at = |x: usize, y: usize| &square[(y * 32 + x) * 3..(y * 32 + x) * 3 + 3];
    for (x, y) in [(0, 0), (31, 0), (0, 31), (31, 31), (1, 16), (30, 16)] {
        assert_eq!(at(x, y), blue, "the ground at {x},{y}");
    }
    assert!(
        near(at(16, 16), red),
        "the bar in the middle: {:?}",
        at(16, 16)
    );
    assert!(
        near(at(16, 8), red) && near(at(16, 24), red) && near(at(16, 1), blue),
        "the bar is upright, with blue over it"
    );
    assert!(
        near(at(7, 16), blue) && near(at(24, 16), blue),
        "blue beside the bar"
    );

    // A wide cut with no margin sits in the square's middle from top to bottom too, and a
    // margin too large to count is the whole picture's.
    let wide: Vec<u8> = (0..w * h)
        .map(|p| u8::from((4..36).contains(&(p % w)) && (10..20).contains(&(p / w))) * 255)
        .collect();
    std::fs::write(dir.path().join("m.u8"), wide).unwrap();
    let crop = |pad_frac: f64| {
        asked(serde_json::json!({
            "op": "crop", "rgb_path": "p.rgb", "width": w, "height": h,
            "mask": { "path": "m.u8", "width": w, "height": h },
            "size": 32, "pad_frac": pad_frac, "out": "crop.u8",
        }));
        std::fs::read(dir.path().join("crop.u8")).unwrap()
    };
    let square = crop(0.0);
    let at = |x: usize, y: usize| &square[(y * 32 + x) * 3..(y * 32 + x) * 3 + 3];
    for y in (0..11).chain(21..32) {
        assert_eq!(at(10, y), blue, "the ground at row {y}");
    }
    assert_eq!(at(10, 16), red, "the bar, six pixels into the cut");
    assert_eq!(at(2, 16), blue);
    let all = crop(1e300);
    let at = |x: usize, y: usize| &all[(y * 32 + x) * 3..(y * 32 + x) * 3 + 3];
    assert!(
        near(at(12, 16), red) && near(at(26, 16), blue),
        "the whole picture"
    );
}

/// `kerf world observe`: under a camera that stands still, a disc that crosses a wall is what
/// moves, in the frames that show it there; asked for depth with nothing to measure it by,
/// it guesses one that puts the disc in front of the wall.
#[test]
fn kerf_world_observe_finds_what_moves_and_guesses_it_nearer() {
    let dir = tempfile::tempdir().unwrap();
    let (w, h) = (64usize, 48usize);
    let on = |frame: usize, x: usize, y: usize| {
        (x as f64 - (12.0 + 10.0 * frame as f64)).powi(2) + (y as f64 - 24.0).powi(2) < 49.0
    };
    let mut frames = Vec::new();
    for frame in 0..5 {
        let mut rgb = vec![0u8; w * h * 3];
        for y in 0..h {
            for x in 0..w {
                let colour = if on(frame, x, y) {
                    [220, 40, 30]
                } else {
                    [30, 60, 160]
                };
                rgb[(y * w + x) * 3..(y * w + x) * 3 + 3].copy_from_slice(&colour);
            }
        }
        std::fs::write(dir.path().join(format!("f{frame}.rgb")), rgb).unwrap();
        frames.push(serde_json::json!({ "rgb_path": format!("f{frame}.rgb") }));
    }
    let spec = serde_json::json!({
        "width": w, "height": h, "frames": frames,
        "find_movers": true, "estimate_depth": true, "out_dir": "out",
    });
    let spec_path = dir.path().join("observe.json");
    std::fs::write(&spec_path, spec.to_string()).unwrap();
    let (stdout, stderr, ok) = kerf_direct(&["world", "observe", spec_path.to_str().unwrap()]);
    assert!(
        ok,
        "kerf world observe failed: stdout={stdout} stderr={stderr}"
    );
    let report: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(report["depth"], "guessed", "{report}");
    for frame in 0..5 {
        let mask = std::fs::read(report["mask_paths"][frame].as_str().unwrap()).unwrap();
        let wrong = (0..w * h)
            .filter(|p| (mask[*p] != 0) != on(frame, p % w, p / w))
            .count();
        assert_eq!(wrong, 0, "frame {frame}: the mask is the disc");
        let depth: Vec<f32> = std::fs::read(report["depth_paths"][frame].as_str().unwrap())
            .unwrap()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect();
        let mean = |disc: bool| {
            let of: Vec<f32> = (0..w * h)
                .filter(|p| on(frame, p % w, p / w) == disc)
                .map(|p| depth[p])
                .collect();
            of.iter().sum::<f32>() / of.len() as f32
        };
        assert!(
            mean(true) < mean(false) - 0.5,
            "frame {frame}: {} {}",
            mean(true),
            mean(false)
        );
    }

    // Given the frames' motion layers as label maps half their size, what moves is what the
    // labels say is not the background, each pixel reading the label at its own place.
    let (lw, lh) = (w / 2, h / 2);
    let label_at = |frame: usize, x: usize, y: usize| -> u8 {
        if !on(frame, x * 2, y * 2) {
            0
        } else if x.is_multiple_of(2) {
            255
        } else {
            1
        }
    };
    let mut label_paths = Vec::new();
    for frame in 0..5 {
        let labels: Vec<u8> = (0..lw * lh)
            .map(|p| label_at(frame, p % lw, p / lw))
            .collect();
        std::fs::write(dir.path().join(format!("labels{frame}.u8")), labels).unwrap();
        label_paths.push(format!("labels{frame}.u8"));
    }
    let mut labelled = spec.clone();
    labelled["estimate_depth"] = false.into();
    labelled["layer_labels"] =
        serde_json::json!({ "width": lw, "height": lh, "paths": label_paths });
    std::fs::write(&spec_path, labelled.to_string()).unwrap();
    let (stdout, stderr, ok) = kerf_direct(&["world", "observe", spec_path.to_str().unwrap()]);
    assert!(
        ok,
        "kerf world observe failed: stdout={stdout} stderr={stderr}"
    );
    let report: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    for frame in 0..5 {
        let mask = std::fs::read(report["mask_paths"][frame].as_str().unwrap()).unwrap();
        let wrong = (0..w * h)
            .filter(|p| (mask[*p] != 0) != (label_at(frame, (p % w) / 2, (p / w) / 2) != 0))
            .count();
        assert_eq!(wrong, 0, "frame {frame}: the mask is the labels' own");
    }
    labelled["layer_labels"]["paths"] = serde_json::json!(["labels0.u8"]);
    std::fs::write(&spec_path, labelled.to_string()).unwrap();
    let (_, stderr, ok) = kerf_direct(&["world", "observe", spec_path.to_str().unwrap()]);
    assert!(
        !ok && stderr.contains("1 label maps for 5 frames"),
        "{stderr}"
    );

    // Asked for nothing, it says nothing moves and gives no depth.
    let mut idle = spec.clone();
    idle["find_movers"] = false.into();
    idle["estimate_depth"] = false.into();
    std::fs::write(&spec_path, idle.to_string()).unwrap();
    let (stdout, _, ok) = kerf_direct(&["world", "observe", spec_path.to_str().unwrap()]);
    let report: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert!(
        ok && report["depth"] == "none" && report.get("mask_paths").is_none(),
        "{report}"
    );
}

/// `kerf world observe` under a camera that travels: a wall with detail all over, at the
/// resting distance, slides across the picture as the camera moves sideways, and its depth
/// is measured from the frames. With a patch that goes its own way across the wall no depth
/// is given, and that is said. Cameras for some of the frames only are refused.
#[test]
fn kerf_world_observe_measures_depth_where_the_camera_travels_and_nothing_else_moves() {
    let dir = tempfile::tempdir().unwrap();
    let (w, h) = (96usize, 54usize);
    // A wall of soft waves of grey, by where on the wall they are.
    let wall = |x: i64, y: i64| -> u8 {
        let (x, y) = (x as f64, y as f64);
        (128.0 + 60.0 * (x * 0.35 + y * 0.21).sin() + 50.0 * (x * 0.11 - y * 0.4 + 1.0).sin()) as u8
    };
    let write = |mover: bool| -> serde_json::Value {
        let mut frames = Vec::new();
        for frame in 0..5usize {
            // A camera `x` frame widths to the right sees a wall at the resting distance
            // slid `x` widths to the left.
            let slid = 2 * frame as i64;
            let mut rgb = vec![0u8; w * h * 3];
            for y in 0..h {
                for x in 0..w {
                    let patch = mover
                        && (x as i64 - 10 - 14 * frame as i64).abs() < 8
                        && (y as i64 - 27).abs() < 8;
                    let colour = if patch {
                        [230, 30, 30]
                    } else {
                        [wall(x as i64 + slid, y as i64); 3]
                    };
                    rgb[(y * w + x) * 3..(y * w + x) * 3 + 3].copy_from_slice(&colour);
                }
            }
            std::fs::write(dir.path().join(format!("t{frame}.rgb")), rgb).unwrap();
            frames.push(serde_json::json!({
                "rgb_path": format!("t{frame}.rgb"),
                "camera": { "x": slid as f64 / w as f64 },
            }));
        }
        serde_json::json!({
            "width": w, "height": h, "frames": frames,
            "find_movers": true, "estimate_depth": true, "out_dir": "out",
        })
    };
    let spec_path = dir.path().join("observe.json");
    let observe = |spec: &serde_json::Value| {
        std::fs::write(&spec_path, spec.to_string()).unwrap();
        kerf_direct(&["world", "observe", spec_path.to_str().unwrap()])
    };

    let still = write(false);
    let (stdout, stderr, ok) = observe(&still);
    assert!(
        ok,
        "kerf world observe failed: stdout={stdout} stderr={stderr}"
    );
    let report: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(report["depth"], "measured", "{report}");
    assert!(
        report.get("mask_paths").is_none(),
        "nothing moves: {report}"
    );
    let resting = 0.5 / 20f64.to_radians().tan();
    let mut depth: Vec<f32> = std::fs::read(report["depth_paths"][2].as_str().unwrap())
        .unwrap()
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect();
    depth.sort_by(f32::total_cmp);
    let middle = f64::from(depth[depth.len() / 2]);
    assert!(
        (middle / resting - 1.0).abs() < 0.1,
        "{middle} for a wall {resting} away"
    );

    let (stdout, stderr, ok) = observe(&write(true));
    assert!(
        ok,
        "kerf world observe failed: stdout={stdout} stderr={stderr}"
    );
    let report: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(report["depth"], "flat_under_motion", "{report}");
    assert!(report.get("depth_paths").is_none(), "{report}");

    let mut some = still.clone();
    some["frames"][3].as_object_mut().unwrap().remove("camera");
    let (_, stderr, ok) = observe(&some);
    assert!(
        !ok && stderr.contains("camera") && !stderr.contains("panicked"),
        "{stderr}"
    );
}

/// `kerf world fill-depth` given a size no map has, or files that are not of the size
/// given, says so as a usage error and does not crash.
#[test]
fn kerf_world_fill_depth_refuses_a_size_its_files_are_not_of() {
    let dir = tempfile::tempdir().unwrap();
    let empty = dir.path().join("empty.u8");
    std::fs::write(&empty, [0u8; 4]).unwrap();
    // A size no map has is a usage error, not a crash.
    let (_, stderr, ok) = kerf_direct(&[
        "world",
        "fill-depth",
        "--size",
        "4294967296x4294967296",
        "--depth",
        empty.to_str().unwrap(),
        "--valid",
        empty.to_str().unwrap(),
        "--out",
        dir.path().join("filled.f32").to_str().unwrap(),
    ]);
    assert!(
        !ok && stderr.contains("--size") && !stderr.contains("panicked"),
        "{stderr}"
    );
    let (_, stderr, ok) = kerf_direct(&[
        "--errors",
        "json",
        "world",
        "fill-depth",
        "--size",
        "2x2",
        "--depth",
        empty.to_str().unwrap(),
        "--valid",
        empty.to_str().unwrap(),
        "--out",
        dir.path().join("filled.f32").to_str().unwrap(),
    ]);
    assert!(
        !ok && stderr.contains("\"USAGE\"") && stderr.contains("16"),
        "{stderr}"
    );
}

#[test]
fn kerf_world_bake_batch_two_objects_shares_observations() {
    let dir = tempfile::tempdir().unwrap();
    let w = 24u32;
    let h = 24u32;
    let positions = vec![
        [-0.5, -0.5, 0.0],
        [0.5, -0.5, 0.0],
        [-0.5, 0.5, 0.0],
        [0.5, 0.5, 0.0],
    ];
    let uvs = vec![[0.0f32, 0.0], [1.0, 0.0], [0.0, 1.0], [1.0, 1.0]];
    let triangles = vec![[0u32, 2, 3], [0, 3, 1]];

    // Shared RGB frames: left half warm orange (for obj_a), right half cool teal (for obj_b).
    let mut rgb = vec![0u8; (w * h * 3) as usize];
    let mut mask_a = vec![0u8; (w * h) as usize];
    let mut mask_b = vec![0u8; (w * h) as usize];
    for y in 0..h {
        for x in 0..w {
            let p = (y * w + x) as usize;
            if x < w / 2 {
                rgb[p * 3..p * 3 + 3].copy_from_slice(&[210, 120, 40]);
                mask_a[p] = 255;
            } else {
                rgb[p * 3..p * 3 + 3].copy_from_slice(&[40, 180, 190]);
                mask_b[p] = 255;
            }
        }
    }

    let atlas_a = dir.path().join("atlas_a.rgb");
    let atlas_b = dir.path().join("atlas_b.rgb");
    let batch_path = dir.path().join("batch_bake.json");
    let spec = serde_json::json!({
        "observations": [
            {
                "width": w,
                "height": h,
                "rgb_u8": rgb,
                "camera": { "x": 0.0, "y": 0.0, "z": 0.0, "pan": 0.0, "tilt": 0.0, "roll": 0.0, "fov": 40.0 }
            }
        ],
        "objects": [
            {
                "id": "bg_shell",
                "positions": positions,
                "uvs": uvs,
                "triangles": triangles,
                "valid_masks": [mask_a],
                "atlas_width": w,
                "atlas_height": h,
                "out_atlas_rgb_path": "atlas_a.rgb"
            },
            {
                "id": "fg_0",
                "positions": positions,
                "uvs": uvs,
                "triangles": triangles,
                "valid_masks": [mask_b],
                "atlas_width": w,
                "atlas_height": h,
                "out_atlas_rgb_path": "atlas_b.rgb"
            }
        ]
    });
    std::fs::write(&batch_path, serde_json::to_string(&spec).unwrap()).unwrap();

    // Passing `--out-atlas` alongside a batch spec must be rejected rather than silently ignored.
    let (_, err_flag, ok_flag) = kerf_direct(&[
        "world",
        "bake",
        batch_path.to_str().unwrap(),
        "--out-atlas",
        atlas_a.to_str().unwrap(),
    ]);
    assert!(
        !ok_flag && err_flag.contains("--out-atlas"),
        "expected --out-atlas rejection on batch spec, got stderr={err_flag}"
    );

    let (stdout, stderr, ok) = kerf_direct(&["world", "bake", batch_path.to_str().unwrap()]);
    assert!(
        ok,
        "batch kerf world bake failed: stdout={stdout} stderr={stderr}"
    );
    let rep: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    let objs = rep["objects"].as_array().expect("batch objects array");
    assert_eq!(objs.len(), 2, "rep={rep}");
    assert_eq!(objs[0]["id"], "bg_shell");
    assert_eq!(objs[1]["id"], "fg_0");
    assert!(objs[0]["observed_ratio"].as_f64().unwrap() > 0.35);
    assert!(objs[1]["observed_ratio"].as_f64().unwrap() > 0.35);

    let bytes_a = std::fs::read(&atlas_a).unwrap();
    let bytes_b = std::fs::read(&atlas_b).unwrap();
    assert_eq!(bytes_a.len(), (w * h * 3) as usize);
    assert_eq!(bytes_b.len(), (w * h * 3) as usize);
    // Inpainted single-color regions must stay distinct (orange vs teal).
    assert!(
        bytes_a[0] > 180 && bytes_a[2] < 70,
        "atlas_a={:?}",
        &bytes_a[..3]
    );
    assert!(
        bytes_b[0] < 70 && bytes_b[2] > 160,
        "atlas_b={:?}",
        &bytes_b[..3]
    );
}

#[test]
fn kerf_bundle_writes_valid_kpb1_multi_pass_and_still() {
    let dir = tempfile::tempdir().unwrap();
    let doc = dir.path().join("project.kerf");
    std::fs::write(
        &doc,
        concat!(
            "kerf 1\n",
            "project name=\"bundle_cli\"\n",
            "sequence s1 rate=24 size=320x180 audio=48000\n",
            "  track V1 video\n",
            "    clip bg gen=solid@1 at=0f dur=24f\n",
            "      set color=#223344\n",
            "  track V2 video\n",
            "    clip cube gen=mesh@1 at=0f dur=24f\n",
            "      set kind=box width=0.5 height=0.5 length=0.5 x={0f:-0.2 23f:0.2} y=0 z=2.0 color=#dd5533\n",
        ),
    )
    .unwrap();

    // 1. Default passes (`clay,depth,normals,ids,motion`) + default `include_bg=true` -> includes `bg`.
    let multi_out = dir.path().join("out/passes.kpb");
    let (stdout, stderr, ok) = kerf_direct(&[
        "bundle",
        doc.to_str().unwrap(),
        "--out",
        multi_out.to_str().unwrap(),
        "--size",
        "160x96",
        "--fps",
        "16",
        "--frames",
        "4",
    ]);
    assert!(ok, "kerf bundle failed: stdout={stdout} stderr={stderr}");
    let rep: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(rep["width"], 160);
    assert_eq!(rep["height"], 96);
    assert_eq!(rep["fps"], 16);
    assert_eq!(rep["frames"], 4);
    assert!(rep["bytes"].as_u64().unwrap() > 0);
    let raw = std::fs::read(&multi_out).unwrap();
    assert_eq!(&raw[..4], b"KPB1", "expected KPB1 magic header");
    let decoded = kerf_engine::render::still::read_multipass_bundle(&multi_out).unwrap();
    assert_eq!(
        (decoded.width, decoded.height, decoded.frames, decoded.fps),
        (160, 96, 4, 16)
    );
    let names: Vec<&str> = decoded.passes.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["clay", "depth", "normals", "ids", "motion", "bg"],
        "unexpected default bundle passes: {names:?}"
    );

    // 2. `--include-bg=false` + explicit `--passes` + `--still --at 6f`.
    let still_out = dir.path().join("still.kpb");
    let (stdout, stderr, ok) = kerf_direct(&[
        "bundle",
        doc.to_str().unwrap(),
        "--out",
        still_out.to_str().unwrap(),
        "--size",
        "128x72",
        "--still",
        "--at",
        "6f",
        "--passes",
        "clay,depth,ids",
        "--include-bg=false",
    ]);
    assert!(
        ok,
        "kerf bundle --still failed: stdout={stdout} stderr={stderr}"
    );
    let decoded_still = kerf_engine::render::still::read_multipass_bundle(&still_out).unwrap();
    assert_eq!(decoded_still.frames, 1);
    let still_names: Vec<&str> = decoded_still
        .passes
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(still_names, vec!["clay", "depth", "ids"]);

    // 3. Explicit bare `--include-bg` flag before positional project arg parses cleanly.
    let explicit_bg_out = dir.path().join("explicit_bg.kpb");
    let (_, stderr, ok) = kerf_direct(&[
        "bundle",
        "--include-bg",
        doc.to_str().unwrap(),
        "--out",
        explicit_bg_out.to_str().unwrap(),
        "--size",
        "128x72",
        "--still",
        "--passes",
        "clay",
    ]);
    assert!(ok, "bare --include-bg failed: stderr={stderr}");
    let decoded_bg = kerf_engine::render::still::read_multipass_bundle(&explicit_bg_out).unwrap();
    let bg_names: Vec<&str> = decoded_bg.passes.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(bg_names, vec!["clay", "bg"]);
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "end-to-end CLI test checks ffmpeg availability and runs `kerf world track`"
)]
fn kerf_world_track_help_and_smoke() {
    let (stdout, stderr, ok) = kerf_direct(&["world", "track", "--help"]);
    assert!(ok, "kerf world track --help failed: stderr={stderr}");
    assert!(
        stdout.contains("--no-split-cuts")
            && stdout.contains("--max-frames")
            && stdout.contains("--fov"),
        "expected track flags in help: {stdout}"
    );

    // Missing file fails cleanly.
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("nope.mp4");
    let (_, err_missing, ok_missing) = kerf_direct(&["world", "track", missing.to_str().unwrap()]);
    assert!(!ok_missing, "missing video must fail");
    assert!(
        err_missing.contains("not found"),
        "unexpected error: {err_missing}"
    );

    if Command::new("ffmpeg").arg("-version").output().is_err() {
        return;
    }
    let scene_doc = concat!(
        "kerf 1\n",
        "project name=\"track_cli_src\"\n",
        "sequence s1 rate=24 size=240x136 audio=48000\n",
        "  track V0 video\n",
        "    clip bg gen=solid@1 at=0f dur=12f\n",
        "      set color=#182436\n",
        "  track V1 video\n",
        "    clip b1 gen=mesh@1 at=0f dur=12f\n",
        "      set kind=box width=0.25 height=0.25 length=0.25 x=-0.5 y=-0.2 z=2.1 color=#e05544 rotate_y=20\n",
        "  track V2 video\n",
        "    clip b2 gen=mesh@1 at=0f dur=12f\n",
        "      set kind=box width=0.25 height=0.25 length=0.25 x=0.45 y=0.2 z=2.3 color=#44cc77 rotate_y=45\n",
        "  track V3 video\n",
        "    clip b3 gen=mesh@1 at=0f dur=12f\n",
        "      set kind=box width=0.25 height=0.25 length=0.25 x=0.0 y=-0.25 z=2.5 color=#eeaa33 rotate_y=65\n",
        "  track V_cam video\n",
        "    clip cam gen=camera@1 at=0f dur=12f\n",
        "      set fov=40 pan={0f:0 11f:8}\n",
    );
    let proj = kerf_lang::parse_document(scene_doc, kerf_model::Catalog::builtin())
        .unwrap()
        .project;
    let mp4 = dir.path().join("pan.mp4");
    kerf_engine::render::still::write_guide_mp4(
        &proj,
        Some("s1"),
        kerf_model::Pass::Picture,
        (240, 136),
        24,
        12,
        &mp4,
    )
    .expect("render smoke mp4");

    let (stdout, stderr, ok) = kerf_direct(&[
        "--dir",
        dir.path().to_str().unwrap(),
        "world",
        "track",
        "pan.mp4",
        "--no-split-cuts",
        "--max-frames",
        "8",
        "--fov",
        "40",
    ]);
    assert!(
        ok,
        "kerf world track failed: stdout={stdout} stderr={stderr}"
    );
    let res: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    let shots = res["shots"].as_array().expect("shots array");
    assert_eq!(shots.len(), 1, "res={res}");
    assert!(shots[0].get("shot_group").is_some(), "res={res}");
    assert!(shots[0].get("points_count").is_some(), "res={res}");
    assert!(res["script"].as_str().unwrap().contains("gen=camera@1"));
    // What the Python SDK reads of a track (`World.from_video(track_camera=True)`): each
    // shot's span, and each key's time and camera, by these names and as numbers.
    for span in ["start_secs", "end_secs"] {
        assert!(shots[0][span].is_number(), "{span}: res={res}");
    }
    let keys = shots[0]["keyframes"].as_array().expect("keyframes");
    assert!(keys.len() >= 2, "res={res}");
    for key in keys {
        for field in ["at_secs", "x", "y", "z", "pan", "tilt", "roll", "fov"] {
            assert!(key[field].is_number(), "{field}: key={key}");
        }
    }
    assert!(res.get("sampled").is_none(), "res={res}");

    // The frames a world is made from, as `kerf world frames` reads them: from the video's
    // first to its last, each a file of raw RGB, at the times the video shows them.
    let (stdout, stderr, ok) = kerf_direct(&[
        "--dir",
        dir.path().to_str().unwrap(),
        "world",
        "frames",
        "pan.mp4",
        "--max-frames",
        "5",
        "--out-dir",
        "read",
    ]);
    assert!(
        ok,
        "kerf world frames failed: stdout={stdout} stderr={stderr}"
    );
    let read: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(
        (read["width"].as_u64(), read["height"].as_u64()),
        (Some(240), Some(136))
    );
    assert_eq!(
        (read["fps"].as_f64(), read["frames_in_video"].as_u64()),
        (Some(24.0), Some(12))
    );
    let numbers: Vec<u64> = read["frame_numbers"]
        .as_array()
        .expect("frame numbers")
        .iter()
        .map(|n| n.as_u64().unwrap())
        .collect();
    assert_eq!(
        (numbers.len(), numbers[0], numbers[4]),
        (5, 0, 11),
        "{read}"
    );
    assert!(numbers.windows(2).all(|pair| pair[0] < pair[1]), "{read}");
    let times: Vec<f64> = read["times_secs"]
        .as_array()
        .expect("times")
        .iter()
        .map(|t| t.as_f64().unwrap())
        .collect();
    for (time, number) in times.iter().zip(&numbers) {
        assert!((time - *number as f64 / 24.0).abs() < 1e-3, "{read}");
    }
    assert_eq!(read["on_the_beat"], true);
    assert!((read["duration_secs"].as_f64().unwrap() - 11.0 / 24.0).abs() < 1e-3);
    let paths = read["frame_paths"].as_array().expect("frame paths");
    assert_eq!(paths.len(), 5);
    let frames: Vec<Vec<u8>> = paths
        .iter()
        .map(|path| std::fs::read(path.as_str().unwrap()).unwrap())
        .collect();
    assert!(frames.iter().all(|frame| frame.len() == 240 * 136 * 3));
    // The camera pans: the last frame is not the first.
    assert_ne!(frames[0], frames[4]);
    // Every frame read is one of those the motion layers are to be found on.
    let layers = &read["layers"];
    let among = layers["frame_numbers"].as_array().expect("layer frames");
    for (number, at) in numbers.iter().zip(layers["at"].as_array().expect("at")) {
        assert_eq!(among[at.as_u64().unwrap() as usize].as_u64(), Some(*number));
    }

    // Asked for the camera at the frames' times, the track says it at each: its own key at
    // a key's time, and between two keys a camera between theirs.
    let asked: Vec<String> = times.iter().map(|t| format!("{t:?}")).collect();
    let times_file = dir.path().join("times.txt");
    std::fs::write(&times_file, format!("{},0.1\n", asked.join(","))).unwrap();
    let (stdout, stderr, ok) = kerf_direct(&[
        "--dir",
        dir.path().to_str().unwrap(),
        "world",
        "track",
        "pan.mp4",
        "--no-split-cuts",
        "--max-frames",
        "8",
        "--fov",
        "40",
        &format!("--sample-at=@{}", times_file.display()),
        "--frame-size",
        "240x136",
    ]);
    assert!(
        ok,
        "kerf world track --sample-at failed: stdout={stdout} stderr={stderr}"
    );
    let res: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    let keys = res["shots"][0]["keyframes"].as_array().expect("keyframes");
    let sampled = res["sampled"].as_array().expect("sampled");
    assert_eq!(sampled.len(), 6, "res={res}");
    for (key, time) in sampled.iter().zip(&times) {
        assert_eq!(key["t"].as_f64(), Some(*time));
    }
    for field in ["x", "y", "z", "pan", "tilt", "roll", "fov"] {
        assert_eq!(sampled[0][field], keys[0][field], "{field}: res={res}");
        // The last frame's time is said to a millionth of a second, a hair before its key's.
        let (last, key) = (&sampled[4][field], &keys[keys.len() - 1][field]);
        assert!(
            (last.as_f64().unwrap() - key.as_f64().unwrap()).abs() < 1e-3,
            "{field}: res={res}"
        );
    }
    let around: Vec<f64> = keys
        .windows(2)
        .find(|pair| {
            pair[0]["at_secs"].as_f64() <= Some(0.1) && Some(0.1) <= pair[1]["at_secs"].as_f64()
        })
        .expect("keys around a tenth of a second")
        .iter()
        .map(|key| key["pan"].as_f64().unwrap())
        .collect();
    let pan = sampled[5]["pan"].as_f64().unwrap();
    assert!(
        around[0].min(around[1]) - 1e-9 <= pan && pan <= around[0].max(around[1]) + 1e-9,
        "res={res}"
    );

    let (_, stderr, ok) = kerf_direct(&[
        "--dir",
        dir.path().to_str().unwrap(),
        "world",
        "track",
        "pan.mp4",
        "--sample-at=0,1",
    ]);
    assert!(!ok && stderr.contains("--frame-size"), "{stderr}");
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "end-to-end CLI test checks ffmpeg availability and runs `kerf world segment`"
)]
fn kerf_world_segment_help_and_smoke() {
    let (stdout, stderr, ok) = kerf_direct(&["world", "segment", "--help"]);
    assert!(ok, "kerf world segment --help failed: stderr={stderr}");
    for flag in [
        "--max-frames",
        "--max-layers",
        "--work-width",
        "--from",
        "--to",
        "--out-dir",
        "--png",
    ] {
        assert!(stdout.contains(flag), "expected {flag} in help: {stdout}");
    }

    // Missing file fails cleanly.
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("nope.mp4");
    let (_, err_missing, ok_missing) =
        kerf_direct(&["world", "segment", missing.to_str().unwrap()]);
    assert!(!ok_missing, "missing video must fail");
    assert!(
        err_missing.contains("not found"),
        "unexpected error: {err_missing}"
    );

    if Command::new("ffmpeg").arg("-version").output().is_err() {
        return;
    }
    // A camera pans across a checkered wall a box stands before. A card with detail on it
    // slides slowly in front, and a box of plain colors crosses faster than the pan. The scene
    // is drawn with each and without: the pixels of each are the ones that differ.
    let scene = |card: bool, mover: bool| {
        let mut doc = String::from(concat!(
            "kerf 1\n",
            "project name=\"segment_cli_src\"\n",
            "sequence s1 rate=24 size=384x216 audio=48000\n",
            "  track V0 video\n",
            "    clip bg gen=solid@1 at=0f dur=24f\n",
            "      set color=#182436\n",
            "  track V1 video\n",
            "    clip wall gen=shape@1 at=0f dur=24f\n",
            "      set kind=rect width=6 height=3 fill_kind=checker fill=#c8b89a fill_2=#3a4a5c fill_cell=0.11 three_d=true z=1.0\n",
            "  track V2 video\n",
            "    clip stands gen=mesh@1 at=0f dur=24f\n",
            "      set kind=box width=0.2 height=0.3 length=0.2 x=0.6 y=-0.2 z=0.8 color=#eeaa33 rotate_y=45\n",
        ));
        if card {
            doc.push_str(concat!(
                "  track V3 video\n",
                "    clip card gen=shape@1 at=0f dur=24f\n",
                "      set kind=rect width=0.75 height=0.4 fill_kind=triangles fill=#e05544 fill_2=#f2e8d0 fill_3=#2a6fdb fill_line=0.03 three_d=true z=0.4 x={0f:-0.4 23f:-0.1} y=-0.22\n",
            ));
        }
        if mover {
            doc.push_str(concat!(
                "  track V4 video\n",
                "    clip mover gen=mesh@1 at=0f dur=24f\n",
                "      set kind=box width=0.3 height=0.3 length=0.3 x={0f:-0.8 23f:0.8} y=0.26 z=0.3 color=#e05544 rotate_y=30\n",
            ));
        }
        doc.push_str(concat!(
            "  track V_cam video\n",
            "    clip cam gen=camera@1 at=0f dur=24f\n",
            "      set fov=40 pan={0f:-4 23f:4}\n",
        ));
        kerf_lang::parse_document(&doc, kerf_model::Catalog::builtin())
            .unwrap()
            .project
    };
    let whole = scene(true, true);
    let mp4 = dir.path().join("pan.mp4");
    kerf_engine::render::still::write_guide_mp4(
        &whole,
        Some("s1"),
        kerf_model::Pass::Picture,
        (384, 216),
        24,
        24,
        &mp4,
    )
    .expect("render smoke mp4");

    let (stdout, stderr, ok) = kerf_direct(&[
        "--dir",
        dir.path().to_str().unwrap(),
        "world",
        "segment",
        "pan.mp4",
        "--out-dir",
        "layers",
        "--png",
    ]);
    assert!(
        ok,
        "kerf world segment failed: stdout={stdout} stderr={stderr}"
    );
    let res: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(
        (res["width"].as_u64(), res["height"].as_u64()),
        (Some(384), Some(216)),
        "res={res}"
    );
    assert_eq!(res["fps"], 24.0, "res={res}");
    assert_eq!(res["mode"], "homography_compensated", "res={res}");
    assert_eq!(res["ref_frame"], 6, "res={res}");
    let before = res["raw_border_mad"].as_f64().unwrap();
    let after = res["comp_border_mad"].as_f64().unwrap();
    assert!(
        after < 0.5 * before,
        "taking the pan out leaves the border much less changed: {before} to {after}"
    );
    let times: Vec<f64> = res["frame_times_secs"]
        .as_array()
        .expect("frame times")
        .iter()
        .map(|time| time.as_f64().unwrap())
        .collect();
    assert_eq!(times.len(), 12, "res={res}");
    // Numbered at the video's own rate where none is asked for.
    let numbers: Vec<i64> = times
        .iter()
        .map(|time| (time * 24.0).round() as i64)
        .collect();
    assert_eq!(
        res["frame_numbers"],
        serde_json::json!(numbers),
        "res={res}"
    );
    let layers = res["layers"].as_array().expect("layers");
    let kinds: Vec<(u64, &str)> = layers
        .iter()
        .map(|layer| {
            (
                layer["index"].as_u64().unwrap(),
                layer["kind"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        kinds,
        [(0, "background"), (1, "plane"), (255, "residual")],
        "the wall, the card, and the box no points are followed on: res={res}"
    );
    let chain = layers[0]["homographies_to_ref"]
        .as_array()
        .expect("homographies");
    assert_eq!(chain.len(), 12, "res={res}");
    assert_eq!(
        chain[6],
        serde_json::json!([1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]),
        "the reference frame is where it is"
    );
    assert_eq!(layers[0]["bboxes"].as_array().expect("boxes").len(), 12);
    let paths = res["label_paths"].as_array().expect("label paths");
    assert_eq!(paths.len(), 12, "res={res}");

    let drawer = |project| kerf_engine::render::still::drawer(project, Some("s1")).unwrap();
    let (whole, no_card, no_mover) = (
        drawer(&whole),
        drawer(&scene(false, true)),
        drawer(&scene(true, false)),
    );
    let rate = whole.rate();
    let differ = |a: &[u8; 4], b: &[u8; 4]| -> bool {
        (0..3)
            .map(|channel| u32::from(a[channel].abs_diff(b[channel])))
            .sum::<u32>()
            > 24
    };
    // How much of what is a thing's or is labelled as it is both.
    let overlap = |labels: &[u8], is: u8, truth: &[bool]| -> f64 {
        let (mut both, mut either) = (0usize, 0usize);
        for (label, truth) in labels.iter().zip(truth) {
            both += usize::from(*label == is && *truth);
            either += usize::from(*label == is || *truth);
        }
        both as f64 / either.max(1) as f64
    };
    let (mut cards, mut movers, mut background) = (Vec::new(), Vec::new(), 0usize);
    for (n, (time, path)) in times.iter().zip(paths).enumerate() {
        let path = Path::new(path.as_str().unwrap());
        assert!(
            path.is_absolute() && path.parent().unwrap().file_name().unwrap() == "layers",
            "{} is in --out-dir",
            path.display()
        );
        assert_eq!(
            path.file_name().unwrap().to_str().unwrap(),
            format!("labels_{n:04}.u8")
        );
        let labels = std::fs::read(path).unwrap();
        assert_eq!(labels.len(), 384 * 216, "a byte a pixel");
        assert!(
            labels.iter().all(|label| matches!(label, 0 | 1 | 255)),
            "every label is a layer's index"
        );
        assert!(
            std::fs::read(path.with_extension("png"))
                .unwrap()
                .starts_with(b"\x89PNG\r\n\x1a\n"),
            "--png writes a picture beside each label map"
        );
        let at = rate.time_of((time * 24.0).round() as i64);
        let shown = whole.frame(at, 1.0).rgba;
        let (bare_of_card, bare_of_mover) =
            (no_card.frame(at, 1.0).rgba, no_mover.frame(at, 1.0).rgba);
        // The box passes in front of the card: where both differ, the pixel is the box's.
        let mover: Vec<bool> = shown
            .as_chunks::<4>()
            .0
            .iter()
            .zip(bare_of_mover.as_chunks::<4>().0)
            .map(|(shown, bare)| differ(shown, bare))
            .collect();
        let card: Vec<bool> = shown
            .as_chunks::<4>()
            .0
            .iter()
            .zip(bare_of_card.as_chunks::<4>().0)
            .zip(&mover)
            .map(|((shown, bare), mover)| differ(shown, bare) && !mover)
            .collect();
        cards.push(overlap(&labels, 1, &card));
        movers.push(overlap(&labels, 255, &mover));
        background += labels.iter().filter(|label| **label == 0).count();
    }
    // Over the frames in which each is whole in the picture and the wall behind it is shown by
    // others.
    let card = cards[2..10].iter().sum::<f64>() / 8.0;
    assert!(
        card > 0.93,
        "the card is the layer in front: IoU {card} over the middle frames of {cards:?}"
    );
    let mover = movers[2..10].iter().sum::<f64>() / 8.0;
    assert!(
        mover > 0.88,
        "the crossing box is what no layer accounts for: IoU {mover} over the middle frames of {movers:?}"
    );
    let share = background as f64 / (12 * 384 * 216) as f64;
    assert!(
        (0.83..0.88).contains(&share),
        "the wall and the box that stands are the background: {share} of the pixels"
    );

    // A part of the shot, smaller, with no layer asked for but the background's, and no pictures.
    let (stdout, stderr, ok) = kerf_direct(&[
        "--dir",
        dir.path().to_str().unwrap(),
        "world",
        "segment",
        "pan.mp4",
        "--from",
        "0.25",
        "--to",
        "0.75",
        "--max-frames",
        "7",
        "--max-layers",
        "1",
        "--work-width",
        "256",
        "--frame-rate",
        "12",
    ]);
    assert!(
        ok,
        "kerf world segment of a part failed: stdout={stdout} stderr={stderr}"
    );
    let res: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(
        (res["width"].as_u64(), res["height"].as_u64()),
        (Some(256), Some(144)),
        "res={res}"
    );
    // Each sampled frame by its number as well as by its time, at the rate asked for: half
    // the video's 24 frames a second here.
    assert_eq!(
        res["frame_numbers"],
        serde_json::json!([3, 4, 5, 6, 7, 8, 9])
    );
    assert_eq!(
        res["frame_times_secs"],
        serde_json::json!([
            6.0 / 24.0,
            8.0 / 24.0,
            10.0 / 24.0,
            12.0 / 24.0,
            14.0 / 24.0,
            16.0 / 24.0,
            18.0 / 24.0
        ]),
        "seven frames from --from to --to"
    );
    let kinds: Vec<&str> = res["layers"]
        .as_array()
        .expect("layers")
        .iter()
        .map(|layer| layer["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        ["background", "residual"],
        "the card is then no layer's: res={res}"
    );
    let paths = res["label_paths"].as_array().expect("label paths");
    assert_eq!(paths.len(), 7, "res={res}");
    for path in paths {
        let path = Path::new(path.as_str().unwrap());
        assert_eq!(
            path.parent().unwrap().file_name().unwrap(),
            "pan_segment",
            "with no --out-dir, a folder named after the video"
        );
        assert_eq!(std::fs::metadata(path).unwrap().len(), 256 * 144);
        assert!(!path.with_extension("png").exists(), "no --png, no picture");
    }
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "a test runs the programs it checks, and git or FFmpeg to set itself up, and waits on each"
)]
fn kerf_look_exposes_rust_solvers_and_analyzers_as_json() {
    let Some(kerfd) = kerfd() else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::write(
        dir.join("project.kerf"),
        "kerf 1\nproject name=\"look_cli\"\n\n\
         sequence s1 rate=24 size=128x72 audio=48000\n  \
           track V1 video\n    \
             clip c1 gen=solid@1 at=0f dur=24f\n      \
               set color=#cc4422\n    \
             clip c2 gen=solid@1 at=24f dur=24f\n      \
               set color=#4488cc\n",
    )
    .unwrap();

    // 1. Frame query omits `imageBase64` by default and keeps it with `--images`.
    let (out_f, err_f, ok_f) = kerf(dir, &kerfd, &["look", r#"{"at":["4f"]}"#]);
    assert!(ok_f, "kerf look frame failed: {err_f}\n{out_f}");
    assert!(
        !out_f.contains("imageBase64"),
        "default look omits base64 images"
    );
    let (out_img, err_img, ok_img) = kerf(dir, &kerfd, &["look", "--images", r#"{"at":["4f"]}"#]);
    assert!(ok_img, "kerf look --images failed: {err_img}\n{out_img}");
    assert!(
        out_img.contains("imageBase64"),
        "--images retains inline base64 PNG"
    );

    // 2. Inline JSON query: numeric scopes at frame 4.
    let (out, err, ok) = kerf(dir, &kerfd, &["look", r#"{"at":["4f"],"scopes":true}"#]);
    assert!(ok, "kerf look scopes failed: {err}\n{out}");
    let scopes: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert!(
        scopes["readings"].as_array().is_some_and(|r| r.len() == 1),
        "{scopes}"
    );

    // 3. Stdin `-` query: Rust matchGrade solver returns structured CDL + script.
    let mut child = Command::new(env!("CARGO_BIN_EXE_kerf"))
        .arg("--dir")
        .arg(dir)
        .arg("--kerfd")
        .arg(&kerfd)
        .arg("--errors")
        .arg("json")
        .args(["look", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(br#"{"matchGrade":{"clip":"c1","targetAt":"28f"}}"#)
            .unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "kerf look matchGrade failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let graded: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        graded["script"]
            .as_str()
            .is_some_and(|s| s.contains("grade.cdl")),
        "{graded}"
    );
    assert!(graded["cdl"].is_object(), "{graded}");

    // 4. Invalid JSON and non-object JSON fail with USAGE code.
    let (_, bad_err, bad_ok) = kerf(dir, &kerfd, &["--errors", "json", "look", "not-json"]);
    assert!(!bad_ok);
    assert!(bad_err.contains("USAGE"), "{bad_err}");
    let (_, arr_err, arr_ok) = kerf(dir, &kerfd, &["--errors", "json", "look", "[]"]);
    assert!(!arr_ok);
    assert!(arr_err.contains("USAGE"), "{arr_err}");

    // 5. Unreachable kerfd propagates typed Refused error (`unreachable: true`).
    let unreach_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        unreach_dir.path().join("project.kerf"),
        "kerf 1\nproject name=\"unreach\"\n",
    )
    .unwrap();
    let (_, unreach_err, unreach_ok) = kerf(
        unreach_dir.path(),
        &unreach_dir.path().join("no-such-kerfd"),
        &["--errors", "json", "look", r#"{"at":["0f"],"scopes":true}"#],
    );
    assert!(!unreach_ok);
    let last_line = unreach_err.lines().last().unwrap_or("");
    let parsed: serde_json::Value = serde_json::from_str(last_line).expect(last_line);
    assert_eq!(parsed["error"]["unreachable"], true, "{parsed}");
}
