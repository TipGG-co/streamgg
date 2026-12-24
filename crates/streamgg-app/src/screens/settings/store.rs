//! The UI's copy of the settings and the stream destinations. SQLite
//! (`services::settings`) is the source of truth: the screen changes values only through the
//! service's `update`, `reset` and destination functions, and what they save or announce comes
//! back here. Stream keys never reach this model, only `has_key`.

use gpui::{App, Context, Entity, SharedString, Subscription};

use crate::i18n::{self, Locale};
use crate::services::db::Store;
use crate::services::hotkeys::{HotkeyAction, HotkeysUnavailable};
use crate::services::settings::{
    SectionSettings, Settings, SettingsChanged, StreamDestination, StreamDestinationsChanged,
};
use crate::services::{AppHandle, ServiceEvents};
use crate::state::EngineState;
use streamgg_engine::OutputState;

pub struct SettingsStore {
    /// `None` until the first read.
    pub settings: Option<Settings>,
    pub destinations: Option<Vec<StreamDestination>>,
    /// Whether the settings could not be read.
    pub load_failed: bool,
    /// Bindings the OS refused at the last registration, usually because another app holds the keys.
    pub refused_hotkeys: Vec<HotkeyAction>,
    _subscriptions: Vec<Subscription>,
}

impl SettingsStore {
    /// Reads the settings and follows the services' events; the screen's one store.
    pub fn new(cx: &mut Context<Self>) -> Self {
        let mut store = Self {
            settings: None,
            destinations: None,
            load_failed: false,
            refused_hotkeys: Vec::new(),
            _subscriptions: Vec::new(),
        };
        let Some(app) = AppHandle::try_global(cx).cloned() else {
            store.load_failed = true;
            return store;
        };
        let events = app.events().clone();
        store._subscriptions = vec![
            cx.subscribe(
                &events,
                |this, _: Entity<ServiceEvents>, event: &SettingsChanged, cx| {
                    this.apply(event.0.clone(), cx);
                },
            ),
            cx.subscribe(
                &events,
                |this, _: Entity<ServiceEvents>, event: &StreamDestinationsChanged, cx| {
                    this.destinations = Some(event.0.clone());
                    cx.notify();
                },
            ),
            cx.subscribe(
                &events,
                |this, _: Entity<ServiceEvents>, event: &HotkeysUnavailable, cx| {
                    this.refused_hotkeys = event.actions.clone();
                    cx.notify();
                },
            ),
        ];
        // Subscribed first, read second: an event that arrives meanwhile is newer than the read.
        match app.try_state::<Store>() {
            Some(db) => match (db.settings(), db.destinations()) {
                (Ok(settings), Ok(destinations)) => {
                    store.settings = Some(settings);
                    store.destinations = Some(destinations);
                }
                _ => store.load_failed = true,
            },
            None => store.load_failed = true,
        }
        store
    }

    /// Puts one saved or announced section in place. The saved language wins over the system's.
    pub fn apply(&mut self, section: SectionSettings, cx: &mut Context<Self>) {
        let settings = self.settings.get_or_insert_with(Settings::default);
        match section {
            SectionSettings::General(value) => {
                // No saved language follows the system's.
                let locale = value
                    .language
                    .and_then(|language| serde_json::to_value(language).ok())
                    .and_then(|tag| tag.as_str().map(Locale::from_tag))
                    .unwrap_or_else(Locale::system);
                let changed = settings.general.language != value.language;
                settings.general = value;
                if changed {
                    i18n::init(locale, cx);
                }
            }
            SectionSettings::Stream(value) => settings.stream = value,
            SectionSettings::Output(value) => settings.output = value,
            SectionSettings::Audio(value) => settings.audio = value,
            SectionSettings::Video(value) => settings.video = value,
            SectionSettings::Hotkeys(value) => settings.hotkeys = value,
            SectionSettings::Advanced(value) => settings.advanced = value,
        }
        self.load_failed = false;
        cx.notify();
    }
}

/// Whether a stream or recording is on air right now (starting, reconnecting and stopping count).
pub fn is_live(cx: &App) -> bool {
    let outputs = &EngineState::global(cx).outputs.read(cx).outputs;
    outputs.stream != OutputState::Idle || outputs.recording != OutputState::Idle
}

/// The body of a reset confirmation: while an output runs it also says the reset can interrupt it.
pub fn reset_body(body: SharedString, cx: &App) -> SharedString {
    if is_live(cx) {
        format!("{body} {}", crate::i18n::t(cx, "settings.reset.live")).into()
    } else {
        body
    }
}
