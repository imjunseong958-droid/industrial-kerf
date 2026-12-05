//! The editor's state, as the bridge's events leave it. Pure data: no
//! window, no GPUI, so every event can be tested on its own. The window
//! draws from it; nothing here keeps a second editable copy of the
//! project, which only kerfd owns.

use crate::model::{
    Conversation, ConversationSummary, RenderJob, RenderStatus, Snapshot, SnapshotShow,
    TimelineShow, TurnShow,
};
use kerf_bridge::event::{
    self, AgentUpdate, ConnectionStatus, Event, Export, ExportStatus, NeuralPreviewStatus,
    PresetInspection, ToolState,
};
use kerf_bridge::CommandName;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

/// The connection to kerfd.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Connection {
    #[default]
    Connecting,
    Connected,
    Failed(String),
}

/// A row of the work log: one tool call.
#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub id: String,
    pub text: String,
    pub state: StepState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepState {
    Running,
    Done,
    Failed,
}

/// One chronological entry in a running turn's live timeline: model reasoning,
/// a tool call, streamed prose, or a mid-turn follow-up message from the user.
#[derive(Clone, Debug, PartialEq)]
pub enum WorkEntry {
    /// Reasoning streamed by the model; `ended` is `None` while still streaming.
    Thinking {
        text: String,
        started: Instant,
        ended: Option<Instant>,
    },
    /// A tool call, updated in place by `id` as it moves from Running to Done/Failed.
    Tool(Step),
    /// Streamed assistant text for the current round.
    Prose(String),
    /// A user follow-up sent while Kerf was working.
    Steer {
        text: String,
        at: Option<f64>,
        /// True once the bridge confirmed delivery into the active turn.
        absorbed: bool,
    },
}

/// What Kerf is doing in the turn under way.
#[derive(Clone, Debug, Default)]
pub struct Work {
    /// When the turn began; None between turns.
    pub started: Option<Instant>,
    /// What it says it is doing ("Planning next step…").
    pub status: String,
    /// Its answer so far, as it streams.
    pub answer: String,
    /// Reasoning streamed so far in this turn.
    pub thinking: String,
    pub steps: Vec<Step>,
    /// Chronological activity entries for the live timeline.
    pub activity: Vec<WorkEntry>,
    /// running, awaiting_review, aborted, completed, failed.
    pub state: String,
    pub message: Option<String>,
    /// The conversation the turn goes on in.
    pub conversation: Option<String>,
    /// The request, as it was sent, until the conversation keeps it.
    pub request: Option<String>,
}

impl Work {
    pub fn busy(&self) -> bool {
        self.started.is_some()
    }

    /// True while the model is actively streaming reasoning tokens.
    pub fn is_thinking(&self) -> bool {
        matches!(
            self.activity.last(),
            Some(WorkEntry::Thinking { ended: None, .. })
        )
    }

    /// Clear per-turn streaming state when a fresh turn starts.
    pub fn clear_turn(&mut self) {
        self.answer.clear();
        self.thinking.clear();
        self.steps.clear();
        self.activity.clear();
        self.status.clear();
        self.message = None;
    }

    /// Finish the latest active thinking block, if any.
    pub fn close_thinking(&mut self, now: Instant) {
        if let Some(WorkEntry::Thinking {
            ended: ended @ None,
            ..
        }) = self.activity.last_mut()
        {
            *ended = Some(now);
        }
    }

    /// Append a streamed reasoning chunk.
    pub fn push_thinking(&mut self, delta: &str, now: Instant) {
        if delta.is_empty() {
            return;
        }
        self.thinking.push_str(delta);
        if let Some(WorkEntry::Thinking {
            text, ended: None, ..
        }) = self.activity.last_mut()
        {
            text.push_str(delta);
        } else {
            self.activity.push(WorkEntry::Thinking {
                text: delta.to_owned(),
                started: now,
                ended: None,
            });
        }
    }

    /// Append streamed assistant prose, starting a new prose entry after tools/thinking.
    pub fn push_prose(&mut self, delta: &str, now: Instant) {
        if delta.is_empty() {
            return;
        }
        self.close_thinking(now);
        self.answer.push_str(delta);
        if let Some(WorkEntry::Prose(prose)) = self.activity.last_mut() {
            prose.push_str(delta);
        } else {
            self.activity.push(WorkEntry::Prose(delta.to_owned()));
        }
    }

    /// Record or update a tool call in both `steps` and `activity`.
    pub fn push_tool(&mut self, id: String, state: StepState, text: String, now: Instant) {
        self.close_thinking(now);
        match self.steps.iter_mut().find(|step| step.id == id) {
            Some(step) => {
                step.text = text.clone();
                step.state = state;
            }
            None => self.steps.push(Step {
                id: id.clone(),
                text: text.clone(),
                state,
            }),
        }
        let existing = self
            .activity
            .iter_mut()
            .rev()
            .find_map(|entry| match entry {
                WorkEntry::Tool(step) if step.id == id => Some(step),
                _ => None,
            });
        match existing {
            Some(step) => {
                step.text = text;
                step.state = state;
            }
            None => self
                .activity
                .push(WorkEntry::Tool(Step { id, text, state })),
        }
    }

    /// Show a mid-turn follow-up optimistically in the live timeline as soon as the user sends it.
    pub fn record_optimistic_steer(&mut self, text: String, at: Option<f64>) {
        let text = text.trim().to_owned();
        if text.is_empty() {
            return;
        }
        self.activity.push(WorkEntry::Steer {
            text,
            at,
            absorbed: false,
        });
    }

    /// Mark an optimistic steer as absorbed by the active turn, or append one if none matched.
    pub fn confirm_steer(&mut self, text: &str, at: Option<f64>, now: Instant) {
        self.close_thinking(now);
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        let existing = self.activity.iter_mut().find_map(|entry| match entry {
            WorkEntry::Steer {
                text: queued,
                at: queued_at,
                absorbed,
            } if !*absorbed && queued == text => Some((queued_at, absorbed)),
            _ => None,
        });
        if let Some((queued_at, absorbed)) = existing {
            *absorbed = true;
            if at.is_some() {
                *queued_at = at;
            }
        } else {
            self.activity.push(WorkEntry::Steer {
                text: text.to_owned(),
                at,
                absorbed: true,
            });
        }
    }
}

/// A making under way: a media being made from its steps.
#[derive(Clone, Debug, PartialEq)]
pub struct Making {
    pub take: u32,
    pub line: String,
    pub since: Instant,
}

/// What a making's words say while it runs:
/// "Making take 2 of m4 from its steps…" before any step has spoken, then
/// "Making m4: <what the step last said>". `name` is the media's name.
pub fn making_status(name: &str, making: &Making) -> String {
    if making.line.trim().is_empty() {
        format!("Making take {} of {name} from its steps…", making.take)
    } else {
        format!("Making {name}: {}", making.line.trim())
    }
}

/// What a media's file is short of, from `media_status`: its badge on a
/// tile, and what its tooltip says to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Badge {
    /// The file is missing.
    Offline,
    /// A Git LFS file not downloaded yet.
    NotDownloaded,
    /// Outside the project folder, or ignored by Git there.
    External,
}

impl Badge {
    pub fn words(self) -> &'static str {
        match self {
            Badge::Offline => "Offline",
            Badge::NotDownloaded => "Not downloaded",
            Badge::External => "External",
        }
    }

    /// What it means, and what to do about it.
    pub fn tip(self) -> &'static str {
        match self {
            Badge::Offline => {
                "Offline: the file is missing. Replace Media… points this slot at another file."
            }
            Badge::NotDownloaded => "Not downloaded: a Git LFS file that a sync downloads.",
            Badge::External => {
                "Outside the project folder, or ignored by Git there, so collaborators do not have it. Consolidate Media copies it into media/."
            }
        }
    }
}

/// The last `media_status`: media whose file is missing, Git LFS files not
/// downloaded, and media outside the project folder, by id.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MediaStatus {
    pub missing: BTreeSet<String>,
    pub pointers: BTreeSet<String>,
    pub external: BTreeSet<String>,
}

impl From<&event::MediaStatus> for MediaStatus {
    fn from(status: &event::MediaStatus) -> Self {
        let ids = |ids: &[String]| ids.iter().cloned().collect();
        Self {
            missing: ids(&status.missing),
            pointers: ids(&status.pointers),
            external: ids(&status.external),
        }
    }
}

impl MediaStatus {
    /// Media `id`'s badge: a missing file outranks the rest, as it cannot
    /// be downloaded or consolidated.
    pub fn badge(&self, id: &str) -> Option<Badge> {
        if self.missing.contains(id) {
            Some(Badge::Offline)
        } else if self.pointers.contains(id) {
            Some(Badge::NotDownloaded)
        } else if self.external.contains(id) {
            Some(Badge::External)
        } else {
            None
        }
    }
}

/// What a media is doing, for its tile and its clips.
#[derive(Clone, Debug, PartialEq)]
pub enum MediaActivity {
    Ready,
    /// Being made: its take and when it began.
    Making {
        take: u32,
        since: Instant,
    },
    /// Waiting its turn on the server ("asked…", "waiting, 2 ahead"): no
    /// stripes and no clock, a dashed amber outline.
    Queued {
        ahead: Option<u32>,
    },
    /// A shot its recipe or steps have not made yet: a dashed hole.
    NotMade,
    /// Its file is gone.
    Offline,
}

impl MediaActivity {
    /// With no file to show: a hole in its lane, a dashed tile.
    pub fn absent(&self) -> bool {
        matches!(self, MediaActivity::NotMade | MediaActivity::Offline)
    }
}

/// How full Kerf's context is, as a turn last said it (`agent_context`):
/// of which conversation (None while the turn's conversation has no id
/// yet), how much is taken of how much, and whether that is counted in the
/// model's tokens or in Kerf's own measure.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ContextUse {
    pub conversation: Option<String>,
    pub used: f64,
    pub limit: f64,
    pub tokens: bool,
}

/// How full the context is, as its ring is coloured: ink2, the warning's
/// amber from three quarters, red from nine tenths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextLevel {
    Room,
    Filling,
    Full,
}

impl ContextUse {
    /// How much is taken, 0..1.
    pub fn fraction(&self) -> f64 {
        if self.limit > 0.0 && self.used.is_finite() {
            (self.used / self.limit).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    /// The share taken, in whole percent.
    pub fn percent(&self) -> u32 {
        (self.fraction() * 100.0).round() as u32
    }

    pub fn level(&self) -> ContextLevel {
        let full = self.fraction();
        if full >= 0.9 {
            ContextLevel::Full
        } else if full >= 0.75 {
            ContextLevel::Filling
        } else {
            ContextLevel::Room
        }
    }

    /// What it is of: "68k of 200k tokens", or, in Kerf's own measure,
    /// what Kerf does as it fills.
    pub fn note(&self) -> String {
        if self.tokens {
            format!(
                "{} of {} tokens",
                short_count(self.used),
                short_count(self.limit)
            )
        } else {
            "Kerf puts older steps away as it fills".to_owned()
        }
    }

    /// "Context 34% full · 68k of 200k tokens": its tip.
    pub fn describe(&self) -> String {
        format!("Context {}% full · {}", self.percent(), self.note())
    }
}

/// A count as a reader takes it in: "950", "68k", "1.2M", "12M".
pub fn short_count(count: f64) -> String {
    let count = count.max(0.0).round();
    if count >= 1_000_000.0 {
        let millions = count / 1_000_000.0;
        if count >= 10_000_000.0 {
            format!("{:.0}M", millions)
        } else {
            format!("{:.1}M", millions)
        }
    } else if count >= 1000.0 {
        format!("{:.0}k", (count / 1000.0).round())
    } else {
        format!("{count:.0}")
    }
}

/// A note the window shows for a while: an error, or what finished.
#[derive(Clone, Debug, PartialEq)]
pub struct Notice {
    /// Its place among every notice there has been, to tell it from the rest.
    pub id: u64,
    pub text: String,
    pub error: bool,
    pub at: Instant,
    /// How long it stays, when it keeps a time of its own (a sync's
    /// summary, its pull request's line and a cast saved:
    /// `theme::motion::NOTICE_LONG_HOLD`); None stays the window's
    /// (`NOTICE_HOLD`, an error `NOTICE_ERROR_HOLD`).
    pub hold: Option<Duration>,
}

impl Notice {
    /// How long it stays: its own hold, else `hold`, or `error_hold` for
    /// an error.
    pub fn held_for(&self, hold: Duration, error_hold: Duration) -> Duration {
        self.hold
            .unwrap_or(if self.error { error_hold } else { hold })
    }
}

/// A rendered preview's state (`preview` events).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Preview {
    pub status: String,
    pub progress: Option<f64>,
    pub message: Option<String>,
    pub proposal: Option<String>,
}

/// Interactive zero-model drag-box 4D fit state (`fit_3d` events).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Fit3dState {
    pub running: bool,
    pub clip: Option<String>,
    pub mesh_clip: Option<String>,
    pub mean_iou: Option<f64>,
    pub message: Option<String>,
}

/// Interactive zero-model visual odometry camera tracking state (`track_camera` events).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrackCameraState {
    pub running: bool,
    /// All emitted shot camera clip ids in chronological order.
    pub camera_clips: Vec<String>,
    pub regime: Option<String>,
    pub fov_deg: Option<f64>,
    pub keyframes: Option<usize>,
    pub mean_reproj_px: Option<f64>,
    pub shots: Option<usize>,
    /// Distinct visual-location `shot_group` count across emitted shots.
    pub shot_groups: Option<usize>,
    pub message: Option<String>,
}

/// The cage of a skinned mesh clip as the bridge last answered (`mesh_handles` events): the
/// question it answers (the clip, the document's revision, the moment in seconds), and each
/// joint the clip's `handles` move, where it is then.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CageState {
    pub clip: String,
    pub revision: Option<u64>,
    pub at: f64,
    pub handles: Vec<event::MeshHandle>,
}

/// Live Neural Viewport preview state (`neural_preview` events).
#[derive(Clone, Debug, PartialEq)]
pub struct NeuralPreview {
    pub active: bool,
    /// `"off"`, `"rendering"`, `"ready"`, `"error"`, or an unknown wire status.
    pub status: String,
    pub elapsed_ms: Option<f64>,
    pub warm_started: bool,
    /// `"vae"` (Crisp) or `"surrogate"` (Fast).
    pub decode_mode: String,
    /// `true` for 1-frame playhead Still Lookdev, `false` for short preview Clip.
    pub still: bool,
    /// `true` to preserve untouched real footage background via 3D-masked dual-stream VACE.
    pub bg_preserve: bool,
    /// Optional live lookdev prompt override (overrides the shot/default prompt).
    pub prompt: Option<String>,
    /// Optional live lookdev reference image path.
    pub reference: Option<String>,
    pub model: Option<String>,
    pub message: Option<String>,
}

impl Default for NeuralPreview {
    fn default() -> Self {
        Self {
            active: false,
            status: "off".to_owned(),
            elapsed_ms: None,
            warm_started: false,
            decode_mode: "vae".to_owned(),
            still: false,
            bg_preserve: true,
            prompt: None,
            reference: None,
            model: None,
            message: None,
        }
    }
}

impl NeuralPreview {
    pub fn rendering(&self) -> bool {
        self.status == "rendering"
    }

    pub fn fast(&self) -> bool {
        self.decode_mode == "surrogate"
    }

    pub fn has_custom_look(&self) -> bool {
        self.prompt.as_deref().is_some_and(|p| !p.trim().is_empty())
            || self
                .reference
                .as_deref()
                .is_some_and(|r| !r.trim().is_empty())
    }
}

/// What a preview needing a render says when the bridge gives no reason.
pub const PREVIEW_REQUIRED: &str = "Rendered preview required";

/// How long "Preview ready" and "Live preview: …" stay.
pub use crate::tokens::motion::NOTICE_SHORT_HOLD as PREVIEW_NOTICE_HOLD;

impl Preview {
    pub fn rendering(&self) -> bool {
        self.status == "running"
    }

    /// Why the picture needs a rendered preview, while it does (`required`,
    /// or `unavailable`): the bridge's reason (what the live picture cannot
    /// show yet, or why the last render failed), else "Rendered preview
    /// required". What the stage's Render preview button says over it.
    pub fn reason(&self) -> Option<String> {
        matches!(self.status.as_str(), "required" | "unavailable").then(|| {
            self.message
                .as_deref()
                .map(str::trim)
                .filter(|message| !message.is_empty())
                .unwrap_or(PREVIEW_REQUIRED)
                .to_owned()
        })
    }
}

/// What a `preview` event says, and for how long (None: the window's
/// `NOTICE_HOLD`): why a rendered preview is needed ([`Preview::reason`]),
/// "Preview ready", or "Live preview: <what it cannot match yet>"
/// ([`PREVIEW_NOTICE_HOLD`]). A render running, one stopped or left, and
/// one that failed (an error notice of its own, which the reason the
/// bridge gives next takes the place of) say nothing here.
pub fn preview_notice(preview: &event::Preview) -> Option<(String, Option<Duration>)> {
    let message = preview
        .message
        .as_deref()
        .map(str::trim)
        .filter(|message| !message.is_empty());
    match preview.status.as_str() {
        "required" | "unavailable" => Some((message.unwrap_or(PREVIEW_REQUIRED).to_owned(), None)),
        "ready" => Some(("Preview ready".to_owned(), Some(PREVIEW_NOTICE_HOLD))),
        "live" => Some((
            match message {
                Some(note) => format!("Live preview: {note}"),
                None => "Live preview".to_owned(),
            },
            Some(PREVIEW_NOTICE_HOLD),
        )),
        _ => None,
    }
}

/// A next step Kerf offers (`agent_next`): the button's few words, and the
/// request pressing it puts in the composer, in the person's words.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NextStep {
    pub label: String,
    pub request: String,
}

impl NextStep {
    /// A step whose button says `label` and that asks `request`.
    pub fn new(label: impl Into<String>, request: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            request: request.into(),
        }
    }

    /// One of `agent_next`'s steps, `{label, request}` (plain words read as
    /// both): a step with no label is none; one with no request asks its
    /// label.
    pub fn offered(step: &event::NextStep) -> Option<Self> {
        let (label, request) = (step.label.as_str(), step.request.as_str());
        let label = label.trim();
        if label.is_empty() {
            return None;
        }
        let request = Some(request.trim()).filter(|request| !request.is_empty());
        Some(Self::new(label, request.unwrap_or(label)))
    }
}

impl From<&str> for NextStep {
    /// Words that are both the step's label and its request.
    fn from(words: &str) -> Self {
        Self::new(words, words)
    }
}

/// The steps an `agent_next` event offers, in its order; none for any
/// other event.
pub fn next_steps(event: &Event) -> Vec<NextStep> {
    match event {
        Event::AgentNext { steps } => steps.iter().filter_map(NextStep::offered).collect(),
        _ => Vec::new(),
    }
}

/// What a change of state means for the window, so views can follow it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    Snapshot,
    Connection,
    Conversations,
    Conversation(String),
    Work,
    TurnEnded,
    Clock,
    Playback,
    Preview,
    Renders,
    Notice,
    Making,
    ViewerReset,
    Other,
}

#[derive(Default)]
pub struct EditorState {
    pub connection: Connection,
    pub snapshot: Snapshot,
    /// Whether any snapshot has come yet.
    pub has_snapshot: bool,
    pub conversations: Vec<ConversationSummary>,
    /// The conversation the person chose; None is a new one, until the
    /// request sent in it starts one.
    pub chosen: Option<String>,
    /// The chosen conversation, as kept beside the project.
    pub open_conversation: Option<Conversation>,
    pub work: Work,
    /// Next steps Kerf offers as buttons (the composer's, and an empty
    /// conversation's Try asking), until the next request goes.
    pub next_steps: Vec<NextStep>,
    pub position: f64,
    pub duration: f64,
    pub dropped: u64,
    pub playing: bool,
    pub preview: Preview,
    pub neural: NeuralPreview,
    /// Active live stage G-buffer pass (`""` / `"picture"`, `"clay"`, `"depth"`, `"normals"`, `"ids"`, `"motion"`).
    pub viewer_pass: String,
    /// Interactive zero-model drag-box 4D fit progress and latest result (`fit_3d` events).
    pub fit_3d: Fit3dState,
    /// Interactive zero-model visual odometry camera tracking state (`track_camera` events).
    pub track_camera: TrackCameraState,
    /// The cage last answered, whichever clip, revision and moment it is of: the stage
    /// draws it only while it is of what the stage shows.
    pub cage: Option<CageState>,
    pub renders: Vec<RenderJob>,
    pub makings: BTreeMap<String, Making>,
    pub notices: Vec<Notice>,
    /// Clips and times Kerf is looking at, for its cursor.
    pub agent_focus: Vec<f64>,
    pub agent_clips: Vec<String>,
    /// How full Kerf's context is, as the last turn said; shown only in
    /// the conversation it is of ([`EditorState::context_shown`]).
    pub context: Option<ContextUse>,
    /// The caption under the playhead.
    pub caption: String,
    /// Peak level, left and right, dBFS.
    pub meter: Option<[f64; 2]>,
    /// Conversations that finished while you looked elsewhere.
    pub settled: Vec<String>,
    /// The project's Git standing, as the last `collab` event said it.
    pub collab: Option<event::CollabStatus>,
    /// The name Save Current as Preset sent, until the bridge answers: a
    /// refusal for a preset of that name already there is then asked
    /// about (`editor_launcher::presets::SavePreset`), not said.
    pub saving_preset: Option<String>,
    /// The preset that refusal named (`presets/Intro.kerfpreset`).
    pub preset_exists: Option<String>,
    /// The preset file last read (`preset_inspect`): its path, and what it
    /// holds.
    pub inspected_preset: Option<(String, PresetInspection)>,
    /// Saved effects looks from `presets/looks/` (`preset_library`).
    pub looks: Vec<event::LookEntry>,
    /// Latest HDR/SDR scope signal status (`scope_signal`).
    pub scope_status: Option<event::SignalStatus>,
    /// The last `media_status`.
    pub media_status: MediaStatus,
    /// What `media_info` said of each media (`pixFmt`, `codec`…), merged
    /// as it comes, and the media it has been asked about since connecting.
    pub media_info: BTreeMap<String, Value>,
    pub info_asked: BTreeSet<String>,
    /// Each media's `media_index` (its shots, silences and loudest
    /// moments), what refused one, and those asked for and not come yet.
    /// One goes when its media's file changes.
    pub media_indexes: BTreeMap<String, Value>,
    pub media_index_errors: BTreeMap<String, String>,
    pub index_asked: BTreeSet<String>,
    /// The shots the last `cast` event said want making as the cast
    /// stands, each with why; one made since is taken off.
    pub wants_making: BTreeMap<String, String>,
    /// The last `cast` event: the project's cast and styles.
    pub cast: Option<event::Cast>,
    /// Whether the picture waits on a rendered preview: from the moment
    /// one is needed (`required`, `unavailable`) or runs (`running`) until
    /// it plays again (`ready`, `live`); a render that ends unshown
    /// (`stopped`, `exited`, `failed`) leaves the picture as it stood before
    /// ([`EditorState::picture_status`]).
    /// Play is unavailable while it does; a pause never is.
    pub preview_required: bool,
    /// What the picture kerfd plays last said of itself: `required`,
    /// `unavailable`, `ready` or `live` (empty before it has). A render
    /// stopped, left or failed before it showed goes back to it.
    pub picture_status: String,
    /// How many notices there have been.
    noticed: u64,
    /// Rung as a notice is said, from wherever it is said, so the window
    /// draws it at once (the session's pump; none without a project).
    pub wake: Option<kerf_bridge::Wake>,
    /// The notice each kind of line last left ([`StatusLine`]): the next of
    /// its kind takes its place.
    said_in_place: BTreeMap<StatusLine, u64>,
    /// Activity lines that only the state knows an event leaves (a preset
    /// written), until the session takes them ([`EditorState::take_logged`]).
    logged: Vec<(&'static str, String)>,
}

/// A kind of notice that takes the place of the last of its kind, so what
/// shows is what holds now, not what held before it: what the preview
/// says, and the mode the composer was set to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum StatusLine {
    Preview,
    Permissions,
}

/// Commands whose refusals the view that sent them shows in place: a
/// making's plan, a shot's graph, the Index page, the Cast dialog, a
/// media's description.
fn answered_in_place(command: Option<&CommandName>) -> bool {
    matches!(
        command,
        Some(
            CommandName::MediaMake
                | CommandName::MediaCarry
                | CommandName::TakesRead
                | CommandName::MediaIndex
                | CommandName::MediaInfo
                | CommandName::Cast
                | CommandName::Recipe
                | CommandName::RecipeGet
                | CommandName::RecipeEdit
                | CommandName::ShotPicture
                | CommandName::ShotFollow
        )
    )
}

/// The first line of a request as a title says it: no list mark, no bold
/// or code marks.
pub fn title_line(body: &str) -> String {
    let line = body.lines().next().unwrap_or_default().trim_start();
    let line = line
        .strip_prefix("- ")
        .or_else(|| line.strip_prefix("* "))
        .unwrap_or(line);
    line.replace("**", "").replace('`', "").trim().to_owned()
}

/// Words on one line: runs of white space as one space, none at the ends.
pub fn simplified(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// What saving the cast (a `cast` event) says: which shots want making for
/// it now.
pub fn cast_saved(event: &Event) -> String {
    let wanting: Vec<&str> = match event {
        Event::Cast(cast) => cast
            .to_make
            .iter()
            .map(|shot| shot.media.as_str())
            .collect(),
        _ => Vec::new(),
    };
    match wanting.len() {
        0 => "Saved the cast; no shot wants making for it".to_owned(),
        1 => format!("Saved the cast; {} wants making again", wanting[0]),
        _ => format!("Saved the cast; {} want making again", wanting.join(", ")),
    }
}

impl EditorState {
    /// Whether the project is up (its first snapshot has come) or kerfd
    /// could not be reached: what waits on the project opening, such as
    /// the warnings a new or cloned project leaves, can be said now. Not
    /// while it is only connecting, or connected with no snapshot yet.
    /// `app::say_when_up` waits for it.
    pub fn opened_or_failed(&self) -> bool {
        self.has_snapshot || matches!(self.connection, Connection::Failed(_))
    }

    /// Folds one bridge event into the state.
    /// Whether `event` would leave this state as it is: a clock, a caption
    /// or a meter reading the same as the last ([`EditorState::apply`]).
    /// Any other event may change it.
    pub fn leaves_as_is(&self, event: &Event) -> bool {
        let same = |a: f64, b: f64| a.to_bits() == b.to_bits();
        match event {
            Event::Clock {
                position,
                duration,
                dropped,
            } => {
                same(self.position, *position)
                    && same(self.duration, *duration)
                    && self.dropped == *dropped
            }
            Event::Caption { text } => {
                let gone = matches!(self.connection, Connection::Failed(_));
                self.caption == if gone { "" } else { text.as_str() }
            }
            Event::Meter(reading) => match (self.meter, reading.peak) {
                (Some(a), Some(b)) => a.iter().zip(b).all(|(a, b)| same(*a, b)),
                (a, b) => a.is_none() && b.is_none(),
            },
            _ => false,
        }
    }

    pub fn apply(&mut self, event: &Event) -> Change {
        match event {
            Event::State { snapshot } => {
                let mut snapshot = Snapshot::clone(snapshot);
                snapshot.name_clips();
                self.forget_relinked(&snapshot);
                self.snapshot = snapshot;
                self.has_snapshot = true;
                if self.duration <= 0.0 {
                    self.duration = self.snapshot.duration;
                }
                Change::Snapshot
            }
            Event::Connection { status, message } => {
                let message = message.clone().unwrap_or_default();
                self.connection = match status {
                    ConnectionStatus::Ready => Connection::Connected,
                    ConnectionStatus::Disconnected => Connection::Failed(if message.is_empty() {
                        "kerfd is not running".into()
                    } else {
                        message
                    }),
                    ConnectionStatus::Connecting => Connection::Connecting,
                };
                // A new connection knows nothing of what was asked before.
                self.info_asked.clear();
                self.index_asked.clear();
                // Not connected, nothing plays and the caption goes with the
                // picture (the session drops the frame).
                if self.connection != Connection::Connected {
                    self.playing = false;
                    self.caption.clear();
                    self.neural.active = false;
                    self.neural.status = "off".to_owned();
                    self.fit_3d.running = false;
                    self.track_camera.running = false;
                    self.cage = None;
                }
                Change::Connection
            }
            Event::Error(error) => {
                let command = error.command.as_ref();
                if command == Some(&CommandName::Fit3d) {
                    self.fit_3d.running = false;
                }
                if command == Some(&CommandName::TrackCamera) {
                    self.track_camera.running = false;
                }
                // A making that failed is over: its stripes and its Stop go.
                if command == Some(&CommandName::MediaMake)
                    && let Some(media) = &error.media
                {
                    self.makings.remove(media);
                }
                // The Index page says why its media could not be indexed.
                if command == Some(&CommandName::MediaIndex) {
                    let media = error.media.clone().unwrap_or_default();
                    self.index_asked.remove(&media);
                    self.media_index_errors.insert(media, error.message.clone());
                }
                // What a shot's graph or a making's plan asked for is answered
                // where it was asked, not again over the conversation.
                if answered_in_place(command) {
                    return Change::Making;
                }
                let message = error.message.as_str();
                // Saving over a preset of that name is asked about, not refused.
                if self.saving_preset.is_some()
                    && let Some(path) = crate::preset_file::existing_preset(message)
                {
                    self.preset_exists = Some(path.to_owned());
                    return Change::Other;
                }
                self.notify(message, true);
                Change::Notice
            }
            Event::Conversations { items } => {
                self.conversations = items.clone();
                // The chosen one deleted (here or in another window): a new one.
                if let Some(chosen) = self.chosen.clone()
                    && !self.conversations.iter().any(|known| known.id == chosen)
                {
                    self.choose(None);
                }
                Change::Conversations
            }
            Event::Conversation(conversation) => {
                // One without an id is none; a turn of someone the editor does
                // not know is left out rather than losing the conversation.
                if conversation.id.is_empty() {
                    return Change::Other;
                }
                let mut conversation = conversation.clone();
                conversation.items.retain(TurnShow::is_shown);
                let id = conversation.id.clone();
                // A request sent with no conversation chosen starts one: that
                // one becomes the chosen, and its turn goes on in it.
                let started = self.chosen.is_none()
                    && self.work.conversation.is_none()
                    && (self.work.busy() || self.work.request.is_some());
                if started {
                    self.chosen = Some(id.clone());
                    self.work.conversation = Some(id.clone());
                    // A reading said before the conversation had its id is of it.
                    if let Some(context) =
                        self.context.as_mut().filter(|c| c.conversation.is_none())
                    {
                        context.conversation = Some(id.clone());
                    }
                }
                // Only the chosen conversation shows: another window's turns
                // in other conversations change the sidebar's list, not this.
                if self.chosen.as_deref() == Some(id.as_str()) {
                    let prev_len = self
                        .open_conversation
                        .as_ref()
                        .filter(|open| open.id == id)
                        .map_or(0, |open| open.items.len());
                    // What it keeps of the request replaces the one shown while sending.
                    // Check the newest item so repeating an earlier prompt does not clear
                    // the in-flight request prematurely.
                    if let Some(last) = conversation.items.last() {
                        if last.kind == "you" && Some(&last.text) == self.work.request.as_ref() {
                            self.work.request = None;
                        }
                        if self.work.busy() && conversation.items.len() > prev_len {
                            if last.kind == "you" {
                                // A boundary fallback steer just persisted as a follow-up turn.
                                if let Some(index) = self.work.activity.iter().position(|entry| {
                                    matches!(
                                        entry,
                                        WorkEntry::Steer { text, absorbed: false, .. }
                                            if text == &last.text
                                    )
                                }) {
                                    self.work.activity.remove(index);
                                }
                            } else if last.kind == "kerf" && self.work.request.is_none() {
                                // The completed turn just persisted: clear its finished live rows
                                // while preserving any unabsorbed boundary steers so the answer
                                // never renders twice or loses pending follow-ups.
                                self.work.answer.clear();
                                self.work.thinking.clear();
                                self.work.steps.clear();
                                self.work.activity.retain(|entry| {
                                    matches!(
                                        entry,
                                        WorkEntry::Steer {
                                            absorbed: false,
                                            ..
                                        }
                                    )
                                });
                                self.work.started = Some(Instant::now());
                            }
                        }
                    }
                    self.open_conversation = Some(conversation);
                }
                Change::Conversation(id)
            }
            Event::AgentBusy { busy } => {
                if *busy {
                    if !self.work.busy() {
                        self.work.started = Some(Instant::now());
                        self.work.clear_turn();
                        self.work.state = "running".into();
                        self.next_steps.clear();
                    }
                    Change::Work
                } else {
                    let was = self.work.busy();
                    self.end_turn();
                    if was {
                        Change::TurnEnded
                    } else {
                        Change::Work
                    }
                }
            }
            Event::AgentState { state, message } => {
                self.work.state = state.as_str().to_owned();
                self.work.message = message.clone();
                if self.work.state == "failed" {
                    let message = self
                        .work
                        .message
                        .clone()
                        .unwrap_or_else(|| "Kerf stopped on an error".into());
                    self.notify(&message, true);
                }
                Change::Work
            }
            Event::Agent(update) => {
                let now = Instant::now();
                match update {
                    AgentUpdate::Delta { text } => self.work.push_prose(text, now),
                    AgentUpdate::Thinking { text } => self.work.push_thinking(text, now),
                    AgentUpdate::Steered { text, at } => self.work.confirm_steer(text, *at, now),
                    AgentUpdate::Status { text } => self.work.status = simplified(text),
                    AgentUpdate::Done { text } => {
                        self.work.close_thinking(now);
                        if !text.is_empty() {
                            self.work.answer = text.clone();
                            if !self
                                .work
                                .activity
                                .iter()
                                .any(|entry| matches!(entry, WorkEntry::Prose(_)))
                            {
                                self.work.activity.push(WorkEntry::Prose(text.clone()));
                            }
                        }
                    }
                    AgentUpdate::Tool {
                        id, state, text, ..
                    } => {
                        let state = match state {
                            ToolState::Done => StepState::Done,
                            ToolState::Failed => StepState::Failed,
                            ToolState::Running => StepState::Running,
                        };
                        // The step it is on is what the work row says beside "Working".
                        let said = simplified(text);
                        if !said.is_empty() {
                            self.work.status = said;
                        }
                        self.work.push_tool(id.clone(), state, text.clone(), now);
                    }
                    AgentUpdate::Other { .. } => {}
                }
                Change::Work
            }
            Event::AgentNext { .. } => {
                self.next_steps = next_steps(event);
                Change::Work
            }
            Event::AgentFocus { times, clips, .. } => {
                // Seconds, or a time as a tool wrote it ("01:00:04:12", "96f").
                let timeline = &self.snapshot.timeline;
                let (rate, start) = (timeline.rate(), timeline.start.unwrap_or(0.0));
                self.agent_focus = times
                    .iter()
                    .filter_map(|time| crate::model::focus_time(time, rate, start))
                    .collect();
                self.agent_clips = clips.clone();
                Change::Work
            }
            Event::AgentContext {
                used,
                limit,
                unit,
                conversation,
            } => {
                // Of the conversation it names, else of the turn's own.
                let conversation = conversation
                    .as_deref()
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
                    .or_else(|| self.work.conversation.clone().filter(|_| self.work.busy()));
                self.context = Some(ContextUse {
                    conversation,
                    used: (*used as f64).max(0.0),
                    limit: (*limit as f64).max(0.0),
                    tokens: unit == "tokens",
                });
                Change::Work
            }
            Event::Clock {
                position,
                duration,
                dropped,
            } => {
                self.position = *position;
                self.duration = *duration;
                self.dropped = *dropped;
                Change::Clock
            }
            // With kerfd gone, nothing plays and no caption shows: what is
            // left of its playback says nothing more.
            Event::Playback { playing } => {
                let gone = matches!(self.connection, Connection::Failed(_));
                self.playing = !gone && *playing;
                Change::Playback
            }
            Event::Caption { text } => {
                self.caption = if matches!(self.connection, Connection::Failed(_)) {
                    String::new()
                } else {
                    text.clone()
                };
                Change::Clock
            }
            Event::Meter(reading) => {
                self.meter = reading.peak;
                Change::Other
            }
            Event::ViewerReset => Change::ViewerReset,
            Event::ViewerPass { pass } => {
                self.viewer_pass = pass.clone();
                Change::Preview
            }
            Event::PickedClip { .. } => Change::Other,
            Event::MeshHandles {
                clip,
                at,
                revision,
                handles,
            } => {
                self.cage = Some(CageState {
                    clip: clip.clone(),
                    revision: *revision,
                    at: *at,
                    handles: handles.clone(),
                });
                Change::Other
            }
            Event::Fit3d(fit) => {
                use kerf_bridge::event::Fit3dStatus;
                self.fit_3d.running = fit.status == Fit3dStatus::Running;
                self.fit_3d.clip = Some(fit.clip.clone());
                self.fit_3d.mesh_clip = fit.mesh_clip.clone();
                self.fit_3d.mean_iou = fit.mean_iou;
                self.fit_3d.message = fit.message.clone();
                match fit.status {
                    Fit3dStatus::Ready => {
                        let id = fit.mesh_clip.as_deref().unwrap_or(fit.clip.as_str());
                        let said = match fit.mean_iou {
                            Some(iou) => format!("Fitted 3D proxy {id} (IoU {iou:.2})"),
                            None => format!("Fitted 3D proxy {id}"),
                        };
                        self.notify(&said, false);
                    }
                    Fit3dStatus::Error => {
                        if let Some(msg) = fit.message.as_deref().filter(|m| !m.trim().is_empty()) {
                            self.notify(&format!("Fit 3D failed: {msg}"), true);
                        }
                    }
                    Fit3dStatus::Idle | Fit3dStatus::Running => {}
                }
                Change::Preview
            }
            Event::TrackCamera(tc) => {
                use kerf_bridge::event::TrackCameraStatus;
                self.track_camera.running = tc.status == TrackCameraStatus::Running;
                if !tc.camera_clips.is_empty() {
                    self.track_camera.camera_clips = tc.camera_clips.clone();
                }
                if tc.regime.is_some() {
                    self.track_camera.regime = tc.regime.clone();
                }
                if tc.fov_deg.is_some() {
                    self.track_camera.fov_deg = tc.fov_deg;
                }
                if tc.keyframes.is_some() {
                    self.track_camera.keyframes = tc.keyframes;
                }
                if tc.mean_reproj_px.is_some() {
                    self.track_camera.mean_reproj_px = tc.mean_reproj_px;
                }
                if tc.status == TrackCameraStatus::Ready {
                    self.track_camera.shots = tc.shots;
                    self.track_camera.shot_groups = tc.shot_groups;
                } else {
                    if tc.shots.is_some() {
                        self.track_camera.shots = tc.shots;
                    }
                    if tc.shot_groups.is_some() {
                        self.track_camera.shot_groups = tc.shot_groups;
                    }
                }
                self.track_camera.message = tc.message.clone();
                match tc.status {
                    TrackCameraStatus::Ready => {
                        let id = tc.camera_clips.first().map_or("cam1", String::as_str);
                        let regime = tc.regime.as_deref().unwrap_or("tracked");
                        let shot_count = tc.shots.unwrap_or(tc.camera_clips.len());
                        let target = if shot_count > 1 {
                            match tc.shot_groups {
                                Some(1) => format!("{shot_count} camera shots · 1 group"),
                                Some(groups) if groups > 1 => {
                                    format!("{shot_count} camera shots · {groups} groups")
                                }
                                _ => format!("{shot_count} camera shots"),
                            }
                        } else {
                            format!("camera {id}")
                        };
                        let said = match tc.mean_reproj_px {
                            Some(px) => format!("Tracked {target} ({regime} · {px:.2} px)"),
                            None => format!("Tracked {target} ({regime})"),
                        };
                        self.notify(&said, false);
                    }
                    TrackCameraStatus::Error => {
                        if let Some(msg) = tc.message.as_deref().filter(|m| !m.trim().is_empty()) {
                            self.notify(&format!("Track Cam failed: {msg}"), true);
                        }
                    }
                    TrackCameraStatus::Idle | TrackCameraStatus::Running => {}
                }
                Change::Preview
            }
            Event::Collab { status } => {
                self.collab = Some(status.clone());
                Change::Other
            }
            Event::Preview(preview) => {
                self.preview = Preview {
                    status: preview.status.as_str().to_owned(),
                    progress: preview.progress,
                    message: preview.message.clone(),
                    proposal: preview.proposal_id.clone(),
                };
                // Play waits from the moment a render is needed or runs
                // until the picture plays again.
                // A render that ends without showing leaves the picture as
                // it was, and Play with it: a stop answers only `stopped`,
                // an exit with nothing shown only `exited`, and the
                // picture says nothing new after either.
                match self.preview.status.as_str() {
                    status @ ("required" | "unavailable") => {
                        self.picture_status = status.to_owned();
                        self.preview_required = true;
                    }
                    status @ ("ready" | "live") => {
                        self.picture_status = status.to_owned();
                        self.preview_required = false;
                    }
                    "running" => self.preview_required = true,
                    "stopped" | "exited" | "failed" => {
                        self.preview_required =
                            matches!(self.picture_status.as_str(), "required" | "unavailable");
                    }
                    _ => {}
                }
                if self.preview.status == "failed" {
                    let message = self
                        .preview
                        .message
                        .clone()
                        .unwrap_or_else(|| "The preview could not render".into());
                    self.say_in_place(StatusLine::Preview, &message, true, None);
                } else if let Some((said, hold)) = preview_notice(preview) {
                    // Why a render is needed, said just as one failed, is
                    // the failure said in the bridge's words: still an
                    // error.
                    let failure =
                        matches!(self.preview.status.as_str(), "required" | "unavailable")
                            && self.preview_line().is_some_and(|line| line.error);
                    let hold = if failure {
                        Some(crate::tokens::motion::NOTICE_HOLD)
                    } else {
                        hold
                    };
                    self.say_in_place(StatusLine::Preview, &said, failure, hold);
                }
                Change::Preview
            }
            Event::NeuralPreview(neural) => {
                let decode_mode = neural
                    .decode_mode
                    .clone()
                    .filter(|mode| !mode.trim().is_empty())
                    .unwrap_or_else(|| self.neural.decode_mode.clone());
                self.neural = NeuralPreview {
                    active: neural.active,
                    status: neural.status.as_str().to_owned(),
                    elapsed_ms: neural.elapsed_ms,
                    warm_started: neural.warm_started,
                    decode_mode,
                    still: neural.still,
                    bg_preserve: neural.bg_preserve,
                    prompt: neural.prompt.clone(),
                    reference: neural.reference.clone(),
                    model: neural.model.clone().or_else(|| self.neural.model.clone()),
                    message: neural.message.clone(),
                };
                if neural.status == NeuralPreviewStatus::Error {
                    let message = neural
                        .message
                        .clone()
                        .unwrap_or_else(|| "Neural preview failed".into());
                    self.say_in_place(StatusLine::Preview, &message, true, None);
                }
                Change::Preview
            }
            Event::RenderQueue { jobs } => {
                // A job kerfd lists with no quality, codec or output (one an
                // older kerfd kept) is left out, as the queue has always shown it.
                self.renders = jobs
                    .iter()
                    .filter(|job| {
                        job.quality.is_some() && job.codec.is_some() && job.output_path.is_some()
                    })
                    .cloned()
                    .collect();
                Change::Renders
            }
            Event::Export(export) => {
                let (status, path, message) = match export {
                    Export::Render(render) => (
                        render.status,
                        render.path.as_deref(),
                        render.message.as_deref(),
                    ),
                    Export::Captions(captions) => (
                        captions.status,
                        captions.path.as_deref(),
                        captions.message.as_deref(),
                    ),
                };
                if let Export::Render(render) = export {
                    let job = &render.job_id;
                    let entry = match self.renders.iter_mut().find(|known| known.job_id == *job) {
                        Some(entry) => entry,
                        None => {
                            self.renders.push(RenderJob {
                                job_id: job.clone(),
                                ..RenderJob::default()
                            });
                            self.renders
                                .last_mut()
                                .expect("`renders` holds the job pushed just above")
                        }
                    };
                    entry.status = render.status.into();
                    entry.progress = render.progress;
                    // A name the event does not say keeps the one known.
                    if !render.name.is_empty() {
                        entry.name = render.name.clone();
                    }
                    if let Some(path) = path {
                        entry.output_path = Some(path.to_owned());
                    }
                    if let Some(quality) = &render.quality {
                        entry.quality = Some(quality.clone());
                    }
                }
                match status {
                    ExportStatus::Completed => {
                        let path = path.unwrap_or_default();
                        let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
                        self.notify(&format!("Exported {name}"), false);
                    }
                    ExportStatus::Failed => {
                        let message = message.unwrap_or("The export failed");
                        self.notify(message, true);
                    }
                    _ => {}
                }
                Change::Renders
            }
            Event::MediaMaking { media, take, line } => {
                let take = *take;
                // Its clock starts as its take does: a new take of a making
                // of several starts afresh, with no line yet. Each event says
                // the step's line as it is now, an empty one among them.
                let entry = self.makings.entry(media.clone()).or_insert_with(|| Making {
                    take,
                    line: String::new(),
                    since: Instant::now(),
                });
                if entry.take != take {
                    entry.take = take;
                    entry.since = Instant::now();
                }
                entry.line = line.clone();
                Change::Making
            }
            Event::MediaMade { media, take } => {
                self.makings.remove(media);
                if media.is_empty() {
                    return Change::Making;
                }
                // Made again, it no longer wants making.
                self.wants_making.remove(media);
                let name = self.snapshot.timeline.media_name(media);
                self.notify(&format!("Made take {take} of {name} from its steps"), false);
                Change::Making
            }
            Event::MediaMakeCancelled { media } => {
                self.makings.remove(media);
                if media.is_empty() {
                    return Change::Making;
                }
                self.notify(&format!("Stopped making {media}; it is as it was"), false);
                Change::Making
            }
            Event::MediaStatus(status) => {
                self.media_status = MediaStatus::from(status);
                Change::Other
            }
            Event::MediaInfo { media, .. } => {
                for (id, info) in media {
                    self.media_info
                        .insert(id.clone(), serde_json::to_value(info).unwrap_or_default());
                }
                Change::Other
            }
            Event::MediaIndex(index) => {
                let media = &index.media;
                if !media.is_empty() {
                    self.index_asked.remove(media);
                    self.media_index_errors.remove(media);
                    self.media_indexes.insert(
                        media.clone(),
                        serde_json::to_value(event).unwrap_or_default(),
                    );
                }
                Change::Other
            }
            Event::Cast(cast) => {
                self.wants_making = cast
                    .to_make
                    .iter()
                    .map(|shot| (shot.media.clone(), shot.why.clone()))
                    .collect();
                self.cast = Some(cast.clone());
                if cast.saved {
                    let said = cast_saved(event);
                    self.notify_held(&said, false, Some(crate::tokens::motion::NOTICE_LONG_HOLD));
                    Change::Notice
                } else {
                    Change::Other
                }
            }
            Event::PresetInspect { path, preset } => {
                self.inspected_preset = Some((path.clone(), preset.clone()));
                Change::Other
            }
            Event::PresetApplied { .. } => {
                self.notify("Preset proposal ready for review", false);
                Change::Notice
            }
            // The bridge hands back the document; the editor writes it.
            Event::PresetExport { path, document } => {
                match crate::preset_file::write_document(std::path::Path::new(path), document) {
                    Ok(()) => {
                        let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
                        self.notify(&format!("Preset exported: {name}"), false);
                        self.log("preset", path);
                    }
                    Err(error) => self.notify(&format!("Could not export preset: {error}"), true),
                }
                Change::Notice
            }
            Event::PresetSaved { path } => {
                self.saving_preset = None;
                self.preset_exists = None;
                self.notify(&format!("Saved preset {path}"), false);
                self.log("preset", path);
                Change::Notice
            }
            Event::PresetLibrary(library) => {
                self.looks = library.looks.clone();
                Change::Other
            }
            Event::LookSaved { id, path, .. } => {
                let shown = if id.is_empty() {
                    path.as_str()
                } else {
                    id.as_str()
                };
                self.notify(&format!("Saved look “{shown}”"), false);
                self.log("look", path);
                Change::Notice
            }
            Event::LookApplied { fx, path, .. } => {
                let shown = if fx.is_empty() {
                    path.as_str()
                } else {
                    fx.as_str()
                };
                self.notify(&format!("Applied look “{shown}”"), false);
                Change::Notice
            }
            Event::ScopeSignal { status } => {
                self.scope_status = Some(*status);
                Change::Other
            }
            _ => Change::Other,
        }
    }

    /// Lets go of what was learned of a media whose file another snapshot
    /// names otherwise, or that it no longer has: an index belongs to the
    /// file it was made of.
    fn forget_relinked(&mut self, next: &Snapshot) {
        let before = &self.snapshot.timeline.sources;
        let gone: Vec<String> = before
            .iter()
            .filter(|old| {
                next.timeline
                    .source(&old.id)
                    .is_none_or(|new| new.path != old.path)
            })
            .map(|old| old.id.clone())
            .collect();
        for id in gone {
            self.media_indexes.remove(&id);
            self.media_index_errors.remove(&id);
            self.index_asked.remove(&id);
            self.media_info.remove(&id);
            self.info_asked.remove(&id);
        }
    }

    /// What media `id` is doing: being made or waiting its turn (as its
    /// making's line says, `chip::phase`), else not made yet or
    /// offline when its file is missing (a shot made from steps, or a file
    /// that is gone), else ready.
    pub fn media_activity(&self, id: &str) -> MediaActivity {
        if let Some(making) = self.makings.get(id) {
            return match crate::chip::phase(&making.line) {
                crate::chip::Phase::Waiting { ahead } => MediaActivity::Queued { ahead },
                phase if phase.queued() => MediaActivity::Queued { ahead: None },
                _ => MediaActivity::Making {
                    take: making.take,
                    since: making.since,
                },
            };
        }
        if self.media_status.missing.contains(id) {
            let made = self
                .snapshot
                .timeline
                .source(id)
                .is_some_and(crate::model::Source::is_made);
            return if made {
                MediaActivity::NotMade
            } else {
                MediaActivity::Offline
            };
        }
        MediaActivity::Ready
    }

    /// How full Kerf's context is, when that reading is of the conversation
    /// shown: the one it names, or (named by none yet) the turn under way in
    /// a conversation just started. None elsewhere, and before any turn
    /// has said.
    pub fn context_shown(&self) -> Option<&ContextUse> {
        let context = self
            .context
            .as_ref()
            .filter(|context| context.limit > 0.0)?;
        let here = match (&context.conversation, &self.chosen) {
            (Some(of), Some(chosen)) => of == chosen,
            (None, chosen) => {
                self.work.busy() && chosen.as_ref() == self.work.conversation.as_ref()
            }
            (Some(_), None) => false,
        };
        here.then_some(context)
    }

    /// Chooses the conversation to show; None is a new one.
    pub fn choose(&mut self, conversation: Option<String>) {
        if conversation != self.chosen {
            self.open_conversation = None;
        }
        if let Some(id) = &conversation {
            self.looked_at(id);
        }
        self.chosen = conversation;
    }

    fn end_turn(&mut self) {
        if let Some(conversation) = self.work.conversation.take()
            && self.chosen.as_deref() != Some(conversation.as_str())
            && !self.settled.contains(&conversation)
        {
            self.settled.push(conversation);
        }
        self.work.started = None;
        self.work.request = None;
        self.work.thinking.clear();
        self.work.activity.clear();
        self.agent_focus.clear();
        self.agent_clips.clear();
    }

    /// The conversation shown, as its title says it: the one chosen, by its
    /// title; else, for a new one, the first line of the request running
    /// in it; else "New conversation".
    pub fn conversation_title(&self) -> String {
        let titled = |title: &str| Some(title.trim().to_owned()).filter(|title| !title.is_empty());
        if let Some(chosen) = &self.chosen {
            let title = self
                .conversations
                .iter()
                .find(|known| &known.id == chosen)
                .and_then(|known| titled(&known.title))
                .or_else(|| {
                    self.open_conversation
                        .as_ref()
                        .filter(|open| &open.id == chosen)
                        .and_then(|open| titled(&open.title))
                });
            if let Some(title) = title {
                return title;
            }
        }
        let live = self
            .work
            .request
            .as_deref()
            .filter(|_| self.work.conversation == self.chosen)
            .map(title_line)
            .filter(|line| !line.is_empty());
        live.unwrap_or_else(|| "New conversation".to_owned())
    }

    /// Says `said` in place of what the last of its kind (`line`) said: what
    /// a `preview` event says ([`preview_notice`]), the mode the composer
    /// was set to. The same words again stay where they are, held afresh.
    pub fn say_in_place(
        &mut self,
        line: StatusLine,
        said: &str,
        error: bool,
        hold: Option<Duration>,
    ) {
        let shown = self
            .said_in_place
            .get(&line)
            .and_then(|id| self.notices.iter().position(|notice| notice.id == *id));
        match shown {
            Some(at) if self.notices[at].text == said && self.notices[at].error == error => {
                self.notices[at].at = Instant::now();
                self.notices[at].hold = hold;
            }
            _ => {
                if let Some(at) = shown {
                    self.notices.remove(at);
                }
                self.notify_held(said, error, hold);
                match self.notices.last().filter(|notice| notice.text == said) {
                    Some(notice) => {
                        self.said_in_place.insert(line, notice.id);
                    }
                    None => {
                        self.said_in_place.remove(&line);
                    }
                }
            }
        }
    }

    /// The notice the last of `line`'s kind left, while it shows.
    pub fn line_shown(&self, line: StatusLine) -> Option<&Notice> {
        let id = self.said_in_place.get(&line)?;
        self.notices.iter().find(|notice| notice.id == *id)
    }

    /// The notice the last `preview` event left, while it shows.
    pub fn preview_line(&self) -> Option<&Notice> {
        self.line_shown(StatusLine::Preview)
    }

    /// Whether a preview can be rendered now (Render Preview): only while
    /// the picture needs one (`required`) or plays live (`live`); not before
    /// the bridge has said, nor while one renders, nor once it is ready. A
    /// render that ended unshown (`stopped`, `exited`, `failed`) goes by
    /// what the picture last said.
    pub fn preview_renderable(&self) -> bool {
        let status = match self.preview.status.as_str() {
            "stopped" | "exited" | "failed" => self.picture_status.as_str(),
            status => status,
        };
        matches!(status, "required" | "live")
    }

    /// Whether Play can run: kerfd is connected, the picture waits on no
    /// rendered preview ([`EditorState::preview_required`]), and there is
    /// something to play.
    pub fn playable(&self) -> bool {
        self.connection == Connection::Connected
            && !self.preview_required
            && self.program_length() > 0.0
    }

    /// What Play / Pause sends now: `pause` whenever something plays (kerfd
    /// plays on through a render started meanwhile), else `play` while Play
    /// can run ([`EditorState::playable`]); None while it cannot.
    pub fn playback_toggle(&self) -> Option<CommandName> {
        if self.playing {
            Some(CommandName::Pause)
        } else {
            self.playable().then_some(CommandName::Play)
        }
    }

    /// Whether Play / Pause waits on a rendered preview, as the command
    /// registry is told (its `previewRequired`): while one is needed or
    /// runs ([`EditorState::preview_required`]) and nothing plays. What
    /// plays (live, as a render runs) can always be paused.
    pub fn play_waits(&self) -> bool {
        self.preview_required && !self.playing
    }

    /// Keeps an Activity line the session takes ([`EditorState::take_logged`]).
    fn log(&mut self, kind: &'static str, text: &str) {
        let text = text.trim();
        if !text.is_empty() {
            self.logged.push((kind, text.to_owned()));
        }
    }

    /// The Activity lines events left that only the state knows of (a
    /// preset exported or saved, by its path), oldest first; taken, they
    /// are gone.
    pub fn take_logged(&mut self) -> Vec<(&'static str, String)> {
        std::mem::take(&mut self.logged)
    }

    pub fn notify(&mut self, text: &str, error: bool) {
        self.notify_held(text, error, None);
    }

    /// Says `text` as [`EditorState::notify`] does, for `hold` when it
    /// keeps a time of its own (None: the window's): a sync's summary, its
    /// pull request's line and a cast saved keep
    /// `theme::motion::NOTICE_LONG_HOLD`.
    pub fn notify_held(&mut self, text: &str, error: bool, hold: Option<Duration>) {
        // The same words again, at once, say nothing new.
        if self
            .notices
            .last()
            .is_some_and(|last| last.text == text && last.at.elapsed().as_secs_f32() < 1.0)
        {
            return;
        }
        self.noticed += 1;
        self.notices.push(Notice {
            id: self.noticed,
            text: text.to_owned(),
            error,
            at: Instant::now(),
            hold,
        });
        // Only the last few are worth showing.
        if self.notices.len() > 4 {
            self.notices.remove(0);
        }
        if let Some(wake) = &self.wake {
            wake.ring();
        }
    }

    /// How many notices there have been: more than when the window last
    /// drew, and there is a new one to draw.
    pub fn noticed(&self) -> u64 {
        self.noticed
    }

    /// When the clock of a making that runs ("Making take 2 · 0:41") next
    /// says another second, after `now`; None while none runs.
    pub fn making_second(&self, now: Instant) -> Option<Instant> {
        self.makings
            .iter()
            .filter(|(id, _)| matches!(self.media_activity(id), MediaActivity::Making { .. }))
            .map(|(_, making)| {
                let elapsed = now.saturating_duration_since(making.since).as_secs();
                making.since + Duration::from_secs(elapsed + 1)
            })
            .min()
    }

    /// Drops notices that have been said for `hold`, and errors for
    /// `error_hold` (what went wrong takes longer to read), each that
    /// keeps a time of its own for that ([`Notice::held_for`]); true when
    /// any went.
    pub fn expire_notices(&mut self, hold: Duration, error_hold: Duration) -> bool {
        let before = self.notices.len();
        self.notices
            .retain(|notice| notice.at.elapsed() < notice.held_for(hold, error_hold));
        before != self.notices.len()
    }

    /// When the first notice still shown goes, as [`EditorState::expire_notices`]
    /// lets them go with `hold` and `error_hold`; None with none shown.
    pub fn notices_due(&self, hold: Duration, error_hold: Duration) -> Option<Instant> {
        self.notices
            .iter()
            .map(|notice| notice.at + notice.held_for(hold, error_hold))
            .min()
    }

    /// Whether anything renders: a preview or a job in the queue.
    pub fn rendering(&self) -> Option<String> {
        if self.preview.rendering() {
            let percent = self
                .preview
                .progress
                .map(|p| format!(" {:.0}%", p * 100.0))
                .unwrap_or_default();
            return Some(format!("Rendering preview{percent}"));
        }
        self.renders
            .iter()
            .find(|job| job.status == RenderStatus::Running)
            .map(|job| {
                let name = if job.name.is_empty() {
                    "export"
                } else {
                    &job.name
                };
                format!("Rendering {name} {:.0}%", job.progress * 100.0)
            })
    }

    /// What a making says on the stage's chip.
    pub fn making_label(&self) -> Option<String> {
        self.makings.iter().next().map(|(media, making)| {
            let elapsed = making.since.elapsed().as_secs();
            format!("Making {media} · {}:{:02}", elapsed / 60, elapsed % 60)
        })
    }

    /// Marks a conversation looked at: its settled dot goes.
    pub fn looked_at(&mut self, conversation: &str) {
        self.settled.retain(|id| id != conversation);
    }

    /// The sequence's length in seconds, as the clock or the snapshot says.
    pub fn program_length(&self) -> f64 {
        if self.duration > 0.0 {
            self.duration
        } else {
            self.snapshot.timeline.duration.max(self.snapshot.duration)
        }
    }
}
