//! Project creation task: runs Create on a background bridge task, polls
//! until it completes, and shows status or errors cleanly below the form.

use super::plan::{folder_name, Plan};
use super::LauncherView;
use editor_ui::theme::{self, text};
use editor_ui::ui;
use gpui::{div, prelude::*, px, App, Context};
use kerf_bridge::{TaskDone, TaskStatus};
use serde_json::Value;
use std::time::Duration;

pub(super) const TASK_POLL: Duration = theme::motion::TASK_POLL;

impl LauncherView {
    fn plan(&self, cx: &App) -> Plan {
        Plan {
            name: self.name.read(cx).text().trim().to_owned(),
            location: self.location(cx),
            template: self.format.wire().to_owned(),
            rate: self.rate.to_owned(),
            kerfd: self.kerfd.clone(),
        }
    }

    pub(super) fn create(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() || self.form_problem(cx).is_some() {
            return;
        }
        let plan = self.plan(cx);
        let folder = folder_name(&plan.name);
        let message = format!("Making {folder}…");
        self.remember(self.mode);
        self.run(plan.request(), message, true, cx);
    }

    fn run(&mut self, request: Value, message: String, made: bool, cx: &mut Context<Self>) {
        self.busy = Some(message.into());
        self.problem = None;
        let task = kerf_bridge::Task::start(request);
        self._task = Some(cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(TASK_POLL).await;
            let status = task.status();
            let running = matches!(status, TaskStatus::Running { .. });
            let followed = this.update(cx, |this, cx| this.task_status(&status, made, cx));
            if followed.is_err() || !running {
                break;
            }
        }));
        cx.notify();
    }

    fn task_status(&mut self, status: &TaskStatus, made: bool, cx: &mut Context<Self>) {
        match status {
            TaskStatus::Running { message } => {
                if let Some(message) = message.as_ref().filter(|message| !message.is_empty()) {
                    self.busy = Some(message.clone().into());
                }
            }
            TaskStatus::Done(done) => {
                self.busy = None;
                match done {
                    TaskDone::Project(created) if !created.path.as_os_str().is_empty() => {
                        let warnings = created.warnings.clone();
                        self.open(created.path.clone(), made.then_some(true), warnings, cx)
                    }
                    _ => self.problem = Some("The task finished without a project folder".into()),
                }
            }
            TaskStatus::Failed { error } => {
                self.busy = None;
                self.problem = Some(error.clone().into());
            }
        }
        cx.notify();
    }

    pub(super) fn status(&self) -> Option<impl IntoElement + use<>> {
        if let Some(busy) = &self.busy {
            let dot = ui::dot(theme::activity::gpu(), 6.0);
            return Some(
                div()
                    .mt(px(theme::space::S12))
                    .flex()
                    .items_center()
                    .gap(px(theme::space::S8))
                    .child(dot)
                    .child(
                        ui::label(busy.clone(), text::CONTROL, theme::ink2())
                            .flex_1()
                            .min_w_0(),
                    ),
            );
        }
        self.problem.as_ref().map(|problem| {
            div()
                .mt(px(theme::space::S12))
                .flex()
                .items_center()
                .gap(px(theme::space::S8))
                .child(ui::dot(theme::neg(), 6.0))
                .child(
                    ui::label(problem.clone(), text::CONTROL, theme::neg())
                        .flex_1()
                        .min_w_0(),
                )
        })
    }
}
