//! One settings section as a form (`useSection`): reads the section from the store as JSON, saves
//! the whole section with a patch applied (the backend resets omitted fields to defaults), keeps
//! the backend's message per field, and holds a change that interrupts a live output until the
//! user confirms it. A rejected value leaves the control on the saved value, with the message
//! next to it.
//!
//! Fields are named as in the saved JSON (`videoBitrateKbps`), so a row needs no code per type:
//! the patch is a JSON value and the service validates it.

use std::collections::HashMap;

use gpui::{App, Context, Entity, SharedString, Subscription};
use serde_json::{Map, Value, json};

use super::store::{SettingsStore, is_live};
use super::ui::error_text;
use crate::services::AppHandle;
use crate::services::error::ServiceError;
use crate::services::settings::{self, SectionSettings, SettingEffect, Settings, SettingsSection};

pub type Patch = Vec<(&'static str, Value)>;

pub struct Form {
    pub section: SettingsSection,
    store: Entity<SettingsStore>,
    /// The backend's message per field, from the last save that touched it.
    pub errors: HashMap<String, SharedString>,
    /// A change waiting for the user to confirm that it interrupts the live output.
    pub pending: Option<Patch>,
    /// The message of the last failed reset.
    pub reset_error: Option<SharedString>,
    /// The id of the open dropdown; one is open at a time.
    pub open: Option<SharedString>,
    pub confirm_reset: bool,
    /// A save just went through: the page shows "Saved" for a moment.
    pub saved: bool,
    saved_count: u32,
    _store: Subscription,
}

impl Form {
    pub fn new(
        section: SettingsSection,
        store: &Entity<SettingsStore>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            section,
            store: store.clone(),
            errors: HashMap::new(),
            pending: None,
            reset_error: None,
            open: None,
            confirm_reset: false,
            saved: false,
            saved_count: 0,
            _store: cx.observe(store, |_, _, cx| cx.notify()),
        }
    }

    pub fn store(&self) -> &Entity<SettingsStore> {
        &self.store
    }

    /// The section as saved, `None` until the settings are read.
    pub fn value(&self, cx: &App) -> Option<Map<String, Value>> {
        let settings = self.store.read(cx).settings.as_ref()?;
        section_json(settings, self.section)
    }

    pub fn get(&self, field: &str, cx: &App) -> Option<Value> {
        self.value(cx)?.remove(field)
    }

    pub fn load_failed(&self, cx: &App) -> bool {
        self.store.read(cx).load_failed
    }

    /// What changing `field` costs: a restart, an interrupted live output, or nothing.
    pub fn effect_of(&self, field: &str) -> Option<SettingEffect> {
        settings::effects()
            .get(&self.section)
            .and_then(|fields| fields.get(field))
            .copied()
    }

    pub fn toggle_open(&mut self, id: SharedString, cx: &mut Context<Self>) {
        self.open = if self.open.as_ref() == Some(&id) {
            None
        } else {
            Some(id)
        };
        cx.notify();
    }

    /// Saves the section with `patch` applied. False when it was refused, or is waiting for the
    /// user to confirm that it interrupts the live output.
    pub fn save(&mut self, patch: Patch, cx: &mut Context<Self>) -> bool {
        self.open = None;
        let interrupts = patch
            .iter()
            .any(|(field, _)| self.effect_of(field) == Some(SettingEffect::InterruptsLive));
        if interrupts && is_live(cx) {
            self.pending = Some(patch);
            cx.notify();
            return false;
        }
        self.write(patch, cx)
    }

    pub fn confirm_pending(&mut self, cx: &mut Context<Self>) {
        if let Some(patch) = self.pending.take() {
            self.write(patch, cx);
        }
        cx.notify();
    }

    pub fn cancel_pending(&mut self, cx: &mut Context<Self>) {
        self.pending = None;
        cx.notify();
    }

    fn write(&mut self, patch: Patch, cx: &mut Context<Self>) -> bool {
        let result = self.send(&patch, cx);
        match result {
            Ok(saved) => {
                for (field, _) in &patch {
                    self.errors.remove(*field);
                }
                self.store.update(cx, |store, cx| store.apply(saved, cx));
                self.saved = true;
                self.saved_count += 1;
                let count = self.saved_count;
                cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(1500))
                        .await;
                    this.update(cx, |form, cx| {
                        // A later save keeps the mark for its own moment.
                        if form.saved_count == count {
                            form.saved = false;
                            cx.notify();
                        }
                    })
                    .ok();
                })
                .detach();
                cx.notify();
                true
            }
            Err(error) => {
                let message = error_text(cx, &error);
                for (field, _) in &patch {
                    self.errors.insert((*field).to_owned(), message.clone());
                }
                cx.notify();
                false
            }
        }
    }

    fn send(&self, patch: &Patch, cx: &App) -> Result<SectionSettings, ServiceError> {
        let mut value = self
            .value(cx)
            .ok_or_else(|| ServiceError::internal("settings are not loaded".into()))?;
        for (field, new) in patch {
            value.insert((*field).to_owned(), new.clone());
        }
        let section = serde_json::from_value::<SectionSettings>(
            json!({ "section": self.section, "value": value }),
        )
        // A value of the wrong type is a bug in a row, not something the user typed.
        .map_err(|error| ServiceError::invalid(error.to_string()))?;
        let app = AppHandle::try_global(cx)
            .ok_or_else(|| ServiceError::internal("services are not running".into()))?;
        settings::update(app, section)
    }

    /// Puts the section back to its defaults.
    pub fn reset(&mut self, cx: &mut Context<Self>) -> bool {
        self.confirm_reset = false;
        let Some(app) = AppHandle::try_global(cx).cloned() else {
            return false;
        };
        match settings::reset(&app, self.section) {
            Ok(saved) => {
                self.reset_error = None;
                self.errors.clear();
                self.store.update(cx, |store, cx| store.apply(saved, cx));
                cx.notify();
                true
            }
            Err(error) => {
                self.reset_error = Some(error_text(cx, &error));
                cx.notify();
                false
            }
        }
    }
}

/// One section of `settings` as a JSON object, in the field names the service saves.
pub fn section_json(settings: &Settings, section: SettingsSection) -> Option<Map<String, Value>> {
    let value = match section {
        SettingsSection::General => serde_json::to_value(&settings.general),
        SettingsSection::Stream => serde_json::to_value(&settings.stream),
        SettingsSection::Output => serde_json::to_value(&settings.output),
        SettingsSection::Audio => serde_json::to_value(&settings.audio),
        SettingsSection::Video => serde_json::to_value(&settings.video),
        SettingsSection::Hotkeys => serde_json::to_value(&settings.hotkeys),
        SettingsSection::Advanced => serde_json::to_value(&settings.advanced),
    };
    match value {
        Ok(Value::Object(map)) => Some(map),
        _ => None,
    }
}
