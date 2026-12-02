//! Live Lookdev popover anchored over the stage transport's Neural controls:
//! lets the editor set a live prompt override, optional reference image path,
//! Still (1f) vs Clip (9f) mode, and Fast vs Crisp decode without editing the
//! shot recipe.

use editor_session::session::Session;
use editor_state::store::Connection;
use editor_ui::input::{InputEvent, TextInput};
use editor_ui::theme::{self, layout, motion as scene, text};
use editor_ui::ui;
use gpui::{
    div, prelude::*, px, AnimationExt, Context, DismissEvent, Entity, EventEmitter, FocusHandle,
    Focusable, MouseButton, Subscription, Window,
};

pub(super) struct LookdevView {
    session: Entity<Session>,
    prompt: Entity<TextInput>,
    reference: Entity<TextInput>,
    still: bool,
    fast: bool,
    bg_preserve: bool,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DismissEvent> for LookdevView {}

impl Focusable for LookdevView {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl LookdevView {
    pub(super) fn new(
        session: Entity<Session>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let neural = session.read(cx).state.neural.clone();
        let initial_prompt = neural.prompt.clone().unwrap_or_default();
        let initial_ref = neural.reference.clone().unwrap_or_default();
        let prompt = cx.new(|cx| {
            let mut input = TextInput::new(
                cx,
                "Lighting, materials, mood… (blank uses shot/default prompt)",
            )
            .multiline()
            .max_height(px(46.0));
            if !initial_prompt.is_empty() {
                input.set_text(initial_prompt, cx);
            }
            input
        });
        let reference = cx.new(|cx| {
            let mut input = TextInput::new(cx, "Optional image path (e.g. refs/mood.png)")
                .with_style(text::CONTROL);
            if !initial_ref.is_empty() {
                input.set_text(initial_ref, cx);
            }
            input
        });
        let subscriptions = vec![
            cx.subscribe_in(
                &prompt,
                window,
                |this, _, event: &InputEvent, _, cx| match event {
                    InputEvent::Submit => this.apply(cx),
                    InputEvent::Cancel => cx.emit(DismissEvent),
                    InputEvent::Changed => cx.notify(),
                },
            ),
            cx.subscribe_in(
                &reference,
                window,
                |this, _, event: &InputEvent, _, cx| match event {
                    InputEvent::Submit => this.apply(cx),
                    InputEvent::Cancel => cx.emit(DismissEvent),
                    InputEvent::Changed => cx.notify(),
                },
            ),
        ];
        Self {
            session,
            prompt,
            reference,
            still: neural.still,
            fast: neural.fast(),
            bg_preserve: neural.bg_preserve,
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
        }
    }

    pub(super) fn focus(&self, window: &mut Window, cx: &gpui::App) {
        self.prompt.read(cx).focus(window);
    }

    fn apply(&mut self, cx: &mut Context<Self>) {
        let prompt = self.prompt.read(cx).text().trim().to_owned();
        let reference = self.reference.read(cx).text().trim().to_owned();
        let decode = if self.fast { "surrogate" } else { "vae" };
        let still = self.still;
        let bg_preserve = self.bg_preserve;
        self.session.update(cx, |session, cx| {
            session.set_neural_options(
                true,
                Some(decode),
                Some(still),
                Some(bg_preserve),
                Some(&prompt),
                Some(&reference),
            );
            cx.notify();
        });
        cx.emit(DismissEvent);
    }

    fn clear(&mut self, cx: &mut Context<Self>) {
        self.prompt.update(cx, |input, cx| input.set_text("", cx));
        self.reference
            .update(cx, |input, cx| input.set_text("", cx));
        self.bg_preserve = true;
        let decode = if self.fast { "surrogate" } else { "vae" };
        let still = self.still;
        self.session.update(cx, |session, cx| {
            if session.state.neural.active {
                session.set_neural_options(
                    true,
                    Some(decode),
                    Some(still),
                    Some(true),
                    Some(""),
                    Some(""),
                );
            } else {
                session.state.neural.prompt = None;
                session.state.neural.reference = None;
                session.state.neural.bg_preserve = true;
            }
            cx.notify();
        });
        cx.notify();
    }
}

impl Render for LookdevView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let connected = self.session.read(cx).state.connection == Connection::Connected;
        let prompt_focused = self.prompt.read(cx).focus_handle(cx).is_focused(window);
        let ref_focused = self.reference.read(cx).focus_handle(cx).is_focused(window);
        let has_any = !self.prompt.read(cx).text().trim().is_empty()
            || !self.reference.read(cx).text().trim().is_empty()
            || self.session.read(cx).state.neural.has_custom_look();
        let mode_hint = if self.still {
            "1f still · playhead"
        } else {
            "9f clip"
        };

        let mode_chip = |id: &'static str, label: &'static str, selected: bool| {
            let mut btn = ui::button(id, label).small();
            if selected {
                btn = btn.primary();
            } else {
                btn = btn.ghost();
            }
            btn
        };

        div()
            .id("neural-lookdev-popover")
            .track_focus(&self.focus_handle)
            .key_context(ui::PANEL)
            .on_action(
                cx.listener(|_, _: &editor_session::commands::Escape, _, cx| cx.emit(DismissEvent)),
            )
            .relative()
            .w(px(layout::LOOKDEV_WIDTH))
            .p(px(theme::space::S12))
            .flex()
            .flex_col()
            .gap(px(theme::space::S8))
            .rounded(px(theme::radius::CARD))
            .bg(theme::card())
            .border_1()
            .border_color(theme::line2())
            .shadow_lg()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down_out(cx.listener(|_, _, _, cx| cx.emit(DismissEvent)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(ui::label("Live Lookdev", text::BODY_NAME, theme::ink()))
                    .child(ui::label(mode_hint, text::META, theme::ink3())),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(theme::space::S4))
                    .child(ui::label("Prompt", text::META, theme::ink2()))
                    .child(
                        div()
                            .h(px(54.0))
                            .px(px(theme::space::S8))
                            .py(px(theme::space::S6))
                            .rounded(px(theme::radius::CONTROL))
                            .bg(theme::raised())
                            .border_1()
                            .border_color(if prompt_focused {
                                theme::accent()
                            } else {
                                theme::line2()
                            })
                            .overflow_hidden()
                            .child(self.prompt.clone()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(theme::space::S4))
                    .child(ui::label("Reference image", text::META, theme::ink2()))
                    .child(
                        div()
                            .h(px(28.0))
                            .px(px(theme::space::S8))
                            .flex()
                            .items_center()
                            .rounded(px(theme::radius::CONTROL))
                            .bg(theme::raised())
                            .border_1()
                            .border_color(if ref_focused {
                                theme::accent()
                            } else {
                                theme::line2()
                            })
                            .overflow_hidden()
                            .child(self.reference.clone()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(theme::space::S4))
                    .child(
                        mode_chip("lookdev-mode-still", "Still", self.still)
                            .tooltip("1-frame playhead lookdev (zero FFmpeg, fastest)")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.still = true;
                                cx.notify();
                            })),
                    )
                    .child(
                        mode_chip("lookdev-mode-clip", "Clip", !self.still)
                            .tooltip("Short motion preview clip")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.still = false;
                                cx.notify();
                            })),
                    )
                    .child(ui::hairline(false).h(px(14.0)).mx(px(theme::space::S2)))
                    .child(
                        mode_chip("lookdev-decode-fast", "Fast", self.fast)
                            .tooltip("Fast decode (scene-adaptive ridge surrogate)")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.fast = true;
                                cx.notify();
                            })),
                    )
                    .child(
                        mode_chip("lookdev-decode-crisp", "Crisp", !self.fast)
                            .tooltip("Crisp decode (3D VAE)")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.fast = false;
                                cx.notify();
                            })),
                    )
                    .child(ui::hairline(false).h(px(14.0)).mx(px(theme::space::S2)))
                    .child(
                        mode_chip("lookdev-bg-preserve", "Keep BG", self.bg_preserve)
                            .tooltip(
                                "Preserve untouched real background via 3D-masked dual-stream VACE",
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.bg_preserve = !this.bg_preserve;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(theme::space::S6))
                    .child(
                        ui::button("lookdev-clear", "Reset")
                            .small()
                            .ghost()
                            .disabled(!has_any)
                            .tooltip("Clear custom prompt and reference")
                            .on_click(cx.listener(|this, _, _, cx| this.clear(cx))),
                    )
                    .child(
                        ui::button("lookdev-apply", "Apply")
                            .small()
                            .primary()
                            .disabled(!connected)
                            .reason("Connect to kerfd to render live neural preview")
                            .tooltip("Apply lookdev and render live preview")
                            .key("↩")
                            .on_click(cx.listener(|this, _, _, cx| this.apply(cx))),
                    ),
            )
            .with_animation(
                "lookdev-popover-open",
                editor_ui::motion::animation(scene::FADE),
                |card, t| card.opacity(t).top(px(scene::MENU_RISE * (1.0 - t))),
            )
    }
}
