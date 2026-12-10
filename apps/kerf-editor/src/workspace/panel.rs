//! The preview panel at the window's right: dedicated to the studio video
//! monitor (`StageView`), sliding smoothly beside the conversation.
//! Where the stage puts the picture in its slot ([`picture_in`]).

use super::{Regions, Workspace};
use editor_ui::theme::{self, layout, motion as scene};
use gpui::{canvas, div, point, prelude::*, px, size, AnyElement, Bounds, Context, Pixels};
use std::time::Duration;

/// Where the stage was laid out in the window, and where the panel's left
/// edge was drawn then and was to come to rest: kept as the stage is laid
/// out, for the next frame and for what flies from the picture.
#[derive(Clone, Copy)]
pub(super) struct StageSlot {
    pub(super) bounds: Bounds<Pixels>,
    pub(super) panel_left: (f32, f32),
}

impl Workspace {
    /// The preview panel's switch: comes in or goes cleanly.
    pub fn set_panel(&mut self, open: bool, cx: &mut Context<Self>) {
        if open {
            self.open_panel(scene::PANEL, cx);
            return;
        }
        // The picture goes back into its cut's card, while that is in sight;
        // what else flew into the panel is let go where it is.
        self.stage.update(cx, |stage, _| stage.cancel_scrub());
        self.send_picture_back(cx);
        self.let_flights_go();
        self.panel_open = false;
        self.panel_by_hand = true;
        self.panel_shown.go(0.0, scene::PANEL);
        self.settle_soon(cx);
        self.tell_picture_open(cx);
    }

    /// Whether the picture shows: the preview panel is open.
    fn picture_in_view(&self) -> bool {
        self.panel_open
    }

    /// The session knows whether the picture shows: a request is stamped
    /// with the playhead, and a cut's card says "On the stage", only while
    /// it does. However the panel came or went, it is told once, when what
    /// changed it is done with: as it then stands.
    pub(super) fn tell_picture_open(&self, cx: &mut Context<Self>) {
        let this = cx.weak_entity();
        let session = self.session.clone();
        cx.defer(move |cx| {
            let Some(picture) = this.upgrade().map(|this| this.read(cx).picture_in_view()) else {
                return;
            };
            session.update(cx, |session, cx| {
                if session.picture_open != Some(picture) {
                    session.picture_open = Some(picture);
                    cx.notify();
                }
            });
        });
    }

    /// Opens the preview panel over `duration`.
    pub(super) fn open_panel(&mut self, duration: Duration, cx: &mut Context<Self>) {
        if !self.panel_open {
            // Coming in anew, nothing in it is growing or going back.
            self.grow = None;
            self.going_back = None;
        }
        self.panel_open = true;
        self.panel_by_hand = false;
        self.panel_shown.go(1.0, duration);
        self.tell_picture_open(cx);
        cx.notify();
    }

    /// Looking at something (a timecode, a Preview, a change reel) brings
    /// the preview panel in.
    pub(super) fn reveal_picture(&mut self, cx: &mut Context<Self>) {
        if !self.panel_open {
            self.open_panel(scene::PANEL, cx);
        }
    }

    /// Where the stage's slot is once the panel has come to rest, as
    /// `regions` lay the window out now: what the picture grows into.
    pub(super) fn picture_slot(&self, regions: &Regions) -> Bounds<Pixels> {
        Bounds::new(
            point(
                px(regions.rest_left),
                px(layout::TOOLBAR + regions.bars_height),
            ),
            size(
                px((regions.panel_width - 8.0).max(1.0)),
                px((regions.content_height - 8.0).max(1.0)),
            ),
        )
    }

    /// The preview panel, beside the conversation as `regions` lay it out
    /// (as wide as its room and what it reaches over the conversation, less
    /// its gutter). `stage_shows` is how much of the stage is drawn (whole,
    /// except while the picture grows or goes back into its card).
    pub(super) fn panel(&self, regions: &Regions, stage_shows: f32) -> AnyElement {
        let width = (regions.panel_width + regions.reach - 8.0).max(0.0);
        let height = (regions.content_height - 8.0).max(0.0);
        let panel_left = (regions.panel_left, regions.rest_left);
        div()
            .w(px(width))
            .h(px(height))
            .relative()
            .rounded(px(theme::radius::PANEL))
            .overflow_hidden()
            .border_1()
            .border_color(theme::line())
            // The monitor is what the room is for: the deepest shadow in it.
            .shadow(theme::lift(24.0))
            .when(stage_shows < 1.0, |panel| panel.opacity(stage_shows))
            .child(self.stage.clone())
            // Where the stage is, for a frame to fly from,
            // and where the panel was as it was laid out.
            .child({
                let slot = self.stage_slot.clone();
                canvas(
                    move |bounds, _, _| slot.set(Some(StageSlot { bounds, panel_left })),
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0()
            })
            .into_any_element()
    }
}

/// Where the stage puts a `width` × `height` picture within `slot` (the
/// stage, its scrub bar and transport under it): in its room, inset as the
/// stage insets its studio mat, at its own aspect, centred.
pub fn picture_within(slot: Bounds<Pixels>, width: u32, height: u32) -> Bounds<Pixels> {
    let aspect = if width == 0 || height == 0 {
        16.0 / 9.0
    } else {
        width as f32 / height as f32
    };
    picture_in(slot, aspect)
}

/// [`picture_within`] for a picture `aspect` wide to its height.
pub fn picture_in(slot: Bounds<Pixels>, aspect: f32) -> Bounds<Pixels> {
    let dock = layout::SCRUB_BAR + layout::TRANSPORT + theme::space::S2 + 1.0;
    let area_height = (f32::from(slot.size.height) - dock).max(1.0);
    let inset = STAGE_MARGIN + STAGE_MAT;
    let room_width = (f32::from(slot.size.width) - inset * 2.0).max(1.0);
    let room_height = (area_height - inset * 2.0).max(1.0);
    let aspect = if aspect.is_finite() && aspect > 0.0 {
        aspect
    } else {
        16.0 / 9.0
    };
    let (shown_width, shown_height) = if room_width / room_height > aspect {
        (room_height * aspect, room_height)
    } else {
        (room_width, room_width / aspect)
    };
    Bounds::new(
        point(
            slot.origin.x + px((f32::from(slot.size.width) - shown_width) / 2.0),
            slot.origin.y + px((area_height - shown_height) / 2.0),
        ),
        size(px(shown_width), px(shown_height)),
    )
}

/// The stage's air round its studio frame, and the frame's neutral mat
/// (matching `editor_stage::stage::picture::place`).
const STAGE_MARGIN: f32 = 20.0;
const STAGE_MAT: f32 = 2.0;
