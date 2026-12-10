//! The launcher's keyboard navigation: Tab and Shift-Tab across visible
//! controls, Up and Down through recent projects, Space and Return on the
//! focused control, Left and Right on format and frame rate, Return to act,
//! and Esc to close the form or return to the editor.

use super::details::RATES;
use super::form::Format;
use super::{LauncherView, Mode};
use crate::settings::Page;
use editor_ui::input::TextInput;
use editor_ui::theme::{self, radius};
use gpui::{
    div, prelude::*, px, App, Context, ElementId, Entity, FocusHandle, Focusable, KeyBinding,
    Keystroke, Window,
};

/// What Esc does in the launcher.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LauncherEscape {
    PutFormAway,
    GiveBack,
    Nothing,
}

/// What Esc does with a form open or not, a task running or not, and an
/// editor behind the launcher or not.
pub fn launcher_escape(form_open: bool, busy: bool, over_editor: bool) -> LauncherEscape {
    match (form_open, busy, over_editor) {
        (true, false, _) => LauncherEscape::PutFormAway,
        (true, true, _) => LauncherEscape::Nothing,
        (false, _, true) => LauncherEscape::GiveBack,
        (false, _, false) => LauncherEscape::Nothing,
    }
}

gpui::actions!(
    launcher,
    [
        NextControl,
        PreviousControl,
        Press,
        Choose,
        Back,
        ChosenUp,
        ChosenDown,
        Earlier,
        Later
    ]
);

pub(super) const CONTEXT: &str = "Launcher";
pub(super) const CONTROL: &str = "LauncherControl";
const RING: f32 = 2.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Field {
    Name,
    Location,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Stop {
    Settings,
    Cancel,
    Way(Option<Mode>),
    Field(Field),
    ChooseLocation,
    Format,
    Details,
    Rate,
    Act,
    Recent,
    ClearRecent,
}

impl Stop {
    pub(super) const FIXED: [Stop; 11] = [
        Stop::Settings,
        Stop::Cancel,
        Stop::Way(Some(Mode::New)),
        Stop::Way(None),
        Stop::ChooseLocation,
        Stop::Format,
        Stop::Details,
        Stop::Rate,
        Stop::Act,
        Stop::Recent,
        Stop::ClearRecent,
    ];
}

pub(super) fn bind_keys(cx: &mut App) {
    let bound = Keystroke::parse("tab").is_ok_and(|tab| {
        cx.all_bindings_for_input(&[tab])
            .iter()
            .any(|binding| binding.action().partial_eq(&NextControl))
    });
    if bound {
        return;
    }
    cx.bind_keys([
        KeyBinding::new("tab", NextControl, Some(CONTEXT)),
        KeyBinding::new("shift-tab", PreviousControl, Some(CONTEXT)),
        KeyBinding::new("enter", Choose, Some(CONTEXT)),
        KeyBinding::new("escape", Back, Some(CONTEXT)),
        KeyBinding::new("up", ChosenUp, Some(CONTEXT)),
        KeyBinding::new("down", ChosenDown, Some(CONTEXT)),
        KeyBinding::new("enter", Press, Some(CONTROL)),
        KeyBinding::new("space", Press, Some(CONTROL)),
        KeyBinding::new("left", Earlier, Some(CONTROL)),
        KeyBinding::new("right", Later, Some(CONTROL)),
    ]);
}

impl LauncherView {
    fn stop_order(&self) -> Vec<Stop> {
        let mut order = vec![Stop::Settings];
        if self.over_editor {
            order.push(Stop::Cancel);
        }
        order.extend([Stop::Way(Some(Mode::New)), Stop::Way(None)]);
        if self.mode == Some(Mode::New) {
            order.extend([
                Stop::Field(Field::Name),
                Stop::Field(Field::Location),
                Stop::ChooseLocation,
                Stop::Format,
                Stop::Details,
            ]);
            if self.details {
                order.push(Stop::Rate);
            }
            order.push(Stop::Act);
        }
        if !self.recent.is_empty() {
            order.extend([Stop::Recent, Stop::ClearRecent]);
        }
        order
    }

    fn field_input(&self, field: Field) -> Option<&Entity<TextInput>> {
        match field {
            Field::Name => Some(&self.name),
            Field::Location => Some(&self.location),
        }
    }

    pub(super) fn arrange(&mut self, cx: &App) {
        let order = self
            .stop_order()
            .into_iter()
            .filter_map(|stop| {
                let handle = match stop {
                    Stop::Field(field) => self.field_input(field)?.read(cx).focus_handle(cx),
                    stop => self.stops.get(&stop)?.clone(),
                };
                Some((stop, handle))
            })
            .collect();
        self.order = order;
    }

    fn focused(&self, window: &Window) -> Option<Stop> {
        self.order
            .iter()
            .find(|(_, handle)| handle.is_focused(window))
            .map(|(stop, _)| *stop)
    }

    pub(super) fn handle(&self, stop: Stop) -> Option<FocusHandle> {
        self.order
            .iter()
            .find(|(known, _)| *known == stop)
            .map(|(_, handle)| handle.clone())
    }

    fn step_focus(&mut self, by: isize, window: &mut Window, cx: &mut Context<Self>) {
        let order = &self.order;
        if order.is_empty() {
            return;
        }
        let count = order.len() as isize;
        let next = match order
            .iter()
            .position(|(_, handle)| handle.is_focused(window))
        {
            Some(at) => (at as isize + by).rem_euclid(count),
            None if by > 0 => 0,
            None => count - 1,
        };
        let handle = order[next as usize].1.clone();
        window.focus(&handle, cx);
        cx.notify();
    }

    fn step_chosen(&mut self, by: isize, window: &mut Window, cx: &mut Context<Self>) {
        match self.focused(window) {
            Some(Stop::Recent) if !self.recent.is_empty() => {
                let last = self.recent.len() as isize - 1;
                self.recent_chosen = (self.recent_chosen as isize + by).clamp(0, last) as usize;
                cx.notify();
            }
            Some(Stop::ClearRecent) | None if !self.recent.is_empty() => {
                if let Some(handle) = self.handle(Stop::Recent) {
                    window.focus(&handle, cx);
                }
                cx.notify();
            }
            _ => cx.propagate(),
        }
    }

    fn press(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(stop) = self.focused(window) else {
            return;
        };
        match stop {
            Stop::Settings => self.show_settings(Page::Chat, window, cx),
            Stop::Cancel => self.cancel(cx),
            Stop::Way(_) => {}
            Stop::ChooseLocation => self.choose_location(window, cx),
            Stop::Format | Stop::Rate => self.cycle(stop, 1, cx),
            Stop::Details => self.set_details(!self.details, cx),
            Stop::Act => self.choose(window, cx),
            Stop::Recent => self.open_chosen(window, cx),
            Stop::ClearRecent => self.clear_recent(window, cx),
            Stop::Field(_) => {}
        }
    }

    fn cycle(&mut self, stop: Stop, by: isize, cx: &mut Context<Self>) {
        let step = |at: usize, count: usize| (at as isize + by).rem_euclid(count as isize) as usize;
        match stop {
            Stop::Format => {
                let at = Format::ALL
                    .iter()
                    .position(|f| *f == self.format)
                    .unwrap_or(0);
                self.format = Format::ALL[step(at, Format::ALL.len())];
            }
            Stop::Rate => {
                let at = RATES.iter().position(|(r, _)| *r == self.rate).unwrap_or(0);
                self.rate = RATES[step(at, RATES.len())].0;
            }
            _ => return,
        }
        cx.notify();
    }

    fn arrow(&mut self, by: isize, window: &mut Window, cx: &mut Context<Self>) {
        match self.focused(window) {
            Some(stop @ (Stop::Format | Stop::Rate)) => self.cycle(stop, by, cx),
            _ => cx.propagate(),
        }
    }

    pub(super) fn ring(
        &self,
        stop: Stop,
        window: &Window,
        control: impl IntoElement,
    ) -> gpui::Stateful<gpui::Div> {
        let handle = self.handle(stop);
        let focused = handle
            .as_ref()
            .is_some_and(|handle| handle.is_focused(window));
        let mut ring = div()
            .id(ElementId::Name(format!("launcher-ring-{stop:?}").into()))
            .key_context(CONTROL)
            .flex_none()
            .p(px(RING))
            .rounded(px(radius::CONTROL + RING))
            .border_1()
            .border_color(if focused {
                theme::accent()
            } else {
                theme::with_alpha(theme::accent(), 0.0)
            })
            .child(control);
        if let Some(handle) = &handle {
            ring = ring.track_focus(handle);
        }
        ring
    }

    pub(super) fn with_keys(&self, column: impl IntoElement, cx: &Context<Self>) -> gpui::Div {
        div()
            .key_context(CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(
                cx.listener(|this, _: &NextControl, window, cx| this.step_focus(1, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &PreviousControl, window, cx| {
                    this.step_focus(-1, window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &Choose, window, cx| this.choose(window, cx)))
            .on_action(cx.listener(|this, _: &Back, window, cx| this.back(window, cx)))
            .on_action(
                cx.listener(|this, _: &ChosenUp, window, cx| this.step_chosen(-1, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ChosenDown, window, cx| this.step_chosen(1, window, cx)),
            )
            .on_action(cx.listener(|this, _: &Press, window, cx| this.press(window, cx)))
            .on_action(cx.listener(|this, _: &Earlier, window, cx| this.arrow(-1, window, cx)))
            .on_action(cx.listener(|this, _: &Later, window, cx| this.arrow(1, window, cx)))
            .size_full()
            .child(column)
    }
}
