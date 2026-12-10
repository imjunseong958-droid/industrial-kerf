//! The interactive scrub bar over the transport: a sleek horizontal progress
//! rail that lets you click or drag anywhere to seek through the program,
//! shows a hover timecode pill, highlights any In/Out loop range, and expands
//! smoothly on hover or drag.

use super::StageView;
use editor_state::model;
use editor_state::store::Connection;
use editor_ui::theme::{self, layout, radius, text};
use editor_ui::ui;
use gpui::{
    canvas, div, fill, point, prelude::*, px, quad, size, BorderStyle, Bounds, Context, Corners,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Window,
};

/// Normalized `0.0..=1.0` position along a horizontal rail starting at `left`
/// with width `width`.
pub fn scrub_fraction(x: f32, left: f32, width: f32) -> f64 {
    if !x.is_finite() || !left.is_finite() || !width.is_finite() || width <= 0.0 {
        return 0.0;
    }
    f64::from(((x - left) / width).clamp(0.0, 1.0))
}

/// Time in seconds along a program of `duration` seconds for pointer `x` over
/// a horizontal rail starting at `left` with width `width`.
pub fn scrub_time(x: f32, left: f32, width: f32, duration: f64) -> f64 {
    if !duration.is_finite() || duration <= 0.0 {
        return 0.0;
    }
    scrub_fraction(x, left, width) * duration
}

/// Normalized `0.0..=1.0` rail position for `time` inside `duration`.
pub fn time_fraction(time: f64, duration: f64) -> f32 {
    if !time.is_finite() || !duration.is_finite() || duration <= 0.0 {
        return 0.0;
    }
    (time / duration).clamp(0.0, 1.0) as f32
}

impl StageView {
    /// Converts a window pointer X coordinate to a program time along the
    /// scrub rail, if the rail has been laid out and the program has length.
    fn scrub_time_at(&self, x: Pixels, cx: &Context<Self>) -> Option<f64> {
        let rail = self.scrub_rail.get()?;
        let session = self.session.read(cx);
        let duration = session.state.program_length();
        if session.state.connection != Connection::Connected || duration <= 0.0 {
            return None;
        }
        Some(scrub_time(
            f32::from(x),
            f32::from(rail.origin.x),
            f32::from(rail.size.width),
            duration,
        ))
    }

    /// Clears any active scrub drag state (e.g. if the preview panel closes mid-drag).
    pub fn cancel_scrub(&mut self) {
        self.scrubbing = false;
        self.scrub_hovered = false;
        self.scrub_hover = None;
    }

    fn abandon_skim(&mut self, cx: &mut Context<Self>) {
        if self.skim.take().is_some() {
            super::skim::forget_skim(self.session.entity_id(), cx);
        }
        self.kept = None;
    }

    fn scrub_press(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(time) = self.scrub_time_at(event.position.x, cx) else {
            return;
        };
        // Abandon any hover-skim without seeking back to the old playhead so
        // late clock replies cannot snap the scrubbed playhead back.
        self.abandon_skim(cx);
        self.scrubbing = true;
        self.scrub_hover = Some(time);
        window.prevent_default();
        let playhead = self.session.update(cx, |session, _| {
            session.seek(time, true);
            session.playhead.clone()
        });
        playhead.update(cx, |_, cx| cx.notify());
        cx.notify();
    }

    fn scrub_move(&mut self, event: &MouseMoveEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if self.scrubbing && event.pressed_button != Some(MouseButton::Left) {
            self.scrub_release(Some(event.position.x), cx);
            return;
        }
        let Some(time) = self.scrub_time_at(event.position.x, cx) else {
            return;
        };
        self.scrub_hover = Some(time);
        if self.scrubbing {
            let playhead = self.session.update(cx, |session, _| {
                session.seek(time, true);
                session.playhead.clone()
            });
            playhead.update(cx, |_, cx| cx.notify());
        }
        cx.notify();
    }

    fn scrub_release(&mut self, x: Option<Pixels>, cx: &mut Context<Self>) {
        if !self.scrubbing {
            return;
        }
        self.scrubbing = false;
        self.abandon_skim(cx);
        let time = x
            .and_then(|x| self.scrub_time_at(x, cx))
            .or(self.scrub_hover);
        if !self.scrub_hovered {
            self.scrub_hover = None;
        }
        if let Some(time) = time {
            let playhead = self.session.update(cx, |session, _| {
                session.seek(time, false);
                session.playhead.clone()
            });
            playhead.update(cx, |_, cx| cx.notify());
        }
        cx.notify();
    }

    /// The interactive scrub bar sitting right above the transport row.
    pub(super) fn scrub_bar(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let session = self.session.read(cx);
        let connected = session.state.connection == Connection::Connected;
        let duration = session.state.program_length();
        let active = connected && duration > 0.0;
        let fps = session.timeline().rate();
        let shown_time = if self.scrubbing {
            self.scrub_hover.unwrap_or(session.state.position)
        } else {
            session.state.position
        };
        let progress = time_fraction(shown_time, duration);
        let hover_share = self
            .scrub_hover
            .filter(|_| active)
            .map(|time| time_fraction(time, duration));
        let (mark_in, mark_out, _) = session.marks();
        let marks = if active && (mark_in.is_some() || mark_out.is_some()) {
            let start = time_fraction(mark_in.unwrap_or(0.0), duration);
            let end = time_fraction(mark_out.unwrap_or(duration), duration);
            Some((start.min(end), start.max(end)))
        } else {
            None
        };
        let hover_tc = self
            .scrub_hover
            .filter(|_| active && (self.scrub_hovered || self.scrubbing))
            .map(|time| model::timecode(time, fps));
        let expanded = active && (self.scrub_hovered || self.scrubbing);
        let scrubbing = self.scrubbing;
        let rail_cell = self.scrub_rail.clone();
        let this = cx.entity().downgrade();

        let track_canvas = canvas(
            move |bounds, _, _| {
                rail_cell.set(Some(bounds));
                bounds
            },
            move |bounds, _, window, _cx| {
                let rail_h = if expanded {
                    layout::SCRUB_RAIL_ACTIVE
                } else {
                    layout::SCRUB_RAIL
                };
                let rail_y = bounds.center().y - px(rail_h / 2.0);
                let rail_rect = Bounds::new(
                    point(bounds.origin.x, rail_y),
                    size(bounds.size.width, px(rail_h)),
                );
                let pill_radius = Corners::all(px(rail_h / 2.0));

                // Base track.
                window.paint_quad(quad(
                    rail_rect,
                    pill_radius,
                    theme::track(),
                    px(0.0),
                    theme::line(),
                    BorderStyle::Solid,
                ));

                // Optional In/Out range tint and end ticks.
                if let Some((start, end)) = marks {
                    let x0 = bounds.origin.x + bounds.size.width * start;
                    let x1 = bounds.origin.x + bounds.size.width * end;
                    let span =
                        Bounds::new(point(x0, rail_y), size((x1 - x0).max(px(2.0)), px(rail_h)));
                    window.paint_quad(fill(span, theme::accent_wash()));
                    for tick_x in [x0, x1] {
                        window.paint_quad(fill(
                            Bounds::new(
                                point(tick_x - px(1.0), rail_y - px(2.0)),
                                size(px(2.0), px(rail_h + 4.0)),
                            ),
                            theme::accent_ink(),
                        ));
                    }
                }

                // Hover preview wash ahead of the playhead.
                if let Some(hover) = hover_share
                    && expanded
                {
                    let hover_w = (bounds.size.width * hover).max(px(0.0));
                    if hover_w > px(0.5) {
                        window.paint_quad(quad(
                            Bounds::new(point(bounds.origin.x, rail_y), size(hover_w, px(rail_h))),
                            pill_radius,
                            theme::with_alpha(theme::ink(), 0.16),
                            px(0.0),
                            theme::line(),
                            BorderStyle::Solid,
                        ));
                    }
                }

                // Played progress fill.
                if active {
                    let fill_w = (bounds.size.width * progress).max(px(0.0));
                    if fill_w > px(0.5) {
                        window.paint_quad(quad(
                            Bounds::new(point(bounds.origin.x, rail_y), size(fill_w, px(rail_h))),
                            pill_radius,
                            theme::playhead(),
                            px(0.0),
                            theme::line(),
                            BorderStyle::Solid,
                        ));
                    }
                    // Playhead thumb: crisp larger knob while hovered/scrubbing, subtle dot at rest.
                    let thumb_d = if expanded { layout::SCRUB_THUMB } else { 7.0 };
                    let thumb_x = (bounds.origin.x + bounds.size.width * progress)
                        .clamp(bounds.left(), bounds.right());
                    let thumb_rect = Bounds::new(
                        point(
                            thumb_x - px(thumb_d / 2.0),
                            bounds.center().y - px(thumb_d / 2.0),
                        ),
                        size(px(thumb_d), px(thumb_d)),
                    );
                    window.paint_quad(quad(
                        thumb_rect,
                        Corners::all(px(thumb_d / 2.0)),
                        theme::ink(),
                        px(if expanded { 1.5 } else { 1.0 }),
                        theme::playhead(),
                        BorderStyle::Solid,
                    ));
                }

                // Capture pointer moves/release across the window while dragging.
                if scrubbing {
                    let on_move = this.clone();
                    window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                        if phase == gpui::DispatchPhase::Bubble {
                            let _ =
                                on_move.update(cx, |stage, cx| stage.scrub_move(event, window, cx));
                        }
                    });
                    let on_up = this.clone();
                    window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                        if phase == gpui::DispatchPhase::Bubble && event.button == MouseButton::Left
                        {
                            let _ = on_up.update(cx, |stage, cx| {
                                stage.scrub_release(Some(event.position.x), cx)
                            });
                        }
                    });
                }
            },
        )
        .size_full();

        // Floating hover/scrub timecode pill positioned cleanly above the pointer.
        let pill = hover_tc.and_then(|tc| {
            let share = hover_share?;
            let rail_w = self
                .scrub_rail
                .get()
                .map_or(0.0, |bounds| f32::from(bounds.size.width));
            if rail_w <= 20.0 {
                return None;
            }
            let pill_w = 78.0_f32;
            let x = (rail_w * share - pill_w / 2.0).clamp(0.0, (rail_w - pill_w).max(0.0));
            Some(
                div()
                    .absolute()
                    .bottom(px(layout::SCRUB_BAR + 2.0))
                    .left(px(x))
                    .w(px(pill_w))
                    .h(px(20.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(radius::CONTROL))
                    .bg(theme::card())
                    .border_1()
                    .border_color(theme::line2())
                    .shadow_sm()
                    .child(ui::label(tc, text::MONO_SMALL, theme::ink())),
            )
        });

        div()
            .id("stage-scrub-bar")
            .h(px(layout::SCRUB_BAR))
            .flex_none()
            .px(px(theme::space::S12))
            .flex()
            .items_center()
            .when(active, |bar| bar.cursor_pointer())
            .on_mouse_down(MouseButton::Left, cx.listener(Self::scrub_press))
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, cx| {
                if !this.scrubbing {
                    this.scrub_move(event, window, cx);
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, _, cx| {
                    this.scrub_release(Some(event.position.x), cx);
                }),
            )
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                this.scrub_hovered = *hovered;
                if !*hovered && !this.scrubbing {
                    this.scrub_hover = None;
                }
                cx.notify();
            }))
            .child(
                div()
                    .relative()
                    .size_full()
                    .child(track_canvas)
                    .children(pill),
            )
    }
}
