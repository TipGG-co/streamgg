//! The saved settings and stream destinations as a gpui entity: read
//! from the store once, then kept current by the settings events. Written only by the services.

use gpui::{App, AppContext, Context, Entity, Global, Subscription};

use crate::services::db::Store;
use crate::services::handle::{AppHandle, ServiceEvents};
use crate::services::settings::{
    SectionSettings, Settings, SettingsChanged, StreamDestination, StreamDestinationsChanged,
};

pub struct SettingsMirror {
    /// `None` until the store could be read.
    pub settings: Option<Settings>,
    pub destinations: Option<Vec<StreamDestination>>,
    _subscriptions: Vec<Subscription>,
}

struct Shared(Entity<SettingsMirror>);
impl Global for Shared {}

impl SettingsMirror {
    /// The one mirror; it reads the store when first asked for.
    pub fn global(cx: &mut App) -> Entity<Self> {
        if let Some(shared) = cx.try_global::<Shared>() {
            return shared.0.clone();
        }
        let mirror = cx.new(Self::new);
        cx.set_global(Shared(mirror.clone()));
        mirror
    }

    fn new(cx: &mut Context<Self>) -> Self {
        let mut subscriptions = Vec::new();
        let (mut settings, mut destinations) = (None, None);
        if let Some(app) = AppHandle::try_global(cx).cloned() {
            if let Some(store) = app.try_state::<Store>() {
                settings = store.settings().ok();
                destinations = store.destinations().ok();
            }
            let events = app.events().clone();
            subscriptions.push(cx.subscribe(&events, Self::settings_changed));
            subscriptions.push(cx.subscribe(&events, Self::destinations_changed));
        }
        Self {
            settings,
            destinations,
            _subscriptions: subscriptions,
        }
    }

    fn settings_changed(
        &mut self,
        _: Entity<ServiceEvents>,
        event: &SettingsChanged,
        cx: &mut Context<Self>,
    ) {
        let Some(settings) = self.settings.as_mut() else {
            return;
        };
        match event.0.clone() {
            SectionSettings::General(value) => settings.general = value,
            SectionSettings::Stream(value) => settings.stream = value,
            SectionSettings::Output(value) => settings.output = value,
            SectionSettings::Audio(value) => settings.audio = value,
            SectionSettings::Video(value) => settings.video = value,
            SectionSettings::Hotkeys(value) => settings.hotkeys = value,
            SectionSettings::Advanced(value) => settings.advanced = value,
        }
        cx.notify();
    }

    fn destinations_changed(
        &mut self,
        _: Entity<ServiceEvents>,
        event: &StreamDestinationsChanged,
        cx: &mut Context<Self>,
    ) {
        self.destinations = Some(event.0.clone());
        cx.notify();
    }
}
