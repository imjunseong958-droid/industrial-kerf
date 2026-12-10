//! The runtime worker: kerfd reached and held, the editor's commands carried out on it in
//! the order they come, and the state each leaves published as a `state` event, the
//! viewer's project with it.

use crate::event::{ConnectionStatus, Snapshot};
use crate::viewer::live;
use crate::viewer::preview::{self, preview_unstarted};
use crate::wake::Outbox;
use crate::{
    analysis, emit, error, key, media, paperwork, presets, proposed, queue, recipes, takes, tracks,
    Command, CommandName, Event, Shared,
};
use kerf_mcp::{KerfMcpRouter, PresetInspection, ToolError};
use kerf_model::Project;
use kerf_runtime::{RuntimeClient, StateSnapshot};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// What the runtime worker published last: the snapshot as JSON, to publish again only what
/// changed; the state it was of; what the open proposals make of its document, each worked
/// out once; and the project as it is, its media paths resolved, as the viewer plays it.
#[derive(Default)]
struct Published {
    snapshot: Option<Value>,
    state: Option<StateSnapshot>,
    made: proposed::Made,
    committed: Option<Arc<Project>>,
}

impl Published {
    /// Publish the next state in full, as though none had been published: the viewer's
    /// project is opened again.
    fn forget(&mut self) {
        self.snapshot = None;
    }
}

fn publish(state: StateSnapshot, shared: &Arc<Shared>, tx: &Outbox, published: &mut Published) {
    publish_snapshot(state, shared, tx, published, false);
}

fn publish_force(
    state: StateSnapshot,
    shared: &Arc<Shared>,
    tx: &Outbox,
    published: &mut Published,
) {
    publish_snapshot(state, shared, tx, published, true);
}

/// Fetch authoritative state for the bridge's currently selected sequence, falling back to the
/// first sequence if the previously selected sequence was removed.
fn state_for_active(
    client: &RuntimeClient,
    shared: &Shared,
) -> Result<StateSnapshot, kerf_runtime::RuntimeError> {
    let active = shared.active_sequence();
    match client.get_state_for(active.as_deref()) {
        Ok(state) => Ok(state),
        Err(err) if active.is_some() && err.code == kerf_runtime::ErrorCode::UnknownSequence => {
            if let Ok(mut slot) = shared.selected_sequence.lock() {
                *slot = None;
            }
            client.get_state()
        }
        Err(err) => Err(err),
    }
}

fn publish_snapshot(
    state: StateSnapshot,
    shared: &Arc<Shared>,
    tx: &Outbox,
    published: &mut Published,
    force: bool,
) {
    let snapshot = serde_json::to_value(&state).unwrap_or_default();
    if !force && published.snapshot.as_ref() == Some(&snapshot) {
        return;
    }

    let active_seq = state
        .timeline
        .get("sequence")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| shared.active_sequence());
    // Proposal-only refreshes must not reopen decoders or interrupt playback,
    // while document edits OR switching active sequences must reopen playback.
    let previous = published.snapshot.as_ref();
    let prev_doc = previous
        .and_then(|snapshot| snapshot.get("document"))
        .and_then(Value::as_str);
    let prev_seq = previous
        .and_then(|snapshot| snapshot.get("timeline"))
        .and_then(|tl| tl.get("sequence"))
        .and_then(Value::as_str);
    let project_changed =
        prev_doc != Some(state.document.as_str()) || prev_seq != active_seq.as_deref();
    let catalog = shared.catalog();
    if project_changed {
        match kerf_runtime::parse_document_with_catalog(&state.document, &catalog) {
            Ok(mut project) => {
                media::publish_status(shared, tx, &project);
                kerf_runtime::resolve_media_paths_with_catalog(
                    &mut project,
                    &catalog,
                    &shared.directory,
                );
                // What new media are, for the bin and the inspector.
                analysis::media_changed(shared, tx, &project);
                if let Ok(mut model) = shared.model.lock() {
                    *model = Some(project.clone());
                }
                published.committed = Some(Arc::new(project));
            }
            Err(err) => {
                published.committed = None;
                // A version previewed live was made on the project as it read: it is left.
                live::end(shared, tx);
                error(tx, err.message);
            }
        }
    }
    let (proposal_timeline, proposal_timelines) =
        published
            .made
            .timelines(&state, &catalog, active_seq.as_deref(), &shared.directory);
    if let Some(committed) = published.committed.clone() {
        show_program(
            shared,
            tx,
            &state,
            committed,
            &mut published.made,
            project_changed,
        );
    }
    if project_changed {
        crate::viewer::neural::refresh_if_active(shared, tx);
    }
    published.snapshot = Some(snapshot);
    emit(
        tx,
        Event::State {
            snapshot: Box::new(snapshot_of(&state, proposal_timeline, proposal_timelines)),
        },
    );
    published.state = Some(state);
}

/// What the viewer shows of the project as `state` has it (`committed`): the project itself,
/// opened again where it changed (`changed`), or the proposal previewed live, made again on it
/// while it can still be accepted as it is, and ended where it cannot (`viewer::live`).
fn show_program(
    shared: &Shared,
    tx: &Outbox,
    state: &StateSnapshot,
    committed: Arc<Project>,
    made: &mut proposed::Made,
    changed: bool,
) {
    let Some((id, made_on)) = live::previewed(shared) else {
        if changed {
            live::program(shared, tx, committed, state.revision, None, true);
        }
        return;
    };
    match proposed::acceptable(state, &id) {
        // Previewed on this very project: it goes on as it is.
        Some(_) if !changed && made_on == state.revision => {}
        Some(script) => {
            let proposed = made
                .project(&id, script, &shared.catalog(), &shared.directory)
                .map(|proposed| (id, resolved(shared, &proposed)));
            live::program(shared, tx, committed, state.revision, proposed, changed);
        }
        None => live::program(shared, tx, committed, state.revision, None, changed),
    }
}

/// `project` with its media paths resolved against the project folder, as the viewer plays it.
fn resolved(shared: &Shared, project: &Project) -> Arc<Project> {
    let mut project = project.clone();
    kerf_runtime::resolve_media_paths_with_catalog(
        &mut project,
        &shared.catalog(),
        &shared.directory,
    );
    Arc::new(project)
}

/// The `state` event's snapshot: the state, and each open proposal's timeline beside the
/// current one, so the editor can show proposals on the timeline before they are
/// accepted: `proposalTimelines` by proposal id (an open proposal's earlier versions too,
/// while they were made on this revision), and `proposalTimeline` for the pending
/// proposal ([`proposed::Made::timelines`]). The lists a state leaves out while empty are
/// always there.
fn snapshot_of(
    state: &StateSnapshot,
    proposal_timeline: Option<kerf_runtime::TimelineView>,
    proposal_timelines: std::collections::BTreeMap<String, kerf_runtime::TimelineView>,
) -> Snapshot {
    Snapshot {
        document: state.document.clone(),
        // kerfd's timeline view, as its own TimelineView wrote it.
        timeline: serde_json::from_value(state.timeline.clone()).unwrap_or_default(),
        revision: state.revision,
        can_undo: state.can_undo,
        can_redo: state.can_redo,
        duration: state.duration,
        pending_proposal: state.pending_proposal.clone(),
        source_version: state.source_version,
        projection_status: state.projection_status.clone(),
        import_warnings: state.import_warnings.clone(),
        proposals: state.proposals.clone(),
        revision_time: state.revision_time.clone(),
        proposal_timeline,
        proposal_timelines,
    }
}

fn connection_event(tx: &Outbox, status: ConnectionStatus, message: Option<&str>) {
    emit(
        tx,
        Event::Connection {
            status,
            message: message.map(str::to_owned),
        },
    );
}

fn connect_runtime(
    directory: &std::path::Path,
    binary: &std::path::Path,
    tx: &Outbox,
    shared: &Arc<Shared>,
    published: &mut Published,
) -> Option<RuntimeClient> {
    connection_event(tx, ConnectionStatus::Connecting, None);
    let bootstrap = match RuntimeClient::connect_or_spawn(directory, Some(binary)) {
        Ok(client) => client,
        Err(error) => {
            connection_event(tx, ConnectionStatus::Disconnected, Some(&error.message));
            return None;
        }
    };
    let state = match state_for_active(&bootstrap, shared) {
        Ok(state) => state,
        Err(error) => {
            connection_event(tx, ConnectionStatus::Disconnected, Some(&error.message));
            return None;
        }
    };
    // Do not retain the binary on the steady-state client: a daemon that
    // disappears must be reported as disconnected until the user reconnects.
    let client = match RuntimeClient::new(directory) {
        Ok(client) => client,
        Err(error) => {
            connection_event(tx, ConnectionStatus::Disconnected, Some(&error.message));
            return None;
        }
    };
    // Rebuild the viewer after a reconnect even when the canonical snapshot
    // did not change while the transport was down.
    published.forget();
    publish(state, shared, tx, published);
    connection_event(tx, ConnectionStatus::Ready, None);
    Some(client)
}

/// How often the state is asked of kerfd while kerfd says when the project changes: for what
/// its changes do not count, such as takes and the document on disk as another program leaves
/// them.
const UNTOLD_POLL: Duration = Duration::from_secs(5);

/// What the runtime worker and the thread that waits on kerfd for changes share.
#[derive(Default)]
struct Changes {
    /// Whether kerfd says when the project changes.
    told: AtomicBool,
    /// A `changed` is on the worker's queue, not yet taken: kerfd is not asked again until it
    /// is, so the queue holds one at most.
    pending: AtomicBool,
    /// How many times the worker reached kerfd again: one that does not say when the project
    /// changes is asked again once it has, as another kerfd may answer now.
    reconnects: std::sync::atomic::AtomicU64,
}

/// Wait on kerfd for each change to the project, and have the runtime worker publish the state
/// as it comes (`changed`). One too old to tell (it does not know `wait_change`) is not asked
/// again until the worker reaches kerfd again; one gone or not yet reached is asked again every
/// half second. Until kerfd tells, the worker asks every half second itself. Each change is a
/// number kerfd moves, and a wait from the last number told is answered at once when it has
/// moved, so none is missed: one the worker's queue has no room for is sent again once it has,
/// without asking kerfd.
fn follow_changes(
    directory: &Path,
    commands: &SyncSender<Command>,
    shared: &Shared,
    changes: &Changes,
) {
    let Ok(client) = RuntimeClient::new(directory) else {
        return;
    };
    let pause = || std::thread::sleep(Duration::from_millis(20));
    let mut after = None;
    // A change told that is not on the worker's queue yet.
    let mut unsent = None;
    while !shared.closed.load(Ordering::Relaxed) {
        if changes.pending.load(Ordering::SeqCst) {
            pause();
            continue;
        }
        if let Some(change) = unsent {
            // Marked pending before it is sent: the worker clears the mark as it takes it.
            changes.pending.store(true, Ordering::SeqCst);
            match commands.try_send(Command::Changed) {
                Ok(()) => {
                    after = Some(change);
                    unsent = None;
                }
                Err(TrySendError::Full(_)) => {
                    changes.pending.store(false, Ordering::SeqCst);
                    pause();
                }
                Err(TrySendError::Disconnected(_)) => return,
            }
            continue;
        }
        match client.wait_change(after, kerf_runtime::MAX_WAIT_CHANGE) {
            Ok(change) => {
                changes.told.store(true, Ordering::Relaxed);
                if after != Some(change) {
                    unsent = Some(change);
                }
            }
            Err(error)
                if matches!(
                    error.code,
                    kerf_runtime::ErrorCode::UnknownOperation
                        | kerf_runtime::ErrorCode::InvalidRequest
                ) =>
            {
                changes.told.store(false, Ordering::Relaxed);
                after = None;
                let reconnects = changes.reconnects.load(Ordering::SeqCst);
                while changes.reconnects.load(Ordering::SeqCst) == reconnects {
                    if shared.closed.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            Err(_) => {
                changes.told.store(false, Ordering::Relaxed);
                after = None;
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    }
}

/// Reach kerfd for the project in `directory` (starting `binary` when none runs for it yet),
/// then carry out the editor's commands on it in the order they come, publishing the state
/// each leaves; with none for a while, publish the state kerfd has now.
pub(crate) fn runtime_worker(
    directory: PathBuf,
    binary: PathBuf,
    rx: Receiver<Command>,
    commands: SyncSender<Command>,
    media: SyncSender<Command>,
    tx: Outbox,
    shared: Arc<Shared>,
) {
    let mut published = Published::default();
    let client = connect_runtime(&directory, &binary, &tx, &shared, &mut published);
    let mut worker = Worker {
        directory,
        binary,
        commands,
        media,
        tx,
        shared,
        published,
        client,
        router: None,
        polled: Instant::now(),
        changes: Arc::default(),
    };
    // Hold kerfd for as long as the editor is open; it exits on its own
    // once the editor and every other client are gone.
    let _lease = RuntimeClient::new(&worker.directory)
        .ok()
        .map(|lease| lease.hold());
    // kerfd says when the project changes, and the state is published then.
    {
        let directory = worker.directory.clone();
        let commands = worker.commands.clone();
        let shared = worker.shared.clone();
        let changes = worker.changes.clone();
        worker
            .shared
            .workers
            .clone()
            .spawn("bridge:changes", move || {
                follow_changes(&directory, &commands, &shared, &changes)
            });
    }
    while !worker.shared.closed.load(Ordering::Relaxed) {
        // What `kerf make` or an agent's own kerf-mcp is making of this project shows as the
        // editor's own makings do.
        media::follow_others_makings(&worker.shared, std::process::id(), &worker.tx);
        let command = match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(command) => command,
            Err(RecvTimeoutError::Timeout) => {
                // Asked of kerfd every half second only while it does not say when the
                // project changes; else now and then, for what its changes do not count.
                let every = if worker.changes.told.load(Ordering::Relaxed) {
                    UNTOLD_POLL
                } else {
                    Duration::from_millis(500)
                };
                if worker.polled.elapsed() >= every {
                    worker.poll();
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if worker.shared.closed.load(Ordering::Relaxed) {
            break;
        }
        worker.command(command);
    }
}

/// The runtime worker's own: what it was started with, the snapshot it published last, and
/// kerfd while it is reached.
///
/// The fields drop in the order they are declared, which is the order the worker's own
/// locals and arguments dropped in before they were gathered here: kerfd's client first.
struct Worker {
    client: Option<RuntimeClient>,
    router: Option<KerfMcpRouter>,
    published: Published,
    /// When the state was last asked of kerfd.
    polled: Instant,
    /// What it shares with the thread that waits on kerfd for changes.
    changes: Arc<Changes>,
    shared: Arc<Shared>,
    tx: Outbox,
    /// The media worker's queue: playback pauses when kerfd goes.
    media: SyncSender<Command>,
    /// The runtime worker's own queue, for the commands a copy into `media/` or a making
    /// sends once it is done.
    commands: SyncSender<Command>,
    binary: PathBuf,
    directory: PathBuf,
}

/// What a command carried out on kerfd comes to.
struct Answer {
    /// The state it leaves, or why it left none.
    result: Result<StateSnapshot, kerf_runtime::RuntimeError>,
    /// What follows that state.
    then: Option<Event>,
    /// The command a refusal of it names; with none, a refusal is a plain error.
    refusal: Option<CommandName>,
}

/// What kerf-mcp's `edit` says of the preset it staged, as much as the editor is told.
#[derive(Deserialize)]
struct Staged {
    /// The proposal it staged.
    #[serde(default)]
    proposal: Option<String>,
}

impl Worker {
    /// With no command for a while: the state kerfd has now, published when it changed, or
    /// kerfd said to be gone.
    fn poll(&mut self) {
        self.polled = Instant::now();
        if let Some(active_client) = self.client.as_ref() {
            match state_for_active(active_client, &self.shared) {
                Ok(state) => publish(state, &self.shared, &self.tx, &mut self.published),
                Err(error) if error.is_transport() => self.disconnect(&error.message),
                Err(_) => {}
            }
        }
    }

    /// kerfd is gone (`message` says how): playback pauses, the editor is told, and commands
    /// wait for a reconnect.
    fn disconnect(&mut self, message: &str) {
        // Never waits on the media worker: it is gone only as the bridge closes, and a pause
        // lost to its full queue leaves playback going until the person stops it.
        let _ = self.media.try_send(Command::Pause);
        connection_event(&self.tx, ConnectionStatus::Disconnected, Some(message));
        self.client = None;
        self.router = None;
    }

    /// `reconnect`: reach kerfd again, pausing playback first while it was reached.
    fn reconnect(&mut self) {
        if self.client.is_some() {
            // As in `disconnect`: never waits on the media worker.
            let _ = self.media.try_send(Command::Pause);
        }
        self.router = None;
        self.client = connect_runtime(
            &self.directory,
            &self.binary,
            &self.tx,
            &self.shared,
            &mut self.published,
        );
        self.changes.reconnects.fetch_add(1, Ordering::SeqCst);
    }

    /// Carry out one command from the editor, and publish the state it leaves.
    fn command(&mut self, command: Command) {
        // A preview's place among those sent, which a stop goes by; and a live preview's,
        // which a leave goes by.
        let turn = match command {
            Command::Preview { .. } => Some(self.shared.preview.turns.take()),
            Command::PreviewLive { .. } => Some(self.shared.viewer.asks.take()),
            _ => None,
        };
        if matches!(command, Command::Reconnect) {
            self.reconnect();
            return;
        }
        // kerfd said the project changed: the next change it tells of may be sent once this
        // one is taken.
        if matches!(command, Command::Changed) {
            self.changes.pending.store(false, Ordering::SeqCst);
            self.poll();
            return;
        }
        let Some(active_client) = self.client.clone() else {
            error(&self.tx, "Runtime is disconnected; reconnect to continue");
            if let (Some(turn), Command::Preview { proposal_id, .. }) = (turn, command) {
                preview_unstarted(&self.shared, &self.tx, turn, proposal_id);
            }
            return;
        };
        let operation = key();
        let force_refresh = matches!(&command, Command::Refresh | Command::SelectSequence { .. });
        // Render queue, paperwork files and saved looks answer with their
        // own events, never a state.
        let Some(command) = self.side(command, &active_client) else {
            return;
        };
        let Some(answer) = self.carry_out(command, &active_client, &operation, turn) else {
            return;
        };
        self.answered(answer, force_refresh, &active_client);
    }

    /// Carry out a command for the render queue, a paperwork file or a saved look, which
    /// answers with its own events, never a state. Any other command is given back.
    fn side(&mut self, command: Command, active_client: &RuntimeClient) -> Option<Command> {
        // A refusal names the command it refused.
        let refused = command.name();
        let result = match command {
            Command::Export(mut request) => {
                if request.sequence.is_none() {
                    request.sequence = self.shared.active_sequence();
                }
                let renders: Arc<dyn queue::Renders> = Arc::new(active_client.clone());
                queue::submit(&self.shared, renders, &request, &self.tx)
            }
            Command::ExportCancel { job_id } => {
                queue::cancel(&self.shared, active_client, &job_id, &self.tx)
            }
            Command::RenderQueue => queue::publish(&self.shared, active_client, &self.tx),
            Command::ExportCaptions(request) => {
                paperwork::export_captions(active_client, &self.shared, &request, &self.tx)
            }
            command => return Some(command),
        };
        match result {
            Ok(()) => {}
            Err(error) if error.is_transport() => self.disconnect(&error.message),
            Err(error) => {
                queue::refused(&self.tx, refused.clone(), &error);
            }
        }
        None
    }

    /// Carry out a command that leaves a state on kerfd: what it comes to, or `None` when it
    /// said what it had to with events of its own.
    fn carry_out(
        &mut self,
        command: Command,
        active_client: &RuntimeClient,
        operation: &str,
        turn: Option<u64>,
    ) -> Option<Answer> {
        // The command a refusal names.
        let mut refusal: Option<CommandName> = None;
        let result = match command {
            Command::Refresh => state_for_active(active_client, &self.shared),
            Command::SelectSequence { sequence } => {
                let normalized = sequence
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                match active_client.get_state_for(normalized.as_deref()) {
                    Ok(state) => {
                        if let Ok(mut slot) = self.shared.selected_sequence.lock() {
                            *slot = normalized;
                        }
                        self.published.forget();
                        Ok(state)
                    }
                    Err(err) => {
                        refusal = Some(CommandName::SelectSequence);
                        Err(err)
                    }
                }
            }
            Command::Reload => {
                self.published.forget();
                state_for_active(active_client, &self.shared)
            }
            // A shared project copies the file into media/ on another
            // thread, then imports the copy.
            Command::Import { path, media_only }
                if media::needs_copy(&self.directory, Path::new(&path)) =>
            {
                media::copy_then(
                    &self.shared,
                    &path,
                    &self.commands,
                    &self.tx,
                    media::probe,
                    move |path| Command::Import { path, media_only },
                );
                return None;
            }
            Command::Import { path, media_only } => active_client.get_state().and_then(|state| {
                if media_only {
                    active_client.add_media_request("ui", operation, &path, state.revision)
                } else {
                    active_client.import_media_request("ui", operation, &path, state.revision)
                }
                .map(|(state, _, _)| state)
            }),
            Command::MediaReplace { media, path }
                if media::needs_copy(&self.directory, Path::new(&path)) =>
            {
                media::copy_then(
                    &self.shared,
                    &path,
                    &self.commands,
                    &self.tx,
                    media::probe,
                    move |path| Command::MediaReplace { media, path },
                );
                return None;
            }
            Command::SignalFromSound { clip, of } => {
                self.signal_from_sound(active_client, operation, clip, of)?
            }
            Command::Fit3d {
                clip,
                bbox,
                mesh,
                keyframes,
                from,
                to,
                revision,
            } => {
                let spec = crate::viewer::three_d::Fit3dSpec {
                    clip: &clip,
                    bbox,
                    mesh: mesh.as_deref(),
                    keyframes,
                    from,
                    to,
                };
                return self.fit_3d(active_client, operation, &spec, revision);
            }
            Command::TrackCamera {
                from,
                to,
                max_frames,
                fov,
                exclude_bbox,
                revision,
            } => {
                let req = crate::viewer::three_d::TrackCameraRequest {
                    from,
                    to,
                    max_frames,
                    fov,
                    exclude_bbox,
                };
                return self.track_camera(active_client, operation, &req, revision);
            }
            Command::MediaReplace { media, path } => active_client.get_state().and_then(|state| {
                active_client.replace_media_request("ui", operation, &media, &path, state.revision)
            }),
            Command::ProjectionImport => active_client.get_state().and_then(|state| {
                active_client.import_projection_request("ui", operation, state.revision)
            }),
            Command::ProjectionRepair => active_client.repair_projection(),
            Command::Edit { ops, revision } => {
                active_client.apply_ops_request("ui", operation, ops, revision)
            }
            Command::Undo { revision } => active_client.undo_request("ui", operation, revision),
            Command::Redo { revision } => active_client.redo_request("ui", operation, revision),
            Command::Accept {
                proposal_id,
                revision,
            } => active_client.accept_proposal(&proposal_id, "ui", operation, revision),
            Command::Reject {
                proposal_id,
                revision,
            } => active_client.reject_proposal_request(&proposal_id, "ui", operation, revision),
            Command::Forward {
                proposal_id,
                revision,
            } => {
                // Its refusal is said as one, with the clip that stopped it.
                refusal = Some(CommandName::Forward);
                active_client.forward_proposal(operation, revision, &proposal_id)
            }
            Command::PresetApply {
                path,
                bindings,
                texts,
                revision,
            } => self.preset_apply(active_client, path, bindings, texts, revision),
            Command::Preview {
                proposal_id,
                start,
                duration,
            } => {
                let turn = turn.expect(
                    "`command` takes a turn for every Command::Preview, and `side` hands the \
                     command on unchanged",
                );
                preview::start(
                    turn,
                    proposal_id,
                    start,
                    duration,
                    active_client,
                    &self.tx,
                    &self.shared,
                );
                return None;
            }
            Command::PreviewLive { proposal_id } => {
                let turn = turn.expect(
                    "`command` takes a turn for every Command::PreviewLive, and `side` hands \
                     the command on unchanged",
                );
                self.preview_live(turn, proposal_id, active_client);
                return None;
            }
            command => {
                self.on_its_own(command, active_client);
                return None;
            }
        };
        Some(Answer {
            result,
            then: None,
            refusal,
        })
    }

    /// Carry out a command that answers with events of its own, never a state: makings, the
    /// cast, recipes, shots and takes, and presets saved, exported or read. Any
    /// other command is let go.
    fn on_its_own(&mut self, command: Command, active_client: &RuntimeClient) {
        match command {
            Command::MediaMake {
                media,
                confirmed,
                rolls,
            } => {
                let rolls = rolls.unwrap_or(1).clamp(1, 16);
                media::make(
                    &self.shared,
                    active_client,
                    &media,
                    confirmed,
                    rolls,
                    &self.commands,
                    &self.tx,
                );
            }
            Command::CastGet => {
                media::cast(&self.shared, active_client, None, &self.tx);
            }
            Command::CastSet { entries } => {
                media::cast(&self.shared, active_client, Some(entries), &self.tx);
            }
            Command::MediaCarry { media, confirmed } => {
                recipes::carry(&self.shared, active_client, &media, confirmed, &self.tx);
            }
            Command::RecipeGet { media } => {
                recipes::get(&self.shared, active_client, &media, &self.tx);
            }
            Command::RecipeEdit(edit) => {
                recipes::edit(&self.shared, active_client, &edit, &self.tx);
            }
            Command::ShotPicture { clip, of } => {
                tracks::picture(&self.shared, active_client, clip, of, &self.tx);
            }
            Command::ShotFollow(asked) => {
                tracks::follow(&self.shared, active_client, asked, &self.tx);
            }
            Command::TakesRead { media } => {
                takes::read(&self.shared, active_client, media, &self.tx);
            }
            Command::PresetSave { name, replace } => {
                self.preset_save(active_client, name, replace);
            }
            Command::PresetExport { path } => {
                self.preset_export(active_client, path);
            }
            Command::PresetInspect { path } => {
                self.preset_inspect(path);
            }
            _ => {}
        }
    }

    /// `fit_3d`: zero-model drag-box 4D rigid fit solved off-document and applied atomically to
    /// kerfd, returning the updated state followed by `Event::Fit3d { status: Ready }`.
    fn fit_3d(
        &mut self,
        active_client: &RuntimeClient,
        operation: &str,
        spec: &crate::viewer::three_d::Fit3dSpec<'_>,
        expected_revision: u64,
    ) -> Option<Answer> {
        use crate::event::{Fit3dEvent, Fit3dStatus};

        crate::viewer::three_d::emit_running(&self.tx, spec.clip);
        let catalog = self.shared.catalog();
        let opened = active_client
            .get_document(false)
            .and_then(|(revision, text)| {
                kerf_runtime::parse_document_with_catalog(&text, &catalog)
                    .map(|project| (revision, project))
            });
        let (revision, project) = match opened {
            Ok(opened) => opened,
            Err(err) => {
                emit(
                    &self.tx,
                    Event::Fit3d(Fit3dEvent {
                        status: Fit3dStatus::Error,
                        clip: spec.clip.to_owned(),
                        message: Some(err.message.clone()),
                        ..Fit3dEvent::default()
                    }),
                );
                return Some(Answer {
                    result: Err(err),
                    then: None,
                    refusal: Some(CommandName::Fit3d),
                });
            }
        };
        let target_rev = if expected_revision > 0 {
            expected_revision
        } else {
            revision
        };
        let active_seq = self.shared.active_sequence();
        match crate::viewer::three_d::plan_fit_3d_in_sequence(
            &project,
            &self.directory,
            active_seq.as_deref(),
            spec,
        ) {
            Ok(plan) => {
                let then = Event::Fit3d(Fit3dEvent {
                    status: Fit3dStatus::Ready,
                    clip: spec.clip.to_owned(),
                    mesh_clip: Some(plan.mesh_clip),
                    mean_iou: Some((plan.mean_iou * 10_000.0).round() / 10_000.0),
                    homography_stabilized: plan.homography_stabilized,
                    interior_flow_active: plan.interior_flow_active,
                    elapsed_ms: Some((plan.elapsed_ms * 10.0).round() / 10.0),
                    message: None,
                });
                let result = active_client.apply_script_request(
                    "ui",
                    operation,
                    &plan.full_script,
                    target_rev,
                );
                if let Err(ref err) = result {
                    emit(
                        &self.tx,
                        Event::Fit3d(Fit3dEvent {
                            status: Fit3dStatus::Error,
                            clip: spec.clip.to_owned(),
                            message: Some(err.message.clone()),
                            ..Fit3dEvent::default()
                        }),
                    );
                }
                Some(Answer {
                    result,
                    then: Some(then),
                    refusal: Some(CommandName::Fit3d),
                })
            }
            Err(why) => {
                emit(
                    &self.tx,
                    Event::Fit3d(Fit3dEvent {
                        status: Fit3dStatus::Error,
                        clip: spec.clip.to_owned(),
                        message: Some(why.clone()),
                        ..Fit3dEvent::default()
                    }),
                );
                error(&self.tx, why);
                self.publish_as_it_is(active_client);
                None
            }
        }
    }

    /// `track_camera`: zero-model visual odometry camera tracker solved off-document and applied
    /// atomically to kerfd, returning the updated state followed by `Event::TrackCamera { status: Ready }`.
    fn track_camera(
        &mut self,
        active_client: &RuntimeClient,
        operation: &str,
        req: &crate::viewer::three_d::TrackCameraRequest,
        expected_revision: u64,
    ) -> Option<Answer> {
        use crate::event::{TrackCameraEvent, TrackCameraStatus};

        crate::viewer::three_d::emit_track_camera_running(&self.tx);
        let catalog = self.shared.catalog();
        let opened = active_client
            .get_document(false)
            .and_then(|(revision, text)| {
                kerf_runtime::parse_document_with_catalog(&text, &catalog)
                    .map(|project| (revision, project))
            });
        let (revision, project) = match opened {
            Ok(opened) => opened,
            Err(err) => {
                emit(
                    &self.tx,
                    Event::TrackCamera(TrackCameraEvent {
                        status: TrackCameraStatus::Error,
                        message: Some(err.message.clone()),
                        ..TrackCameraEvent::default()
                    }),
                );
                return Some(Answer {
                    result: Err(err),
                    then: None,
                    refusal: Some(CommandName::TrackCamera),
                });
            }
        };
        let target_rev = if expected_revision > 0 {
            expected_revision
        } else {
            revision
        };
        let active_seq = self.shared.active_sequence();
        match crate::viewer::three_d::plan_track_camera_in_sequence(
            &project,
            &self.directory,
            active_seq.as_deref(),
            req,
        ) {
            Ok(plan) => {
                let then = Event::TrackCamera(plan.to_ready_event());
                let result = active_client.apply_script_request(
                    "ui",
                    operation,
                    &plan.full_script,
                    target_rev,
                );
                if let Err(ref err) = result {
                    emit(
                        &self.tx,
                        Event::TrackCamera(TrackCameraEvent {
                            status: TrackCameraStatus::Error,
                            message: Some(err.message.clone()),
                            ..TrackCameraEvent::default()
                        }),
                    );
                }
                Some(Answer {
                    result,
                    then: Some(then),
                    refusal: Some(CommandName::TrackCamera),
                })
            }
            Err(why) => {
                emit(
                    &self.tx,
                    Event::TrackCamera(TrackCameraEvent {
                        status: TrackCameraStatus::Error,
                        message: Some(why.clone()),
                        ..TrackCameraEvent::default()
                    }),
                );
                error(&self.tx, why);
                self.publish_as_it_is(active_client);
                None
            }
        }
    }

    /// `signal_from_sound`: the keys of the signal clip `clip` set from the onsets of the
    /// sound `of` plays, as one edit; `None` once keys that cannot be read (the clips are not
    /// what it takes, or the sound has no onsets) are said here, with no edit asked of kerfd.
    fn signal_from_sound(
        &mut self,
        active_client: &RuntimeClient,
        operation: &str,
        clip: String,
        of: String,
    ) -> Option<Result<StateSnapshot, kerf_runtime::RuntimeError>> {
        let catalog = self.shared.catalog();
        let opened = active_client
            .get_document(false)
            .and_then(|(revision, text)| {
                kerf_runtime::parse_document_with_catalog(&text, &catalog)
                    .map(|project| (revision, project))
            });
        let (revision, project) = match opened {
            Ok(opened) => opened,
            Err(error) => return Some(Err(error)),
        };
        match kerf_shots::signals::from_sound(&project, &self.shared.directory, &of, &clip, None) {
            Ok(read) => Some(active_client.apply_script_request(
                "ui",
                operation,
                &read.script(&clip),
                revision,
            )),
            Err(why) => {
                error(&self.tx, why);
                self.publish_as_it_is(active_client);
                None
            }
        }
    }

    /// `preset_save`: the program saved as the project's preset `name`.
    fn preset_save(&self, active_client: &RuntimeClient, name: String, replace: bool) {
        let catalog = self.shared.catalog();
        let saved = active_client
            .get_document(false)
            .and_then(|(_, text)| kerf_runtime::parse_document_with_catalog(&text, &catalog))
            .map_err(|error| error.message)
            .and_then(|project| presets::export_program(&project, &catalog, Some(&name)))
            .and_then(|document| presets::save(&self.directory, &name, &document, replace));
        match saved {
            Ok(path) => emit(&self.tx, Event::PresetSaved { path }),
            Err(message) => error(&self.tx, message),
        }
    }

    /// `preset_export`: the program as a preset document, for the editor to write to `path`.
    fn preset_export(&self, active_client: &RuntimeClient, path: String) {
        let catalog = self.shared.catalog();
        match active_client
            .get_document(false)
            .and_then(|(_, text)| kerf_runtime::parse_document_with_catalog(&text, &catalog))
        {
            Ok(project) => match presets::export_program(&project, &catalog, None) {
                Ok(document) => emit(&self.tx, Event::PresetExport { path, document }),
                Err(message) => error(&self.tx, message),
            },
            Err(err) => error(&self.tx, err.message),
        }
    }

    /// Lazily construct and reuse one [`KerfMcpRouter`] across preset inspections and applies so
    /// skills, catalogs, and runtime clients are not rebuilt on every UI click.
    fn router(&mut self) -> Result<KerfMcpRouter, String> {
        if let Some(router) = &self.router {
            return Ok(router.clone());
        }
        let router = KerfMcpRouter::new(&self.directory, Some(&self.binary))?;
        // The editor's own controls are the person's: a preset they apply is their proposal.
        router.set_author(kerf_runtime::Author::person());
        crate::tools::begin_on_drawers(&router, &self.shared);
        self.router = Some(router.clone());
        Ok(router)
    }

    /// `preset_inspect`: what the preset at `path` holds, as kerf-mcp's `look` reads it.
    fn preset_inspect(&mut self, path: String) {
        match self.router() {
            Ok(router) => {
                match router.call_as::<PresetInspection>("look", json!({"preset":path})) {
                    Ok(preset) => emit(&self.tx, Event::PresetInspect { path, preset }),
                    Err(ToolError::Refused(refusal)) => error(&self.tx, refusal.message),
                    Err(ToolError::Unread(why)) => {
                        error(&self.tx, format!("cannot read preset: {why}"));
                    }
                }
            }
            Err(message) => error(&self.tx, message),
        }
    }

    /// `preset_apply`: the preset at `path` staged as a proposal with kerf-mcp's `edit`,
    /// while the project is still at `revision`. The state to publish either way.
    fn preset_apply(
        &mut self,
        active_client: &RuntimeClient,
        path: String,
        bindings: Value,
        texts: Value,
        revision: u64,
    ) -> Result<StateSnapshot, kerf_runtime::RuntimeError> {
        match active_client.get_state() {
            Ok(state) if state.revision == revision => match self.router() {
                Ok(router) => {
                    match router.call_as::<Staged>(
                        "edit",
                        json!({"preset":path,"bindings":bindings,"texts":texts}),
                    ) {
                        Ok(staged) => emit(
                            &self.tx,
                            Event::PresetApplied {
                                path,
                                proposal: staged.proposal.into(),
                            },
                        ),
                        Err(ToolError::Refused(refusal)) => error(&self.tx, refusal.message),
                        Err(ToolError::Unread(why)) => {
                            error(&self.tx, format!("cannot apply preset: {why}"));
                        }
                    }
                }
                Err(message) => error(&self.tx, message),
            },
            Ok(_) => error(
                &self.tx,
                "The project changed while choosing preset media. Apply the preset again.",
            ),
            Err(err) => error(&self.tx, err.message),
        }
        // Publish the same proposal state used by the native review UI.
        active_client.get_state()
    }

    /// Publish the state a command left, then what follows it; or say why it left none, and
    /// publish the state as it is.
    fn answered(&mut self, answer: Answer, force_refresh: bool, active_client: &RuntimeClient) {
        let Answer {
            result,
            mut then,
            refusal,
        } = answer;
        match result {
            Ok(mut state) => {
                // Mutations (`ApplyOps`, `Undo`, `Redo`, `AcceptProposal`, etc.) return kerfd's
                // default first-sequence snapshot; when another sequence is selected, project
                // that sequence so the editor stays on the selected sequence across edits.
                if let Some(active) = self.shared.active_sequence()
                    && state.timeline.get("sequence").and_then(Value::as_str)
                        != Some(active.as_str())
                    && let Ok(projected) = state_for_active(active_client, &self.shared)
                {
                    state = projected;
                }
                if force_refresh {
                    publish_force(state, &self.shared, &self.tx, &mut self.published);
                } else {
                    publish(state, &self.shared, &self.tx, &mut self.published);
                }
                if let Some(event) = then.take() {
                    emit(&self.tx, event);
                }
            }
            Err(error) if error.is_transport() => self.disconnect(&error.message),
            Err(runtime_error) => {
                match refusal {
                    Some(name) => {
                        queue::refused(&self.tx, name, &runtime_error);
                    }
                    None => error(&self.tx, runtime_error.message),
                }
                self.publish_as_it_is(active_client);
            }
        }
    }

    /// `preview_live`: the state as kerfd has it now is published, then the version `proposal`
    /// is previewed live on it (`viewer::live`), or with none the one previewed is left. `turn`
    /// is its place among those sent, which a leave sent after it goes by.
    fn preview_live(&mut self, turn: u64, proposal: Option<String>, active_client: &RuntimeClient) {
        // The rendered previews sent before it were asked to stop as it was sent.
        preview::cancel_preview(&self.shared);
        match state_for_active(active_client, &self.shared) {
            Ok(state) => publish(state, &self.shared, &self.tx, &mut self.published),
            Err(error) if error.is_transport() => return self.disconnect(&error.message),
            Err(error) => {
                queue::refused(&self.tx, CommandName::PreviewLive, &error);
                return;
            }
        }
        let Some(id) = proposal else {
            live::end(&self.shared, &self.tx);
            return;
        };
        let refused = |code, message: String| {
            queue::refused(
                &self.tx,
                CommandName::PreviewLive,
                &kerf_runtime::RuntimeError::new(code, message),
            );
        };
        let Published {
            state,
            made,
            committed,
            ..
        } = &mut self.published;
        let (Some(state), Some(committed)) = (state.as_ref(), committed.clone()) else {
            refused(
                kerf_runtime::ErrorCode::InvalidRequest,
                "the project does not read, so nothing can be previewed on it".to_owned(),
            );
            return;
        };
        let Some(script) = proposed::acceptable(state, &id) else {
            refused(
                kerf_runtime::ErrorCode::ProposalStale,
                format!(
                    "{id} is not open on the project as it is: only a version made on revision {} \
                     can be previewed live",
                    state.revision
                ),
            );
            return;
        };
        let catalog = self.shared.catalog();
        let Some(project) = made.project(&id, script, &catalog, &self.shared.directory) else {
            refused(
                kerf_runtime::ErrorCode::InvalidRequest,
                format!("{id} does not run on the project as it is"),
            );
            return;
        };
        live::select(
            &self.shared,
            &self.tx,
            turn,
            id,
            state.revision,
            committed,
            resolved(&self.shared, &project),
        );
    }

    /// Publish the state as it is, after a command that left none; or say kerfd is gone.
    fn publish_as_it_is(&mut self, active_client: &RuntimeClient) {
        if let Ok(state) = state_for_active(active_client, &self.shared) {
            publish_force(state, &self.shared, &self.tx, &mut self.published);
        } else {
            self.disconnect("runtime became unavailable");
        }
    }
}
