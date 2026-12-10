//! Details under a new project's name and place: the frame rate, and a
//! one-line summary when folded.

use super::form::{form_row, FORM_LABEL};
use super::keys::Stop;
use super::plan::home_relative;
use super::LauncherView;
use editor_ui::icons::Icon;
use editor_ui::motion;
use editor_ui::theme::{self, text};
use editor_ui::ui;
use gpui::{div, prelude::*, px, AnimationExt, AnyElement, App, Context, ElementId, Window};

/// The frame rates a new project can have, as documents write them.
pub(super) const RATES: [(&str, &str); 6] = [
    ("23.976", "23.976"),
    ("24", "24"),
    ("25", "25"),
    ("29.97", "29.97"),
    ("30", "30"),
    ("60", "60"),
];

impl LauncherView {
    /// Details unfolded or folded, kept for the next time.
    pub(super) fn set_details(&mut self, open: bool, cx: &mut Context<Self>) {
        self.details = open;
        self.prefs.refresh();
        self.prefs.launcher_details = open;
        self.prefs.save();
        cx.notify();
    }

    /// What Create makes, in one line.
    fn summary(&self, cx: &App) -> String {
        let name = self.name.read(cx).text().trim().to_owned();
        let mut summary = vec![if name.is_empty() {
            "Create an unnamed project".to_owned()
        } else {
            format!("Create “{name}”")
        }];
        summary.push(self.format.label().to_owned());
        summary.push(format!("{} fps", self.rate));
        summary.push(home_relative(&self.location(cx)));
        summary.join(" · ")
    }

    pub(super) fn details_rows(&self, window: &Window, cx: &Context<Self>) -> Vec<AnyElement> {
        let mut rows = vec![self.details_toggle(window, cx)];
        if !self.details {
            return rows;
        }
        rows.push(
            div()
                .child(self.rate_row(window, cx))
                .with_animation(
                    ElementId::named_usize("launcher-details-in", 1),
                    motion::animation(theme::motion::APPEAR),
                    |row, t| row.opacity(t),
                )
                .into_any_element(),
        );
        rows
    }

    fn details_toggle(&self, window: &Window, cx: &Context<Self>) -> AnyElement {
        let toggle = div()
            .id("launcher-details")
            .flex()
            .items_center()
            .gap(px(theme::space::S4))
            .cursor_pointer()
            .child(
                if self.details {
                    Icon::ChevronDown
                } else {
                    Icon::ChevronRight
                }
                .view(12.0, theme::ink2()),
            )
            .child(ui::label("Details", text::CONTROL, theme::ink2()))
            .on_click(cx.listener(|this, _, _, cx| this.set_details(!this.details, cx)));
        div()
            .flex()
            .items_center()
            .gap(px(theme::space::S12))
            .child(
                self.ring(Stop::Details, window, toggle)
                    .w(px(FORM_LABEL))
                    .flex_none(),
            )
            .when(!self.details, |row| {
                row.child(
                    ui::line(self.summary(cx), text::CONTROL, theme::ink3())
                        .flex_1()
                        .min_w_0(),
                )
            })
            .into_any_element()
    }

    fn rate_row(&self, window: &Window, cx: &Context<Self>) -> AnyElement {
        form_row(
            "Frame rate",
            div()
                .flex()
                .items_center()
                .gap(px(theme::space::S12))
                .child(self.ring(
                    Stop::Rate,
                    window,
                    ui::segmented(
                        "launcher-rate",
                        &RATES,
                        self.rate,
                        Self::chooser(cx, |this, rate, _, cx| {
                            this.rate = rate;
                            cx.notify();
                        }),
                    ),
                ))
                .child(ui::label("fps", text::CONTROL, theme::ink3())),
        )
    }
}
