//! The transport under the picture: a round Play (its command, its key in
//! its tip, greyed with why while it cannot run), a line where a timeline's
//! playhead would stand with what the picture shows now beside it, the
//! tabular timecode, Loop, the viewer's zoom menu, audio monitor mute/VU
//! meter, and preview status when relevant. Going to the start or end and
//! stepping a frame keep their commands and keys ([`TRANSPORT`]).

use super::picture::{zoom_words, ZOOMS};
use super::StageView;
use editor_state::model;
use editor_state::store::Connection;
use editor_ui::icons::Icon;
use editor_ui::theme::{self, layout, text};
use editor_ui::ui::{self, icon_button};
use gpui::{div, prelude::*, px, App, Context, DismissEvent, Div, Window};
use serde_json::Value;
use std::collections::HashMap;

/// The transport's controls: Go to start, Previous frame, Play, Next
/// frame, Go to end; each its command, name and icon.
pub const TRANSPORT: [(&str, &str, Icon); 5] = [
    ("playback.goToStart", "Go to start", Icon::StepBack),
    (
        "playback.previousFrame",
        "Previous frame",
        Icon::ChevronLeft,
    ),
    ("playback.toggle", "Play", Icon::Play),
    ("playback.nextFrame", "Next frame", Icon::ChevronRight),
    ("playback.goToEnd", "Go to end", Icon::StepForward),
];

/// The transport's other commands whose keys its tips say: Loop and the
/// viewer's zoom.
const TRANSPORT_MORE: [&str; 2] = ["playback.loop", "viewer.zoom"];

/// Converts a peak meter reading in dBFS (`-60..=0`) to a normalized `0.0..=1.0` bar fill.
pub fn meter_bar_fill(db: f64) -> f32 {
    if !db.is_finite() || db <= -60.0 {
        0.0
    } else if db >= 0.0 {
        1.0
    } else {
        ((db + 60.0) / 60.0) as f32
    }
}

/// Compact transport label for the playback monitor volume / mute state.
pub fn volume_button_label(volume: f32, muted: bool) -> String {
    if muted || !volume.is_finite() || volume <= 0.005 {
        "Muted".to_owned()
    } else {
        format!("{:.0}%", (volume.clamp(0.0, 1.0) * 100.0).round())
    }
}

/// Steps the monitor volume through standard attenuation presets (`100% → 75% → 50% → 25% → 100%`).
pub fn next_volume_step(volume: f32) -> f32 {
    if !volume.is_finite() || volume > 0.875 {
        0.75
    } else if volume > 0.625 {
        0.5
    } else if volume > 0.375 {
        0.25
    } else {
        1.0
    }
}

/// What a transport control's tip says: its name while it can be pressed;
/// greyed, its name and why not.
pub fn transport_tip(name: &str, reason: Option<&str>) -> String {
    match reason.filter(|reason| !reason.is_empty()) {
        Some(reason) => format!("{name} · {reason}"),
        None => name.to_owned(),
    }
}

/// Why each transport control cannot run in `context` (the registry's
/// command context, `Session::command_context`), by its command: no
/// kerfd, or a timeline that plays only once a preview is rendered.
pub fn transport_reasons(context: &Value) -> HashMap<&'static str, String> {
    let states = kerf_bridge::commands_states(context);
    TRANSPORT
        .iter()
        .filter_map(|(id, _, _)| {
            let reason = editor_session::palette::unavailable(&states, id)?;
            Some((*id, reason.to_owned()))
        })
        .collect()
}

/// Zero-JSON typed variant of [`transport_reasons`].
pub fn transport_reasons_typed(
    context: &kerf_bridge::CommandContext,
) -> HashMap<&'static str, String> {
    let states = kerf_bridge::commands_states_typed(context);
    TRANSPORT
        .iter()
        .filter_map(|(id, _, _)| {
            let reason = editor_session::palette::unavailable_typed(&states, id)?;
            Some((*id, reason.to_owned()))
        })
        .collect()
}

impl StageView {
    /// Why each transport control cannot run now (no kerfd; a preview to
    /// render first): asked of the registry again only when what it is
    /// asked about changes, not on every frame played.
    pub(super) fn follow_transport(&mut self, cx: &mut Context<Self>) {
        let context = self.session.read(cx).command_context_typed();
        if self
            .transport_asked
            .as_ref()
            .is_none_or(|(asked, _)| *asked != context)
        {
            let reasons = transport_reasons_typed(&context);
            self.transport_asked = Some((context, reasons));
        }
    }

    /// The transport's keys, read again when the keymap has changed;
    /// whether it had.
    pub(super) fn follow_keymap(&mut self, cx: &App) -> bool {
        let keymap = self.session.read(cx).prefs.keymap.wire();
        let changed = self.keys.0 != keymap;
        if changed {
            let keys = editor_session::commands::catalog(keymap)
                .into_iter()
                .filter(|command| {
                    TRANSPORT.iter().any(|(id, _, _)| *id == command.id)
                        || TRANSPORT_MORE.contains(&command.id.as_str())
                })
                .filter_map(|command| {
                    let key = command
                        .keys
                        .first()
                        .map(|key| editor_state::shortcuts::shown_keys(key))?;
                    Some((command.id, key))
                })
                .collect();
            self.keys = (keymap.to_owned(), keys);
        }
        changed
    }

    /// The clean studio transport strip under the picture.
    pub(super) fn transport(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let keys = self.keys.1.clone();
        let reasons = self
            .transport_asked
            .as_ref()
            .map(|(_, reasons)| reasons.clone())
            .unwrap_or_default();
        let session = self.session.read(cx);
        let fps = session.timeline().rate();
        let position = model::timecode(session.state.position, fps);
        let length = model::timecode(session.state.program_length(), fps);
        let playing = session.state.playing;
        let (mark_in, mark_out, looping) = session.marks();
        let marked = mark_in.is_some() || mark_out.is_some();
        let preview_control = self.preview_control(cx);
        let showing = now_showing(session.timeline(), session.state.position);
        let (name, place) = match showing {
            Some((index, count, name)) => (name, format!("{index} of {count}")),
            None => (
                session.project_name(),
                "Nothing on the timeline yet".to_owned(),
            ),
        };
        let (slit_width, slit_height) = layout::TRANSPORT_SLIT;
        div()
            .h(px(layout::TRANSPORT))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(theme::space::S12))
            .pl(px(theme::space::S12))
            .pr(px(theme::space::S8))
            .child(play_button(playing, &keys, &reasons))
            // Where a timeline's playhead would stand: one line, and beside
            // it what the picture shows now.
            .child(
                div()
                    .flex_none()
                    .w(px(slit_width))
                    .h(px(slit_height))
                    .rounded(px(slit_width / 2.0))
                    .bg(theme::marker::orange()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        ui::label(name, text::TITLE, theme::ink())
                            .truncate()
                            .min_w_0(),
                    )
                    .child(ui::label(place, text::CONTROL, theme::ink3())),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(theme::space::S4))
                    .pr(px(theme::space::S4))
                    .child(ui::label(position, text::TIMECODE_STRONG, theme::ink()))
                    .child(ui::label("/", text::TIMECODE, theme::ink3()))
                    .child(ui::label(length, text::TIMECODE, theme::ink3())),
            )
            .children(preview_control)
            .child(loop_button(looping, marked, &keys, cx))
            .child(self.zoom_button(&keys, cx))
            .child(self.audio_controls(cx))
    }

    /// Live stereo VU meter (`Event::Meter`) + monitor mute/volume controls (`Command::Volume`).
    fn audio_controls(&self, cx: &Context<Self>) -> Div {
        let session = self.session.read(cx);
        let connected = session.state.connection == Connection::Connected;
        let volume = session.volume;
        let muted = session.muted;
        let meter = session.state.meter;
        let silent = muted || volume <= 0.005;
        let (left_db, right_db) = meter
            .map(|[l, r]| (l, r))
            .unwrap_or((f64::NEG_INFINITY, f64::NEG_INFINITY));
        let left_fill = if silent { 0.0 } else { meter_bar_fill(left_db) };
        let right_fill = if silent {
            0.0
        } else {
            meter_bar_fill(right_db)
        };
        let bar_color = |db: f64| {
            if db >= -1.0 {
                theme::neg()
            } else if db >= -6.0 {
                theme::warn()
            } else {
                theme::pos()
            }
        };
        let meter_tip = match meter {
            Some([l, r]) if l.is_finite() || r.is_finite() => {
                let fmt = |v: f64| {
                    if v.is_finite() && v > -120.0 {
                        format!("{v:.1}")
                    } else {
                        "−∞".to_owned()
                    }
                };
                format!("Stereo peak: L {} · R {} dBFS", fmt(l), fmt(r))
            }
            _ => "Stereo peak meter (dBFS)".to_owned(),
        };
        let mute_btn = icon_button(
            "transport-mute",
            if silent { Icon::Mute } else { Icon::Audio },
        )
        .on(muted)
        .disabled(!connected)
        .tooltip(if muted {
            "Unmute monitor"
        } else {
            "Mute monitor"
        })
        .reason("Connect to kerfd to control monitor volume")
        .on_click(cx.listener(|this, _, _, cx| {
            this.session.update(cx, |session, cx| {
                session.toggle_mute();
                cx.notify();
            });
        }));
        let vol_label = volume_button_label(volume, muted);
        let bar_w = 28.0_f32;
        let vu_meter = ui::tip_on(
            div()
                .id("transport-vu-meter")
                .w(px(bar_w))
                .h(px(22.0))
                .flex()
                .flex_col()
                .justify_center()
                .gap(px(2.0))
                .px(px(2.0))
                .rounded(px(theme::radius::CONTROL))
                .when(connected, |el| {
                    el.cursor_pointer()
                        .hover(|s| s.bg(theme::raised()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.session.update(cx, |session, cx| {
                                let target = if session.muted {
                                    session.volume.max(0.25)
                                } else {
                                    next_volume_step(session.volume)
                                };
                                session.set_volume(target);
                                cx.notify();
                            });
                        }))
                })
                .child(
                    div()
                        .w_full()
                        .h(px(3.0))
                        .rounded(px(1.5))
                        .bg(theme::raised())
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(px(((bar_w - 4.0) * left_fill).round()))
                                .bg(bar_color(left_db)),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .h(px(3.0))
                        .rounded(px(1.5))
                        .bg(theme::raised())
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(px(((bar_w - 4.0) * right_fill).round()))
                                .bg(bar_color(right_db)),
                        ),
                ),
            Some(ui::Tip::new(format!(
                "{meter_tip} · Monitor {vol_label} (click to step)"
            ))),
        );
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(theme::space::S2))
            .child(mute_btn)
            .child(vu_meter)
    }

    /// The viewer's zoom ("Fit", "50%"), which opens its menu over it.
    fn zoom_button(&self, keys: &HashMap<String, String>, cx: &Context<Self>) -> Div {
        div()
            .relative()
            .child(ui::tip_on(
                theme::type_style(
                    ui::capture_trigger("viewer-zoom", {
                        let this = cx.entity().downgrade();
                        move |_, window, cx| {
                            this.update(cx, |this, cx| this.toggle_zoom_menu(window, cx))
                                .ok();
                        }
                    }),
                    text::CONTROL,
                )
                .flex()
                .items_center()
                .h(px(22.0))
                .px(px(7.0))
                .rounded(px(theme::radius::CONTROL))
                .cursor_pointer()
                .text_color(if self.zoom_menu.is_some() || self.zoom > 0.0 {
                    theme::ink()
                } else {
                    theme::ink3()
                })
                .when(self.zoom_menu.is_some(), |button| button.bg(theme::on()))
                .hover(|style| style.bg(theme::raised()).text_color(theme::ink()))
                .child(zoom_words(self.zoom)),
                self.zoom_menu.is_none().then(|| {
                    ui::Tip::new("Viewer zoom").maybe_key(keys.get("viewer.zoom").cloned())
                }),
            ))
            .children(self.zoom_menu())
    }

    /// The viewer's zoom: 0 is Fit.
    pub fn zoom(&self) -> f32 {
        self.zoom
    }

    /// Draws the frame at `zoom` (0 fits it to the picture), and closes the
    /// zoom's menu.
    pub fn set_zoom(&mut self, zoom: f32, cx: &mut Context<Self>) {
        self.zoom = zoom.max(0.0);
        self.zoom_menu = None;
        cx.notify();
    }

    /// Opens the zoom's menu (Fit, 50%, 100%, 200%) over the transport, or
    /// closes it: View ▸ Viewer Zoom… (`viewer.zoom`, ⇧Z) calls it, and the
    /// transport's zoom.
    pub fn toggle_zoom_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.zoom_menu.take().is_some() {
            cx.notify();
            return;
        }
        let this = cx.entity().downgrade();
        let items = ZOOMS
            .map(|zoom| {
                let this = this.clone();
                let item = ui::MenuItem::new(zoom_words(zoom))
                    .checked((zoom - self.zoom).abs() < f32::EPSILON)
                    .on_choose(move |_, cx| {
                        let _ = this.update(cx, |stage, cx| stage.set_zoom(zoom, cx));
                    });
                if zoom <= 0.0 {
                    item.key(editor_state::shortcuts::shown_keys("Shift+Z"))
                } else {
                    item
                }
            })
            .to_vec();
        let menu = cx.new(|cx| ui::Menu::new(items, window, cx).width(168.0).from_keys());
        let dismissed = cx.subscribe(&menu, |this, _, _: &DismissEvent, cx| {
            this.zoom_menu = None;
            cx.notify();
        });
        self.zoom_menu = Some((menu, dismissed));
        cx.notify();
    }

    /// The zoom's menu, over the transport's zoom.
    fn zoom_menu(&self) -> Option<impl IntoElement + use<>> {
        let (menu, _) = self.zoom_menu.as_ref()?;
        Some(
            div()
                .absolute()
                .bottom(px(layout::TRANSPORT - 4.0))
                .right(px(0.0))
                .child(menu.clone()),
        )
    }
}

/// What the picture shows at `at` seconds into `cut`: which of the clips
/// on its first picture track that has any (counted from 1, in time
/// order), how many there are, and what that clip goes by (its name, else
/// "Clip 3"). Before the first clip, the first; past the last, the last.
/// None with no picture clip.
pub fn now_showing(cut: &model::Timeline, at: f64) -> Option<(usize, usize, String)> {
    let track = cut
        .tracks
        .iter()
        .find(|track| track.kind == model::TrackKind::Video && !track.clips.is_empty())?;
    let mut clips: Vec<_> = track.clips.iter().collect();
    clips.sort_by(|a, b| a.timeline_start.total_cmp(&b.timeline_start));
    let index = clips
        .iter()
        .rposition(|clip| clip.timeline_start <= at)
        .unwrap_or(0);
    let name = clips[index]
        .name
        .clone()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| format!("Clip {}", index + 1));
    Some((index + 1, clips.len(), name))
}

/// Play (Pause while `playing`): round, the one bright thing under the
/// picture. It runs its command, its key (`keys`) in its tip, greyed with
/// why while it cannot run (`reasons`).
fn play_button(
    playing: bool,
    keys: &HashMap<String, String>,
    reasons: &HashMap<&'static str, String>,
) -> impl IntoElement + use<> {
    const ID: &str = "playback.toggle";
    let (name, icon) = if playing {
        ("Pause", Icon::Pause)
    } else {
        ("Play", Icon::Play)
    };
    let reason = reasons.get(ID);
    let tip = match reason {
        Some(reason) => ui::Tip::new(transport_tip(name, Some(reason))),
        None => ui::Tip::new(name).maybe_key(keys.get(ID).cloned()),
    };
    let greyed = reason.is_some();
    ui::tip_on(
        div()
            .id("transport-playback.toggle")
            .flex_none()
            .size(px(layout::TRANSPORT_PLAY))
            .rounded_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(theme::ink())
            .when(greyed, |button| button.opacity(0.4))
            .when(!greyed, |button| {
                button
                    .cursor_pointer()
                    .hover(|button| button.opacity(0.88))
                    .on_click(|_, window, cx| {
                        window.dispatch_action(
                            Box::new(editor_session::commands::RunCommand::new(ID)),
                            cx,
                        );
                    })
            })
            .child(icon.view(14.0, theme::surround())),
        Some(tip),
    )
}

/// Loop, held down while it is on: "Loop in to out" with marks set.
fn loop_button(
    looping: bool,
    marked: bool,
    keys: &HashMap<String, String>,
    cx: &Context<StageView>,
) -> Div {
    div().child(
        icon_button("loop-playback", Icon::Loop)
            .on(looping)
            .tooltip(if looping && marked {
                "Loop in to out"
            } else {
                "Loop"
            })
            .when_some(keys.get("playback.loop").cloned(), |button, key| {
                button.key(key)
            })
            .on_click(cx.listener(|_, _, window, cx| {
                window.dispatch_action(
                    Box::new(editor_session::commands::RunCommand::new("playback.loop")),
                    cx,
                );
            })),
    )
}
