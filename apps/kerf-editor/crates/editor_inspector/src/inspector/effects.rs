//! The clip's effects: a card each, folded to its head or open on its
//! parameters, switched off or removed; Look save/apply from `presets/looks/`;
//! and Add Effect…, the list of effects with live `EffectPreviews` thumbnails.

use super::catalog::catalog;
use super::clip::{name_id, Field, Inspected, Target};
use super::sections::{note, section_head};
use super::values::same_words;
use super::{field_frame, InspectorView};
use editor_ui::icons::Icon;
use editor_ui::input::{InputEvent, TextInput};
use editor_ui::motion;
use editor_ui::theme::{self, height, radius, space, text};
use editor_ui::ui;
use gpui::{
    div, img, prelude::*, px, AnimationExt, AnyElement, ClickEvent, Context, DismissEvent, Div,
    Entity, Focusable, ImageSource, ObjectFit, Stateful, Subscription, Window,
};
use kerf_bridge::event::{EffectPreview, ViewEffect};
use kerf_bridge::{Command, EditOp, EffectPreviewsRequest, PreviewEffect};
use std::collections::BTreeMap;

/// Maximum video effects pre-rendered with thumbnails when opening `Add Effect…`.
const PREVIEW_BATCH_LIMIT: usize = 24;
const THUMB_W: f32 = 44.0;
const THUMB_H: f32 = 25.0;

/// The list Add Effect… opens.
pub(super) struct Adding {
    search: Entity<TextInput>,
    opened: u64,
    _subscription: Subscription,
}

/// Decodes standard RFC 4648 base64 (`Event::EffectPreview.rgba`) into raw RGBA bytes.
fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !clean.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    for chunk in clean.as_chunks::<4>().0 {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        }
    }
    Some(out)
}

impl InspectorView {
    fn open_adding(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let search = cx.new(|cx| TextInput::new(cx, "Search effects").with_style(text::CONTROL));
        let subscription = cx.subscribe_in(
            &search,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Changed => cx.notify(),
                InputEvent::Submit => {
                    // Enter adds the first that matches.
                    let first = this.inspected(cx).and_then(|clip| {
                        let query = this.adding.as_ref()?.search.read(cx).text().to_owned();
                        let domain = clip.domain.clone()?;
                        catalog()
                            .effects(&domain, &query)
                            .first()
                            .map(|entry| (clip.id, entry.id.clone()))
                    });
                    if let Some((clip, fx)) = first {
                        this.add_effect(&clip, &fx, window, cx);
                    }
                }
                InputEvent::Cancel => this.close_adding(window, cx),
            },
        );
        search.read(cx).focus(window);
        self.addings_opened += 1;
        self.look_menu = None;
        self.adding = Some(Adding {
            search,
            opened: self.addings_opened,
            _subscription: subscription,
        });
        self.request_fx_previews(cx);
        cx.notify();
    }

    /// Requests live preview thumbnails from `kerf-bridge` for video effects on the chosen clip.
    fn request_fx_previews(&mut self, cx: &mut Context<Self>) {
        let Some(clip) = self.inspected(cx) else {
            return;
        };
        if clip.domain.as_deref() != Some("video") {
            return;
        }
        let effects: Vec<PreviewEffect> = catalog()
            .effects("video", "")
            .into_iter()
            .take(PREVIEW_BATCH_LIMIT)
            .map(|entry| PreviewEffect::Id(entry.id.clone()))
            .collect();
        if effects.is_empty() {
            return;
        }
        let key = format!("inspector-fx-{}", self.addings_opened);
        self.fx_preview_key = Some(key.clone());
        self.fx_thumbs.clear();
        let at = self
            .session
            .read(cx)
            .state
            .position
            .clamp(clip.start, (clip.start + clip.duration).max(clip.start));
        let req = EffectPreviewsRequest {
            clip: clip.id,
            at,
            effects,
            width: 88,
            key: Some(key),
        };
        self.session.update(cx, |session, _| {
            session.send(Command::EffectPreviews(req));
        });
    }

    /// Stores a decoded `Event::EffectPreview` thumbnail for the open `Add Effect…` browser.
    pub(super) fn hear_fx_preview(&mut self, preview: &EffectPreview, cx: &mut Context<Self>) {
        let Some(expected) = self.fx_preview_key.as_deref() else {
            return;
        };
        if preview.key.as_deref() != Some(expected) {
            return;
        }
        let Some(rgba) = decode_base64(&preview.rgba) else {
            return;
        };
        if let Some((image, _)) = editor_session::session::render_image_scaled(
            &rgba,
            preview.width,
            preview.height,
            Some((88, 50)),
        ) {
            self.fx_thumbs.insert(preview.fx.clone(), image);
            cx.notify();
        }
    }

    fn close_adding(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.adding.take().is_some() {
            window.blur();
        }
        self.fx_preview_key = None;
        cx.notify();
    }

    fn add_effect(&mut self, clip: &str, fx: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.edit_ops(
            vec![EditOp::FxAdd {
                clip: clip.to_owned(),
                fx: fx.to_owned(),
                params: BTreeMap::new(),
                index: None,
            }],
            cx,
        );
        self.close_adding(window, cx);
    }

    /// Opens the inline Look name input to save the current clip's effect stack (`Command::LookSave`).
    fn open_save_look(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving_look.is_some() {
            self.saving_look = None;
            cx.notify();
            return;
        }
        self.look_menu = None;
        let input =
            cx.new(|cx| TextInput::new(cx, "Look name (Enter to save)").with_style(text::CONTROL));
        let sub = cx.subscribe_in(
            &input,
            window,
            |this, input, event: &InputEvent, window, cx| match event {
                InputEvent::Submit => {
                    let name = input.read(cx).text().trim().to_owned();
                    let clip_id = this.clip.clone();
                    this.saving_look = None;
                    window.blur();
                    if !name.is_empty()
                        && let Some(clip_id) = clip_id
                    {
                        this.session.update(cx, |session, cx| {
                            session.save_look(clip_id, name, false);
                            cx.notify();
                        });
                    }
                    cx.notify();
                }
                InputEvent::Cancel => {
                    this.saving_look = None;
                    window.blur();
                    cx.notify();
                }
                InputEvent::Changed => {}
            },
        );
        input.read(cx).focus(window);
        self.saving_look = Some((input, sub));
        cx.notify();
    }

    /// Opens or closes the saved Looks picker menu (`Command::LookApply`).
    fn toggle_look_menu(&mut self, clip_id: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.look_menu.take().is_some() {
            cx.notify();
            return;
        }
        self.saving_look = None;
        let looks = self.session.read(cx).state.looks.clone();
        if looks.is_empty() {
            return;
        }
        let this = cx.entity().downgrade();
        let items: Vec<ui::MenuItem> = looks
            .into_iter()
            .filter(|look| look.error.is_none())
            .map(|look| {
                let this = this.clone();
                let clip_id = clip_id.clone();
                let path = look.path.clone();
                let label = match look.effects {
                    Some(count) if count > 0 => format!("{} ({count})", look.name),
                    _ => look.name,
                };
                ui::MenuItem::new(label).on_choose(move |_, cx| {
                    let _ = this.update(cx, |view, cx| {
                        view.look_menu = None;
                        view.session.update(cx, |session, cx| {
                            session.apply_look(clip_id.clone(), path.clone());
                            cx.notify();
                        });
                        cx.notify();
                    });
                })
            })
            .collect();
        if items.is_empty() {
            return;
        }
        let menu = cx.new(|cx| ui::Menu::new(items, window, cx).width(180.0).from_keys());
        let sub = cx.subscribe(&menu, |this, _, _: &DismissEvent, cx| {
            this.look_menu = None;
            cx.notify();
        });
        self.look_menu = Some((menu, sub));
        cx.notify();
    }

    /// The section: Add Effect…, Save/Apply Look, and a card for each effect in the stack.
    pub(super) fn effects_section(
        &self,
        clip: &Inspected,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        clip.domain.as_deref()?;
        let has_looks = !self.session.read(cx).state.looks.is_empty();
        let can_save = !clip.effects.is_empty();
        let clip_for_menu = clip.id.clone();

        let mut actions = div().relative().flex().items_center().gap(px(space::S2));
        if has_looks {
            actions = actions.child(
                ui::button("apply-look", "Looks ▾")
                    .small()
                    .ghost()
                    .tooltip("Apply a saved Look preset to this clip")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.toggle_look_menu(clip_for_menu.clone(), window, cx)
                    })),
            );
        }
        if can_save {
            actions = actions.child(
                ui::button("save-look", "Save Look")
                    .small()
                    .ghost()
                    .tooltip("Save this clip's effects stack to presets/looks/")
                    .on_click(cx.listener(|this, _, window, cx| this.open_save_look(window, cx))),
            );
        }
        actions = actions.child(
            ui::button("add-effect", "Add Effect…")
                .small()
                .ghost()
                .icon(Icon::Plus)
                .on_click(cx.listener(|this, _, window, cx| this.open_adding(window, cx))),
        );
        if let Some((menu, _)) = &self.look_menu {
            actions = actions.child(
                div()
                    .absolute()
                    .top(px(height::H28))
                    .right_0()
                    .child(menu.clone()),
            );
        }

        let mut section = div().flex().flex_col().child(section_head(
            "Effects".to_owned(),
            Some(clip.effects.len()),
            Some(actions.into_any_element()),
        ));

        if let Some((input, _)) = &self.saving_look {
            let focused = input.focus_handle(cx).is_focused(window);
            section = section.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(space::S6))
                    .px(px(space::S12))
                    .pb(px(space::S6))
                    .child(field_frame(input, focused, height::H24).flex_1())
                    .child(
                        ui::icon_button("cancel-save-look", Icon::Close)
                            .size(height::H20)
                            .tooltip("Cancel")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.saving_look = None;
                                window.blur();
                                cx.notify();
                            })),
                    ),
            );
        }

        if clip.effects.is_empty() {
            section = section.child(note("None yet.".to_owned()));
        }
        for (index, effect) in clip.effects.iter().enumerate() {
            section = section.child(self.effect_card(clip, index, effect, window, cx));
        }
        Some(section.into_any_element())
    }

    fn effect_card(
        &self,
        clip: &Inspected,
        index: usize,
        effect: &ViewEffect,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let fx = effect.fx.as_str();
        let entry = catalog().fx.get(fx);
        let name = entry.map_or_else(|| fx.to_owned(), |entry| entry.name.clone());
        let enabled = effect.enabled;
        let folded = self.folded.contains(&index);
        let head = self.effect_head(clip, index, name, enabled, folded, cx);
        let mut card = div()
            .mx(px(space::S8))
            .mb(px(space::S6))
            .pb(px(if folded { 0.0 } else { space::S4 }))
            .flex()
            .flex_col()
            .rounded(px(radius::CARD))
            .border_1()
            .border_color(theme::line())
            .bg(theme::card())
            .child(head);
        if folded {
            return card.into_any_element();
        }
        match entry {
            None => card = card.child(note(format!("“{fx}” is not in this version of Kerf."))),
            Some(entry) if entry.params.is_empty() => {
                card = card.child(note("Nothing to set.".to_owned()))
            }
            Some(entry) => {
                let values = &effect.params;
                for param in &entry.params {
                    let field = Field::new(Target::Effect(index), &param.name);
                    card = card.child(self.param_row(
                        clip,
                        &field,
                        param,
                        values.get(&param.name),
                        window,
                        cx,
                    ));
                }
            }
        }
        card.into_any_element()
    }

    /// An effect card's head: fold, its name (dim while off), its switch
    /// and Remove.
    fn effect_head(
        &self,
        clip: &Inspected,
        index: usize,
        name: String,
        enabled: bool,
        folded: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let this = cx.entity().downgrade();
        let clip_id = clip.id.clone();
        let toggle = move |on: bool, _: &mut Window, cx: &mut gpui::App| {
            let op = EditOp::FxSet {
                clip: clip_id.clone(),
                index,
                enabled: Some(on),
                params: BTreeMap::new(),
            };
            this.update(cx, |view, cx| view.edit_ops(vec![op], cx)).ok();
        };
        let clip_id = clip.id.clone();
        div()
            .flex()
            .items_center()
            .gap(px(space::S6))
            .h(px(height::H32))
            .pl(px(space::S4))
            .pr(px(space::S6))
            .child(
                ui::icon_button(
                    name_id(format!("fold-{index}")),
                    if folded {
                        Icon::ChevronRight
                    } else {
                        Icon::ChevronDown
                    },
                )
                .size(height::H20)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if !this.folded.remove(&index) {
                        this.folded.insert(index);
                    }
                    cx.notify();
                })),
            )
            .child(
                ui::line(
                    name,
                    text::CONTROL_STRONG,
                    if enabled { theme::ink() } else { theme::ink3() },
                )
                .flex_1()
                .min_w_0(),
            )
            .child(ui::switch(
                format!("effect-on-{}-{index}", clip.id),
                enabled,
                toggle,
            ))
            .child(
                ui::icon_button(name_id(format!("remove-effect-{index}")), Icon::Trash)
                    .size(height::H24)
                    .tooltip("Remove")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        // The cards after it move up a place.
                        this.folded.clear();
                        this.edit_ops(
                            vec![EditOp::FxRemove {
                                clip: clip_id.clone(),
                                index,
                            }],
                            cx,
                        );
                    })),
            )
    }

    /// The effects a clip takes, by category, to add one.
    pub(super) fn adding_list(
        &self,
        clip: &Inspected,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let adding = self.adding.as_ref()?;
        let domain = clip.domain.clone()?;
        let query = adding.search.read(cx).text().to_owned();
        let focused = adding.search.focus_handle(cx).is_focused(window);
        let list = self.effect_entries(clip, &domain, &query, cx);
        Some(
            div()
                .absolute()
                .inset_0()
                .flex()
                .flex_col()
                .bg(theme::chrome())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(space::S6))
                        .p(px(space::S8))
                        .child(Icon::Search.view(14.0, theme::ink3()))
                        .child(field_frame(&adding.search, focused, height::H28).flex_1())
                        .child(
                            ui::icon_button("close-effects", Icon::Close)
                                .size(height::H24)
                                .tooltip("Close")
                                .on_click(
                                    cx.listener(|this, _, window, cx| {
                                        this.close_adding(window, cx)
                                    }),
                                ),
                        ),
                )
                .child(ui::hairline(true))
                .child(list)
                // It fades in where it is; Esc or its close takes it away at once.
                .with_animation(
                    ("add-effect", adding.opened),
                    motion::animation(theme::motion::FADE),
                    |list, t| list.opacity(t),
                )
                .into_any_element(),
        )
    }

    /// The effects of `domain` whose name, id or category has `query` in
    /// it, under their categories, each with its live preview thumbnail (when video)
    /// and added when pressed.
    fn effect_entries(
        &self,
        clip: &Inspected,
        domain: &str,
        query: &str,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let found = catalog().effects(domain, query);
        let show_thumbs = domain == "video";
        let mut list = div()
            .id("effect-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .py(px(space::S4));
        if found.is_empty() {
            list = list.child(note("No effect matches.".to_owned()).py(px(space::S12)));
        }
        let mut category = None;
        for (index, entry) in found.into_iter().enumerate() {
            if category != Some(entry.category.as_str()) {
                category = Some(entry.category.as_str());
                let words = if entry.category.is_empty() {
                    "Other"
                } else {
                    entry.category.as_str()
                };
                list = list.child(
                    ui::label(words.to_owned(), text::META_STRONG, theme::ink3())
                        .px(px(space::S12))
                        .pt(px(space::S8))
                        .pb(px(space::S2)),
                );
            }
            let (clip_id, fx) = (clip.id.clone(), entry.id.clone());
            let blurb = entry.blurb();
            let thumb = show_thumbs.then(|| {
                let mut box_el = div()
                    .w(px(THUMB_W))
                    .h(px(THUMB_H))
                    .flex_none()
                    .rounded(px(radius::SMALL))
                    .overflow_hidden()
                    .bg(theme::well())
                    .border_1()
                    .border_color(theme::line());
                if let Some(image) = self.fx_thumbs.get(&entry.id) {
                    box_el = box_el.child(
                        img(ImageSource::Render(image.clone()))
                            .size_full()
                            .object_fit(ObjectFit::Cover),
                    );
                }
                box_el
            });
            let text_col = div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(ui::line(entry.name.clone(), text::CONTROL, theme::ink()))
                .when(!same_words(blurb, &entry.name), |col| {
                    col.child(ui::line(blurb.to_owned(), text::META, theme::ink3()))
                });
            list = list.child(
                div()
                    .id(("effect-entry", index))
                    .px(px(space::S12))
                    .py(px(space::S4))
                    .flex()
                    .items_center()
                    .gap(px(space::S8))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::raised()))
                    .children(thumb)
                    .child(text_col)
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.add_effect(&clip_id, &fx, window, cx)
                    })),
            );
        }
        list
    }
}
