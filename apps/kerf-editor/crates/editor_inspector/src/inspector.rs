//! The chosen clip's inspector, beside the picture: its name and where it
//! sits, a generator's parameters, its properties, its effects and their
//! parameters, and its masks. And the toolbar's format bank.
//!
//! Nothing here keeps an editable copy of the clip. Every field draws what
//! the newest snapshot says (its timeline, kept from the bridge's `state`
//! event), and a change goes back to kerfd as one typed edit: `set`,
//! `fx-add`, `fx-set`, `fx-remove` or `set-sequence`. While a slider is
//! dragged it shows where the pointer has it; the picture changes only when
//! the edit comes back as a new snapshot.

mod catalog;
mod choice;
mod clip;
mod effects;
mod fields;
mod format_bank;
mod keyframes;
mod number;
mod sections;
mod values;

pub use choice::{
    choice_is_compact, choice_menu_opens_up, choice_menu_shift, choice_menu_stays, choice_rows,
    choice_sends, scroll_to_show,
};
pub use format_bank::{format_beside, format_index, FormatBank};
pub use keyframes::{
    clip_frame_of, key_at_frame, next_key_frame, prev_key_frame, toggle_keyframe, upsert_keyframe,
};

use choice::ChoiceMenu;
use clip::{Field, Inspected};
use editor_session::session::{BridgeEvent, Session};
use editor_state::model::{EditParam, Timeline, ViewParam};
use editor_ui::input::{InputEvent, TextInput};
use editor_ui::theme::{self, radius, space, text};
use editor_ui::ui;
use effects::Adding;
use fields::{TextField, TypedIn};
use gpui::{
    div, prelude::*, px, AnyElement, Bounds, Context, Entity, FocusHandle, Focusable, MouseButton,
    Pixels, RenderImage, ScrollHandle, Subscription, Window,
};
use kerf_bridge::{Command, EditOp, Event};
use number::{Drag, Pending, Typing};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

/// The chosen clip's inspector, beside the picture.
pub struct InspectorView {
    session: Entity<Session>,
    /// The newest snapshot's timeline, as the bridge sent it.
    timeline: Option<Timeline>,
    revision: u64,
    asked_for_state: bool,
    /// The clip the fields are for.
    clip: Option<String>,
    name: Entity<TextInput>,
    name_sent: Option<String>,
    number: Entity<TextInput>,
    typing: Option<Typing>,
    drag: Option<Drag>,
    pending: Option<Pending>,
    texts: HashMap<Field, TextField>,
    /// The field of words that had the keys as the inspector last drew.
    typed_in: Option<TypedIn>,
    /// Where each slider's rail was drawn, left and width.
    rails: Rc<RefCell<HashMap<Field, (f32, f32)>>>,
    /// Groups opened or closed by hand.
    groups: HashMap<String, bool>,
    /// Effects folded to their heads, by their place in the stack.
    folded: HashSet<usize>,
    /// The colour whose palette is open.
    palette: Option<Field>,
    /// The choice whose menu (the kit's) is open.
    choice_menu: Option<ChoiceMenu>,
    /// Each choice button's (a Tab stop), by its field; given the keys, it
    /// is scrolled into sight.
    choice_focus: HashMap<Field, (FocusHandle, Subscription)>,
    /// Where each choice button was laid out: its menu opens there, as wide.
    choice_bounds: Rc<RefCell<HashMap<Field, Bounds<Pixels>>>>,
    /// Return or Space went down on this choice's button: as it comes up,
    /// its menu opens.
    choice_armed: Option<Field>,
    adding: Option<Adding>,
    addings_opened: u64,
    /// Batch key of the active `Command::EffectPreviews` request for `Add Effect…`.
    fx_preview_key: Option<String>,
    /// Decoded live effect preview thumbnails keyed by effect id (`kernel.fx`, etc.).
    fx_thumbs: HashMap<String, Arc<RenderImage>>,
    /// The body's scroll, back at the top for each clip chosen.
    scroll: ScrollHandle,
    /// Where the playhead was on the clip last inspected ([`Inspected::at`]).
    at_drawn: Cell<Option<f64>>,
    _subscriptions: Vec<Subscription>,
}

impl InspectorView {
    pub fn new(session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name = cx.new(|cx| TextInput::new(cx, "Clip name").with_style(text::BODY_NAME));
        let number = cx.new(|cx| TextInput::new(cx, "").with_style(text::TIMECODE));
        let name_focus = name.focus_handle(cx);
        let number_focus = number.focus_handle(cx);
        let playhead = session.read(cx).playhead.clone();
        let subscriptions = vec![
            cx.observe(&session, Self::session_notified),
            // What the clip is at the playhead: drawn again only when the
            // playhead is at another of the clip's frames, not for each of
            // playback's frames with no clip chosen or the playhead off it.
            cx.observe(&playhead, |this, _, cx| {
                if this.clip_time(cx) != this.at_drawn.get() {
                    cx.notify();
                }
            }),
            cx.subscribe(&session, Self::bridge_event),
            cx.subscribe_in(
                &name,
                window,
                |this, _, event: &InputEvent, window, cx| match event {
                    InputEvent::Submit => this.commit_name(cx),
                    InputEvent::Cancel => {
                        this.revert_name(cx);
                        window.blur();
                    }
                    InputEvent::Changed => {}
                },
            ),
            cx.on_blur(&name_focus, window, |this, _, cx| {
                this.left(&TypedIn::Name);
                this.commit_name(cx);
            }),
            cx.subscribe_in(
                &number,
                window,
                |this, _, event: &InputEvent, _, cx| match event {
                    InputEvent::Submit => this.commit_typed(cx),
                    InputEvent::Cancel => {
                        this.typing = None;
                        cx.notify();
                    }
                    InputEvent::Changed => {}
                },
            ),
            cx.on_blur(&number_focus, window, |this, _, cx| this.commit_typed(cx)),
        ];
        Self {
            session,
            timeline: None,
            revision: 0,
            asked_for_state: false,
            clip: None,
            name,
            name_sent: None,
            number,
            typing: None,
            drag: None,
            pending: None,
            texts: HashMap::new(),
            typed_in: None,
            rails: Rc::default(),
            groups: HashMap::new(),
            folded: HashSet::new(),
            palette: None,
            choice_menu: None,
            choice_focus: HashMap::new(),
            choice_bounds: Rc::default(),
            choice_armed: None,
            adding: None,
            addings_opened: 0,
            fx_preview_key: None,
            fx_thumbs: HashMap::new(),
            scroll: ScrollHandle::new(),
            at_drawn: Cell::new(None),
            _subscriptions: subscriptions,
        }
    }

    fn session_notified(&mut self, session: Entity<Session>, cx: &mut Context<Self>) {
        // The snapshot came before this view listened: ask for it again, once.
        let missing = self.timeline.is_none() && session.read(cx).state.has_snapshot;
        if missing && !self.asked_for_state {
            self.asked_for_state = true;
            session.update(cx, |session, _| {
                session.send(Command::Refresh);
            });
        }
        cx.notify();
    }

    fn bridge_event(&mut self, _: Entity<Session>, event: &BridgeEvent, cx: &mut Context<Self>) {
        match &*event.0 {
            Event::State { snapshot } => {
                let revision = snapshot.revision;
                self.timeline = Some(snapshot.timeline.clone());
                if revision != self.revision {
                    self.forget_sent();
                }
                if self
                    .pending
                    .as_ref()
                    .is_some_and(|pending| pending.revision != revision)
                {
                    self.pending = None;
                }
                self.revision = revision;
                cx.notify();
            }
            Event::Error(_) => {
                // A refused edit leaves the clip as it was: show it so.
                self.pending = None;
                self.forget_sent();
                cx.notify();
            }
            Event::EffectPreview(preview) => {
                self.hear_fx_preview(preview, cx);
            }
            _ => {}
        }
    }

    fn forget_sent(&mut self) {
        self.name_sent = None;
        for field in self.texts.values_mut() {
            field.sent = None;
        }
    }

    fn inspected(&self, cx: &Context<Self>) -> Option<Inspected> {
        let session = self.session.read(cx);
        let id = self.clip.as_deref()?;
        Inspected::find(
            self.timeline.as_ref()?,
            id,
            session.state.position,
            session.selection.len(),
        )
    }

    /// Where the playhead is on the clip inspected, as [`Inspected::at`]
    /// says it; None with no clip.
    fn clip_time(&self, cx: &Context<Self>) -> Option<f64> {
        let position = self.session.read(cx).state.position;
        clip::time_on(self.timeline.as_ref()?, self.clip.as_deref()?, position)
    }

    fn edit_ops(&mut self, ops: Vec<EditOp>, cx: &mut Context<Self>) {
        self.session.update(cx, |session, cx| {
            session.edit_ops(ops);
            cx.notify();
        });
    }

    fn set_param(&mut self, clip: &str, field: &Field, value: EditParam, cx: &mut Context<Self>) {
        // When the target field is already keyframed and the user edits its value live at the
        // playhead, upsert a keyframe at the current clip-local frame instead of discarding the
        // existing animation curve.
        let param = match value {
            EditParam::Value(v) => {
                let keyed = self.inspected(cx).filter(|c| c.id == clip).and_then(|c| {
                    let (_, set) = c.lookup(field)?;
                    matches!(set, Some(ViewParam::Keyed(_))).then(|| {
                        let frame = keyframes::clip_frame_of(c.at, c.fps);
                        keyframes::upsert_keyframe(set.as_ref(), frame, v.clone())
                    })
                });
                keyed.unwrap_or(EditParam::Value(v))
            }
            other => other,
        };
        self.edit_ops(vec![field.op(clip, param)], cx);
    }

    /// Seeks playback to `start_frame + frame` at `fps`.
    fn seek_clip_frame(&mut self, start_frame: i64, frame: i64, fps: f64, cx: &mut Context<Self>) {
        let target_sec = ((start_frame + frame).max(0) as f64 / fps.max(1.0)).max(0.0);
        self.session.update(cx, |session, cx| {
            session.seek(target_sec, false);
            cx.notify();
        });
    }

    /// Toggles a keyframe for `field` at the current clip-local playhead frame.
    fn toggle_keyframe_at_playhead(
        &mut self,
        clip_id: &str,
        field: &Field,
        cx: &mut Context<Self>,
    ) {
        let Some(clip) = self.inspected(cx).filter(|c| c.id == clip_id) else {
            return;
        };
        let Some((param, set)) = clip.lookup(field) else {
            return;
        };
        let current = clip::held(param, set.as_ref(), clip.at).value;
        let frame = keyframes::clip_frame_of(clip.at, clip.fps);
        let next = keyframes::toggle_keyframe(set.as_ref(), frame, current);
        self.edit_ops(vec![field.op(clip_id, next)], cx);
    }

    /// Another clip is chosen: what was typed for the last one goes to it
    /// first, and the fields start again.
    fn choose(&mut self, clip: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        if self.clip.is_some() {
            if self.name.focus_handle(cx).is_focused(window) {
                self.commit_name(cx);
            }
            let focused: Vec<Field> = self
                .texts
                .iter()
                .filter(|(_, field)| field.input.focus_handle(cx).is_focused(window))
                .map(|(key, _)| key.clone())
                .collect();
            for key in focused {
                self.commit_text(&key, cx);
            }
            self.commit_typed(cx);
        }
        self.clip = clip;
        self.texts.clear();
        self.rails.borrow_mut().clear();
        self.typing = None;
        self.drag = None;
        self.pending = None;
        self.palette = None;
        self.close_choice(window, cx);
        self.choice_bounds.borrow_mut().clear();
        self.adding = None;
        self.fx_preview_key = None;
        self.fx_thumbs.clear();
        self.folded.clear();
        self.scroll.set_offset(gpui::point(px(0.0), px(0.0)));
        self.name_sent = None;
        let name = self.inspected(cx).map(|clip| clip.name).unwrap_or_default();
        self.name.update(cx, |input, cx| input.set_text(name, cx));
    }
}

impl Render for InspectorView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Only as it draws: what the inspector holds for its clip (folded
        // cards, its scroll, a list open, what is typed) stays while it is
        // put away, whatever is chosen meanwhile, until it shows another
        // clip; and a field left as it goes keeps what was typed for it.
        self.commit_left(window, cx);
        let first = self.session.read(cx).selection.first().cloned();
        if first != self.clip {
            self.choose(first, window, cx);
        }
        let root = div()
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme::chrome());
        let clip = self.inspected(cx);
        self.at_drawn.set(clip.as_ref().map(|clip| clip.at));
        let Some(clip) = clip else {
            // Its clip gone, a choice's menu has no button to stay under.
            self.close_choice(window, cx);
            let words = if self.timeline.is_none() {
                "Waiting for the project…"
            } else {
                "Choose a clip on the timeline."
            };
            return root
                .items_center()
                .justify_center()
                .child(ui::label(words, text::CONTROL, theme::ink3()))
                .into_any_element();
        };
        self.sync_fields(&clip, window, cx);
        // Scrolled since its menu opened (the wheel over the body): the
        // menu goes before it is drawn somewhere it did not open.
        self.keep_choice_menu(window, cx);
        let sections: Vec<AnyElement> = [
            self.generator_section(&clip, window, cx),
            self.caption_section(&clip),
            self.clip_section(&clip, window, cx),
            self.effects_section(&clip, window, cx),
            self.masks_section(&clip, window, cx),
        ]
        .into_iter()
        .flatten()
        .collect();
        let body = div()
            .id("inspector-body")
            .track_scroll(&self.scroll)
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .pb(px(space::S16))
            .child(self.head(&clip, window, cx))
            .children(sections.into_iter().map(|section| {
                div()
                    .flex()
                    .flex_col()
                    .child(ui::hairline(true))
                    .child(section)
            }));
        root.child(body)
            .child(ui::scroll_fade(&self.scroll, theme::chrome()))
            .children(self.drag_listener(cx))
            .children(self.adding_list(&clip, window, cx))
            .into_any_element()
    }
}

/// A text field in its frame, ringed in the accent while typed in. A press
/// anywhere in the frame types in it.
fn field_frame(input: &Entity<TextInput>, focused: bool, tall: f32) -> gpui::Div {
    let input = input.clone();
    div()
        .min_w_0()
        .h(px(tall))
        .flex()
        .items_center()
        .px(px(space::S6))
        .overflow_hidden()
        .rounded(px(radius::SMALL))
        .bg(theme::well())
        .border_1()
        .border_color(if focused {
            theme::accent()
        } else {
            theme::line2()
        })
        .on_mouse_down(MouseButton::Left, {
            let input = input.clone();
            move |_, window, cx| {
                input.read(cx).focus(window);
            }
        })
        .child(input)
}

#[cfg(test)]
mod tests {
    use super::clip::{Field, Target};
    use super::number::Drag;
    use super::values::{format_number, parse_number};
    use proptest::prelude::*;

    proptest! {

        #[test]
        fn a_shown_number_reads_back_as_it_was(value in -1.0e5f64..1.0e5, places in 0usize..4) {
            let shown = format_number(value, places);
            let back = parse_number(&shown).expect("a number");
            // Never further than half its last place, which is at most the fourth.
            prop_assert!((back - value).abs() <= 0.5e-4 + 1e-9, "{} shown as {}", value, shown);
            // Showing what it reads back as changes nothing.
            prop_assert_eq!(format_number(back, places), shown);
        }

        #[test]
        fn a_drag_stays_within_what_the_edit_may_take(x in -1000.0f32..1000.0, from in -10.0f64..10.0) {
            for rail in [Some((10.0, 200.0)), None] {
                let mut drag = Drag {
                    clip: "c".into(),
                    field: Field::new(Target::Clip, "x"),
                    soft: (-1.0, 1.0),
                    hard: (-10.0, 10.0),
                    decimals: 2,
                    from,
                    value: from,
                    start_x: 0.0,
                    scrub: rail.is_none(),
                    moved: false,
                    rail,
                };
                drag.follow(x);
                prop_assert!(drag.value >= -10.0 && drag.value <= 10.0);
                if rail.is_some() {
                    prop_assert!(drag.value >= -1.0 && drag.value <= 1.0);
                }
            }
        }
    }

    #[test]
    fn keyframe_helpers_upsert_navigate_and_toggle_cleanly() {
        use super::keyframes::{
            clip_frame_of, key_at_frame, next_key_frame, prev_key_frame, toggle_keyframe,
            upsert_keyframe,
        };
        use editor_state::model::{EditParam, Interp, ViewKey, ViewParam};
        use serde_json::json;

        assert_eq!(clip_frame_of(1.5, 24.0), 36);
        let keyed = ViewParam::Keyed(vec![
            ViewKey {
                frame: 0,
                at: 0.0,
                value: json!(0.2),
                interp: Interp::Ease,
            },
            ViewKey {
                frame: 48,
                at: 2.0,
                value: json!(1.0),
                interp: Interp::Linear,
            },
        ]);
        assert!(key_at_frame(Some(&keyed), 0));
        assert!(!key_at_frame(Some(&keyed), 24));
        assert_eq!(prev_key_frame(Some(&keyed), 24), Some(0));
        assert_eq!(next_key_frame(Some(&keyed), 24), Some(48));
        assert_eq!(prev_key_frame(Some(&keyed), 0), None);
        assert_eq!(next_key_frame(Some(&keyed), 48), None);

        // Upserting at frame 24 inherits preceding key's Ease interpolation and stays sorted.
        let inserted = upsert_keyframe(Some(&keyed), 24, json!(0.6));
        let EditParam::Keyed(keys) = inserted else {
            panic!("expected keyed param");
        };
        assert_eq!(keys.len(), 3);
        assert_eq!(
            (keys[1].at, &keys[1].value, keys[1].interp),
            (24, &json!(0.6), Interp::Ease)
        );

        // Upserting on an existing frame replaces value in place.
        let replaced = upsert_keyframe(Some(&keyed), 48, json!(0.8));
        let EditParam::Keyed(keys) = replaced else {
            panic!("expected keyed param");
        };
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[1].value, json!(0.8));

        // Toggling off the only remaining keyframe demotes cleanly back to a static value.
        let single = ViewParam::Keyed(vec![ViewKey {
            frame: 12,
            at: 0.5,
            value: json!(0.5),
            interp: Interp::Linear,
        }]);
        assert_eq!(
            toggle_keyframe(Some(&single), 12, json!(0.5)),
            EditParam::Value(json!(0.5))
        );
        // Toggling on an unkeyed param creates a keyframe at the playhead frame.
        let newly_keyed = toggle_keyframe(None, 12, json!(0.75));
        let EditParam::Keyed(keys) = newly_keyed else {
            panic!("expected newly keyed param");
        };
        assert_eq!(keys.len(), 1);
        assert_eq!((keys[0].at, &keys[0].value), (12, &json!(0.75)));
    }

    #[test]
    fn mask_target_field_emits_typed_mask_set_op() {
        use editor_state::model::EditParam;
        use kerf_bridge::{EditOp, MaskOutline};
        use serde_json::json;

        let field = Field::new(Target::Mask("k1".into()), "feather");
        let op = field.op("c1", EditParam::Value(json!(18.0)));
        match op {
            EditOp::MaskSet {
                clip,
                name,
                outline,
                mode,
                inverted,
                params,
            } => {
                assert_eq!(clip, "c1");
                assert_eq!(name, "k1");
                assert_eq!(outline, MaskOutline::default());
                assert_eq!(mode, None);
                assert_eq!(inverted, None);
                assert_eq!(params.get("feather"), Some(&EditParam::Value(json!(18.0))));
            }
            other => panic!("expected MaskSet, got {other:?}"),
        }
    }
}
