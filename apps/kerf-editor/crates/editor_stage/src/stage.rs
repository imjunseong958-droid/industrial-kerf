//! The stage: a clean, neutral video preview monitor with an interactive scrub
//! bar and studio transport controls underneath.
//!
//! Nothing colours the picture: the room around it stays neutral. While
//! something works a light runs round just outside the picture's edge (blue
//! for Kerf, amber for rendering, amber winning) and a quiet chip at its top
//! left says what runs. Under Reduce Motion the ring is still.
//!
//! A click on the picture plays or pauses; moving the pointer across it skims
//! the program and leaving it restores the playhead's frame. Dragging the
//! scrub bar below seeks smoothly and commits exact frames on release.

mod activity;
mod caption;
pub mod hud;
mod picture;
mod preview;
mod reel;
pub mod scrub;
mod skim;
mod stand_in;
mod transport;

pub use activity::{kerf_cutting, pulse_level};
pub use hud::{render_card_shows, render_stop_holds, RenderCard};
pub use picture::{shown_aspect, snap_bounds, wide, zoom_words, zoomed, WIDE_FROM, ZOOMS};
pub use preview::{preview_chip_words, preview_offer, previewed_version, PreviewOffer};
pub use reel::{base64_decode, compare_at};
pub use scrub::{scrub_fraction, scrub_time, time_fraction};
pub use skim::{skim, Heard, Kept};
pub use stand_in::{placed_clips, poster_source, releases_cover};
pub use transport::{
    meter_bar_fill, next_volume_step, transport_reasons, transport_reasons_typed, transport_tip,
    volume_button_label, TRANSPORT,
};

use activity::{Hue, Said};
use editor_session::session::{BridgeEvent, Session};
use editor_state::store::Change;
use editor_ui::motion::{self, Tween};
use editor_ui::theme;
use editor_ui::ui;
use gpui::{
    div, point, prelude::*, px, App, Bounds, Context, Div, Entity, FocusHandle, Global, KeyContext,
    MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, RenderImage, Subscription, Task, Window,
};
use kerf_bridge::Event;
use picture::{place, to_pt, FramePicture, Painting, Placement, ScaledPicture};
use skim::forget_skim;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

/// The viewer's zoom chosen from a menu (the app's View ▸ Viewer Zoom): a
/// percent of the frame's own pixels, 0 to fit it. The window carries it
/// out, bringing the picture in for it.
#[derive(Clone, Debug, PartialEq, gpui::Action)]
#[action(namespace = kerf, no_json)]
pub struct SetZoom {
    pub percent: u32,
}

/// The picture's key context, there while the stage has the focus.
pub const CONTEXT: &str = "Stage";

/// Signals that a keymap was just bound so each stage refreshes its transport
/// shortcut tooltips.
pub fn bind_keys(cx: &mut App) {
    cx.set_global(KeymapBound);
}

/// Set each time a keymap is bound (Settings, View ▸ Keyboard): each stage
/// reads its transport's keys again then.
struct KeymapBound;

impl Global for KeymapBound {}

// --------------------------------------------------------------------- view

pub struct StageView {
    session: Entity<Session>,
    focus_handle: FocusHandle,
    area: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// The picture as last placed, in the window: what a press and skim hit.
    picture: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// The scrub bar rail as last placed, in the window.
    scrub_rail: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Pointer is hovering or dragging the scrub bar.
    scrub_hovered: bool,
    scrubbing: bool,
    scrub_hover: Option<f64>,
    /// The viewer's zoom: 0 fits the frame to the picture; else the share
    /// of its own pixels it is drawn at.
    zoom: f32,
    /// The zoom's menu while it is open, and what drops it as it closes.
    zoom_menu: Option<(Entity<ui::Menu>, Subscription)>,
    hue: Option<Hue>,
    /// The light's hue as it fades out.
    last_hue: Hue,
    edge: Tween,
    edge_since: Instant,
    /// The time the pointer shows across the picture, while it skims.
    skim: Option<f64>,
    /// The playhead while kerfd may still answer the skim's seeks.
    kept: Option<Kept>,
    /// What the chip over the picture said last, kept while it fades out.
    said: Option<Said>,
    /// Ticks the chip's clock once a second while a making runs and
    /// nothing else asks for frames (Reduce Motion).
    clock: Option<Task<()>>,
    /// The snapshot's proposals, their versions and timelines: what the
    /// preview's card says it renders.
    book: Rc<editor_state::book::ProposalBook>,
    /// The proposal whose preview render Stop was pressed on, hidden until
    /// that run ends.
    stopped: Option<String>,
    /// The caption's balanced width on a vertical picture, cached per text/width.
    caption_fit: RefCell<Option<(gpui::SharedString, i32, f32, usize)>>,
    /// The transport's commands' keys in the keymap they were read for.
    keys: (String, HashMap<String, String>),
    /// Why each transport control cannot run, cached per command context.
    transport_asked: Option<(kerf_bridge::CommandContext, HashMap<&'static str, String>)>,
    /// The clips of a cut Kerf builds that have been seen placed, and the
    /// media of the newest: the picture stands in as that clip until its
    /// render comes.
    cut_seen: HashSet<String>,
    cut_newest: Option<String>,
    /// The poster standing in for the picture, and the one before it as it
    /// crossfades over APPEAR.
    stand_in_poster: Option<(String, Instant)>,
    stand_in_before: Option<String>,
    /// Watching what a proposal changed: the segment whose Before still
    /// is asked for or shown ("proposal/index"), the still and since when
    /// its line sweeps; the side last seen, the frame showing as the side
    /// changed (it wipes away once the next frame comes), the wipe, and
    /// the frame last seen.
    compare_key: Option<String>,
    compare: Option<(Arc<RenderImage>, Instant)>,
    reel_side: Option<editor_session::session::ReelSide>,
    wipe_armed: Option<Arc<RenderImage>>,
    wipe: Option<(Arc<RenderImage>, Instant)>,
    last_frame: Option<Arc<RenderImage>>,
    /// Display-sized resample of the paused frame when the stage resized or
    /// zoomed after `Session::show_frame` uploaded it.
    scaled: Rc<RefCell<Option<ScaledPicture>>>,
    /// Pictures let go of, for the atlas to drop as the stage next draws.
    retired: Rc<RefCell<Vec<Arc<RenderImage>>>>,
    _subscriptions: Vec<Subscription>,
}

impl StageView {
    pub fn new(session: Entity<Session>, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let id = session.entity_id();
        let playhead = session.read(cx).playhead.clone();
        let subscriptions = vec![
            cx.observe(&session, |_, _, cx| cx.notify()),
            // The picture, its caption, the scrub bar and the transport's time.
            cx.observe(&playhead, |_, _, cx| cx.notify()),
            // A keymap bound: the transport's tips say its keys.
            cx.observe_global::<KeymapBound>(|this, cx| {
                if this.follow_keymap(cx) {
                    cx.notify();
                }
            }),
            cx.subscribe(&session, |this, _, event: &BridgeEvent, cx| {
                this.bridge_event(&event.0, cx)
            }),
            cx.subscribe(&session, |this, session, change: &Change, cx| {
                this.session_change(&session, change, cx)
            }),
            // A key that moves the playhead while the pointer skims ends the skim.
            cx.observe_keystrokes(|this, _, _, cx| this.follow_playhead(cx)),
            cx.on_release(move |_, cx| {
                forget_skim(id, cx);
            }),
        ];
        Self {
            session,
            focus_handle: cx.focus_handle(),
            area: Rc::new(Cell::new(None)),
            picture: Rc::new(Cell::new(None)),
            scrub_rail: Rc::new(Cell::new(None)),
            scrub_hovered: false,
            scrubbing: false,
            scrub_hover: None,
            zoom: 0.0,
            zoom_menu: None,
            hue: None,
            last_hue: Hue::Kerf,
            edge: Tween::at(0.0),
            edge_since: Instant::now(),
            skim: None,
            kept: None,
            said: None,
            clock: None,
            book: Rc::default(),
            stopped: None,
            caption_fit: RefCell::new(None),
            keys: (String::new(), HashMap::new()),
            cut_seen: HashSet::new(),
            cut_newest: None,
            transport_asked: None,
            stand_in_poster: None,
            stand_in_before: None,
            compare_key: None,
            compare: None,
            reel_side: None,
            wipe_armed: None,
            wipe: None,
            last_frame: None,
            scaled: Rc::new(RefCell::new(None)),
            retired: Rc::new(RefCell::new(Vec::new())),
            _subscriptions: subscriptions,
        }
    }

    fn bridge_event(&mut self, event: &Event, cx: &mut Context<Self>) {
        match event {
            Event::State { snapshot } => {
                self.book = Rc::new(editor_state::book::ProposalBook::read(snapshot));
                self.follow_cut(cx);
            }
            Event::Preview(_) => {
                if !render_stop_holds(self.stopped.as_deref(), event) {
                    self.stopped = None;
                }
                let cut = self
                    .session
                    .read(cx)
                    .first_cut()
                    .map(|(proposal, _)| proposal.proposal_id.clone());
                if releases_cover(event, cut.as_deref()) && self.cut_newest.is_some() {
                    self.cut_newest = None;
                    cx.notify();
                }
            }
            Event::Clock { position, .. } => {
                if position.is_finite() {
                    self.hear_clock(*position, cx);
                }
            }
            Event::EffectPreview(preview) => self.hear_compare(preview, cx),
            _ => {}
        }
    }

    fn session_change(
        &mut self,
        session: &Entity<Session>,
        change: &Change,
        cx: &mut Context<Self>,
    ) {
        let state = &session.read(cx).state;
        match change {
            Change::Playback if state.playing && self.kept.is_some() => {
                let kept = self.kept.take();
                if self.skim.take().is_some() {
                    forget_skim(session.entity_id(), cx);
                    if let Some(kept) = kept {
                        session.update(cx, |session, cx| {
                            session.seek(kept.playhead(), false);
                            cx.notify();
                        });
                    }
                }
                cx.notify();
            }
            Change::Connection
                if state.connection != editor_state::store::Connection::Connected =>
            {
                if self.skim.take().is_some() {
                    forget_skim(session.entity_id(), cx);
                }
                self.kept = None;
                self.scrubbing = false;
                self.scrub_hover = None;
                if let Some(old) = self.scaled.borrow_mut().take() {
                    self.retired.borrow_mut().push(old.image);
                }
                cx.notify();
            }
            _ => {}
        }
    }

    /// Click on the picture closes an open zoom menu first, else toggles
    /// play/pause without stealing focus or raising an error toast when
    /// playback is unavailable.
    fn press(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.zoom_menu.take().is_some() {
            window.prevent_default();
            cx.notify();
            return;
        }
        let Some(picture) = self.picture.get() else {
            return;
        };
        if !picture.contains(&event.position) {
            return;
        }
        window.prevent_default();
        self.end_skim(cx);
        self.session.update(cx, |session, cx| {
            session.toggle_playback();
            cx.notify();
        });
    }

    /// Moving the pointer over the picture skims the program while paused.
    fn hover(&mut self, event: &MouseMoveEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if self.scrubbing {
            return;
        }
        let Some(picture) = self.picture.get() else {
            return;
        };
        self.skim_to(picture, to_pt(event.position), cx);
    }

    fn follow(&mut self, cx: &mut Context<Self>) -> Option<Said> {
        self.follow_reel(cx);
        self.end_wipe(cx);
        let chip = self.follow_activity(cx);
        self.follow_posters(cx);
        self.follow_transport(cx);
        self.follow_keymap(cx);
        chip
    }

    fn over_picture(
        &self,
        placed: Option<Placement>,
        over: Over,
        window: &mut Window,
        cx: &Context<Self>,
    ) -> Div {
        let mut overlays = div().absolute().inset_0();
        let Some(placed) = placed else {
            return overlays;
        };
        let picture = placed.picture;
        let card_says =
            over.preview_card.is_some() && self.session.read(cx).state.makings.is_empty();
        overlays =
            overlays.children(self.work_chip(&placed, over.chip, over.edge, card_says, window, cx));
        if over.comparing && over.framed {
            overlays = overlays.children(self.compare_tags(picture));
        }
        overlays = overlays
            .children(self.reel_strip_over(picture, cx))
            .children(stand_in::poster_layers(&over.posters, picture))
            .children(
                over.stand_in
                    .map(|words| stand_in::words_over(words, picture)),
            )
            .child(self.on_frame(picture, over.aspect, over.frame_size, window, cx));
        if let Some((title, detail, progress)) = over.preview_card {
            overlays = overlays.child(preview::PreviewCard {
                card: picture,
                title,
                detail,
                progress,
                on_stop: Box::new(
                    cx.listener(|this, _: &gpui::ClickEvent, _, cx| this.stop_render(cx)),
                ),
            });
        }
        overlays
    }
}

/// What the stage lays over the picture this frame, worked out as it draws.
struct Over {
    chip: Option<Said>,
    edge: f32,
    comparing: bool,
    framed: bool,
    posters: Vec<(Arc<RenderImage>, f32)>,
    stand_in: Option<gpui::SharedString>,
    aspect: f32,
    frame_size: (u32, u32),
    preview_card: Option<(String, String, f64)>,
}

impl Render for StageView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let chip = self.follow(cx);
        let session = self.session.read(cx);
        let aspect = shown_aspect(session);
        let frame_size = picture::frame_size(session);
        let frame = session.picture.as_ref().map(|picture| FramePicture {
            id: picture.id,
            image: picture.image.clone(),
            pixels: picture.pixels.clone(),
            width: picture.width,
            height: picture.height,
            shown_size: picture.shown_size,
        });
        let framed = frame.is_some();
        let safe_zones = session.prefs.safe_zones;
        let compare = self.compare_now(window);
        let comparing = compare.is_some();
        let wipe = self.wipe_now(window);
        let edge = self.edge.sample(window);
        if edge > 0.0 && !motion::reduced() {
            window.request_animation_frame();
        }
        let posters = self.posters(window, cx);
        let covering = posters.iter().any(|(_, level)| *level >= 1.0);
        let stand_in = self.standing_in(framed, !posters.is_empty(), cx);
        let mut context = KeyContext::default();
        context.add(CONTEXT);

        let scale = window.scale_factor();
        let placed = self.area.get().map(|area| {
            place(
                Bounds::new(point(px(0.0), px(0.0)), area.size),
                aspect,
                scale,
            )
        });
        let stage = self.picture_canvas(
            Painting {
                aspect,
                frame_size,
                zoom: self.zoom,
                frame,
                covering,
                wipe,
                compare,
                safe_zones,
                edge,
                hue_color: self.last_hue.color(),
                since: self.edge_since,
            },
            cx,
        );
        let overlays = self.over_picture(
            placed,
            Over {
                chip,
                edge,
                comparing,
                framed,
                posters,
                stand_in,
                aspect,
                frame_size,
                preview_card: self.preview_card(cx),
            },
            window,
            cx,
        );

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::surround())
            .child(
                div()
                    .id("stage-picture")
                    .track_focus(&self.focus_handle)
                    .key_context(context)
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::press))
                    .on_mouse_move(cx.listener(Self::hover))
                    .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                        if !*hovered {
                            this.end_skim(cx);
                        }
                    }))
                    .child(stage)
                    .child(overlays),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .border_t_1()
                    .border_color(theme::line())
                    .bg(theme::chrome())
                    .pt(px(theme::space::S2))
                    .child(self.scrub_bar(cx))
                    .child(self.transport(cx)),
            )
    }
}
