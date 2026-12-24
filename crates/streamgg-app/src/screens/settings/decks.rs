//! Settings › Control decks: button decks and MIDI controllers that run the stream
//! from physical keys. Rust is the source of truth: the screen changes things only through the
//! deck service, and every change comes back as one `DecksChanged` event carrying the whole state.

use crate::components::keyboard::{is_press, keyboard_stop};
use gpui::{
    AnyElement, App, Context, Entity, InteractiveElement, IntoElement, ParentElement, Render,
    SharedString, StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};
use gpui_component::button::ButtonVariants;
use gpui_component::{Disableable, h_flex, v_flex};

use super::hotkey_actions::{Names, Offered, tipgg_actions};
use super::page_frame::Frame;
use super::ui::{
    Choice, Commit, Confirm, Dropdown, Modal, Row, band, bold_note, button, column, columns,
    empty_state, error_state, error_text, field, group, icon_small_button, input, loading, note,
    small_button, switch,
};
use crate::i18n::{t, t_args};
use crate::services::decks::{
    self, Deck, DeckKey, DeckKind, DecksChanged, DecksState, FoundDeck, TransportState,
};
use crate::services::hotkeys::HotkeyAction;
use crate::services::{AppHandle, ServiceEvents};
use crate::theme::Palette;

/// The decks' state as the screen sees it: read once, then followed by `DecksChanged`.
pub struct DecksModel {
    pub state: Option<DecksState>,
    pub failed: bool,
    _subscription: Option<Subscription>,
}

impl DecksModel {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let mut model = Self {
            state: None,
            failed: false,
            _subscription: None,
        };
        let Some(app) = AppHandle::try_global(cx).cloned() else {
            model.failed = true;
            return model;
        };
        model._subscription = Some(cx.subscribe(
            app.events(),
            |this, _: Entity<ServiceEvents>, event: &DecksChanged, cx| {
                this.state = Some(event.0.clone());
                this.failed = false;
                cx.notify();
            },
        ));
        // Subscribed first, read second: an event that arrives meanwhile is newer than the read.
        match decks::state(&app) {
            Ok(state) => {
                model.state.get_or_insert(state);
            }
            Err(_) => model.failed = true,
        }
        model
    }

    #[cfg(test)]
    pub fn empty() -> Self {
        Self {
            state: None,
            failed: false,
            _subscription: None,
        }
    }

    #[cfg(test)]
    pub fn set(&mut self, state: DecksState, cx: &mut Context<Self>) {
        self.state = Some(state);
        self.failed = false;
        cx.notify();
    }
}

fn key_count(columns: u8, rows: u8) -> usize {
    usize::from(columns) * usize::from(rows)
}

fn select_deck(this: &Entity<Decks>, id: u32, cx: &mut App) {
    this.update(cx, |decks, cx| {
        decks.selected = Some(id);
        cx.notify();
    });
}

fn meta_of(cx: &App, model: &str, columns: u8, rows: u8) -> SharedString {
    let keys = t_args(
        cx,
        "settings.decks.keysCount",
        &[("count", &key_count(columns, rows))],
    );
    [model.to_owned(), keys.to_string()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
        .into()
}

fn kind_key(kind: DeckKind) -> &'static str {
    match kind {
        DeckKind::StreamDeck => "streamDeck",
        DeckKind::Midi => "midi",
    }
}

fn transport_key(state: TransportState) -> &'static str {
    match state {
        TransportState::Starting => "starting",
        TransportState::Ready => "ready",
        TransportState::Unavailable => "unavailable",
    }
}

pub struct Decks {
    model: Entity<DecksModel>,
    selected: Option<u32>,
    adding: bool,
    add_kind: Option<DeckKind>,
    removing: Option<Deck>,
    failure: Option<SharedString>,
    // The key editor's state, reset when another deck is shown.
    editor_deck: Option<u32>,
    key: Option<u16>,
    naming: Option<SharedString>,
    action_open: bool,
    tested: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

impl Decks {
    pub fn new(model: Entity<DecksModel>, cx: &mut Context<Self>) -> Self {
        let scenes = crate::state::EngineState::global(cx).scenes.clone();
        Self {
            _subscriptions: vec![
                cx.observe(&model, |_, _, cx| cx.notify()),
                cx.observe(&scenes, |_, _, cx| cx.notify()),
            ],
            model,
            selected: None,
            adding: false,
            add_kind: None,
            removing: None,
            failure: None,
            editor_deck: None,
            key: None,
            naming: None,
            action_open: false,
            tested: None,
        }
    }

    /// Runs a deck operation: a failure is worded and shown on the screen. True when it worked.
    fn run<T>(
        &mut self,
        result: Result<T, crate::services::error::ServiceError>,
        cx: &mut Context<Self>,
    ) -> Option<T> {
        let ok = match result {
            Ok(value) => {
                self.failure = None;
                Some(value)
            }
            Err(error) => {
                self.failure = Some(error_text(cx, &error));
                None
            }
        };
        cx.notify();
        ok
    }

    fn app(cx: &App) -> Option<AppHandle> {
        AppHandle::try_global(cx).cloned()
    }

    fn with_app<T>(
        &mut self,
        cx: &mut Context<Self>,
        call: impl FnOnce(&AppHandle) -> Result<T, crate::services::error::ServiceError>,
    ) -> Option<T> {
        let app = Self::app(cx)?;
        let result = call(&app);
        self.run(result, cx)
    }

    fn add_profile(&mut self, deck: u32, cx: &mut Context<Self>) {
        let name = self.naming.clone().unwrap_or_default().trim().to_owned();
        if name.is_empty() {
            return;
        }
        let Some(profile) = self.with_app(cx, |app| decks::add_profile(app, deck, &name)) else {
            return;
        };
        self.naming = None;
        // A profile is added to be filled in: show its keys at once.
        self.with_app(cx, |app| decks::set_active_profile(app, deck, profile));
    }

    fn overlays(&self, this: &Entity<Self>, cx: &App) -> Vec<AnyElement> {
        let decks = self;
        let mut overlays = Vec::new();
        if let Some(deck) = &decks.removing {
            let (yes, no, id) = (this.clone(), this.clone(), deck.id);
            overlays.push(
                Confirm::new(
                    "remove-deck",
                    t_args(cx, "settings.decks.remove.title", &[("name", &deck.name)]),
                    t(cx, "settings.decks.remove.body"),
                    t(cx, "settings.decks.remove.confirm"),
                    t(cx, "settings.cancel"),
                    move |_, cx| {
                        yes.update(cx, |decks, cx| {
                            decks.removing = None;
                            if decks.with_app(cx, |app| decks::remove(app, id)).is_some() {
                                decks.selected = None;
                            }
                        })
                    },
                    move |_, cx| {
                        no.update(cx, |decks, cx| {
                            decks.removing = None;
                            cx.notify();
                        })
                    },
                )
                .destructive()
                .into_any_element(),
            );
        }
        if decks.adding
            && let Some(state) = &decks.model.read(cx).state
        {
            overlays.push(self.add_dialog(this, state, cx));
        }
        overlays
    }

    /// The two steps of adding a deck: its kind, then the decks found of that kind.
    fn add_dialog(&self, this: &Entity<Self>, state: &DecksState, cx: &App) -> AnyElement {
        let d = |cx: &App, key: &str| t(cx, &format!("settings.decks.{key}"));
        let kind = self.add_kind;
        let mut modal = Modal::new(
            "add-deck",
            d(
                cx,
                if kind.is_some() {
                    "add.step2"
                } else {
                    "add.step1"
                },
            ),
            match kind {
                Some(kind) => d(cx, &format!("add.title.{}", kind_key(kind))),
                None => d(cx, "add.title.type"),
            },
        );
        match kind {
            None => {
                for (kind, key) in [(DeckKind::StreamDeck, "button"), (DeckKind::Midi, "midi")] {
                    let target = this.clone();
                    modal = modal.body(Button::kind_choice(
                        format!("add-kind-{}", kind_key(kind)),
                        d(cx, &format!("how.{key}.title")),
                        d(cx, &format!("how.{key}.body")),
                        false,
                        move |_, cx| {
                            target.update(cx, |decks, cx| {
                                decks.add_kind = Some(kind);
                                cx.notify();
                            })
                        },
                        cx,
                    ));
                }
                modal = modal.body(Button::kind_choice(
                    "add-kind-phone".into(),
                    d(cx, "how.phone.title"),
                    d(cx, "phone.unavailable"),
                    true,
                    |_, _| {},
                    cx,
                ));
            }
            Some(kind) => {
                let found: Vec<&FoundDeck> = state
                    .found
                    .iter()
                    .filter(|each| each.kind == kind)
                    .collect();
                let transport = match kind {
                    DeckKind::StreamDeck => state.transports.stream_deck,
                    DeckKind::Midi => state.transports.midi,
                };
                let p = *Palette::global(cx);
                if !found.is_empty() {
                    modal = modal.body(div().child(t_args(
                        cx,
                        "settings.decks.add.found",
                        &[("count", &found.len())],
                    )));
                    for deck in &found {
                        let (target, device, deck_kind, name_for_add) = (
                            this.clone(),
                            deck.device.clone(),
                            deck.kind,
                            deck.name.clone(),
                        );
                        modal = modal.body(
                            h_flex()
                                .flex_wrap()
                                .items_center()
                                .justify_between()
                                .gap(px(8.))
                                .px(px(16.))
                                .py(px(8.))
                                .border_1()
                                .border_color(p.border_strong)
                                .child(
                                    v_flex()
                                        .min_w(px(0.))
                                        .child(
                                            div()
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(p.text)
                                                .child(deck.name.clone()),
                                        )
                                        .child(note(
                                            meta_of(cx, &deck.model, deck.columns, deck.rows),
                                            cx,
                                        )),
                                )
                                .child(
                                    button(
                                        format!("add-found-{}", deck.device),
                                        d(cx, "add.thisShort"),
                                        move |_, cx| {
                                            let profile = t(cx, "settings.decks.defaultProfile");
                                            target.update(cx, |decks, cx| {
                                                if decks
                                                    .with_app(cx, |app| {
                                                        decks::add(
                                                            app, deck_kind, &device, &profile,
                                                        )
                                                    })
                                                    .is_some()
                                                {
                                                    decks.adding = false;
                                                    decks.add_kind = None;
                                                }
                                            });
                                            let _ = &name_for_add;
                                        },
                                    )
                                    .primary(),
                                ),
                        );
                    }
                } else if transport == TransportState::Starting {
                    modal = modal.body(
                        div()
                            .min_h(px(108.))
                            .flex()
                            .items_center()
                            .px(px(16.))
                            .border_1()
                            .border_color(p.border_strong)
                            .bg(p.ground)
                            .child(d(cx, "add.scanning")),
                    );
                } else {
                    modal = modal.body(
                        v_flex()
                            .gap(px(8.))
                            .p(px(16.))
                            .border_1()
                            .border_color(p.border_strong)
                            .bg(p.ground)
                            .child(
                                div()
                                    .text_size(px(15.))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child(d(cx, "add.noneTitle")),
                            )
                            .child(div().child(format!("1. {}", d(cx, "add.noneCable"))))
                            .child(div().child(format!(
                                "2. {}",
                                d(cx, &format!("add.help.{}", kind_key(kind)))
                            )))
                            .child(div().child(format!("3. {}", d(cx, "add.noneOtherApps")))),
                    );
                }
                if !found.is_empty() {
                    modal = modal.body(note(d(cx, &format!("add.help.{}", kind_key(kind))), cx));
                }
                if !(transport == TransportState::Starting && found.is_empty()) {
                    modal = modal.body(div().debug_selector(|| "transport-status".into()).child(
                        bold_note(
                            d(
                                cx,
                                &format!(
                                    "transport.{}.{}",
                                    kind_key(kind),
                                    transport_key(transport)
                                ),
                            ),
                            cx,
                        ),
                    ));
                }
                let back = this.clone();
                modal = modal.footer(button("add-another", d(cx, "add.another"), move |_, cx| {
                    back.update(cx, |decks, cx| {
                        decks.add_kind = None;
                        cx.notify();
                    })
                }));
            }
        }
        let close = this.clone();
        let close = move |_: &mut Window, cx: &mut App| {
            close.update(cx, |decks, cx| {
                decks.adding = false;
                decks.add_kind = None;
                cx.notify();
            })
        };
        modal
            .on_close(close.clone())
            .footer(button("add-cancel", t(cx, "settings.cancel"), close))
            .into_any_element()
    }
}

/// A two-line choice button of the add dialog.
trait KindChoice {
    fn kind_choice(
        id: String,
        title: SharedString,
        body: SharedString,
        disabled: bool,
        on_click: impl Fn(&mut Window, &mut App) + 'static,
        cx: &App,
    ) -> AnyElement;
}

type Button = gpui_component::button::Button;

impl KindChoice for Button {
    fn kind_choice(
        id: String,
        title: SharedString,
        body: SharedString,
        disabled: bool,
        on_click: impl Fn(&mut Window, &mut App) + 'static,
        cx: &App,
    ) -> AnyElement {
        let p = Palette::global(cx);
        let (title_color, body_color) = if disabled {
            (p.text_3, p.text_3)
        } else {
            (p.text, p.text_2)
        };
        let (selector, text) = (id.clone(), format!("{id}-text"));
        // The button centres one line of content that never wraps: the text fills the width and
        // wraps instead, and the row grows with it.
        Button::new(SharedString::from(id))
            .outline()
            .disabled(disabled)
            .w_full()
            .h_auto()
            .min_h(px(56.))
            .px(px(16.))
            .py(px(8.))
            .debug_selector(move || selector.clone())
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .items_start()
                    .whitespace_normal()
                    .debug_selector(move || text.clone())
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(title_color)
                            .child(title),
                    )
                    .child(div().text_size(px(12.)).text_color(body_color).child(body)),
            )
            .on_click(move |_, window, cx| on_click(window, cx))
            .into_any_element()
    }
}

impl Render for Decks {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let p = *Palette::global(cx);
        let d = |cx: &App, key: &str| t(cx, &format!("settings.decks.{key}"));
        let (state, failed) = {
            let model = self.model.read(cx);
            (model.state.clone(), model.failed)
        };
        let body: AnyElement = match &state {
            Some(state) => {
                let deck = state
                    .decks
                    .iter()
                    .find(|each| Some(each.id) == self.selected)
                    .or_else(|| state.decks.first())
                    .cloned();
                if self.editor_deck != deck.as_ref().map(|deck| deck.id) {
                    self.editor_deck = deck.as_ref().map(|deck| deck.id);
                    self.key = None;
                    self.naming = None;
                    self.action_open = false;
                    self.tested = None;
                }
                let current = deck.as_ref().map(|deck| deck.id);
                let list: AnyElement = if state.decks.is_empty() {
                    empty_state(d(cx, "yours.empty.title"), d(cx, "yours.empty.body"), cx)
                        .into_any_element()
                } else {
                    v_flex()
                        .children(state.decks.iter().map(|each| {
                            let (select, select_key, remove, deck) =
                                (this.clone(), this.clone(), this.clone(), each.clone());
                            let id = each.id;
                            h_flex()
                                .items_center()
                                .gap(px(8.))
                                .pr(px(8.))
                                .border_t_1()
                                .border_color(p.border)
                                .when_selected(Some(id) == current, p.surface_raised, p.accent)
                                .child(
                                    keyboard_stop(
                                        h_flex().id(SharedString::from(format!("deck-{id}"))),
                                        format!("deck-{id}-stop"),
                                        p.accent,
                                        window,
                                        cx,
                                    )
                                    .debug_selector(move || format!("deck-{id}"))
                                    .flex_1()
                                    .min_w(px(0.))
                                    .min_h(px(56.))
                                    .flex_wrap()
                                    .items_center()
                                    .justify_between()
                                    .gap_x(px(12.))
                                    .px(px(16.))
                                    .py(px(8.))
                                    .cursor_pointer()
                                    .on_click(move |_, _, cx| select_deck(&select, id, cx))
                                    .on_key_down(move |event, _, cx| {
                                        if is_press(event) {
                                            select_deck(&select_key, id, cx);
                                        }
                                    })
                                    .child(
                                        v_flex()
                                            .min_w(px(0.))
                                            // Names come from the device or the user: text only.
                                            .child(
                                                div()
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .child(each.name.clone()),
                                            )
                                            .child(note(
                                                meta_of(cx, &each.model, each.columns, each.rows),
                                                cx,
                                            )),
                                    )
                                    .child(
                                        div()
                                            .px(px(8.))
                                            .py(px(4.))
                                            .border_1()
                                            .border_color(p.border_strong)
                                            .text_size(px(12.))
                                            .child(d(
                                                cx,
                                                if each.connected {
                                                    "status.connected"
                                                } else {
                                                    "status.offline"
                                                },
                                            )),
                                    ),
                                )
                                .child(icon_small_button(
                                    format!("remove-deck-{id}"),
                                    "trash",
                                    t_args(
                                        cx,
                                        "settings.decks.yours.remove",
                                        &[("name", &each.name)],
                                    ),
                                    move |_, cx| {
                                        remove.update(cx, |decks, cx| {
                                            decks.removing = Some(deck.clone());
                                            cx.notify();
                                        })
                                    },
                                ))
                        }))
                        .into_any_element()
                };
                let add = this.clone();
                let enabled = state.enabled;
                let toggle = this.clone();
                let how = ["button", "midi", "phone"];
                let left = column()
                    .child(
                        group(d(cx, "yours.title"), false, cx).child(list).child(
                            band(cx)
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap_x(px(16.))
                                .gap_y(px(8.))
                                .child(
                                    button("add-deck", d(cx, "yours.add"), move |_, cx| {
                                        add.update(cx, |decks, cx| {
                                            decks.adding = true;
                                            decks.add_kind = None;
                                            cx.notify();
                                        })
                                    })
                                    .primary(),
                                )
                                .child(
                                    button("pair-phone", d(cx, "yours.pair"), |_, _| {})
                                        .disabled(true),
                                )
                                .child(bold_note(d(cx, "phone.unavailable"), cx)),
                        ),
                    )
                    .child(
                        group(d(cx, "how.title"), false, cx)
                            .children(how.iter().map(|item| {
                                v_flex()
                                    .px(px(16.))
                                    .py(px(12.))
                                    .border_t_1()
                                    .border_color(p.border)
                                    .child(
                                        div()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .child(d(cx, &format!("how.{item}.title"))),
                                    )
                                    .child(note(d(cx, &format!("how.{item}.body")), cx))
                                    .children(
                                        (*item == "phone")
                                            .then(|| bold_note(d(cx, "phone.unavailable"), cx)),
                                    )
                            }))
                            .child(
                                Row::new("decks-enabled", d(cx, "enabled.label"))
                                    .help(Some(if enabled {
                                        d(cx, "enabled.help")
                                    } else {
                                        d(cx, "enabled.off")
                                    }))
                                    .fit()
                                    .control(switch(
                                        "decks-enabled",
                                        enabled,
                                        false,
                                        d(cx, "enabled.label"),
                                        move |next, _, cx| {
                                            toggle.update(cx, |decks, cx| {
                                                decks.with_app(cx, |app| {
                                                    decks::set_enabled(app, next)
                                                });
                                            })
                                        },
                                    )),
                            ),
                    );
                let right = match &deck {
                    Some(deck) => column()
                        .child(self.key_editor(deck, state.enabled, window, cx))
                        .children(self.key_panel(deck, window, cx)),
                    None => column().child(group(d(cx, "editor.titleEmpty"), false, cx).child(
                        empty_state(d(cx, "editor.empty.title"), d(cx, "editor.empty.body"), cx),
                    )),
                };
                columns().child(left).child(right).into_any_element()
            }
            None if failed => error_state(d(cx, "loadError.title"), d(cx, "loadError.body"), cx)
                .into_any_element(),
            None => loading(d(cx, "loading"), 6, cx).into_any_element(),
        };

        let overlays = self.overlays(&this, cx);
        Frame::new(d(cx, "title"))
            .intro(d(cx, "intro"))
            .failure(self.failure.clone())
            .render(body, overlays, cx)
    }
}

trait WhenSelected: Sized {
    fn when_selected(self, selected: bool, background: gpui::Hsla, outline: gpui::Hsla) -> Self;
}

impl WhenSelected for gpui::Div {
    fn when_selected(self, selected: bool, background: gpui::Hsla, outline: gpui::Hsla) -> Self {
        if selected {
            self.bg(background).border_l_2().border_color(outline)
        } else {
            self
        }
    }
}

impl Decks {
    /// The deck's keys: its profiles, the grid of keys and what is lit.
    fn key_editor(
        &mut self,
        deck: &Deck,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = *Palette::global(cx);
        let d = |cx: &App, key: &str| t(cx, &format!("settings.decks.{key}"));
        let this = cx.entity();
        let names = Names::of(cx);
        let profile = deck
            .profiles
            .iter()
            .find(|each| each.id == deck.active_profile)
            .cloned();
        let lit: std::collections::HashSet<u16> = deck.lit.iter().copied().collect();
        let deck_id = deck.id;

        let mut profiles = h_flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .child(bold_note(d(cx, "editor.profile"), cx));
        for each in &deck.profiles {
            let (target, id) = (this.clone(), each.id);
            let active = each.id == deck.active_profile;
            let b = small_button(format!("profile-{id}"), each.name.clone(), move |_, cx| {
                target.update(cx, |decks, cx| {
                    decks.key = None;
                    decks.with_app(cx, |app| decks::set_active_profile(app, deck_id, id));
                    cx.notify();
                })
            });
            profiles = profiles.child(if active { b.primary() } else { b });
        }
        profiles = match self.naming.clone() {
            None => {
                let target = this.clone();
                profiles.child(small_button(
                    "add-profile",
                    d(cx, "editor.addProfile"),
                    move |_, cx| {
                        target.update(cx, |decks, cx| {
                            decks.naming = Some(SharedString::default());
                            cx.notify();
                        })
                    },
                ))
            }
            Some(naming) => {
                let (typed, add, cancel) = (this.clone(), this.clone(), this.clone());
                let placeholder = d(cx, "editor.profileName");
                let name_field = field(
                    window,
                    cx,
                    "field-profile-name",
                    &naming,
                    Some(placeholder),
                    false,
                    Commit::OnChange,
                    move |text, _, cx| {
                        let text = SharedString::from(text.to_owned());
                        typed.update(cx, |decks, _| decks.naming = Some(text));
                        false
                    },
                );
                let empty = naming.trim().is_empty();
                profiles
                    .child(
                        div()
                            .w(px(200.))
                            .child(input(&name_field, "profile-name", cx)),
                    )
                    .child(
                        small_button("save-profile", d(cx, "editor.saveProfile"), move |_, cx| {
                            add.update(cx, |decks, cx| decks.add_profile(deck_id, cx))
                        })
                        .primary()
                        .disabled(empty),
                    )
                    .child(small_button(
                        "cancel-profile",
                        t(cx, "settings.cancel"),
                        move |_, cx| {
                            cancel.update(cx, |decks, cx| {
                                decks.naming = None;
                                cx.notify();
                            })
                        },
                    ))
            }
        };

        let keys: Option<AnyElement> = profile.as_ref().map(|profile| {
            let columns = usize::from(deck.columns.max(1));
            let all: Vec<u16> = (0..key_count(deck.columns, deck.rows) as u16).collect();
            v_flex()
                .gap(px(8.))
                .p(px(16.))
                .border_t_1()
                .border_color(p.border)
                .children(all.chunks(columns).map(|row| {
                    h_flex().gap(px(8.)).children(row.iter().map(|&index| {
                        let assigned = profile.keys.iter().find(|key| key.key == index);
                        let label = assigned
                            .map_or_else(|| d(cx, "key.empty"), |key| names.label(&key.action, cx));
                        let on = lit.contains(&index);
                        let picked = self.key == Some(index);
                        let target = this.clone();
                        let aria = format!(
                            "{}{}",
                            t_args(
                                cx,
                                "settings.decks.key.aria",
                                &[("number", &(index + 1)), ("label", &label)]
                            ),
                            if on {
                                format!(" {}", d(cx, "key.lit"))
                            } else {
                                String::new()
                            }
                        );
                        div().flex_1().child(
                            gpui_component::button::Button::new(SharedString::from(format!(
                                "deck-key-{index}"
                            )))
                            .outline()
                            .w_full()
                            .h(px(56.))
                            .selected_key(picked)
                            .accessibility_label(aria)
                            .debug_selector(move || format!("deck-key-{index}"))
                            .when(on, |b| b.bg(p.text).text_color(p.ground))
                            .when(assigned.is_none() && !on, |b| b.text_color(p.text_2))
                            .label(label)
                            .on_click(move |_, _, cx| {
                                target.update(cx, |decks, cx| {
                                    decks.key = Some(index);
                                    decks.action_open = false;
                                    decks.tested = None;
                                    cx.notify();
                                })
                            }),
                        )
                    }))
                }))
                .into_any_element()
        });

        group(
            t_args(cx, "settings.decks.editor.title", &[("name", &deck.name)]),
            false,
            cx,
        )
        .children((!deck.connected).then(|| band(cx).child(bold_note(d(cx, "editor.offline"), cx))))
        .children((!enabled).then(|| band(cx).child(bold_note(d(cx, "editor.disabled"), cx))))
        .child(band(cx).child(profiles))
        .children(keys)
        .child(band(cx).child(note(d(cx, "editor.litHelp"), cx)))
        .into_any_element()
    }

    /// The selected key: what it does when pressed, its flags, and a test.
    fn key_panel(
        &mut self,
        deck: &Deck,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let index = self.key?;
        let profile = deck
            .profiles
            .iter()
            .find(|each| each.id == deck.active_profile)?;
        let current = profile.keys.iter().find(|key| key.key == index).cloned();
        let d = |cx: &App, key: &str| t(cx, &format!("settings.decks.{key}"));
        let this = cx.entity();
        let names = Names::of(cx);
        let offered = Offered::of(cx);
        // The same actions Settings › Hotkeys offers. A target the loaded collection does not have
        // stays, to be seen.
        let mut actions = vec![
            HotkeyAction::ToggleStream,
            HotkeyAction::ToggleRecording,
            HotkeyAction::TogglePauseRecording,
            HotkeyAction::SaveClip,
            HotkeyAction::TakeScreenshot,
        ];
        actions.extend(offered.mutes);
        actions.push(HotkeyAction::PushToTalk);
        actions.extend(offered.in_scenes);
        actions.extend(tipgg_actions());
        if let Some(current) = &current
            && !actions.contains(&current.action)
        {
            actions.push(current.action.clone());
        }
        let (profile_id, deck_id, connected) = (profile.id, deck.id, deck.connected);
        let save = {
            let this = this.clone();
            move |key: DeckKey, cx: &mut App| {
                this.update(cx, |decks, cx| {
                    decks.with_app(cx, |app| decks::set_key(app, profile_id, key));
                })
            }
        };
        let choices: Vec<Choice> = actions
            .iter()
            .enumerate()
            .map(|(position, action)| Choice::new(position.to_string(), names.label(action, cx)))
            .collect();
        let selected = current
            .as_ref()
            .and_then(|key| actions.iter().position(|action| *action == key.action))
            .map(|position| SharedString::from(position.to_string()));
        let (toggle, pick_save) = (this.clone(), save.clone());
        let (light, hold) = (
            current.as_ref().is_some_and(|key| key.light),
            current.as_ref().is_some_and(|key| key.hold),
        );
        let flag =
            |id: &'static str, label: SharedString, value: bool, edit: fn(&mut DeckKey, bool)| {
                let (save, current) = (save.clone(), current.clone());
                Row::new(id, label.clone())
                    .fit()
                    .help(match id {
                        "key-hold" => Some(d(cx, "key.holdHelp")),
                        _ => None,
                    })
                    .control(switch(
                        id,
                        value,
                        current.is_none(),
                        label,
                        move |next, _, cx| {
                            if let Some(mut key) = current.clone() {
                                edit(&mut key, next);
                                save(key, cx);
                            }
                        },
                    ))
            };
        let (test, clear) = (this.clone(), this.clone());
        let tested = self.tested.clone();
        let open = self.action_open;
        Some(
            group(
                t_args(cx, "settings.decks.key.title", &[("number", &(index + 1))]),
                true,
                cx,
            )
            .child(
                Row::new("key-action", d(cx, "key.action")).stack().control(
                    Dropdown::new(
                        "key-action",
                        choices,
                        selected,
                        move |_, cx| {
                            toggle.update(cx, |decks, cx| {
                                decks.action_open = !decks.action_open;
                                cx.notify();
                            })
                        },
                        {
                            let actions = actions.clone();
                            let (light, hold) =
                                (current.as_ref().is_none_or(|key| key.light), hold);
                            move |id, _, cx| {
                                if let Some(action) =
                                    id.parse::<usize>().ok().and_then(|at| actions.get(at))
                                {
                                    pick_save(
                                        DeckKey {
                                            key: index,
                                            action: action.clone(),
                                            light,
                                            hold,
                                        },
                                        cx,
                                    );
                                }
                            }
                        },
                    )
                    .open(open),
                ),
            )
            .child(flag("key-light", d(cx, "key.light"), light, |key, next| {
                key.light = next
            }))
            .child(flag("key-hold", d(cx, "key.hold"), hold, |key, next| {
                key.hold = next
            }))
            .child(
                band(cx)
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x(px(16.))
                    .gap_y(px(8.))
                    .child(
                        button("test-key", d(cx, "key.test"), move |_, cx| {
                            test.update(cx, |decks, cx| {
                                let Some(app) = Self::app(cx) else { return };
                                decks.tested = Some(match decks::test_key(&app, deck_id, index) {
                                    Ok(()) => t(cx, "settings.decks.key.tested"),
                                    Err(error) => error_text(cx, &error),
                                });
                                cx.notify();
                            })
                        })
                        .disabled(current.is_none() || !connected),
                    )
                    .child(
                        button("clear-key", d(cx, "key.clear"), move |_, cx| {
                            clear.update(cx, |decks, cx| {
                                decks.with_app(cx, |app| decks::clear_key(app, profile_id, index));
                            })
                        })
                        .disabled(current.is_none()),
                    )
                    .children((!connected).then(|| bold_note(d(cx, "key.testOffline"), cx)))
                    .children(tested.map(|text| {
                        div()
                            .debug_selector(|| "key-tested".into())
                            .child(bold_note(text, cx))
                    })),
            )
            .children(current.is_none().then(|| {
                div()
                    .px(px(16.))
                    .pb(px(12.))
                    .child(note(t(cx, "settings.hotkeys.notSet"), cx))
            }))
            .into_any_element(),
        )
    }
}

use gpui::prelude::FluentBuilder as _;

trait SelectedKey: Sized {
    fn selected_key(self, picked: bool) -> Self;
}

impl SelectedKey for gpui_component::button::Button {
    fn selected_key(self, picked: bool) -> Self {
        gpui_component::Selectable::selected(self, picked)
    }
}
