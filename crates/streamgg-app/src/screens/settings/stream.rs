//! Settings › Stream, with the platforms' sign-in rows.

use std::collections::{HashMap, HashSet};

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement,
    Render, SharedString, Styled, Subscription, Window, div, px,
};
use gpui_component::button::ButtonVariants;
use gpui_component::{Disableable, h_flex, v_flex};
use serde_json::json;

use super::Page as SettingsPage;
use super::destination::{DestinationEditor, NewCustomRtmp, key_of};
use super::form::Form;
use super::page::Page;
use super::rows::{help, plain, select_row, toggle_row};
use super::session::Session;
use super::ui::{
    Choice, Dropdown, alert, button, column, columns, error_text, group, loading, note,
};
use crate::app::{Route, navigate};
use crate::i18n::{t, t_args};
use crate::services::AppHandle;
use crate::services::handle;
use crate::services::platforms::{self, Platform, PlatformAccount, PlatformStatus, StreamSetup};
use crate::services::settings::{self, DestinationInput, StreamDestination, StreamService};
use crate::theme::{CONTROL_HEIGHT, Palette};

const PLATFORMS: [Platform; 3] = [Platform::Youtube, Platform::Twitch, Platform::Tiktok];
/// What the "add" row offers; custom RTMP has its own panel but can still be added again here.
const SERVICES: [StreamService; 7] = [
    StreamService::Youtube,
    StreamService::Twitch,
    StreamService::Tiktok,
    StreamService::Facebook,
    StreamService::Kick,
    StreamService::Restream,
    StreamService::CustomRtmp,
];

pub(crate) fn tag(service: StreamService) -> &'static str {
    match service {
        StreamService::Youtube => "YT",
        StreamService::Twitch => "TW",
        StreamService::Tiktok => "TT",
        StreamService::Facebook => "FB",
        StreamService::Kick => "KI",
        StreamService::Restream => "RS",
        StreamService::CustomRtmp => "RTMP",
    }
}

fn service_of(platform: Platform) -> StreamService {
    match platform {
        Platform::Youtube => StreamService::Youtube,
        Platform::Twitch => StreamService::Twitch,
        Platform::Tiktok => StreamService::Tiktok,
    }
}

/// Servers a new destination starts with; the user can still edit them. Others start empty.
/// shortcut: Restream's auto-select ingest; if Restream changes it, the user pastes the one from
/// their dashboard.
fn default_server(service: StreamService) -> &'static str {
    match service {
        StreamService::Restream => "rtmp://live.restream.io/live",
        _ => "",
    }
}

pub struct Stream {
    form: Entity<Form>,
    session: Entity<Session>,
    editing: HashSet<u32>,
    editors: HashMap<u32, Entity<DestinationEditor>>,
    custom: Entity<DestinationEditor>,
    new_custom: Entity<NewCustomRtmp>,
    add_open: bool,
    add_list_open: bool,
    add_service: StreamService,
    add_error: Option<SharedString>,
    platform_error: Option<(Platform, SharedString)>,
    /// The platform whose "Check again" is still reading TipGG.
    pub(super) checking: Option<Platform>,
    _subscriptions: Vec<Subscription>,
}

impl Stream {
    pub fn new(form: Entity<Form>, session: Entity<Session>, cx: &mut Context<Self>) -> Self {
        Self {
            _subscriptions: vec![
                cx.observe(&form, |_, _, cx| cx.notify()),
                cx.observe(&session, |_, _, cx| cx.notify()),
                // SQLite hands a removed destination's id to the next one, so a removed one's
                // editor state must not outlive it.
                cx.observe(&form.read(cx).store().clone(), |this, store, cx| {
                    if let Some(list) = &store.read(cx).destinations {
                        let kept = |id: &u32| list.iter().any(|each| each.id == *id);
                        this.editing.retain(kept);
                        this.editors.retain(|id, _| kept(id));
                    }
                    cx.notify();
                }),
            ],
            form,
            session,
            editing: HashSet::new(),
            editors: HashMap::new(),
            custom: cx.new(|_| DestinationEditor::new(0, true)),
            new_custom: cx.new(|_| NewCustomRtmp::new()),
            add_open: false,
            add_list_open: false,
            add_service: StreamService::Facebook,
            add_error: None,
            platform_error: None,
            checking: None,
        }
    }

    /// Saves a new destination for `service`, with the server its service starts with.
    fn create(
        &self,
        service: StreamService,
        cx: &App,
    ) -> Option<Result<StreamDestination, crate::services::error::ServiceError>> {
        let app = AppHandle::try_global(cx)?;
        Some(settings::save_destination(
            app,
            DestinationInput {
                id: None,
                service,
                server_url: default_server(service).to_owned(),
            },
        ))
    }

    /// Opens a destination's editor with its first empty field focused: a new one is no use until
    /// the server and the key are filled in.
    fn open_editor(&mut self, id: u32, cx: &mut Context<Self>) {
        self.editing.insert(id);
        self.editor(id, cx)
            .update(cx, |editor, _| editor.focus_first_empty = true);
    }

    fn add(&mut self, cx: &mut Context<Self>) {
        let Some(created) = self.create(self.add_service, cx) else {
            return;
        };
        match created {
            Ok(destination) => {
                self.add_error = None;
                self.add_open = false;
                self.open_editor(destination.id, cx);
            }
            Err(error) => self.add_error = Some(error_text(cx, &error)),
        }
        cx.notify();
    }

    /// "Add key" on a platform TipGG has no key for: the key goes in that platform's destination
    /// below the row, which is made first when there is none.
    fn add_key(&mut self, platform: Platform, cx: &mut Context<Self>) {
        let service = service_of(platform);
        let existing = self
            .form
            .read(cx)
            .store()
            .read(cx)
            .destinations
            .iter()
            .flatten()
            .find(|each| each.service == service)
            .map(|each| each.id);
        let id = match existing {
            Some(id) => Ok(id),
            None => match self.create(service, cx) {
                Some(created) => created.map(|created| created.id),
                None => return,
            },
        };
        match id {
            Ok(id) => {
                self.platform_error = None;
                self.open_editor(id, cx);
            }
            Err(error) => self.platform_error = Some((platform, error_text(cx, &error))),
        }
        cx.notify();
    }

    pub(super) fn platform_action(
        &mut self,
        platform: Platform,
        refresh: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(app) = AppHandle::try_global(cx).cloned() else {
            return;
        };
        self.platform_error = None;
        if refresh {
            self.checking = Some(platform);
            cx.notify();
            let refreshing = handle::spawn({
                let app = app.clone();
                async move { platforms::refresh(&app).await }
            });
            cx.spawn(async move |this, cx| {
                let result = refreshing.await;
                this.update(cx, |this, cx| {
                    this.checking = None;
                    if let Ok(Err(error)) = result {
                        this.platform_error = Some((platform, error_text(cx, &error)));
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
        } else if let Err(error) = platforms::open_tipgg(&app) {
            self.platform_error = Some((platform, error_text(cx, &error)));
        }
        cx.notify();
    }

    fn editor(&mut self, id: u32, cx: &mut Context<Self>) -> Entity<DestinationEditor> {
        self.editors
            .entry(id)
            .or_insert_with(|| cx.new(|_| DestinationEditor::new(id, false)))
            .clone()
    }

    /// One platform: tag, name, where it stands with TipGG, and the buttons that move it on.
    /// Platforms are linked on TipGG's integrations page, so Connect, Reconnect and Disconnect
    /// all open it, and "Check again" re-reads it on demand.
    fn platform_row(&self, account: &PlatformAccount, cx: &mut Context<Self>) -> AnyElement {
        let p = *Palette::global(cx);
        let platform = account.platform;
        let name = t(cx, &format!("common.platforms.names.{}", key_of(&platform)));
        let c = |cx: &App, key: &str| t(cx, &format!("common.platforms.{key}"));
        let this = cx.entity();
        let open = |label: SharedString, primary: bool, id: &'static str| {
            let this = this.clone();
            let b = button(
                format!("{id}-{}", key_of(&platform)),
                label,
                move |_, cx| {
                    this.update(cx, |stream, cx| stream.platform_action(platform, false, cx))
                },
            );
            if primary { b.primary() } else { b }
        };
        let check = || {
            let this = this.clone();
            button(
                format!("check-{}", key_of(&platform)),
                c(cx, "checkAgain"),
                move |_, cx| {
                    this.update(cx, |stream, cx| stream.platform_action(platform, true, cx))
                },
            )
        };
        let mut note_text = c(cx, "status.notLinked");
        let mut warn = false;
        let mut pending = false;
        let mut buttons: Vec<AnyElement> = vec![
            open(c(cx, "settings.connect"), true, "connect").into_any_element(),
            check().into_any_element(),
        ];
        let status = if self.checking == Some(platform) {
            &PlatformStatus::Checking
        } else {
            &account.status
        };
        match status {
            PlatformStatus::TipggSignedOut => {
                note_text = c(cx, "status.tipggSignedOut");
                buttons = vec![
                    button(
                        format!("sign-in-{}", key_of(&platform)),
                        c(cx, "actions.tipggSignIn"),
                        |_, cx| navigate(Route::Settings(SettingsPage::Tipgg), cx),
                    )
                    .primary()
                    .into_any_element(),
                ];
            }
            PlatformStatus::Checking => {
                note_text = c(cx, "status.checking");
                buttons = Vec::new();
            }
            PlatformStatus::NotInTipgg => {
                note_text = t_args(cx, "common.platforms.status.notInTipgg", &[("name", &name)]);
                buttons = vec![
                    button(
                        format!("add-key-{}", key_of(&platform)),
                        c(cx, "actions.addKey"),
                        {
                            let this = this.clone();
                            move |_, cx| this.update(cx, |stream, cx| stream.add_key(platform, cx))
                        },
                    )
                    .into_any_element(),
                ];
            }
            PlatformStatus::NotConfigured => {
                note_text = t_args(
                    cx,
                    "common.platforms.status.notConfigured",
                    &[("name", &name)],
                );
                pending = true;
                buttons = vec![
                    button(
                        format!("connect-{}", key_of(&platform)),
                        c(cx, "settings.connect"),
                        |_, _| {},
                    )
                    .disabled(true)
                    .into_any_element(),
                ];
            }
            PlatformStatus::NotLinked => {}
            PlatformStatus::Linked {
                account_name,
                stream,
            } => {
                note_text = t_args(
                    cx,
                    "common.platforms.settings.signedInAs",
                    &[("channel", account_name)],
                );
                buttons = vec![
                    open(c(cx, "settings.disconnect"), false, "disconnect").into_any_element(),
                ];
                match stream {
                    StreamSetup::Preparing => {
                        note_text = t_args(
                            cx,
                            "common.platforms.status.preparing",
                            &[("account", account_name)],
                        );
                    }
                    StreamSetup::PasteKey => {
                        let guide = match platform.key_page() {
                            Some(_) => "common.platforms.status.pasteKeyGuide",
                            None => "common.platforms.status.pasteKey",
                        };
                        note_text =
                            t_args(cx, guide, &[("account", account_name), ("name", &name)]);
                        pending = true;
                        if let Some(url) = platform.key_page() {
                            buttons.insert(
                                0,
                                button(
                                    format!("key-page-{}", key_of(&platform)),
                                    t_args(
                                        cx,
                                        "common.platforms.actions.openKeyPage",
                                        &[("name", &name)],
                                    ),
                                    move |_, cx| crate::platform::browser::open(url, cx),
                                )
                                .primary()
                                .into_any_element(),
                            );
                        }
                        buttons.insert(
                            1.min(buttons.len()),
                            button(
                                format!("add-key-{}", key_of(&platform)),
                                c(cx, "actions.addKey"),
                                {
                                    let this = this.clone();
                                    move |_, cx| {
                                        this.update(cx, |stream, cx| stream.add_key(platform, cx))
                                    }
                                },
                            )
                            .into_any_element(),
                        );
                    }
                    StreamSetup::Failed { failure } => {
                        note_text = t_args(
                            cx,
                            &format!("common.platforms.failure.{}", key_of(failure)),
                            &[("name", &name)],
                        );
                        warn = true;
                        buttons = vec![check().into_any_element()];
                        if key_of(failure) == "relink" {
                            buttons.insert(
                                0,
                                open(c(cx, "settings.reconnect"), true, "reconnect")
                                    .into_any_element(),
                            );
                        }
                    }
                    StreamSetup::Ready { .. } => {}
                }
            }
        }
        let tone = if warn || pending { p.pending } else { p.text_2 };
        let error = self
            .platform_error
            .as_ref()
            .filter(|(failed, _)| *failed == platform)
            .map(|(_, message)| message.clone());
        h_flex()
            .id(SharedString::from(format!(
                "platform-{}",
                key_of(&platform)
            )))
            .debug_selector({
                let key = key_of(&platform);
                move || format!("platform-{key}")
            })
            .flex_wrap()
            .items_center()
            .gap_x(px(16.))
            .gap_y(px(8.))
            .min_h(px(60.))
            .px(px(16.))
            .py(px(12.))
            .border_t_1()
            .border_color(p.border)
            .child(tag_box(tag(service_of(platform)), CONTROL_HEIGHT, cx))
            .child(
                v_flex()
                    .min_w(px(0.))
                    .flex_basis(px(220.))
                    .flex_grow_1()
                    .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(name))
                    .child(div().text_size(px(12.)).text_color(tone).child(note_text)),
            )
            .children(buttons)
            .children(error.map(|message| div().w_full().child(alert(message, cx))))
            .into_any_element()
    }

    /// A saved destination as a row: what it is and whether its key is saved, with an Edit toggle
    /// for the server, the key and removing it. `attached` is a platform's destination, drawn
    /// under that platform's sign-in row.
    fn destination_item(
        &mut self,
        destination: &StreamDestination,
        attached: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = *Palette::global(cx);
        let d = |cx: &App, key: &str| t(cx, &format!("settings.stream.destinations.{key}"));
        let name = d(cx, &format!("services.{}", key_of(&destination.service)));
        let id = destination.id;
        let open = self.editing.contains(&id);
        let editor = self.editor(id, cx);
        let this = cx.entity();
        v_flex()
            // A row that belongs to the one above it has no line between them.
            .when(!attached, |this| this.border_t_1().border_color(p.border))
            .child(
                h_flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x(px(16.))
                    .gap_y(px(8.))
                    .px(px(16.))
                    .py(px(8.))
                    .min_h(px(if attached { 44. } else { 60. }))
                    .child(if attached {
                        div().w(px(44.)).flex_none().into_any_element()
                    } else {
                        tag_box(tag(destination.service), CONTROL_HEIGHT, cx).into_any_element()
                    })
                    .child(
                        v_flex()
                            .min_w(px(0.))
                            .flex_basis(px(220.))
                            .flex_grow_1()
                            .children((!attached).then(|| {
                                div()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(name.clone())
                            }))
                            .child(div().text_size(px(12.)).text_color(p.text_2).child(d(
                                cx,
                                if destination.has_key && destination.needs_vertical_key() {
                                    "noVerticalKey"
                                } else if destination.has_key
                                    || (destination.has_vertical_key && !destination.horizontal)
                                {
                                    "keySaved"
                                } else if destination.server_url.is_empty()
                                    && destination.ingest.is_none()
                                {
                                    "noServer"
                                } else {
                                    "noKey"
                                },
                            ))),
                    )
                    .child(
                        button(
                            format!("edit-{id}"),
                            d(cx, if open { "done" } else { "editShort" }),
                            move |_, cx| {
                                this.update(cx, |stream, cx| {
                                    if !stream.editing.remove(&id) {
                                        stream.editing.insert(id);
                                    }
                                    cx.notify();
                                })
                            },
                        )
                        .aria_expanded(open),
                    ),
            )
            .children(open.then(|| DestinationEditor::render_for(&editor, destination, window, cx)))
            .into_any_element()
    }

    /// The add row: pick a service, and its destination appears to be filled in.
    fn add_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = *Palette::global(cx);
        let d = |cx: &App, key: &str| t(cx, &format!("settings.stream.destinations.{key}"));
        let this = cx.entity();
        let (toggle, toggle_list, pick, add) =
            (this.clone(), this.clone(), this.clone(), this.clone());
        v_flex()
            .border_t_1()
            .border_color(p.border)
            .child(
                button("add-other", d(cx, "addOther"), move |_, cx| {
                    toggle.update(cx, |stream, cx| {
                        stream.add_open = !stream.add_open;
                        cx.notify();
                    })
                })
                .ghost()
                .aria_expanded(self.add_open),
            )
            .children(self.add_open.then(|| {
                let choices = SERVICES
                    .iter()
                    .map(|service| {
                        Choice::new(
                            key_of(service),
                            d(cx, &format!("services.{}", key_of(service))),
                        )
                    })
                    .collect();
                h_flex()
                    .flex_wrap()
                    .items_end()
                    .gap(px(8.))
                    .px(px(16.))
                    .pb(px(12.))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w(px(160.))
                            .gap(px(4.))
                            .child(note(d(cx, "addService"), cx))
                            .child(
                                Dropdown::new(
                                    "add-service",
                                    choices,
                                    Some(key_of(&self.add_service).into()),
                                    move |_, cx| {
                                        toggle_list.update(cx, |stream, cx| {
                                            stream.add_list_open = !stream.add_list_open;
                                            cx.notify();
                                        })
                                    },
                                    move |id, _, cx| {
                                        let Some(service) = SERVICES
                                            .iter()
                                            .find(|each| key_of(*each) == id.as_ref())
                                        else {
                                            return;
                                        };
                                        pick.update(cx, |stream, cx| {
                                            stream.add_service = *service;
                                            stream.add_list_open = false;
                                            cx.notify();
                                        })
                                    },
                                )
                                .open(self.add_list_open),
                            ),
                    )
                    .child(button("add-destination", d(cx, "add"), move |_, cx| {
                        add.update(cx, |stream, cx| stream.add(cx))
                    }))
            }))
            .children(
                self.add_error
                    .clone()
                    .map(|message| div().px(px(16.)).pb(px(12.)).child(alert(message, cx))),
            )
            .into_any_element()
    }
}

fn tag_box(text: &'static str, size: f32, cx: &App) -> impl IntoElement {
    crate::components::platform_mark(text, size, cx)
}

impl Render for Stream {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let form = self.form.clone();
        let destinations: Option<Vec<StreamDestination>> =
            self.form.read(cx).store().read(cx).destinations.clone();
        let accounts = self.session.read(cx).platforms.clone();

        // The first custom destination is the "Custom RTMP" panel's.
        let custom = destinations
            .iter()
            .flatten()
            .find(|each| each.service == StreamService::CustomRtmp)
            .cloned();
        let mut overlays = Vec::new();
        let mut rows: Vec<AnyElement> = Vec::new();
        for platform in PLATFORMS {
            let account = accounts
                .iter()
                .flatten()
                .find(|account| account.platform == platform)
                .cloned();
            let attached = account.is_some();
            if let Some(account) = &account {
                rows.push(self.platform_row(account, cx));
            }
            for destination in destinations
                .iter()
                .flatten()
                .filter(|each| each.service == service_of(platform))
            {
                rows.push(self.destination_item(destination, attached, window, cx));
            }
        }
        let others: Vec<StreamDestination> = destinations
            .iter()
            .flatten()
            .filter(|each| {
                !PLATFORMS.iter().any(|p| service_of(*p) == each.service)
                    && Some(each.id) != custom.as_ref().map(|c| c.id)
            })
            .cloned()
            .collect();
        for destination in &others {
            rows.push(self.destination_item(destination, false, window, cx));
        }
        for destination in destinations.iter().flatten() {
            if let Some(editor) = self.editors.get(&destination.id) {
                overlays.extend(DestinationEditor::overlay(editor, destination, cx));
            }
        }
        let custom_panel: Option<AnyElement> = destinations.as_ref().map(|_| match &custom {
            Some(destination) => {
                // One editor for whichever destination is the custom one.
                if self.custom.read(cx).id != destination.id {
                    self.custom = cx.new(|_| DestinationEditor::new(destination.id, true));
                }
                overlays.extend(DestinationEditor::overlay(&self.custom, destination, cx));
                DestinationEditor::render_for(&self.custom, destination, window, cx)
            }
            None => NewCustomRtmp::render_for(&self.new_custom, window, cx),
        });
        let add_row = self.add_row(cx);

        Page::new(t(cx, "settings.stream.title")).render(
            &form.clone(),
            window,
            cx,
            overlays,
            move |_, cx| {
                let s = |cx: &App, key: &str| t(cx, &format!("settings.stream.{key}"));
                let delays = vec![
                    (json!(0), s(cx, "connection.delay.off")),
                    (
                        json!(5),
                        t_args(
                            cx,
                            "settings.stream.connection.delay.seconds",
                            &[("count", &5)],
                        ),
                    ),
                    (
                        json!(15),
                        t_args(
                            cx,
                            "settings.stream.connection.delay.seconds",
                            &[("count", &15)],
                        ),
                    ),
                    (
                        json!(30),
                        t_args(
                            cx,
                            "settings.stream.connection.delay.seconds",
                            &[("count", &30)],
                        ),
                    ),
                ];
                let links = vec![
                    (
                        json!("every15Minutes"),
                        s(cx, "every.tipLink.every15Minutes"),
                    ),
                    (
                        json!("every30Minutes"),
                        s(cx, "every.tipLink.every30Minutes"),
                    ),
                    (json!("onGoLive"), s(cx, "every.tipLink.onGoLive")),
                    (json!("never"), s(cx, "every.tipLink.never")),
                ];
                let panel = group(s(cx, "destinations.title"), false, cx)
                    .children(destinations.is_none().then(|| {
                        div().px(px(16.)).py(px(12.)).child(loading(
                            t(cx, "settings.loading"),
                            1,
                            cx,
                        ))
                    }))
                    .children(rows)
                    .child(add_row);
                columns()
                    .child(column().child(panel).children(custom_panel.map(|panel| {
                        group(s(cx, "destinations.services.customRtmp"), false, cx).child(panel)
                    })))
                    .child(
                        column()
                            .child(
                                group(s(cx, "connection.title"), false, cx)
                                    .child(toggle_row(
                                        &form,
                                        "reconnectAutomatically",
                                        s(cx, "connection.reconnect.label"),
                                        help(s(cx, "connection.reconnect.help")),
                                        false,
                                        cx,
                                    ))
                                    .child(toggle_row(
                                        &form,
                                        "lowerBitrateWhenCongested",
                                        s(cx, "connection.lowerBitrate.label"),
                                        help(s(cx, "connection.lowerBitrate.help")),
                                        false,
                                        cx,
                                    ))
                                    .child(select_row(
                                        &form,
                                        "delaySeconds",
                                        s(cx, "connection.delay.label"),
                                        help(s(cx, "connection.delay.help")),
                                        delays,
                                        &plain,
                                        false,
                                        false,
                                        cx,
                                    )),
                            )
                            .child(
                                group(s(cx, "every.title"), false, cx)
                                    .child(toggle_row(
                                        &form,
                                        "sameTitleEverywhere",
                                        s(cx, "every.sameTitle"),
                                        None,
                                        false,
                                        cx,
                                    ))
                                    .child(select_row(
                                        &form,
                                        "postTipLink",
                                        s(cx, "every.tipLink.label"),
                                        help(s(cx, "every.tipLink.help")),
                                        links,
                                        &plain,
                                        false,
                                        false,
                                        cx,
                                    ))
                                    .child(toggle_row(
                                        &form,
                                        "mergeChat",
                                        s(cx, "every.mergeChat"),
                                        None,
                                        false,
                                        cx,
                                    )),
                            ),
                    )
                    .into_any_element()
            },
        )
    }
}
