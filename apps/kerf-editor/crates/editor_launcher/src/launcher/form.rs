//! The ways to begin (New Project and Open Folder…) and the New Project form.

use super::keys::{Stop, CONTROL};
use super::plan::{details_problem, expanded, folder_name, home_relative};
use super::{choose_paths, LauncherView, Mode, Picked};
use editor_ui::icons::Icon;
use editor_ui::input::TextInput;
use editor_ui::motion;
use editor_ui::theme::{self, height, radius, text};
use editor_ui::ui;
use gpui::{
    div, prelude::*, px, AnimationExt, AnyElement, App, Context, ElementId, Entity, Focusable,
    MouseButton, PathPromptOptions, Window,
};
use std::path::PathBuf;

/// A new project's frame format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Format {
    Standard,
    Vertical,
    Square,
}

impl Format {
    pub(super) const ALL: [Format; 3] = [Format::Standard, Format::Vertical, Format::Square];

    pub(super) fn label(self) -> &'static str {
        match self {
            Format::Standard => "16:9",
            Format::Vertical => "9:16",
            Format::Square => "1:1",
        }
    }

    fn size(self) -> &'static str {
        match self {
            Format::Standard => "1920 × 1080",
            Format::Vertical => "1080 × 1920",
            Format::Square => "1080 × 1080",
        }
    }

    pub(super) fn wire(self) -> &'static str {
        match self {
            Format::Standard => "standard",
            Format::Vertical => "vertical",
            Format::Square => "square",
        }
    }
}

/// A form's labels stand in a column this wide.
pub(super) const FORM_LABEL: f32 = 96.0;

pub(super) fn form_row(label: &'static str, control: impl IntoElement) -> gpui::AnyElement {
    form_row_owned(label.to_owned(), control)
}

pub(super) fn form_row_owned(label: String, control: impl IntoElement) -> gpui::AnyElement {
    div()
        .flex()
        .items_center()
        .gap(px(theme::space::S12))
        .child(
            ui::label(label, text::CONTROL, theme::ink2())
                .w(px(FORM_LABEL))
                .flex_none(),
        )
        .child(div().flex_1().min_w_0().flex().child(control))
        .into_any_element()
}

/// A text field in its frame, ringed in the accent while focused.
pub fn field(input: &Entity<TextInput>, window: &Window, cx: &App) -> gpui::Div {
    let handle = input.read(cx).focus_handle(cx);
    let focused = handle.is_focused(window);
    div()
        .h(px(height::H28))
        .flex()
        .items_center()
        .px(px(theme::space::S8))
        .overflow_hidden()
        .rounded(px(radius::CONTROL))
        .bg(theme::well())
        .border_1()
        .border_color(if focused {
            theme::accent()
        } else {
            theme::line2()
        })
        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
            window.focus(&handle, cx);
            window.prevent_default();
        })
        .child(input.clone())
}

impl LauncherView {
    fn way(
        &self,
        mode: Option<Mode>,
        icon: Icon,
        title: &'static str,
        hint: &'static str,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let on = mode.is_some() && mode == self.mode;
        let idle = self.busy.is_none();
        let handle = self.handle(Stop::Way(mode));
        let focused = handle
            .as_ref()
            .is_some_and(|handle| handle.is_focused(window));
        let mut way = div()
            .id(title)
            .key_context(CONTROL)
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(theme::space::S6))
            .p(px(theme::space::S16))
            .rounded(px(radius::CARD))
            .bg(if on || focused {
                theme::card()
            } else {
                theme::chrome()
            })
            .border_1()
            .border_color(if on || focused {
                theme::accent()
            } else {
                theme::line()
            })
            .when(idle, |way| {
                way.cursor_pointer().hover(|style| {
                    style.bg(theme::card()).border_color(if on {
                        theme::accent()
                    } else {
                        theme::lineh()
                    })
                })
            })
            .child(icon.view(
                20.0,
                if on {
                    theme::accent_ink()
                } else {
                    theme::ink2()
                },
            ))
            .child(ui::label(
                title,
                text::TITLE,
                if idle { theme::ink() } else { theme::dis() },
            ))
            .child(ui::label(hint, text::CONTROL, theme::ink3()))
            .on_click(cx.listener(move |this, _, window, cx| match mode {
                Some(mode) => this.choose_mode(mode, window, cx),
                None => this.open_folder(window, cx),
            }));
        if let Some(handle) = &handle {
            way = way.track_focus(handle);
        }
        way
    }

    /// Two clean primary actions side by side: New Project and Open Folder….
    pub(super) fn ways(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement + use<> {
        div()
            .mt(px(28.0))
            .flex()
            .gap(px(theme::space::S12))
            .child(self.way(
                Some(Mode::New),
                Icon::Plus,
                "New Project",
                "Start fresh in a folder of its own",
                window,
                cx,
            ))
            .child(self.way(
                None,
                Icon::Folder,
                "Open Folder…",
                "Open a project or a folder of footage",
                window,
                cx,
            ))
    }

    pub(super) fn choose_mode(&mut self, mode: Mode, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        self.problem = None;
        if self.mode == Some(mode) {
            self.mode = None;
            window.focus(&self.focus_handle, cx);
        } else {
            self.mode = Some(mode);
            match mode {
                Mode::New => {
                    let name_focus = self.name.focus_handle(cx);
                    window.focus(&name_focus, cx);
                }
            }
        }
        cx.notify();
    }

    pub(super) fn choose(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        match self.mode {
            Some(Mode::New) => self.create(cx),
            None => self.open_chosen(window, cx),
        }
    }

    fn location_row(&self, window: &Window, cx: &Context<Self>) -> gpui::Div {
        let idle = self.busy.is_none();
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(theme::space::S8))
            .child(field(&self.location, window, cx).flex_1())
            .child(
                self.ring(
                    Stop::ChooseLocation,
                    window,
                    ui::button("launcher-location", "Choose…")
                        .disabled(!idle)
                        .on_click(
                            cx.listener(|this, _, window, cx| this.choose_location(window, cx)),
                        ),
                ),
            )
    }

    pub(super) fn choose_location(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let chosen = choose_paths(
            cx,
            PathPromptOptions {
                files: false,
                directories: true,
                multiple: false,
                prompt: Some("Choose".into()),
            },
        );
        cx.spawn_in(window, async move |this, cx| {
            let chosen = chosen.await;
            let _ = this.update(cx, |this, cx| match chosen {
                Picked::Paths(paths) => {
                    if let Some(folder) = paths.into_iter().next() {
                        this.location
                            .update(cx, |input, cx| input.set_text(home_relative(&folder), cx));
                    }
                }
                Picked::Failed(error) => {
                    this.problem = Some(
                        format!("No folder chooser could open: {error}; type the folder instead")
                            .into(),
                    );
                    cx.notify();
                }
                Picked::Unusable(words) => {
                    this.problem = Some(words.into());
                    cx.notify();
                }
                Picked::Nothing => {}
            });
        })
        .detach();
    }

    pub(super) fn location(&self, cx: &App) -> PathBuf {
        expanded(self.location.read(cx).text().trim())
    }

    pub(super) fn form_problem(&self, cx: &App) -> Option<String> {
        match self.mode? {
            Mode::New => details_problem(self.name.read(cx).text(), &self.location(cx)),
        }
    }

    pub(super) fn form(
        &self,
        mode: Mode,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let idle = self.busy.is_none();
        let problem = if idle { self.form_problem(cx) } else { None };
        let location = self.location(cx);
        let folder = folder_name(self.name.read(cx).text());
        let mut rows: Vec<AnyElement> = vec![
            form_row("Name", field(&self.name, window, cx).flex_1()),
            form_row("Location", self.location_row(window, cx)),
            self.format_row(window, cx),
        ];
        rows.extend(self.details_rows(window, cx));
        let destination = if folder.is_empty() {
            String::new()
        } else {
            format!("Creates {}", home_relative(&location.join(folder)))
        };
        let (foot, foot_ink) = match &problem {
            Some(problem) => (problem.clone(), theme::warn()),
            None => (destination, theme::ink3()),
        };
        let act = self.act(
            "launcher-create",
            "Create Project",
            problem,
            idle,
            window,
            cx,
        );
        div()
            .mt(px(theme::space::S12))
            .flex()
            .flex_col()
            .gap(px(theme::space::S12))
            .p(px(theme::space::S16))
            .rounded(px(radius::CARD))
            .bg(theme::chrome())
            .border_1()
            .border_color(theme::line())
            .children(rows)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(theme::space::S12))
                    .pt(px(theme::space::S4))
                    .child(ui::line(foot, text::CONTROL, foot_ink).flex_1().min_w_0())
                    .child(act),
            )
            .with_animation(
                ElementId::Name(format!("launcher-form-{mode:?}").into()),
                motion::animation(theme::motion::APPEAR),
                |form, t| form.opacity(t),
            )
    }

    fn format_row(&self, window: &Window, cx: &Context<Self>) -> AnyElement {
        let formats = Format::ALL.map(|format| (format, format.label()));
        form_row(
            "Format",
            div()
                .flex()
                .items_center()
                .gap(px(theme::space::S12))
                .child(self.ring(
                    Stop::Format,
                    window,
                    ui::segmented(
                        "launcher-format",
                        &formats,
                        self.format,
                        Self::chooser(cx, |this, format, _, cx| {
                            this.format = format;
                            cx.notify();
                        }),
                    ),
                ))
                .child(ui::label(self.format.size(), text::CONTROL, theme::ink3())),
        )
    }

    fn act(
        &self,
        act_id: &'static str,
        act_words: &'static str,
        problem: Option<String>,
        idle: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let act_button = ui::button(act_id, act_words)
            .primary()
            .disabled(!idle || problem.is_some())
            .on_click(cx.listener(|this, _, window, cx| this.choose(window, cx)));
        let act_button = match problem {
            Some(why) => act_button.reason(why),
            None => act_button,
        };
        div()
            .id("launcher-act-why")
            .child(self.ring(Stop::Act, window, act_button))
    }

    pub(super) fn chooser<T, F>(
        cx: &Context<Self>,
        choose: F,
    ) -> impl Fn(T, &mut Window, &mut App) + 'static + use<T, F>
    where
        T: Copy + 'static,
        F: Fn(&mut Self, T, &mut Window, &mut Context<Self>) + 'static,
    {
        let this = cx.entity().downgrade();
        move |value, window, cx| {
            let _ = this.update(cx, |this, cx| choose(this, value, window, cx));
        }
    }
}
