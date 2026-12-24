//! Global hotkeys with the OS, so they work while the window is unfocused or minimised: the
//! `global-hotkey` crate (RegisterHotKey on Windows, Carbon hot keys on macOS). What a binding does, which bindings are valid and which can
//! act right now is `services::hotkeys`; this module registers what it is given, says what the OS
//! refused, follows the windows' focus and tells when hotkeys should be registered at all.
//!
//! Generic over the action, `services::hotkeys::HotkeyAction`, so this file does not depend on how
//! the bindings are stored. Registration happens on the UI thread, which is the main thread: both
//! systems want it there, and that serialises re-registrations.

use std::collections::HashMap;
use std::rc::Rc;

use futures::StreamExt as _;
use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use gpui::App;

use crate::app::Shell;

/// What decides whether the bindings are registered, besides Settings › Hotkeys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Flags {
    /// A text field of the app has the keyboard focus.
    pub typing: bool,
    /// A shortcut is being recorded: its key must reach the app, whatever the settings say.
    pub capturing: bool,
    /// A window of the app (the main, Settings, Mixer, Chat or Tips window) has the focus.
    pub window_focused: bool,
}

impl Default for Flags {
    fn default() -> Self {
        Self {
            typing: false,
            capturing: false,
            window_focused: true,
        }
    }
}

/// Settings › Hotkeys: `whileGameFocused` (hotkeys work in every app) and `ignoreWhileTyping`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mode {
    pub while_game_focused: bool,
    pub ignore_while_typing: bool,
}

/// Whether the bindings should be registered right now.
pub fn is_active(mode: Mode, flags: Flags) -> bool {
    !flags.capturing
        && (mode.while_game_focused || flags.window_focused)
        && !(mode.ignore_while_typing && flags.typing)
}

/// Applies a focus, typing or capturing change to `flags`. True when that turns hotkeys on or
/// off, and only then should they be registered again: focus changes arrive often, and each
/// re-registration is a round of OS calls.
pub fn change(mode: Mode, flags: &mut Flags, update: impl FnOnce(&mut Flags)) -> bool {
    let before = is_active(mode, *flags);
    update(flags);
    is_active(mode, *flags) != before
}

/// The bindings registered with the OS.
pub struct Registered<A> {
    manager: GlobalHotKeyManager,
    actions: HashMap<u32, (HotKey, A)>,
}

impl<A: Clone> Registered<A> {
    /// Opens the OS registration. On the main thread only.
    pub fn new() -> global_hotkey::Result<Self> {
        Ok(Self {
            manager: GlobalHotKeyManager::new()?,
            actions: HashMap::new(),
        })
    }

    /// Replaces every registration with `bindings` (none while hotkeys are suspended). Returns the
    /// actions the OS refused, usually because another app already holds their key. On an error
    /// nothing stays registered and nothing dispatches; the next call tries again.
    pub fn sync(&mut self, bindings: Vec<(HotKey, A)>) -> global_hotkey::Result<Vec<A>> {
        let old: Vec<HotKey> = self.actions.drain().map(|(_, (key, _))| key).collect();
        self.manager.unregister_all(&old)?;
        let mut refused = Vec::new();
        for (key, action) in bindings {
            match self.manager.register(key) {
                Ok(()) => {
                    self.actions.insert(key.id(), (key, action));
                }
                Err(_) => refused.push(action),
            }
        }
        Ok(refused)
    }

    /// The action bound to the hotkey `id` of an event.
    pub fn action(&self, id: u32) -> Option<A> {
        self.actions.get(&id).map(|(_, action)| action.clone())
    }
}

/// Calls `on_hotkey(id, pressed)` on the UI thread for every press and release of a registered
/// hotkey; look the action up with [`Registered::action`]. Call it once: the crate keeps one handler
/// for the process.
pub fn listen(on_hotkey: impl Fn(u32, bool, &mut App) + 'static, cx: &mut App) {
    let (events, mut received) = futures::channel::mpsc::unbounded();
    GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
        let _ = events.unbounded_send(event);
    }));
    cx.spawn(async move |cx| {
        while let Some(event) = received.next().await {
            cx.update(|cx| on_hotkey(event.id, event.state == HotKeyState::Pressed, cx));
        }
    })
    .detach();
}

/// Calls `on_focus(any)` whenever a window of the app gains or loses the focus, with whether any
/// window of the app has it now: moving between the app's own windows keeps the app focused.
pub fn follow_focus(on_focus: impl Fn(bool, &mut App) + 'static, cx: &mut App) {
    let on_focus = Rc::new(on_focus);
    // Every window's root view is a `Shell`, so this sees each window as it opens.
    cx.observe_new::<Shell>(move |_, window, cx| {
        let Some(window) = window else { return };
        let on_focus = on_focus.clone();
        cx.observe_window_activation(window, move |_, window, cx| {
            let this = window.window_handle();
            let any = window.is_window_active()
                || cx.active_window().is_some_and(|active| active != this);
            on_focus(any, cx);
        })
        .detach();
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    const EVERYWHERE: Mode = Mode {
        while_game_focused: true,
        ignore_while_typing: true,
    };

    fn flags(window_focused: bool, typing: bool) -> Flags {
        Flags {
            typing,
            window_focused,
            capturing: false,
        }
    }

    #[test]
    fn focus_changes_matter_only_when_hotkeys_follow_the_window() {
        assert!(is_active(EVERYWHERE, flags(false, false)));
        assert_eq!(
            is_active(EVERYWHERE, flags(true, false)),
            is_active(EVERYWHERE, flags(false, false)),
            "a focus change while hotkeys work in every app must not re-register"
        );
        assert!(!is_active(EVERYWHERE, flags(true, true)));

        let in_app = Mode {
            while_game_focused: false,
            ..EVERYWHERE
        };
        assert!(!is_active(in_app, flags(false, false)));
        assert!(is_active(in_app, flags(true, false)));

        // Recording a shortcut suspends hotkeys even when they may fire while typing.
        let while_typing = Mode {
            ignore_while_typing: false,
            ..EVERYWHERE
        };
        assert!(is_active(while_typing, flags(true, true)));
        let capturing = Flags {
            capturing: true,
            ..flags(true, false)
        };
        assert!(!is_active(while_typing, capturing));
    }

    #[test]
    fn only_a_change_that_turns_hotkeys_on_or_off_asks_for_registration() {
        let mut state = Flags::default();
        assert!(
            !change(EVERYWHERE, &mut state, |f| f.window_focused = false),
            "hotkeys work in every app: leaving the window changes nothing"
        );
        assert!(!state.window_focused);
        assert!(change(EVERYWHERE, &mut state, |f| f.typing = true));
        assert!(!change(EVERYWHERE, &mut state, |f| f.capturing = true));
        assert!(!change(EVERYWHERE, &mut state, |f| f.typing = false));
        assert!(change(EVERYWHERE, &mut state, |f| f.capturing = false));
    }
}
