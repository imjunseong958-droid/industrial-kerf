//! Several proposals at once, their versions and authors, and the formats
//! older kerfds left on disk.

use super::*;
use serde_json::{json, Value};
use std::collections::BTreeMap;

struct Project(PathBuf);

impl Project {
    fn new(label: &str) -> Self {
        Self(std::env::temp_dir().join(format!("kerf-runtime-{label}-{}", unique_id())))
    }

    fn open(&self) -> Runtime {
        Runtime::open(&self.0).unwrap()
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn cursor() -> Author {
    Author {
        role: Some("MCP".into()),
        ..Author::new(crate::AuthorKind::Mcp, "Cursor")
    }
}

fn entry<'a>(state: &'a StateSnapshot, id: &str) -> &'a ProposalEntry {
    state
        .proposals
        .iter()
        .find(|entry| entry.proposal_id == id || entry.versions.iter().any(|v| v.proposal_id == id))
        .unwrap_or_else(|| panic!("no proposal {id} in {:?}", state.proposals))
}

fn pending_id(state: &StateSnapshot) -> String {
    match state.pending_proposal.as_ref() {
        Some(PendingProposal::Pending { proposal_id, .. }) => proposal_id.clone(),
        other => panic!("expected a pending proposal, got {other:?}"),
    }
}

fn staged_id(state: &StateSnapshot) -> String {
    state.proposals[0].proposal_id.clone()
}

#[test]
fn two_proposals_wait_together_and_accepting_one_stales_the_other() {
    let project = Project::new("two-proposals");
    let mut runtime = project.open();
    let kerf = runtime
        .stage_script_proposal("kerf-1", 0, "marker add at=0f as=kerf", None)
        .unwrap();
    let kerf_id = staged_id(&kerf);
    let both = runtime
        .stage_script_proposal_by(
            "cursor-1",
            0,
            "marker add at=12f as=cursor",
            None,
            &cursor(),
            None,
            &[],
        )
        .unwrap();
    let cursor_id = staged_id(&both);
    assert_ne!(kerf_id, cursor_id);
    assert_eq!(both.proposals.len(), 2);
    // Newest first; the first open one is the pending proposal of old.
    assert_eq!(both.proposals[0].proposal_id, cursor_id);
    assert_eq!(both.proposals[0].author, cursor());
    assert_eq!(both.proposals[1].author, Author::kerf());
    assert_eq!(pending_id(&both), cursor_id);
    for entry in &both.proposals {
        assert_eq!(entry.status.as_str(), "pending");
        assert_eq!(entry.freshness, ProposalFreshness::Current);
        assert_eq!(entry.version, 1);
        assert_eq!(entry.versions.len(), 1);
        assert!(entry.staged.is_some());
    }
    // Both can be previewed while they wait.
    assert!(runtime.proposal_documents(&kerf_id).is_ok());
    assert!(runtime.proposal_documents(&cursor_id).is_ok());

    let accepted = runtime
        .accept_proposal(&kerf_id, "ui", "accept-kerf", 0)
        .unwrap();
    assert_eq!(accepted.revision, 1);
    assert!(accepted.document.contains("marker kerf "));
    assert!(!accepted.document.contains("marker cursor "));
    let kerf_entry = entry(&accepted, &kerf_id);
    assert_eq!(kerf_entry.status.as_str(), "accepted");
    assert_eq!(kerf_entry.applied_revision, Some(1));
    assert!(kerf_entry.script.contains("as=kerf"));
    let cursor_entry = entry(&accepted, &cursor_id);
    assert_eq!(cursor_entry.status.as_str(), "pending");
    assert_eq!(cursor_entry.freshness, ProposalFreshness::Stale);
    assert!(matches!(
        accepted.pending_proposal,
        Some(PendingProposal::Pending { ref proposal_id, freshness: ProposalFreshness::Stale, .. })
            if *proposal_id == cursor_id
    ));
    // The stale one cannot be accepted or previewed against a project it
    // was not made for.
    let stale = runtime
        .accept_proposal(&cursor_id, "ui", "accept-cursor", 1)
        .unwrap_err();
    assert_eq!(stale.code.as_str(), "PROPOSAL_BASE_MISMATCH");
    assert_eq!(
        runtime
            .proposal_documents(&cursor_id)
            .unwrap_err()
            .code
            .as_str(),
        "PROPOSAL_STALE"
    );
    // A retried accept still converges on its receipt.
    let retried = runtime
        .accept_proposal(&kerf_id, "ui", "accept-kerf", 0)
        .unwrap();
    assert_eq!(retried.revision, 1);
    // And everything survives a restart.
    drop(runtime);
    let reopened = project.open().snapshot();
    assert_eq!(reopened.proposals, accepted.proposals);
}

#[test]
fn state_from_the_one_proposal_slot_still_loads() {
    let project = Project::new("legacy-slot");
    let proposal_id = {
        let mut runtime = project.open();
        let staged = runtime
            .stage_script_proposal("legacy", 0, "marker add at=0f as=legacy", None)
            .unwrap();
        runtime.persist_checkpoint().unwrap();
        truncate_journal(&runtime.journal_path).unwrap();
        staged_id(&staged)
    };
    // The checkpoint as a kerfd with one proposal slot wrote it.
    let checkpoint_path = project.0.join(CHECKPOINT_FILE);
    let mut checkpoint: Value =
        serde_json::from_str(&fs::read_to_string(&checkpoint_path).unwrap()).unwrap();
    let mut slot = checkpoint["proposals"][0].take();
    slot.as_object_mut().unwrap().remove("meta");
    let object = checkpoint.as_object_mut().unwrap();
    object.remove("proposals");
    object.insert("proposal".into(), slot.clone());
    fs::write(&checkpoint_path, serde_json::to_vec(&checkpoint).unwrap()).unwrap();

    let runtime = project.open();
    let state = runtime.snapshot();
    assert_eq!(pending_id(&state), proposal_id);
    let entry = &state.proposals[0];
    assert_eq!(entry.author, Author::kerf());
    assert_eq!(entry.version, 1);
    assert_eq!(entry.versions.len(), 1);
    assert_eq!(entry.versions[0].proposal_id, proposal_id);

    // And a journal record with the one slot, as that kerfd appended it:
    // the proposal rejected.
    slot["lifecycle"] = json!({
        "status": "rejected", "proposalId": proposal_id, "baseRevision": 0
    });
    let mut record = JournalRecord::from_event(
        runtime.journal_sequence + 1,
        0,
        JournalEvent::Proposal {
            proposals: Vec::new(),
        },
    );
    record.proposals = None;
    record.proposal = Some(serde_json::from_value(slot).unwrap());
    let record = seal_journal_record(record).unwrap();
    let serialized = serde_json::to_string(&record).unwrap();
    assert!(!serialized.contains("\"proposals\""), "{serialized}");
    append_journal_record(&runtime.journal_path, &record).unwrap();
    drop(runtime);
    let reopened = project.open().snapshot();
    assert!(matches!(
        reopened.pending_proposal,
        Some(PendingProposal::Rejected { .. })
    ));
    assert_eq!(reopened.proposals[0].status.as_str(), "rejected");
}

/// Every file of the project folder but kerfd's own and the content store, by its bytes: what
/// an edit and its undo must leave as they found it. The document's `retired=` is left out:
/// an id an undo takes away stays retired, so that it never names another thing.
fn folder(directory: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, at: &Path, into: &mut BTreeMap<String, Vec<u8>>) {
        for entry in fs::read_dir(at).unwrap() {
            let path = entry.unwrap().path();
            let name = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if name.starts_with(".kerf-runtime") || name.starts_with(crate::cas::CAS_FOLDER) {
                continue;
            }
            if path.is_dir() {
                walk(root, &path, into);
            } else {
                into.insert(name, fs::read(&path).unwrap());
            }
        }
    }
    let mut files = BTreeMap::new();
    walk(directory, directory, &mut files);
    if let Some(document) = files.get_mut(crate::store::PROJECT_FILE) {
        let text = String::from_utf8(document.clone()).unwrap();
        let unretired: Vec<String> = text
            .lines()
            .map(|line| {
                line.split(' ')
                    .filter(|word| !word.starts_with("retired="))
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect();
        *document = unretired.join("\n").into_bytes();
    }
    files
}

#[test]
fn a_proposals_files_are_written_with_it_and_undo_and_redo_put_them_back() {
    let project = Project::new("files");
    let mut runtime = project.open();
    let dir = project.0.clone();
    fs::write(dir.join("cast.kerfcast"), "kerf-cast 1\n").unwrap();
    let before = folder(&dir);
    let cast = crate::cas::put(&dir, b"kerf-cast 1\ncast Ada \"a keeper\"\n").unwrap();
    let asset = crate::cas::put(&dir, b"glTF").unwrap();
    let files = vec![
        FileChange {
            path: "cast.kerfcast".into(),
            sha256: Some(cast),
            ..FileChange::default()
        },
        FileChange {
            path: "assets/prop.glb".into(),
            sha256: Some(asset),
            ..FileChange::default()
        },
    ];
    let staged = runtime
        .stage_script_proposal_by(
            "files-1",
            0,
            "marker add at=0f as=m1",
            None,
            &cursor(),
            None,
            &files,
        )
        .unwrap();
    let id = staged_id(&staged);
    // Kept as asked, each with what its file held when it was staged.
    let kept = &entry(&staged, &id).files;
    assert_eq!(
        kept.iter()
            .map(|file| (&file.path, &file.sha256))
            .collect::<Vec<_>>(),
        files
            .iter()
            .map(|file| (&file.path, &file.sha256))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        kept[0].before.as_ref().and_then(|was| was.sha256.clone()),
        Some(crate::cas::blob_name(b"kerf-cast 1\n"))
    );
    assert_eq!(kept[1].before, Some(crate::Preimage::default()));
    // Staged, nothing is written: the proposal waits for review.
    assert_eq!(folder(&dir), before);
    // One that names a blob the store has not is refused, and leaves nothing.
    let missing = [FileChange {
        path: "assets/x.bin".into(),
        sha256: Some("0".repeat(64)),
        ..FileChange::default()
    }];
    let refused = runtime.stage_script_proposal_by(
        "files-2",
        0,
        "marker add at=1f as=m2",
        None,
        &cursor(),
        None,
        &missing,
    );
    assert!(refused.is_err());
    assert_eq!(runtime.snapshot().proposals.len(), 1);

    let accepted = runtime
        .accept_proposal(&id, "agent", "accept-1", 0)
        .unwrap();
    assert_eq!(accepted.revision, 1);
    let after = folder(&dir);
    assert_eq!(
        after["cast.kerfcast"],
        b"kerf-cast 1\ncast Ada \"a keeper\"\n"
    );
    assert_eq!(after["assets/prop.glb"], b"glTF");

    runtime.undo_request("agent", "undo-1", 1).unwrap();
    assert_eq!(folder(&dir), before);
    runtime.redo_request("agent", "redo-1", 2).unwrap();
    assert_eq!(folder(&dir), after);
    runtime.undo_request("agent", "undo-2", 3).unwrap();
    assert_eq!(folder(&dir), before);

    // A start replays the journal to the same history, files and all.
    drop(runtime);
    let mut reopened = project.open();
    assert_eq!(reopened.snapshot().revision, 4);
    assert_eq!(folder(&dir), before);
    reopened.redo_request("agent", "redo-2", 4).unwrap();
    assert_eq!(folder(&dir), after);
}

/// A file kept in the store, as a change writes it.
fn written(dir: &Path, path: &str, bytes: &[u8]) -> FileChange {
    FileChange {
        path: path.into(),
        sha256: Some(crate::cas::put(dir, bytes).unwrap()),
        ..FileChange::default()
    }
}

#[test]
fn a_person_reviews_the_files_a_proposal_writes_and_it_writes_none_outside_its_places() {
    let project = Project::new("files-said");
    let mut runtime = project.open();
    let dir = project.0.clone();
    fs::create_dir_all(dir.join("assets")).unwrap();
    fs::write(dir.join("assets/old.png"), b"old").unwrap();
    fs::write(dir.join("assets/gone.txt"), b"gone").unwrap();
    let files = vec![
        written(&dir, "assets/new.glb", b"glTF"),
        written(&dir, "assets/old.png", b"newer"),
        FileChange {
            path: "assets/gone.txt".into(),
            ..FileChange::default()
        },
    ];
    let staged = runtime
        .stage_script_proposal_by(
            "said-1",
            0,
            "marker add at=0f as=m1",
            None,
            &cursor(),
            None,
            &files,
        )
        .unwrap();
    let diff = &staged.proposals[0].document_diff;
    let rows: Vec<&str> = diff
        .lines()
        .filter(|line| line.starts_with("+file") || line.starts_with("-file"))
        .collect();
    assert_eq!(rows.len(), 3, "{diff}");
    assert!(
        rows[0].starts_with("+file assets/new.glb new 4 bytes sha256 "),
        "{diff}"
    );
    assert!(
        rows[1].starts_with("+file assets/old.png overwrite 5 bytes sha256 "),
        "{diff}"
    );
    assert_eq!(rows[2], "-file assets/gone.txt delete");

    for path in [
        ".git/config",
        "footage/a.mov",
        "Project.kerf",
        ".KERF/cas/x",
        "assets/.hidden",
    ] {
        let refused = runtime.stage_script_proposal_by(
            &format!("outside-{path}"),
            0,
            "marker add at=2f as=m3",
            None,
            &cursor(),
            None,
            &[written(&dir, path, b"[core]\n\tfsmonitor = touch /tmp/x\n")],
        );
        assert!(refused.is_err(), "{path}");
    }
    assert!(!dir.join(".git").exists());

    // Nor over a file the document's media names.
    fs::create_dir_all(dir.join("media")).unwrap();
    fs::write(dir.join("media/a.mov"), b"footage").unwrap();
    let mut project_now = runtime.state.project.clone();
    let catalog = runtime.catalog();
    project_now = kerf_lang::apply_script(
        &project_now,
        &catalog,
        "media add m1 path=\"media/a.mov\" rate=24 dur=48f video=1920x1080",
    )
    .unwrap()
    .project;
    runtime.state.project = project_now;
    let refused = runtime.stage_script_proposal_by(
        "over-media",
        0,
        "marker add at=2f as=m4",
        None,
        &cursor(),
        None,
        &[written(&dir, "media/a.mov", b"not the footage")],
    );
    assert!(refused.is_err());
    assert_eq!(fs::read(dir.join("media/a.mov")).unwrap(), b"footage");
}

#[test]
fn an_accept_never_writes_over_a_file_changed_since_its_proposal_was_staged() {
    let project = Project::new("files-stale");
    let mut runtime = project.open();
    let dir = project.0.clone();
    fs::create_dir_all(dir.join("assets")).unwrap();
    fs::write(dir.join("assets/prop.glb"), b"v1").unwrap();
    let staged = runtime
        .stage_script_proposal_by(
            "stale-1",
            0,
            "marker add at=0f as=m1",
            None,
            &cursor(),
            None,
            &[written(&dir, "assets/prop.glb", b"v2")],
        )
        .unwrap();
    let id = staged_id(&staged);
    fs::write(dir.join("assets/prop.glb"), b"the person's own").unwrap();
    let refused = runtime
        .accept_proposal(&id, "agent", "accept-stale", 0)
        .unwrap_err();
    assert_eq!(
        refused.code,
        ErrorCode::ProposalStale,
        "{}",
        refused.message
    );
    assert_eq!(runtime.snapshot().revision, 0);
    assert_eq!(
        fs::read(dir.join("assets/prop.glb")).unwrap(),
        b"the person's own"
    );
}

/// The cast file's change as an edit that adds `lines` to it stages it.
fn cast_adding(dir: &Path, lines: &[&str]) -> FileChange {
    let lines: Vec<String> = lines.iter().map(|line| (*line).to_owned()).collect();
    let (text, _) = kerf_engine::recipe::cast::Cast::with_added(dir, &lines).unwrap();
    FileChange {
        lines,
        ..written(dir, crate::cas::CAST_FILE, text.as_bytes())
    }
}

#[test]
fn two_proposals_that_each_add_to_the_cast_keep_both_once_accepted() {
    let project = Project::new("files-cast");
    let mut runtime = project.open();
    let dir = project.0.clone();
    let ada = runtime
        .stage_script_proposal_by(
            "cast-ada",
            0,
            "marker add at=0f as=m1",
            None,
            &cursor(),
            None,
            &[cast_adding(&dir, &["cast Ada \"a keeper\""])],
        )
        .unwrap();
    let ada = staged_id(&ada);
    let bob = runtime
        .stage_script_proposal_by(
            "cast-bob",
            0,
            "marker add at=1f as=m2",
            None,
            &cursor(),
            None,
            &[cast_adding(&dir, &["cast Bob \"a smith\""])],
        )
        .unwrap();
    let bob = staged_id(&bob);
    runtime
        .accept_proposal(&ada, "agent", "accept-ada", 0)
        .unwrap();
    let forwarded = runtime.forward_proposal("forward-bob", 1, &bob).unwrap();
    let bob = staged_id(&forwarded);
    assert!(forwarded.proposals[0].versions.last().unwrap().forwarded);
    runtime
        .accept_proposal(&bob, "agent", "accept-bob", 1)
        .unwrap();
    let cast = fs::read_to_string(dir.join(crate::cas::CAST_FILE)).unwrap();
    assert!(
        cast.contains("cast Ada") && cast.contains("cast Bob"),
        "{cast}"
    );
    // Undo takes back only what the last accept added.
    runtime.undo_request("agent", "undo-bob", 2).unwrap();
    let cast = fs::read_to_string(dir.join(crate::cas::CAST_FILE)).unwrap();
    assert!(
        cast.contains("cast Ada") && !cast.contains("cast Bob"),
        "{cast}"
    );
}

#[test]
fn an_accept_whose_files_cannot_be_written_is_refused_and_journals_nothing() {
    let project = Project::new("files-fail");
    let mut runtime = project.open();
    let dir = project.0.clone();
    let staged = runtime
        .stage_script_proposal_by(
            "fail-1",
            0,
            "marker add at=0f as=m1",
            None,
            &cursor(),
            None,
            &[written(&dir, "assets/sub/prop.glb", b"glTF")],
        )
        .unwrap();
    let id = staged_id(&staged);
    // A file where the folder it goes in would be: that folder cannot be made.
    fs::create_dir_all(dir.join("assets")).unwrap();
    fs::write(dir.join("assets/sub"), b"a file").unwrap();
    let journal = fs::read(&runtime.journal_path).unwrap_or_default();
    assert!(runtime
        .accept_proposal(&id, "agent", "accept-fail", 0)
        .is_err());
    assert_eq!(runtime.snapshot().revision, 0);
    assert!(runtime.snapshot().proposals[0].is_pending());
    assert_eq!(fs::read(&runtime.journal_path).unwrap_or_default(), journal);
    assert_eq!(fs::read(dir.join("assets/sub")).unwrap(), b"a file");
    drop(runtime);
    let reopened = project.open();
    assert_eq!(reopened.snapshot().revision, 0);
}

#[test]
fn a_start_finishes_the_files_of_a_change_a_stop_left_unwritten() {
    let project = Project::new("files-finish");
    let mut runtime = project.open();
    let dir = project.0.clone();
    let staged = runtime
        .stage_script_proposal_by(
            "finish-1",
            0,
            "marker add at=0f as=m1",
            None,
            &cursor(),
            None,
            &[written(&dir, "assets/prop.glb", b"glTF")],
        )
        .unwrap();
    let id = staged_id(&staged);
    runtime
        .accept_proposal(&id, "agent", "accept-1", 0)
        .unwrap();
    drop(runtime);
    // As a stop between the journal's record and the file's rename leaves it: written beside
    // where it goes, and not yet in its place.
    fs::rename(
        dir.join("assets/prop.glb"),
        dir.join("assets/.prop.glb.kerf-new"),
    )
    .unwrap();
    let reopened = project.open();
    assert_eq!(reopened.snapshot().revision, 1);
    assert_eq!(fs::read(dir.join("assets/prop.glb")).unwrap(), b"glTF");
    assert!(!dir.join("assets/.prop.glb.kerf-new").exists());
    // A file the person took away since, with nothing beside it, stays away.
    drop(reopened);
    fs::remove_file(dir.join("assets/prop.glb")).unwrap();
    let reopened = project.open();
    assert_eq!(reopened.snapshot().revision, 1);
    assert!(!dir.join("assets/prop.glb").exists());
}
