//! The transport under the picture: Go to start, Previous frame, Play,
//! Next frame and Go to end (each its command, its key in its tip, greyed
//! with why while it cannot run), the timecode, Loop, the viewer's zoom and
//! its menu, the mask tools with the hint of the one out, and at its end
//! what the preview needs or plays.

use super::lookdev::LookdevView;
use super::picture::{zoom_words, ZOOMS};
use super::shown::Shown;
use super::tools::MaskTool;
use super::StageView;
use editor_state::model;
use editor_state::store::{Connection, NeuralPreview};
use editor_ui::icons::Icon;
use editor_ui::theme::{self, layout, text};
use editor_ui::ui::{self, icon_button};
use gpui::{div, prelude::*, px, App, Context, DismissEvent, Div, ElementId, Window};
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

/// The live compositor G-buffer passes available in the stage viewport inspector.
pub const VIEWER_PASSES: [(&str, &str); 6] = [
    ("picture", "Picture"),
    ("clay", "Clay"),
    ("depth", "Depth"),
    ("normals", "Normals"),
    ("ids", "IDs"),
    ("motion", "Motion"),
];

/// Display name for a live compositor G-buffer pass (`"picture"` → `"Picture"`, etc.).
pub fn viewer_pass_label(pass: &str) -> &'static str {
    let (canon, _) = kerf_bridge::parse_viewer_pass(pass);
    VIEWER_PASSES
        .iter()
        .find_map(|&(id, label)| (id == canon).then_some(label))
        .unwrap_or("Picture")
}

/// Compact transport button label for the live G-buffer pass selector:
/// `"Pass"` when showing normal `Picture`, or the active G-buffer name (`"Clay"`, `"Depth"`,
/// `"Normals"`, `"IDs"`, `"Motion"`) when inspecting a 3D pass.
pub fn viewer_pass_button_label(pass: &str) -> &'static str {
    let (canon, _) = kerf_bridge::parse_viewer_pass(pass);
    if canon == "picture" {
        "Pass"
    } else {
        viewer_pass_label(canon)
    }
}

/// Available 3D proxy shape/rig kinds for drag-box `Fit 3D`, in menu order.
pub const FIT_3D_SHAPES: [(&str, &str); 5] = [
    ("box", "Box"),
    ("ball", "Ball"),
    ("cylinder", "Cylinder"),
    ("human", "Human"),
    ("car", "Car"),
];

/// Display label for a `Fit 3D` mesh/rig kind (`"box"` -> `"Box"`, etc.).
pub fn fit_3d_shape_label(id: &str) -> &'static str {
    FIT_3D_SHAPES
        .iter()
        .find(|(k, _)| *k == id)
        .map(|(_, label)| *label)
        .unwrap_or("Box")
}

/// Compact transport button label for the zero-model drag-box `Fit 3D` tool.
pub fn fit_3d_button_label(running: bool) -> &'static str {
    if running {
        "Fit 3D…"
    } else {
        "Fit 3D"
    }
}

/// Compact transport button label for 1-click zero-model visual odometry camera tracking.
pub fn track_camera_button_label(running: bool) -> &'static str {
    if running {
        "Track Cam…"
    } else {
        "Track Cam"
    }
}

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

/// What the transport's Neural preview button says: "Neural" while off,
/// "Neural…" while rendering on GPU, and "Neural · 0.8s" once ready.
pub fn neural_button_label(neural: &NeuralPreview) -> String {
    if neural.rendering() {
        "Neural…".to_owned()
    } else if neural.active {
        match neural.elapsed_ms {
            Some(ms) if ms.is_finite() && ms >= 0.0 => format!("Neural · {:.1}s", ms / 1000.0),
            _ => "Neural".to_owned(),
        }
    } else {
        "Neural".to_owned()
    }
}

/// What the Neural preview decode-mode switch says: "Fast" (surrogate) or "Crisp" (VAE).
pub fn neural_decode_label(fast: bool) -> &'static str {
    if fast {
        "Fast"
    } else {
        "Crisp"
    }
}

/// What the Neural preview frame-mode switch says: "Still" (1-frame playhead lookdev)
/// or "Clip" (short motion preview).
pub fn neural_frame_mode_label(still: bool) -> &'static str {
    if still {
        "Still"
    } else {
        "Clip"
    }
}

/// What the Neural Lookdev popover trigger says: while off, "Look" (or "Look •" with
/// custom prompt/reference); while active, the compact frame mode ("Still"/"Clip", with
/// " •" when a custom prompt or reference override is active) so the transport stays
/// two buttons wide and never overflows narrow stage panes.
pub fn neural_lookdev_button_label(neural: &NeuralPreview) -> &'static str {
    match (neural.active, neural.still, neural.has_custom_look()) {
        (false, _, false) => "Look",
        (false, _, true) => "Look •",
        (true, true, false) => "Still",
        (true, true, true) => "Still •",
        (true, false, false) => "Clip",
        (true, false, true) => "Clip •",
    }
}

/// Tooltip for the transport's Neural preview toggle button.
pub fn neural_button_tip(neural: &NeuralPreview) -> String {
    if neural.rendering() {
        let frame = neural_frame_mode_label(neural.still);
        let mode = neural_decode_label(neural.fast());
        return format!("Rendering live neural preview ({frame}, {mode}) on GPU…");
    }
    if neural.active {
        let mut parts = vec!["Live neural preview".to_owned()];
        if let Some(model) = neural.model.as_deref().filter(|m| !m.is_empty()) {
            parts.push(model.to_owned());
        }
        let frame = neural_frame_mode_label(neural.still);
        if let Some(ms) = neural.elapsed_ms
            && ms.is_finite()
            && ms >= 0.0
        {
            let kind = if neural.warm_started { "warm" } else { "cold" };
            let mode = neural_decode_label(neural.fast());
            parts.push(format!("{:.2}s ({frame}, {kind}, {mode})", ms / 1000.0));
        } else {
            parts.push(frame.to_owned());
        }
        if let Some(prompt) = neural
            .prompt
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            let short = if prompt.chars().count() > 42 {
                let cut: String = prompt.chars().take(41).collect();
                format!("{cut}…")
            } else {
                prompt.to_owned()
            };
            parts.push(format!("“{short}”"));
        }
        parts.push("click to return to 3D proxy".to_owned());
        return parts.join(" · ");
    }
    if neural.status == "error"
        && let Some(msg) = neural
            .message
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
    {
        return format!("Neural preview failed · {msg} · click to retry");
    }
    "Live neural preview (3D proxy → GPU diffusion) · click to enable".to_owned()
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
        let mut context = self.session.read(cx).command_context_typed();
        context.playhead_frame = 0;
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

    /// The transport, under the picture. Its mask tools are greyed while
    /// the clip `shown` over the picture cannot be seen to draw on.
    pub(super) fn transport(
        &self,
        shown: Option<&Shown>,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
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
        let drawable = shown.is_some_and(|shown| shown.placement.picture.shows());
        let preview_control = self.preview_control(cx);
        let neural_controls = self.neural_controls(cx);
        div()
            .h(px(layout::TRANSPORT))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(theme::space::S2))
            .px(px(theme::space::S6))
            // Go to start, Previous frame, Play, Next frame, Go to end: each
            // its command, its key in its tip, greyed with why while it
            // cannot run.
            .children(transport_buttons(playing, &keys, &reasons))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(theme::space::S2))
                    .pl(px(theme::space::S2))
                    .child(ui::label(position, text::TIMECODE_STRONG, theme::ink()))
                    .child(ui::label("/", text::TIMECODE, theme::ink3()))
                    .child(ui::label(length, text::TIMECODE, theme::ink3())),
            )
            .child(loop_button(looping, marked, &keys, cx))
            .child(self.zoom_button(&keys, cx))
            .child(self.pass_button(cx))
            .child(ui::hairline(false).h(px(16.0)).mx(px(theme::space::S2)))
            .children(self.tool_buttons(drawable, cx))
            .child(self.fit_3d_button(drawable, cx))
            .child(self.fit_3d_shape_button(drawable, cx))
            .child(self.track_camera_button(cx))
            .children(
                self.tool
                    .map(MaskTool::hint)
                    .or_else(|| {
                        self.fit_3d_tool
                            .then_some("Drag a box over the subject to fit 3D (Esc to cancel)")
                    })
                    .map(|hint| {
                        ui::line(hint, text::CONTROL, theme::ink3())
                            .pl(px(theme::space::S4))
                            .min_w_0()
                            .flex_shrink()
                    }),
            )
            .child(div().flex_1())
            .child(self.audio_controls(cx))
            .children(preview_control)
            .child(neural_controls)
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
            .pr(px(theme::space::S2))
            .child(mute_btn)
            .child(vu_meter)
    }

    /// Live Neural Viewport controls: a single compact Lookdev/mode trigger ("Look",
    /// "Still •", "Clip") opening the anchored Live Lookdev popover (prompt, reference,
    /// Still/Clip, Fast/Crisp), beside the primary "Neural" toggle.
    fn neural_controls(&self, cx: &Context<Self>) -> Div {
        let session = self.session.read(cx);
        let connected = session.state.connection == Connection::Connected;
        let neural = session.state.neural.clone();
        let label = neural_button_label(&neural);
        let tip = neural_button_tip(&neural);
        let mut toggle = ui::button("neural-preview-toggle", label)
            .small()
            .icon(Icon::Sparkle)
            .disabled(!connected)
            .tooltip(tip)
            .reason("Connect to kerfd to enable live neural preview")
            .on_click(cx.listener(|this, _, _, cx| {
                this.session.update(cx, |session, cx| {
                    session.toggle_neural_preview();
                    cx.notify();
                });
            }));
        if neural.active {
            toggle = toggle.primary();
        }
        let look_open = self.lookdev_menu.is_some();
        let look_label = neural_lookdev_button_label(&neural);
        let look_tip = (!look_open).then(|| {
            let frame = neural_frame_mode_label(neural.still);
            let mode = neural_decode_label(neural.fast());
            ui::Tip::new(if neural.has_custom_look() {
                format!("Live Lookdev ({frame}, {mode}, custom look) · click to edit")
            } else {
                format!("Live Lookdev ({frame}, {mode}) · click to edit prompt, reference, or mode")
            })
        });
        let look_trigger = ui::tip_on(
            theme::type_style(
                ui::capture_trigger("neural-lookdev-toggle", {
                    let this = cx.entity().downgrade();
                    move |_, window, cx| {
                        this.update(cx, |this, cx| {
                            if this.session.read(cx).state.connection == Connection::Connected {
                                this.toggle_lookdev_popover(window, cx);
                            }
                        })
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
            .when(connected, |el| el.cursor_pointer())
            .text_color(if !connected {
                theme::ink3()
            } else if look_open || neural.has_custom_look() || neural.active {
                theme::ink()
            } else {
                theme::ink2()
            })
            .when(look_open, |button| button.bg(theme::on()))
            .when(connected && !look_open, |button| {
                button.hover(|style| style.bg(theme::raised()).text_color(theme::ink()))
            })
            .child(look_label),
            look_tip,
        );
        div()
            .relative()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(theme::space::S4))
            .child(look_trigger)
            .child(toggle)
            .children(self.lookdev_popover())
    }

    /// Opens or closes the Live Lookdev popover anchored over the Neural controls.
    pub fn toggle_lookdev_popover(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.lookdev_menu.take().is_some() {
            cx.notify();
            return;
        }
        let session = self.session.clone();
        let view = cx.new(|cx| LookdevView::new(session, window, cx));
        view.read(cx).focus(window, cx);
        let dismissed = cx.subscribe(&view, |this, _, _: &DismissEvent, cx| {
            this.lookdev_menu = None;
            cx.notify();
        });
        self.lookdev_menu = Some((view, dismissed));
        cx.notify();
    }

    /// The Live Lookdev popover, anchored right above the transport's Neural controls.
    fn lookdev_popover(&self) -> Option<impl IntoElement + use<>> {
        let (popover, _) = self.lookdev_menu.as_ref()?;
        Some(
            div()
                .absolute()
                .bottom(px(layout::TRANSPORT - 4.0))
                .right(px(0.0))
                .child(popover.clone()),
        )
    }

    /// The viewer's zoom ("Fit", "50%"), which opens its menu over it.
    fn zoom_button(&self, keys: &HashMap<String, String>, cx: &Context<Self>) -> Div {
        div()
            .relative()
            .pl(px(theme::space::S2))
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
                // Its menu says all the tip would: none while it is open.
                self.zoom_menu.is_none().then(|| {
                    ui::Tip::new("Viewer zoom").maybe_key(keys.get("viewer.zoom").cloned())
                }),
            ))
            .children(self.zoom_menu())
    }

    /// Live multi-pass G-buffer selector ("Pass" / "Clay" / "Depth" / "Normals" / "IDs" / "Motion"),
    /// opening its menu right over the transport.
    fn pass_button(&self, cx: &Context<Self>) -> Div {
        let session = self.session.read(cx);
        let connected = session.state.connection == Connection::Connected;
        let current = session.state.viewer_pass.clone();
        let (canon, _) = kerf_bridge::parse_viewer_pass(&current);
        let inspecting = canon != "picture";
        let open = self.pass_menu.is_some();
        let label = viewer_pass_button_label(canon);
        let tip = (!open).then(|| {
            if inspecting {
                ui::Tip::new(format!(
                    "G-buffer pass: {} · click to switch",
                    viewer_pass_label(canon)
                ))
            } else {
                ui::Tip::new("Inspect 3D G-buffer pass (Clay, Depth, Normals, IDs, Motion)")
            }
        });
        div()
            .relative()
            .pl(px(theme::space::S2))
            .child(ui::tip_on(
                theme::type_style(
                    ui::capture_trigger("viewer-pass", {
                        let this = cx.entity().downgrade();
                        move |_, window, cx| {
                            this.update(cx, |this, cx| {
                                if this.session.read(cx).state.connection == Connection::Connected {
                                    this.toggle_pass_menu(window, cx);
                                }
                            })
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
                .when(connected, |el| el.cursor_pointer())
                .text_color(if !connected {
                    theme::ink3()
                } else if inspecting {
                    theme::accent()
                } else if open {
                    theme::ink()
                } else {
                    theme::ink3()
                })
                .when(open || inspecting, |button| button.bg(theme::on()))
                .when(connected && !open, |button| {
                    button.hover(|style| style.bg(theme::raised()).text_color(theme::ink()))
                })
                .child(label),
                tip,
            ))
            .children(self.pass_menu())
    }

    /// Switches the live stage viewport G-buffer pass and closes the pass menu.
    pub fn set_viewer_pass(&mut self, pass: &str, cx: &mut Context<Self>) {
        self.pass_menu = None;
        self.session.update(cx, |session, cx| {
            session.set_viewer_pass(pass);
            cx.notify();
        });
        cx.notify();
    }

    /// Opens or closes the live G-buffer pass selector menu over the transport.
    pub fn toggle_pass_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pass_menu.take().is_some() {
            cx.notify();
            return;
        }
        self.zoom_menu = None;
        self.fit_3d_shape_menu = None;
        let current = self.session.read(cx).state.viewer_pass.clone();
        let (canon, _) = kerf_bridge::parse_viewer_pass(&current);
        let this = cx.entity().downgrade();
        let items = VIEWER_PASSES
            .map(|(id, label)| {
                let this = this.clone();
                ui::MenuItem::new(label)
                    .checked(id == canon)
                    .on_choose(move |_, cx| {
                        let _ = this.update(cx, |stage, cx| stage.set_viewer_pass(id, cx));
                    })
            })
            .to_vec();
        let menu = cx.new(|cx| ui::Menu::new(items, window, cx).width(148.0).from_keys());
        let dismissed = cx.subscribe(&menu, |this, _, _: &DismissEvent, cx| {
            this.pass_menu = None;
            cx.notify();
        });
        self.pass_menu = Some((menu, dismissed));
        cx.notify();
    }

    /// The G-buffer pass menu, anchored over the transport's pass button.
    fn pass_menu(&self) -> Option<impl IntoElement + use<>> {
        let (menu, _) = self.pass_menu.as_ref()?;
        Some(
            div()
                .absolute()
                .bottom(px(layout::TRANSPORT - 4.0))
                .left(px(0.0))
                .child(menu.clone()),
        )
    }

    /// The mask tools, the one out held down; greyed while there is no
    /// picture clip to draw on (`drawable`).
    fn tool_buttons(&self, drawable: bool, cx: &Context<Self>) -> [ui::IconButton; 3] {
        MaskTool::ALL.map(|tool| {
            icon_button(tool.id(), tool.icon())
                .on(self.tool == Some(tool))
                .disabled(!drawable)
                .tooltip(tool.label())
                .key(editor_state::shortcuts::shown_keys(tool.shortcut()))
                .reason(transport_tip(
                    tool.label(),
                    Some("Choose a picture clip to draw on"),
                ))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.toggle_tool(tool, window, cx);
                }))
        })
    }

    /// Drag-box zero-model `Fit 3D` toggle button right beside the mask tools.
    fn fit_3d_button(&self, drawable: bool, cx: &Context<Self>) -> ui::Button {
        let session = self.session.read(cx);
        let connected = session.state.connection == Connection::Connected;
        let running = session.state.fit_3d.running;
        let active = self.fit_3d_tool;
        let mut button = ui::button("stage-fit-3d", fit_3d_button_label(running))
            .small()
            .disabled(!connected || !drawable || running)
            .tooltip(if running {
                "Solving 4D world-space 3D proxy fit…"
            } else if active {
                "Drag a box on the picture over a subject · click or press Esc to cancel"
            } else {
                "Drag a box over a subject to fit a 3D proxy (zero-model 4D solver)"
            })
            .reason(if !connected {
                "Connect to kerfd to fit 3D proxies"
            } else {
                "Choose a video or 3D clip to fit 3D"
            })
            .on_click(cx.listener(|this, _, window, cx| {
                this.toggle_fit_3d(window, cx);
            }));
        if active || running {
            button = button.primary();
        }
        button
    }

    /// Compact `Fit 3D` mesh/rig shape selector (`Box`, `Ball`, `Cylinder`, `Human`, `Car`)
    /// opening a Kit menu right over the transport.
    fn fit_3d_shape_button(&self, drawable: bool, cx: &Context<Self>) -> impl IntoElement + use<> {
        let session = self.session.read(cx);
        let connected = session.state.connection == Connection::Connected;
        let running = session.state.fit_3d.running;
        let enabled = connected && drawable && !running;
        let open = self.fit_3d_shape_menu.is_some();
        let label = format!("{} ▾", fit_3d_shape_label(self.fit_3d_shape));
        let tip = (!open).then(|| {
            ui::Tip::new(format!(
                "Fit 3D proxy shape: {} · click to choose Box, Ball, Cylinder, Human, or Car",
                fit_3d_shape_label(self.fit_3d_shape)
            ))
        });
        div()
            .relative()
            .child(ui::tip_on(
                theme::type_style(
                    ui::capture_trigger("fit-3d-shape", {
                        let this = cx.entity().downgrade();
                        move |_, window, cx| {
                            this.update(cx, |this, cx| {
                                let st = &this.session.read(cx).state;
                                if st.connection == Connection::Connected && !st.fit_3d.running {
                                    this.toggle_fit_3d_shape_menu(window, cx);
                                }
                            })
                            .ok();
                        }
                    }),
                    text::CONTROL,
                )
                .flex()
                .items_center()
                .h(px(22.0))
                .px(px(6.0))
                .rounded(px(theme::radius::CONTROL))
                .when(enabled, |el| el.cursor_pointer())
                .text_color(if !enabled {
                    theme::ink3()
                } else if open || self.fit_3d_tool {
                    theme::ink()
                } else {
                    theme::ink2()
                })
                .when(open, |button| button.bg(theme::on()))
                .when(enabled && !open, |button| {
                    button.hover(|style| style.bg(theme::raised()).text_color(theme::ink()))
                })
                .child(label),
                tip,
            ))
            .children(self.fit_3d_shape_menu())
    }

    /// Selects the active `Fit 3D` mesh/rig shape and closes the shape menu.
    pub fn set_fit_3d_shape(&mut self, shape: &'static str, cx: &mut Context<Self>) {
        self.fit_3d_shape = shape;
        self.fit_3d_shape_menu = None;
        cx.notify();
    }

    /// Opens or closes the `Fit 3D` shape picker menu over the transport.
    pub fn toggle_fit_3d_shape_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.fit_3d_shape_menu.take().is_some() {
            cx.notify();
            return;
        }
        self.zoom_menu = None;
        self.pass_menu = None;
        let current = self.fit_3d_shape;
        let this = cx.entity().downgrade();
        let items = FIT_3D_SHAPES
            .map(|(id, label)| {
                let this = this.clone();
                ui::MenuItem::new(label)
                    .checked(id == current)
                    .on_choose(move |_, cx| {
                        let _ = this.update(cx, |stage, cx| stage.set_fit_3d_shape(id, cx));
                    })
            })
            .to_vec();
        let menu = cx.new(|cx| ui::Menu::new(items, window, cx).width(128.0).from_keys());
        let dismissed = cx.subscribe(&menu, |this, _, _: &DismissEvent, cx| {
            this.fit_3d_shape_menu = None;
            cx.notify();
        });
        self.fit_3d_shape_menu = Some((menu, dismissed));
        cx.notify();
    }

    fn fit_3d_shape_menu(&self) -> Option<impl IntoElement + use<>> {
        let (menu, _) = self.fit_3d_shape_menu.as_ref()?;
        Some(
            div()
                .absolute()
                .bottom(px(layout::TRANSPORT - 4.0))
                .left(px(0.0))
                .child(menu.clone()),
        )
    }

    /// 1-click zero-model visual odometry `Track Cam` button beside `Fit 3D`.
    fn track_camera_button(&self, cx: &Context<Self>) -> ui::Button {
        let session = self.session.read(cx);
        let connected = session.state.connection == Connection::Connected;
        let running = session.state.track_camera.running;
        let has_program = session.state.program_length() > 0.0;
        let mut button = ui::button("stage-track-cam", track_camera_button_label(running))
            .small()
            .disabled(!connected || !has_program || running)
            .tooltip(if running {
                "Tracking 3D camera motion (SO(3)/SE(3) visual odometry)…".to_owned()
            } else if let Some(ref regime) = session.state.track_camera.regime {
                match session.state.track_camera.mean_reproj_px {
                    Some(px) => format!(
                        "Track camera motion · last: {regime} ({px:.2} px) · click to re-track"
                    ),
                    None => format!("Track camera motion · last: {regime} · click to re-track"),
                }
            } else {
                "Track moving camera into a gen=camera@1 clip (zero-model visual odometry)"
                    .to_owned()
            })
            .reason(if !connected {
                "Connect to kerfd to track camera motion"
            } else {
                "Add a clip to the timeline to track camera motion"
            })
            .on_click(cx.listener(|this, _, _, cx| {
                this.session.update(cx, |session, cx| {
                    session.track_camera();
                    cx.notify();
                });
            }));
        if running {
            button = button.primary();
        }
        button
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
        self.fit_3d_shape_menu = None;
        cx.notify();
    }

    /// Opens the zoom's menu (Fit, 50%, 100%, 200%) over the transport, or
    /// closes it: View ▸ Viewer Zoom… (`viewer.zoom`, ⇧Z) calls it, and the
    /// transport's zoom. Open, the picture takes Esc to close it.
    pub fn toggle_zoom_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.zoom_menu.take().is_some() {
            cx.notify();
            return;
        }
        self.pass_menu = None;
        self.fit_3d_shape_menu = None;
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
        // Its first row is lit at once, so the arrows and Return work from
        // the keys (⇧Z) as from the pointer.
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
                .left(px(0.0))
                .child(menu.clone()),
        )
    }
}

/// Go to start, Previous frame, Play (Pause while `playing`), Next frame
/// and Go to end: each runs its command, its key (`keys`) in its tip,
/// greyed with why while it cannot run (`reasons`).
fn transport_buttons(
    playing: bool,
    keys: &HashMap<String, String>,
    reasons: &HashMap<&'static str, String>,
) -> [ui::IconButton; 5] {
    TRANSPORT.map(|(id, name, icon)| {
        let play = id == "playback.toggle";
        let (name, icon) = match (play, playing) {
            (true, true) => ("Pause", Icon::Pause),
            _ => (name, icon),
        };
        let reason = reasons.get(id).cloned();
        let mut button = icon_button(ElementId::Name(format!("transport-{id}").into()), icon)
            .tooltip(name)
            .disabled(reason.is_some())
            .on_click(move |_, window, cx| {
                window.dispatch_action(
                    Box::new(editor_session::commands::RunCommand { id: id.into() }),
                    cx,
                );
            });
        if play {
            button = button.color(theme::ink());
        }
        if let Some(key) = keys.get(id) {
            button = button.key(key.clone());
        }
        if let Some(reason) = reason {
            button = button.reason(transport_tip(name, Some(&reason)));
        }
        button
    })
}

/// Loop, held down while it is on: "Loop in to out" with marks set.
fn loop_button(
    looping: bool,
    marked: bool,
    keys: &HashMap<String, String>,
    cx: &Context<StageView>,
) -> Div {
    div().pl(px(theme::space::S2)).child(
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
