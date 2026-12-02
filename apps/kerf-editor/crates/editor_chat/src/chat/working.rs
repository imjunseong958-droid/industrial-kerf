//! While Kerf works, under your request ([`ChatView::working`]): a live
//! chronological timeline of model reasoning, grouped tool calls, streamed
//! prose, mid-turn follow-up steers, the cut card being built, the footage
//! gathered, and a compact status footer.

use super::picture::{cut_frames, poster_layer, PictureState, CARD_CROSSFADE, CARD_DONE};
use super::script::script_summary;
use super::turns::work_length;
use super::ChatView;
use editor_state::model::TimelineShow;
use editor_state::store::{Step, StepState, WorkEntry};
use editor_ui::icons::Icon;
use editor_ui::motion;
use editor_ui::selectable;
use editor_ui::theme::{self, motion as scene, text};
use editor_ui::ui;
use gpui::{
    div, prelude::*, px, AnimationExt, AnyElement, App, Context, ElementId, HighlightStyle, Rgba,
    StyledText, Window,
};
use std::time::{Duration, Instant};

/// A footage tile's size (`theme::layout`).
pub use editor_ui::theme::layout::FOOTAGE_TILE;
/// The drafting dots' beat (`theme::motion`).
pub use editor_ui::theme::motion::DRAFT_BEAT;
/// The most footage tiles that gather.
pub const FOOTAGE_MOST: usize = 8;

/// How many steps a live tool group shows before collapsing earlier completed ones.
const LIVE_TOOLS_FOLD_AFTER: usize = 5;
const LIVE_TOOLS_TAIL: usize = 4;
/// How many tail lines of live reasoning show before the user expands the block.
const THINKING_PREVIEW_LINES: usize = 3;

/// The clock beside live work: minutes and seconds so far, "0:07", "12:40".
pub fn work_clock(seconds: f64) -> String {
    let whole = if seconds.is_finite() {
        seconds.max(0.0).floor() as u64
    } else {
        0
    };
    format!("{}:{:02}", whole / 60, whole % 60)
}

/// Which of the three drafting dots is lit `elapsed` into the pulse; None
/// under Reduce Motion, when all three hold still.
pub fn draft_dot(elapsed: Duration, reduced: bool) -> Option<usize> {
    if reduced {
        return None;
    }
    Some((elapsed.as_millis() / DRAFT_BEAT.as_millis().max(1)) as usize % 3)
}

/// Semantic icon for a finished tool step line, shared by the live work log
/// and completed turn folds.
pub(super) fn step_icon(line: &str) -> Icon {
    let trimmed = line.trim();
    if trimmed.starts_with("Looked") || trimmed.starts_with("Looking") {
        Icon::Eye
    } else if trimmed.starts_with("Proposed")
        || trimmed.starts_with("Changed")
        || trimmed.starts_with("Edited")
        || trimmed.starts_with("Editing")
    {
        Icon::Scissors
    } else if trimmed.starts_with("Rendered")
        || trimmed.starts_with("Rendering")
        || trimmed.starts_with("Started a render")
    {
        Icon::Film
    } else if trimmed.starts_with("Made")
        || trimmed.starts_with("Making")
        || trimmed.starts_with("Asked to make")
        || trimmed.starts_with("Preparing a making")
        || trimmed.starts_with("Checked the making")
        || trimmed.starts_with("Stopped making")
        || trimmed.starts_with("Synthesized")
        || trimmed.starts_with("Synthesizing")
        || trimmed.starts_with("Suggested")
        || trimmed.starts_with("Suggesting")
    {
        Icon::Sparkle
    } else if trimmed.starts_with("Read earlier") || trimmed.starts_with("Reading earlier") {
        Icon::Search
    } else {
        Icon::Check
    }
}

/// Headline for a finished thinking block ("Thought for 4s", or "Thought").
pub(super) fn thought_headline(seconds: Option<f64>) -> String {
    match seconds.filter(|seconds| seconds.is_finite() && *seconds >= 0.5) {
        Some(seconds) => format!("Thought for {}", work_length(seconds)),
        None => "Thought".to_owned(),
    }
}

/// Tail preview of live thinking text: the latest `max_lines` non-empty lines.
fn thinking_preview(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.len() <= max_lines {
        lines.join("\n")
    } else {
        format!("…\n{}", lines[lines.len() - max_lines..].join("\n"))
    }
}

/// Chronological groups built from `Work::activity` for rendering.
enum LiveChunk {
    Thinking {
        index: usize,
        text: String,
        started: Instant,
        ended: Option<Instant>,
    },
    Tools {
        index: usize,
        steps: Vec<Step>,
    },
    Prose {
        index: usize,
        text: String,
    },
    Steer {
        index: usize,
        text: String,
        at: Option<f64>,
        absorbed: bool,
    },
}

fn group_activity(activity: &[WorkEntry]) -> Vec<LiveChunk> {
    let mut chunks = Vec::new();
    for (index, entry) in activity.iter().enumerate() {
        match entry {
            WorkEntry::Thinking {
                text,
                started,
                ended,
            } => chunks.push(LiveChunk::Thinking {
                index,
                text: text.clone(),
                started: *started,
                ended: *ended,
            }),
            WorkEntry::Tool(step) => {
                if let Some(LiveChunk::Tools { steps, .. }) = chunks.last_mut() {
                    steps.push(step.clone());
                } else {
                    chunks.push(LiveChunk::Tools {
                        index,
                        steps: vec![step.clone()],
                    });
                }
            }
            WorkEntry::Prose(text) => chunks.push(LiveChunk::Prose {
                index,
                text: text.clone(),
            }),
            WorkEntry::Steer { text, at, absorbed } => chunks.push(LiveChunk::Steer {
                index,
                text: text.clone(),
                at: *at,
                absorbed: *absorbed,
            }),
        }
    }
    chunks
}

impl ChatView {
    /// Under Reduce Motion, the working clock's one timer: it draws the
    /// conversation again once each `CLOCK_FRAME` while Kerf works, and
    /// stops when it does not (or motion is on again: the row's own frames
    /// move the clock then). Asking again while it runs starts no other.
    fn keep_clock(&mut self, cx: &mut Context<Self>) {
        if self.clock.is_some() {
            return;
        }
        self.clock = Some(cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(scene::CLOCK_FRAME).await;
            let going = this
                .update(cx, |this, cx| {
                    let busy = this.session.read(cx).state.work.busy();
                    if busy && motion::reduced() {
                        cx.notify();
                    } else {
                        this.clock = None;
                    }
                    busy && motion::reduced()
                })
                .unwrap_or(false);
            if !going {
                break;
            }
        }));
    }

    /// As the conversation draws the working row under Reduce Motion, the
    /// clock's timer is kept ([`Self::keep_clock`]). Reduce Motion is read
    /// as it draws: Settings turns it on or off with only the window drawn
    /// again to say so.
    pub(super) fn follow_clock(&mut self, cx: &mut Context<Self>) {
        if motion::reduced() && self.working_shows(cx) {
            self.keep_clock(cx);
        }
    }

    /// Whether the working row shows: a turn under way that has started,
    /// in the conversation open (the list draws it there only).
    fn working_shows(&self, cx: &App) -> bool {
        let session = self.session.read(cx);
        let work = &session.state.work;
        work.busy() && work.started.is_some() && work.conversation == session.conversation
    }

    /// What Kerf is doing now, under your request: chronological reasoning,
    /// grouped tool calls, interleaved prose, mid-turn steers, the building
    /// cut card, gathered footage, and a compact live status footer.
    pub(super) fn working(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let started = self.session.read(cx).state.work.started?;
        if !motion::reduced() {
            window.request_animation_frame();
        }
        let (activity, steps, answer, status, is_thinking) = {
            let session = self.session.read(cx);
            let work = &session.state.work;
            (
                work.activity.clone(),
                work.steps.clone(),
                work.answer.clone(),
                work.status.clone(),
                work.is_thinking(),
            )
        };
        let chunks = if !activity.is_empty() {
            group_activity(&activity)
        } else {
            let mut fallback = Vec::new();
            if !steps.is_empty() {
                fallback.push(LiveChunk::Tools { index: 0, steps });
            }
            if !answer.trim().is_empty() {
                fallback.push(LiveChunk::Prose {
                    index: 1,
                    text: answer,
                });
            }
            fallback
        };

        let mut column = div().flex().flex_col().gap(px(12.0));
        let mut has_running_tool = false;
        let mut last_was_prose = false;

        for chunk in chunks {
            match chunk {
                LiveChunk::Thinking {
                    index,
                    text,
                    started: think_started,
                    ended,
                } => {
                    last_was_prose = false;
                    column = column.child(self.live_thinking(
                        index,
                        &text,
                        think_started,
                        ended,
                        window,
                        cx,
                    ));
                }
                LiveChunk::Tools { index, steps } => {
                    last_was_prose = false;
                    if steps.iter().any(|step| step.state == StepState::Running) {
                        has_running_tool = true;
                    }
                    column = column.child(self.live_tools(index, steps, cx));
                }
                LiveChunk::Prose { index, text } => {
                    if !text.trim().is_empty() {
                        last_was_prose = true;
                        column = column.child(self.prose(
                            &text,
                            &format!("live-prose-{index}"),
                            theme::ink(),
                            cx,
                        ));
                    }
                }
                LiveChunk::Steer {
                    index,
                    text,
                    at,
                    absorbed,
                } => {
                    last_was_prose = false;
                    let mut steer = self.you(&text, at, &format!("live-steer-{index}"), cx);
                    if !absorbed {
                        steer = steer.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(theme::space::S4))
                                .child(
                                    div()
                                        .size(px(4.0))
                                        .rounded_full()
                                        .bg(theme::activity::kerf()),
                                )
                                .child(ui::label("Steering…", text::META, theme::ink3())),
                        );
                    }
                    column = column.child(steer.with_animation(
                        ElementId::Name(format!("live-steer-in-{index}").into()),
                        motion::animation(scene::APPEAR),
                        |item, t| item.opacity(t).mt(px(scene::APPEAR_RISE * (1.0 - t))),
                    ));
                }
            }
        }

        // The first cut it is making: its card, at work.
        if let Some(card) = self.building_card(window, cx) {
            column = column.child(card);
        }
        // The footage it will choose from.
        if let Some(tiles) = self.footage_sheet(cx) {
            column = column.child(tiles);
        }

        // Compact live footer at the bottom of the stream. When actively
        // streaming a Thinking block (and not stopping), the Thinking header
        // itself carries the live indicator and clock.
        if self.stopping || !is_thinking {
            let phase_word = if self.stopping {
                "Stopping…"
            } else if has_running_tool {
                "Working"
            } else if last_was_prose {
                "Writing"
            } else {
                "Thinking"
            };
            let detail = if self.stopping || has_running_tool || last_was_prose {
                String::new()
            } else {
                status
            };
            column = column.child(live_footer(started, phase_word, detail, self.stopping));
        }

        Some(column.into_any_element())
    }

    /// A live or finished reasoning block inside the running turn.
    fn live_thinking(
        &self,
        index: usize,
        text: &str,
        started: Instant,
        ended: Option<Instant>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let key = format!("live-think-{index}");
        let expanded = self.is_open(&key);
        let toggle = key.clone();
        let active = ended.is_none();

        let header = if active {
            let secs = started.elapsed().as_secs_f64();
            let elapsed = (secs >= 1.0).then(|| format!(" · {}", work_clock(secs)));
            div()
                .id(ElementId::Name(key.clone().into()))
                .flex()
                .items_center()
                .gap(px(theme::space::S6))
                .cursor_pointer()
                .child(Icon::Sparkle.view(12.0, theme::accent_ink()))
                .child(shimmer_word("Thinking", started, theme::ink3()))
                .when_some(elapsed, |row, elapsed| {
                    row.child(ui::label(elapsed, text::MONO_SMALL, theme::ink3()).flex_none())
                })
                .child(self.chevron(&key, theme::ink3(), window))
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_fold(&toggle, cx)))
        } else {
            let seconds = ended
                .map(|end| end.saturating_duration_since(started).as_secs_f64())
                .filter(|seconds| *seconds >= 0.5);
            div()
                .id(ElementId::Name(key.clone().into()))
                .flex()
                .items_center()
                .gap(px(theme::space::S6))
                .cursor_pointer()
                .hover(|row| row.text_color(theme::ink2()))
                .child(Icon::Sparkle.view(11.0, theme::ink3()))
                .child(ui::label(
                    thought_headline(seconds),
                    text::META,
                    theme::ink3(),
                ))
                .child(self.chevron(&key, theme::ink3(), window))
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_fold(&toggle, cx)))
        };

        let mut block = div()
            .flex()
            .flex_col()
            .gap(px(theme::space::S6))
            .child(header);
        let trimmed = text.trim();
        let show_body = !trimmed.is_empty() && (active || expanded);
        if show_body {
            let shown = if expanded {
                trimmed.to_owned()
            } else {
                thinking_preview(trimmed, THINKING_PREVIEW_LINES)
            };
            block = block.child(
                div()
                    .pl(px(10.0))
                    .py(px(2.0))
                    .border_l_1()
                    .border_color(if active {
                        theme::line2()
                    } else {
                        theme::line()
                    })
                    .child(
                        theme::type_style(div(), text::CONTROL)
                            .text_color(theme::ink3())
                            .child(selectable::selectable(
                                &self.selections,
                                ElementId::Name(format!("live-think-body-{index}").into()),
                                format!("live-think-{index}"),
                                0,
                                shown,
                            )),
                    ),
            );
        }
        block
    }

    /// A grouped block of tool calls inside the live timeline, folding long
    /// earlier runs cleanly while keeping running/failed calls visible.
    fn live_tools(&self, index: usize, steps: Vec<Step>, cx: &mut Context<Self>) -> gpui::Div {
        let key = format!("live-tools-{index}");
        let expanded = self.is_open(&key);
        let total = steps.len();
        let latest = total.saturating_sub(1);
        let tail_start = total.saturating_sub(LIVE_TOOLS_TAIL);

        let mut hidden = 0usize;
        let mut visible: Vec<(usize, Step)> = Vec::with_capacity(total);
        for (i, step) in steps.into_iter().enumerate() {
            let keep = expanded
                || total <= LIVE_TOOLS_FOLD_AFTER
                || i >= tail_start
                || step.state != StepState::Done;
            if keep {
                visible.push((i, step));
            } else {
                hidden += 1;
            }
        }

        let mut list = div()
            .flex()
            .flex_col()
            .gap(px(theme::space::S4))
            .pl(px(10.0))
            .border_l_1()
            .border_color(theme::line());

        if hidden > 0 {
            let toggle = key.clone();
            let label = if hidden == 1 {
                "Show 1 earlier step".to_owned()
            } else {
                format!("Show {hidden} earlier steps")
            };
            list = list.child(
                div()
                    .id(ElementId::Name(key.into()))
                    .flex()
                    .items_center()
                    .gap(px(theme::space::S4))
                    .cursor_pointer()
                    .child(Icon::ChevronRight.view(11.0, theme::ink3()))
                    .child(ui::label(label, text::META, theme::ink3()))
                    .hover(|row| row.text_color(theme::ink2()))
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_fold(&toggle, cx))),
            );
        }

        list.children(visible.into_iter().map(|(i, step)| {
            let (icon, color) = match step.state {
                StepState::Running => (Icon::Dot, theme::activity::kerf()),
                StepState::Done => (step_icon(&step.text), theme::ink3()),
                StepState::Failed => (Icon::Close, theme::neg()),
            };
            let ink = match step.state {
                StepState::Failed => theme::neg(),
                StepState::Running => theme::ink(),
                StepState::Done if i == latest => theme::ink2(),
                StepState::Done => theme::ink3(),
            };
            div()
                .flex()
                .items_center()
                .gap(px(theme::space::S6))
                .child(icon.view(12.0, color))
                .child(ui::line(step.text, text::CONTROL, ink))
        }))
    }

    /// Follows the turn and the first cut it makes as the session changes,
    /// before the conversation is drawn again: footage is wanted as a turn
    /// starts on footage with no cut, gathers once its posters have come,
    /// and goes when it ends; the cut being made is followed (its newest
    /// clip as it draws, [`ChatView::follow_newest`]), and when it is done
    /// it says so.
    pub(super) fn follow_turn(&mut self, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let started = session.state.work.started;
        if started != self.turn_seen {
            self.turn_seen = started;
            self.footage = None;
            self.taken.clear();
            let timeline = session.timeline();
            self.footage_wanted = started.is_some()
                && !motion::reduced()
                && session.picture_open != Some(true)
                && !timeline.has_clips()
                && !timeline.sources.is_empty();
        }
        if started.is_none() {
            self.footage = None;
            self.footage_wanted = false;
        }
        let cutting = session
            .cutting()
            .then(|| {
                session
                    .first_cut()
                    .map(|(proposal, _)| proposal.proposal_id.clone())
            })
            .flatten();
        match cutting {
            Some(id) => self.building = Some(id),
            None => {
                if let Some(was) = self.building.take() {
                    self.built = Some((was, Instant::now()));
                    self.newest = None;
                    self.turning = None;
                }
            }
        }
        if self
            .built
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() >= CARD_DONE)
        {
            self.built = None;
        }
        // The picture went back from the stage: the card has it again. (A
        // card just pressed, the picture not yet in, keeps it.)
        let open = session.picture_open;
        if self.picture_seen == Some(true) && open == Some(false) {
            self.stage_proposal = None;
        }
        self.picture_seen = open;
        self.gather_footage(cx);
    }

    /// The newest clip a building cut's picture shows, as its posters come
    /// while the working row shows it: a newer one turns in over the last
    /// (at once under Reduce Motion) until `CARD_CROSSFADE` has gone by, or
    /// the poster it turns from has.
    ///
    /// As the conversation draws, in the same frame as the picture that
    /// shows the newest poster come: a poster lands before the session says
    /// so, and the picture never shows it whole before it turns in.
    pub(super) fn follow_newest(&mut self, cx: &App) {
        if self.building.is_none() || !self.working_shows(cx) {
            return;
        }
        let session = self.session.read(cx);
        let Some((_, cut)) = session.first_cut() else {
            return;
        };
        let (frames, _) = cut_frames(cut);
        let newest = frames
            .iter()
            .rev()
            .find(|(_, source)| session.artwork.poster(source).is_some())
            .map(|(_, source)| source.clone());
        if newest != self.newest {
            if let (Some(old), false) = (self.newest.take(), motion::reduced()) {
                self.turning = Some((old, Instant::now()));
            }
            self.newest = newest;
        }
        if self.turning.as_ref().is_some_and(|(before, at)| {
            at.elapsed() >= CARD_CROSSFADE || session.artwork.poster(before).is_none()
        }) {
            self.turning = None;
        }
    }

    /// The footage a turn wants gathers while the working row shows, once
    /// its posters have come.
    fn gather_footage(&mut self, cx: &App) {
        if !self.footage_wanted || self.footage.is_some() || !self.working_shows(cx) {
            return;
        }
        let session = self.session.read(cx);
        let timeline = session.timeline();
        let posters: Vec<String> = timeline
            .sources
            .iter()
            .filter(|source| session.artwork.poster(&source.id).is_some())
            .take(FOOTAGE_MOST)
            .map(|source| source.id.clone())
            .collect();
        // A folder just brought in has its posters still to come.
        if !timeline.sources.is_empty() && posters.len() >= timeline.sources.len().min(FOOTAGE_MOST)
        {
            self.footage = Some((posters, Instant::now()));
            self.footage_wanted = false;
        }
    }

    /// The card of the first cut Kerf is making: its picture at work, its
    /// title, and nothing to do with it yet.
    fn building_card(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let id = self.building.clone()?;
        let (title, cut) = {
            let session = self.session.read(cx);
            let (proposal, cut) = session.first_cut()?;
            (
                script_summary(&proposal.script, proposal.version),
                cut.clone(),
            )
        };
        let state = self.building_state(&id, cx);
        let picture = self.cut_picture(&id, &cut, state, window, cx);
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(theme::space::S8))
                .p(px(10.0))
                .rounded(px(theme::radius::CARD))
                .bg(theme::raised())
                .border_1()
                .border_color(theme::line())
                .child(picture)
                .child(div().px(px(theme::space::S4)).child(ui::line(
                    title,
                    text::BODY_NAME,
                    theme::ink(),
                )))
                .with_animation(
                    "building-card",
                    motion::animation(scene::APPEAR),
                    |card, t| card.opacity(t),
                )
                .into_any_element(),
        )
    }

    /// How a building cut's picture stands: at work, the newest clip placed
    /// turning in over the last ([`ChatView::follow_newest`]).
    fn building_state(&self, id: &str, cx: &App) -> PictureState {
        let mut state = PictureState {
            working: true,
            finished: None,
            ..self.picture_state(id, cx)
        };
        if let Some((before, at)) = &self.turning {
            let t = at.elapsed().as_secs_f32() / CARD_CROSSFADE.as_secs_f32();
            let session = self.session.read(cx);
            if let Some(poster) = session.artwork.poster(before).filter(|_| t < 1.0) {
                state.before = Some((poster, motion::ease(t)));
            }
        }
        state
    }

    /// The footage Kerf starts on, as named poster tiles popping in one
    /// after another; it goes when the turn ends.
    fn footage_sheet(&self, cx: &App) -> Option<AnyElement> {
        let (ids, _) = self.footage.as_ref()?;
        let session = self.session.read(cx);
        let timeline = session.timeline();
        let tiles = ids.iter().enumerate().filter_map(|(index, id)| {
            let poster = session.artwork.poster(id)?;
            let name = timeline.media_name(id);
            let delay = scene::POP_STAGGER.as_secs_f32() * index as f32;
            let pop = scene::POP.as_secs_f32();
            let whole = Duration::from_secs_f32(delay + pop);
            // Gone on from here to become a clip, its place stays.
            let taken = self.taken.contains(id);
            let (tiles, key) = (self.tiles.clone(), id.clone());
            Some(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(theme::space::S4))
                    .w(px(FOOTAGE_TILE.0))
                    .when(taken, |tile| tile.invisible())
                    .child(
                        div()
                            .relative()
                            .w(px(FOOTAGE_TILE.0))
                            .h(px(FOOTAGE_TILE.1))
                            .rounded(px(theme::radius::SMALL))
                            .overflow_hidden()
                            .bg(theme::well())
                            .child(poster_layer(poster, theme::radius::SMALL))
                            // Where it is, for what goes on from it.
                            .child(
                                gpui::canvas(
                                    move |bounds, _, _| {
                                        tiles.borrow_mut().insert(key.clone(), bounds);
                                    },
                                    |_, _, _, _| {},
                                )
                                .absolute()
                                .inset_0(),
                            ),
                    )
                    .child(ui::line(name, text::META, theme::ink2()))
                    .with_animation(
                        ElementId::Name(format!("footage-{id}").into()),
                        gpui::Animation::new(motion::duration(whole).max(Duration::from_millis(1))),
                        move |tile, t| {
                            let local = ((t * (delay + pop) - delay) / pop).clamp(0.0, 1.0);
                            let eased = motion::ease(local);
                            tile.opacity(eased)
                                .mt(px(scene::FOOTAGE_RISE * (1.0 - eased)))
                        },
                    ),
            )
        });
        Some(
            div()
                .flex()
                .flex_wrap()
                .gap(px(theme::space::S12))
                .children(tiles)
                .into_any_element(),
        )
    }

    /// Where media `source`'s footage tile shows in the window, as last
    /// laid out, while it is in sight and has not gone on.
    pub fn footage_tile_bounds(&self, source: &str) -> Option<gpui::Bounds<gpui::Pixels>> {
        if self.taken.contains(source) {
            return None;
        }
        let bounds = self.tiles.borrow().get(source).copied()?;
        self.in_sight(bounds).then_some(bounds)
    }

    /// Footage `source` has gone on from its tile (to become a clip): its
    /// place stays, empty, until the sheet goes.
    pub fn take_footage(&mut self, source: &str, cx: &mut Context<Self>) {
        if self.taken.insert(source.to_owned()) {
            cx.notify();
        }
    }
}

/// A label whose letters brighten in a soft travelling wave once each
/// `WORK_SHIMMER` (still under Reduce Motion).
fn shimmer_word(word: &'static str, started: Instant, base: Rgba) -> gpui::Div {
    if motion::reduced() {
        return ui::label(word, text::CONTROL_STRONG, theme::ink2()).flex_none();
    }
    let phase = motion::phase(started, scene::WORK_SHIMMER);
    let Some(at) = motion::shimmer_at(phase, 1.0) else {
        return ui::label(word, text::CONTROL_STRONG, base).flex_none();
    };
    let peak = theme::ink();
    let count = word.chars().count().max(1) as f32;
    let half_width = 0.32_f32;
    let runs: Vec<(std::ops::Range<usize>, HighlightStyle)> = word
        .char_indices()
        .enumerate()
        .filter_map(|(i, (byte, ch))| {
            let center = (i as f32 + 0.5) / count;
            let dist = (center - at).abs();
            if dist >= half_width {
                return None;
            }
            let t = 0.5 * (1.0 + (std::f32::consts::PI * dist / half_width).cos());
            let blended = Rgba {
                r: base.r + (peak.r - base.r) * t,
                g: base.g + (peak.g - base.g) * t,
                b: base.b + (peak.b - base.b) * t,
                a: base.a + (peak.a - base.a) * t,
            };
            Some((
                byte..byte + ch.len_utf8(),
                HighlightStyle {
                    color: Some(blended.into()),
                    ..Default::default()
                },
            ))
        })
        .collect();
    theme::type_style(div(), text::CONTROL_STRONG)
        .text_color(base)
        .flex_none()
        .child(StyledText::new(word).with_highlights(runs))
}

/// Compact live status row at the foot of an active turn.
fn live_footer(
    started: Instant,
    phase_word: &'static str,
    detail: String,
    stopping: bool,
) -> gpui::Div {
    let clock = format!(" · {}", work_clock(started.elapsed().as_secs_f64()));
    let dot_alpha = if stopping {
        0.4
    } else if motion::reduced() {
        0.85
    } else {
        let phase = motion::phase(started, scene::WORK_PULSE);
        0.35 + 0.65 * (0.5 - 0.5 * (phase * std::f32::consts::TAU).cos())
    };
    let label = if stopping {
        ui::label(phase_word, text::CONTROL_STRONG, theme::ink3()).flex_none()
    } else {
        shimmer_word(phase_word, started, theme::ink3())
    };
    div()
        .flex()
        .items_center()
        .gap(px(theme::space::S6))
        .pt(px(2.0))
        .min_w_0()
        .child(
            div()
                .size(px(5.0))
                .flex_none()
                .rounded_full()
                .bg(if stopping {
                    theme::ink3()
                } else {
                    theme::activity::kerf()
                })
                .opacity(dot_alpha),
        )
        .child(label)
        .child(ui::label(clock, text::MONO_SMALL, theme::ink3()).flex_none())
        .when(!detail.trim().is_empty(), |row| {
            row.child(
                ui::line(detail, text::META, theme::ink3())
                    .ml(px(theme::space::S4))
                    .flex_1()
                    .min_w_0(),
            )
        })
}
