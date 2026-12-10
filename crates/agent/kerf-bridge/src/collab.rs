//! Collaboration over Git for the editor. One worker runs every git
//! operation in order, off the GUI thread and off kerfd's actor; kerfd
//! itself merges and switches branches, since those rewrite `project.kerf`.
//! Network and staging (which hashes new media) happen here, never inside
//! kerfd. Live sync runs on the same worker between commands.

use crate::event::{CollabStatus, CollabSync, Event, SyncReport};
use crate::wake::Outbox;
use crate::{emit, key, media, Command, Shared};
use kerf_collab::git::{self, CollabError};
use kerf_runtime::{RuntimeClient, RuntimeError, StateSnapshot};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How often live sync runs unless asked otherwise.
const DEFAULT_INTERVAL: Duration = Duration::from_secs(10);
/// How long after an edit live sync waits for the next one before syncing.
const EDIT_DELAY: Duration = Duration::from_secs(3);
/// How long kerfd may take to commit and merge, or switch branches.
const COLLAB_TIMEOUT: Duration = Duration::from_secs(60);
/// How often the worker looks at the clock and the project between
/// commands.
const TICK: Duration = Duration::from_millis(250);

/// A read-only `git` in `dir` that takes no locks: its trimmed output, or
/// `None` when it fails or prints nothing.
#[expect(
    clippy::disallowed_methods,
    reason = "short-lived and waited on: a read-only git that takes no locks"
)]
pub(crate) fn git_text(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Process::new("git")
        .arg("-C")
        .arg(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("LC_ALL", "C")
        .args(args)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (output.status.success() && !text.is_empty()).then_some(text)
}

fn text(error: CollabError) -> String {
    error.message
}

/// What kerfd says a merge or a switch did, as the report it begins: kerf-collab's report is
/// JSON in kerfd's answer, read here once. Each field reads on its own ([`SyncReport`] says
/// how), and what kerfd has to say beyond them is kept as it said it.
fn kerfds_report(said: Value) -> SyncReport {
    serde_json::from_value(said).unwrap_or_default()
}

fn count(dir: &Path, range: &str) -> u32 {
    git_text(dir, &["rev-list", "--count", range])
        .and_then(|count| count.parse().ok())
        .unwrap_or(0)
}

/// Whether the branch has commits its remote lacks, or has never been
/// published to a remote it could be.
fn unpushed(dir: &Path) -> bool {
    if git::branch(dir).is_none()
        || git_text(dir, &["rev-parse", "--verify", "-q", "HEAD"]).is_none()
    {
        return false;
    }
    match git::upstream(dir) {
        None => git::remote_name(dir).is_some(),
        Some(_) => count(dir, "@{upstream}..HEAD") > 0,
    }
}

/// Branches to switch to: local ones, and the remote's, which a switch
/// checks out tracking it.
fn all_branches(dir: &Path, local: &[String]) -> Vec<String> {
    let mut branches = local.to_vec();
    if let Some(remote) = git::remote_name(dir) {
        let prefix = format!("refs/remotes/{remote}");
        let remote_branches = git_text(
            dir,
            &["for-each-ref", "--format=%(refname:lstrip=3)", &prefix],
        )
        .unwrap_or_default();
        branches.extend(
            remote_branches
                .lines()
                .filter(|name| !name.is_empty() && *name != "HEAD")
                .map(str::to_owned),
        );
    }
    branches.sort();
    branches.dedup();
    branches
}

/// The program git runs to merge `project.kerf`, as kerfd chooses it: the
/// `KERF_MERGE_DRIVER` override, else this bridge's kerfd.
fn merge_driver(binary: &Path) -> Option<PathBuf> {
    let program = std::env::var_os("KERF_MERGE_DRIVER")
        .map(PathBuf::from)
        .unwrap_or_else(|| binary.to_owned());
    kerf_paths::program_path(&program, std::env::var_os("PATH").as_deref())
}

/// The collaboration worker's state; see [`run`].
struct Collab {
    directory: PathBuf,
    driver: Option<PathBuf>,
    tx: Outbox,
    /// The runtime worker, asked to republish after the project changed.
    runtime: SyncSender<Command>,
    shared: Arc<Shared>,
    /// kerfd, with time for merges; made when first needed.
    client: Option<RuntimeClient>,
    gh: bool,
    /// Non-blocking startup probe for `gh` availability so slow external CLI/keychain lookups
    /// never delay the initial Git status.
    gh_probe: Option<Receiver<bool>>,
    live: bool,
    interval: Duration,
    next_cycle: Instant,
    /// When live sync follows the last edit.
    edited: Option<Instant>,
    /// The bridge's project generation last seen.
    generation: u64,
    /// kerfd's revision after the last sync, so a sync's own change is not
    /// taken for an edit.
    synced: Option<u64>,
    /// The last `collab` status emitted.
    status: Option<CollabStatus>,
    /// The failure the editor shows: live sync does not repeat it, and
    /// reports `done` once a sync succeeds so the editor clears it.
    failure: Option<String>,
    /// Stages are not reported.
    quiet: bool,
}

/// Run collaboration commands and live sync for the project in `directory`
/// until the bridge closes.
pub(crate) fn run(
    directory: PathBuf,
    binary: PathBuf,
    rx: Receiver<Command>,
    runtime: SyncSender<Command>,
    tx: Outbox,
    shared: Arc<Shared>,
) {
    let mut collab = Collab::new(directory, &binary, runtime, tx, shared);
    let (gh_tx, gh_rx) = std::sync::mpsc::sync_channel(1);
    if std::thread::Builder::new()
        .name("bridge:gh-probe".into())
        .spawn(move || {
            let _ = gh_tx.send(git::gh_available());
        })
        .is_ok()
    {
        collab.gh_probe = Some(gh_rx);
    }
    if git::is_repository(&collab.directory) {
        collab.ensure_driver();
    }
    collab.emit_status(true);
    while !collab.shared.closed.load(Ordering::Relaxed) {
        match rx.recv_timeout(TICK) {
            Ok(command) => collab.handle(command),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if collab.shared.closed.load(Ordering::Relaxed) {
            break;
        }
        collab.tick();
    }
}

impl Collab {
    fn new(
        directory: PathBuf,
        binary: &Path,
        runtime: SyncSender<Command>,
        tx: Outbox,
        shared: Arc<Shared>,
    ) -> Self {
        Self {
            driver: merge_driver(binary),
            directory,
            tx,
            runtime,
            generation: shared.revision.load(Ordering::SeqCst),
            shared,
            client: None,
            gh: false,
            gh_probe: None,
            live: false,
            interval: DEFAULT_INTERVAL,
            next_cycle: Instant::now() + DEFAULT_INTERVAL,
            edited: None,
            synced: None,
            status: None,
            failure: None,
            quiet: false,
        }
    }

    fn handle(&mut self, command: Command) {
        if let Command::CollabLive { enabled, interval } = command {
            self.live = enabled;
            if let Some(seconds) = interval.filter(|seconds| seconds.is_finite()) {
                self.interval = Duration::from_secs_f64(seconds.clamp(2.0, 3600.0));
            }
            // The next failure is reported afresh, so the last one is
            // cleared rather than left on the editor's sync chip.
            if self.failure.take().is_some() {
                self.done(SyncReport::default());
            }
            self.next_cycle = Instant::now();
            self.emit_status(true);
        }
    }

    /// Between commands: follow edits, and run live sync when it is due.
    fn tick(&mut self) {
        if let Some(rx) = &self.gh_probe {
            match rx.try_recv() {
                Ok(gh) => {
                    self.gh_probe = None;
                    if self.gh != gh {
                        self.gh = gh;
                        self.emit_status(false);
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.gh_probe = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        let now = Instant::now();
        let generation = self.shared.revision.load(Ordering::SeqCst);
        if generation != self.generation {
            self.generation = generation;
            if self.edited_here() {
                self.edited = Some(now + EDIT_DELAY);
            }
        }
        let edit_due = self.edited.is_some_and(|at| now >= at);
        if self.live && (edit_due || now >= self.next_cycle) {
            // A copy into media/ that lands mid-sync would be hashed inside
            // kerfd's commit; sync once copies are done.
            if self.shared.media.copies.load(Ordering::SeqCst) > 0 {
                return;
            }
            self.edited = None;
            self.live_cycle();
            self.next_cycle = Instant::now() + self.interval;
        } else if edit_due {
            // Without live sync, still show that there is something to commit.
            self.edited = None;
            self.emit_status(false);
        }
    }

    /// Whether the project changed since the last sync made it what it is.
    fn edited_here(&mut self) -> bool {
        let Ok(client) = self.client() else {
            return false;
        };
        client
            .get_state()
            .is_ok_and(|state| Some(state.revision) != self.synced)
    }

    fn live_cycle(&mut self) {
        // After a failure, cycles show no progress until one succeeds or
        // fails differently, so a failure that is not repeated never leaves
        // a stage hanging.
        self.quiet = self.failure.is_some();
        let result = self.sync(false, None);
        self.quiet = false;
        match result {
            Ok(report) => {
                // A quiet cycle after a failure still tells the editor that
                // syncing works again.
                let recovered = self.failure.take().is_some();
                if let Some(report) = report.or_else(|| recovered.then(SyncReport::default)) {
                    self.done(report);
                }
            }
            Err(message) => {
                if self.failure.as_deref() != Some(message.as_str()) {
                    self.failed(&message);
                }
                self.failure = Some(message);
            }
        }
        self.emit_status(false);
    }

    fn stage(&self, stage: CollabSync) {
        if !self.quiet {
            emit(&self.tx, Event::CollabSync(stage));
        }
    }

    fn done(&self, report: SyncReport) {
        emit(&self.tx, Event::CollabSync(CollabSync::Done { report }));
    }

    fn failed(&self, message: &str) {
        emit(
            &self.tx,
            Event::CollabSync(CollabSync::Failed {
                message: message.to_owned(),
            }),
        );
    }

    fn client(&mut self) -> Result<RuntimeClient, String> {
        if let Some(client) = &self.client {
            return Ok(client.clone());
        }
        let client = RuntimeClient::new(&self.directory)
            .map_err(|error| error.message)?
            .with_request_timeout(COLLAB_TIMEOUT);
        self.client = Some(client.clone());
        Ok(client)
    }

    /// A kerfd error's message; a lost connection is made again next time.
    fn lost(&mut self, error: RuntimeError) -> String {
        if error.is_transport() {
            self.client = None;
        }
        error.message
    }

    fn require_repository(&self) -> Result<(), String> {
        if git::is_repository(&self.directory) {
            return Ok(());
        }
        Err(match git::enclosing_repository(&self.directory) {
            Some(enclosing) => format!(
                "The project is inside the repository at {}; publish it as its own repository to sync it",
                enclosing.display()
            ),
            None => "The project is not shared with Git yet; publish it first".into(),
        })
    }

    fn ensure_driver(&self) {
        if let Some(driver) = &self.driver
            && let Err(error) = git::ensure_merge_driver(&self.directory, driver)
        {
            log::warn!(
                "the merge driver was not set up, so Git merges project.kerf as text: {error}"
            );
        }
    }

    /// Commit local edits, bring in what the upstream branch has (kerfd
    /// merges), push, and download Git LFS media. A live cycle (`manual`
    /// false) does only the steps there is work for, says nothing when
    /// there was none, and returns `None` then.
    fn sync(&mut self, manual: bool, message: Option<&str>) -> Result<Option<SyncReport>, String> {
        self.require_repository()?;
        let dir = self.directory.clone();
        let status = git::status(&dir).map_err(text)?;
        let mut shown = manual;
        let mut report = SyncReport::default();
        // Staging hashes new media, the slow part of a commit; doing it here
        // leaves kerfd only a quick commit.
        let mut changed = false;
        if status.changed || manual {
            self.stage(CollabSync::Committing);
            shown = true;
            changed = git::stage(&dir).map_err(text)?;
        }
        let remote = status.remote.is_some();
        let mut behind = false;
        if remote {
            if shown {
                self.stage(CollabSync::Fetching);
            }
            git::fetch(&dir).map_err(text)?;
            behind = git::upstream(&dir).is_some() && count(&dir, "HEAD..@{upstream}") > 0;
        }
        let mut state = None;
        if manual || changed || behind {
            self.stage(CollabSync::Merging);
            shown = true;
            let client = self.client()?;
            let actor = if manual { "ui" } else { "system" };
            let (snapshot, merged) = client
                .collab_integrate(actor, &key(), message)
                .map_err(|error| self.lost(error))?;
            self.synced = Some(snapshot.revision);
            report = kerfds_report(merged);
            state = Some(snapshot);
        }
        let mut pushed = false;
        if remote && unpushed(&dir) {
            self.stage(CollabSync::Pushing);
            shown = true;
            pushed = git::push(&dir).map_err(text)?.pushed;
        }
        report.pushed = pushed;
        let incoming = !report.incoming.is_empty();
        let downloaded = self.download(manual || incoming)?;
        report.say_downloaded(downloaded);
        if manual || state.is_some() || downloaded {
            self.refresh(state.as_ref(), downloaded);
        }
        Ok((shown || downloaded).then_some(report))
    }

    /// Download the Git LFS files a merge or switch left as pointers, when
    /// `wanted` or some media is a pointer. `true` when files came.
    fn download(&self, wanted: bool) -> Result<bool, String> {
        let pointers = self
            .shared
            .media
            .status
            .lock()
            .is_ok_and(|status| !status.pointers.is_empty());
        if !(wanted || pointers) {
            return Ok(false);
        }
        if git_text(&self.directory, &["lfs", "ls-files", "--name-only"]).is_none() {
            return Ok(false);
        }
        self.stage(CollabSync::Downloading);
        git::lfs_pull(&self.directory).map_err(text)
    }

    /// Show what a sync left: republish the state (reopening the viewer's
    /// media when files were downloaded under an unchanged document), and
    /// the media status.
    fn refresh(&mut self, state: Option<&StateSnapshot>, downloaded: bool) {
        if downloaded {
            // The runtime worker is gone only as the bridge closes, with nothing to reload.
            let _ = self.runtime.send(Command::Reload);
        } else if state.is_some() {
            // The runtime worker republishes a changed state on its own
            // soon, so a full queue can drop this.
            let _ = self.runtime.try_send(Command::Refresh);
        }
        let document = match state {
            Some(state) => Some(state.document.clone()),
            None => self
                .client()
                .ok()
                .and_then(|client| client.get_document(false).ok())
                .map(|(_, document)| document),
        };
        let catalog = self.shared.catalog();
        if let Some(project) = document
            .and_then(|text| kerf_runtime::parse_document_with_catalog(&text, &catalog).ok())
        {
            media::publish_status(&self.shared, &self.tx, &project);
        }
    }

    /// Emit the `collab` status when it changed, or always when `force`.
    fn emit_status(&mut self, force: bool) {
        let dir = &self.directory;
        let mut git = git::status(dir).unwrap_or_default();
        let mut enclosing = None;
        if git.repository {
            git.branches = all_branches(dir, &git.branches);
        } else {
            enclosing = git::enclosing_repository(dir);
        }
        let status = CollabStatus {
            git,
            enclosing,
            gh: self.gh,
            live: self.live,
            busy: false,
        };
        if force || self.status.as_ref() != Some(&status) {
            emit(
                &self.tx,
                Event::Collab {
                    status: status.clone(),
                },
            );
            self.status = Some(status);
        }
    }
}
