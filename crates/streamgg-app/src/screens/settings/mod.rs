//! Settings: the sections, in a window of their own (ADR 0012).
//!
//! The window's root view is [`SettingsScreen`], which [`view`] builds for the shell: the section
//! list on the left and the routed section on the right. Each section is its own file here:
//!
//! - a section of saved settings (General, Stream, Output, Audio, Video, Hotkeys, Advanced) has a
//!   [`form::Form`] over the settings service and draws [`rows`] inside a [`page::Page`];
//! - Control decks and TipGG & accounts follow their own services;
//! - About has nothing to save.
//!
//! What the OS glue owns (the updater, the log export, suspending global hotkeys) is reached only
//! through [`system`]. [`apply_saved_language`] belongs in the start-up, after the services.

mod about;
mod advanced;
mod audio;
mod decks;
mod destination;
mod form;
mod general;
mod hotkey_actions;
mod hotkeys;
mod key_capture;
mod logs;
mod output;
mod page;
mod page_frame;
mod recommended_bitrate;
mod rows;
mod session;
mod store;
mod stream;
#[cfg(test)]
pub(crate) mod testing;
#[cfg(test)]
mod tests;
mod tipgg;
pub(crate) mod ui;
mod updates;
mod video;

use std::collections::HashMap;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyView, App, AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement,
    Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::{Selectable, h_flex, v_flex};

use crate::app::{ChildWindow, Chrome, HeaderSlots, Route, Router, navigate};
use crate::i18n::t;
use crate::services::settings::SettingsSection;
use crate::theme::{CONTROL_HEIGHT, Palette};
pub(crate) use destination::key_of;
use form::Form;
pub(crate) use recommended_bitrate::youtube_minimum;
use store::SettingsStore;
pub(crate) use stream::tag as service_tag;
pub(crate) use video::encoded_size;

/// The i18n key of the screen's title.
pub const TITLE: &str = "settings.nav.label";

/// The screen's pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Page {
    General,
    Stream,
    Output,
    Audio,
    Video,
    Hotkeys,
    Decks,
    Advanced,
    Tipgg,
    About,
}

impl Page {
    pub const ALL: [Self; 10] = [
        Self::General,
        Self::Stream,
        Self::Output,
        Self::Audio,
        Self::Video,
        Self::Hotkeys,
        Self::Decks,
        Self::Advanced,
        Self::Tipgg,
        Self::About,
    ];

    /// The route's path, for deep links and the app menu.
    pub fn path(self) -> &'static str {
        match self {
            Self::General => "/settings/general",
            Self::Stream => "/settings/stream",
            Self::Output => "/settings/output",
            Self::Audio => "/settings/audio",
            Self::Video => "/settings/video",
            Self::Hotkeys => "/settings/hotkeys",
            Self::Decks => "/settings/decks",
            Self::Advanced => "/settings/advanced",
            Self::Tipgg => "/settings/tipgg",
            Self::About => "/settings/about",
        }
    }

    /// The app frame around the page.
    pub fn chrome(self) -> Chrome {
        match self {
            Self::General
            | Self::Stream
            | Self::Output
            | Self::Audio
            | Self::Video
            | Self::Hotkeys
            | Self::Decks
            | Self::Advanced
            | Self::Tipgg
            | Self::About => Chrome::Window(ChildWindow::Settings),
        }
    }
}

impl Page {
    /// The i18n key of the page's title, which is its entry in the section list.
    fn title_key(self) -> &'static str {
        match self {
            Self::General => "settings.general.title",
            Self::Stream => "settings.stream.title",
            Self::Output => "settings.output.title",
            Self::Audio => "settings.audio.title",
            Self::Video => "settings.video.title",
            Self::Hotkeys => "settings.hotkeys.title",
            Self::Decks => "settings.decks.title",
            Self::Advanced => "settings.advanced.title",
            Self::Tipgg => "settings.tipgg.title",
            Self::About => "common.menu.about",
        }
    }

    fn key(self) -> &'static str {
        self.path().trim_start_matches("/settings/")
    }
}

/// The Settings window's root view: the section list on the left and the routed section on the
/// right (`SettingsLayout`). Each section's view is made when it is first shown and kept, so a
/// half-typed field and an open list survive a visit to another section.
pub struct SettingsScreen {
    store: Entity<SettingsStore>,
    session: Entity<session::Session>,
    pages: HashMap<Page, AnyView>,
    _router: Subscription,
    /// Redraws the section list when the account changes (its dot).
    _account: Subscription,
}

/// The screen's view. It reads its page from the router on every render; the header is not used
/// (Settings has a window of its own, ADR 0012).
pub fn view(_header: &Entity<HeaderSlots>, _window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(SettingsScreen::new).into()
}

impl SettingsScreen {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let router = Router::global(cx);
        let session = cx.new(session::Session::new);
        Self {
            store: cx.new(SettingsStore::new),
            _account: cx.observe(&session, |_, _, cx| cx.notify()),
            session,
            pages: HashMap::new(),
            _router: cx.observe(&router, |_, _, cx| cx.notify()),
        }
    }

    fn page_view(&mut self, page: Page, cx: &mut Context<Self>) -> AnyView {
        if let Some(view) = self.pages.get(&page) {
            return view.clone();
        }
        let store = self.store.clone();
        let session = self.session.clone();
        let form = |section, cx: &mut Context<Self>| cx.new(|cx| Form::new(section, &store, cx));
        let view: AnyView = match page {
            Page::General => {
                let form = form(SettingsSection::General, cx);
                cx.new(|cx| general::General::new(form, cx)).into()
            }
            Page::Stream => {
                let form = form(SettingsSection::Stream, cx);
                cx.new(|cx| stream::Stream::new(form, session, cx)).into()
            }
            Page::Output => {
                let form = form(SettingsSection::Output, cx);
                cx.new(|cx| output::Output::new(form, cx)).into()
            }
            Page::Audio => {
                let form = form(SettingsSection::Audio, cx);
                cx.new(|cx| audio::Audio::new(form, cx)).into()
            }
            Page::Video => {
                let form = form(SettingsSection::Video, cx);
                cx.new(|cx| video::Video::new(form, cx)).into()
            }
            Page::Hotkeys => {
                let form = form(SettingsSection::Hotkeys, cx);
                cx.new(|cx| hotkeys::Hotkeys::new(form, cx)).into()
            }
            Page::Advanced => {
                let form = form(SettingsSection::Advanced, cx);
                cx.new(|cx| advanced::Advanced::new(form, session, cx))
                    .into()
            }
            Page::Decks => {
                let model = cx.new(decks::DecksModel::new);
                cx.new(|cx| decks::Decks::new(model, cx)).into()
            }
            Page::Tipgg => cx.new(|cx| tipgg::ConnectTipgg::new(session, cx)).into(),
            Page::About => cx.new(|_| about::About).into(),
        };
        self.pages.insert(page, view.clone());
        view
    }
}

impl Render for SettingsScreen {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let route = Router::route_in(window, cx);
        let page = match route {
            Route::Settings(page) => page,
            _ => Page::General,
        };
        let main = self.page_view(page, cx);
        let connected = self.session.read(cx).signed_in();
        let autosave: Option<SharedString> =
            (!matches!(page, Page::Tipgg | Page::About)).then(|| t(cx, "settings.autosave"));
        h_flex()
            .id("screen-settings")
            .debug_selector(|| "screen-settings".into())
            .size_full()
            .child(
                v_flex()
                    .id("settings-nav")
                    .w(px(208.))
                    .flex_none()
                    .h_full()
                    // The list is taller than the window at its smallest.
                    .overflow_y_scroll()
                    .gap(px(4.))
                    .px(px(12.))
                    .py(px(20.))
                    .border_r_1()
                    .border_color(p.border)
                    .children(Page::ALL.iter().map(|&each| {
                        let current = each == page;
                        Button::new(SharedString::from(format!("settings-nav-{}", each.key())))
                            .ghost()
                            .selected(current)
                            .w_full()
                            .h(px(CONTROL_HEIGHT))
                            .justify_start()
                            .debug_selector(move || format!("settings-nav-{}", each.key()))
                            .label(t(cx, each.title_key()))
                            .when(current, |button| button.bg(p.text).text_color(p.ground))
                            .when(each == Page::Tipgg, |button| button.mt(px(12.)))
                            // A connected TipGG account shows as the accent dot.
                            .when(each == Page::Tipgg && connected, |button| {
                                button.child(
                                    div()
                                        .ml(px(8.))
                                        .size(px(6.))
                                        .rounded_full()
                                        .bg(p.accent)
                                        .debug_selector(|| "settings-nav-tipgg-dot".into()),
                                )
                            })
                            .on_click(move |_, _, cx| navigate(Route::Settings(each), cx))
                    }))
                    .child(div().flex_1())
                    .children(autosave.map(|text| {
                        div()
                            .px(px(12.))
                            .pt(px(16.))
                            .text_size(px(12.))
                            .text_color(p.text_2)
                            .child(text)
                    })),
            )
            .child(div().flex_1().min_w(px(0.)).h_full().child(main))
    }
}

/// Applies the saved language (Settings › General › Language) at start-up: it wins over the
/// system's until the user picks another. Call it after `services::start`; changing the language
/// later is applied by the screen itself.
pub fn apply_saved_language(cx: &mut App) {
    let saved = crate::services::AppHandle::try_global(cx)
        .and_then(|app| app.try_state::<crate::services::db::Store>())
        .and_then(|db| db.settings().ok())
        .and_then(|settings| settings.general.language)
        .and_then(|language| serde_json::to_value(language).ok())
        .and_then(|tag| tag.as_str().map(crate::i18n::Locale::from_tag));
    if let Some(locale) = saved {
        crate::i18n::init(locale, cx);
    }
}
