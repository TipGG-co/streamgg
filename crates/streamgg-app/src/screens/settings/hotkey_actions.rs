//! How an action is worded and which target it names.

use std::collections::HashMap;

use gpui::{App, SharedString};

use crate::i18n::{t, t_args};
use crate::services::hotkeys::HotkeyAction;
use crate::state::EngineState;

/// The uuid of the channel, scene or source the action names, if it names one.
pub fn target_of(action: &HotkeyAction) -> Option<&str> {
    match action {
        HotkeyAction::ToggleMute { channel } => Some(channel),
        HotkeyAction::SwitchScene { scene } => Some(scene),
        HotkeyAction::ToggleSource { source } => Some(source),
        _ => None,
    }
}

/// The name of every scene and source of the loaded collection, by uuid, to word actions that
/// name one. A target the loaded collection does not have reads as unknown.
pub struct Names(HashMap<String, String>);

impl Names {
    pub fn of(cx: &App) -> Self {
        let scenes = EngineState::global(cx).scenes.read(cx);
        Self(
            scenes
                .scenes
                .iter()
                .map(|scene| (scene.uuid.clone(), scene.name.clone()))
                .chain(
                    scenes
                        .sources
                        .iter()
                        .map(|source| (source.uuid.clone(), source.name.clone())),
                )
                .collect(),
        )
    }

    pub fn has(&self, uuid: &str) -> bool {
        self.0.contains_key(uuid)
    }

    /// Words an action the way Settings › Hotkeys does.
    pub fn label(&self, action: &HotkeyAction, cx: &App) -> SharedString {
        let name = target_of(action).and_then(|uuid| self.0.get(uuid));
        let (key, slot) = match action {
            HotkeyAction::ToggleMute { .. } => ("toggleMute", "channel"),
            HotkeyAction::SwitchScene { .. } => ("switchScene", "scene"),
            HotkeyAction::ToggleSource { .. } => ("toggleSource", "source"),
            HotkeyAction::SoundboardPad { pad } => {
                return t_args(
                    cx,
                    "settings.hotkeys.actions.soundboardPad",
                    &[("pad", pad)],
                );
            }
            other => return t(cx, &format!("settings.hotkeys.actions.{}", kind(other))),
        };
        match name {
            None => t(cx, &format!("settings.hotkeys.unknown.{key}")),
            Some(name) => t_args(
                cx,
                &format!("settings.hotkeys.actions.{key}"),
                &[(slot, name)],
            ),
        }
    }
}

/// The action's `kind` in the saved JSON, which is its key in the catalogue.
fn kind(action: &HotkeyAction) -> String {
    serde_json::to_value(action)
        .ok()
        .and_then(|value| {
            value
                .get("kind")
                .and_then(|kind| kind.as_str().map(str::to_owned))
        })
        .unwrap_or_default()
}

/// The actions Settings › Hotkeys and the decks' keys offer, in the screen's order: stream,
/// mutes, push-to-talk, scenes, shown sources, then TipGG. Scenes and sources come from the
/// loaded collection; a source is offered when a scene shows it.
pub struct Offered {
    pub mutes: Vec<HotkeyAction>,
    pub in_scenes: Vec<HotkeyAction>,
}

impl Offered {
    pub fn of(cx: &App) -> Self {
        let scenes = EngineState::global(cx).scenes.read(cx);
        let shown: std::collections::HashSet<_> = scenes
            .scenes
            .iter()
            .flat_map(|scene| scene.items.iter().map(|item| item.source))
            .collect();
        Self {
            mutes: scenes
                .sources
                .iter()
                .filter(|source| source.audio.is_some())
                .map(|source| HotkeyAction::ToggleMute {
                    channel: source.uuid.clone(),
                })
                .collect(),
            in_scenes: scenes
                .scenes
                .iter()
                .map(|scene| HotkeyAction::SwitchScene {
                    scene: scene.uuid.clone(),
                })
                .chain(
                    scenes
                        .sources
                        .iter()
                        .filter(|source| shown.contains(&source.id))
                        .map(|source| HotkeyAction::ToggleSource {
                            source: source.uuid.clone(),
                        }),
                )
                .collect(),
        }
    }
}

/// The TipGG actions, in the screen's order.
pub fn tipgg_actions() -> Vec<HotkeyAction> {
    let mut actions = vec![
        HotkeyAction::SkipAlert,
        HotkeyAction::ReplayLastAlert,
        HotkeyAction::ToggleAlertsPaused,
        HotkeyAction::PlayNextMediashare,
        HotkeyAction::SkipMediashare,
    ];
    actions.extend((1..=6).map(|pad| HotkeyAction::SoundboardPad { pad }));
    actions
}
