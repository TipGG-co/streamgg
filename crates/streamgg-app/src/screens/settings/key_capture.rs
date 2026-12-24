//! Shows a shortcut and records a new one (`KeyCapture.tsx`). Keyboard only: Tab to the button,
//! Enter or Space starts listening, press the combination, Escape cancels. A second button clears
//! the binding.
//! A keypad digit records as `Num1` (asked of the OS, `platform::keyboard`).

use std::rc::Rc;

use gpui::{
    AnyElement, App, Context, FocusHandle, InteractiveElement, IntoElement, KeyDownEvent,
    Keystroke, ParentElement, SharedString, StatefulInteractiveElement, Styled, Subscription,
    Window, div, px,
};
use gpui_component::{Disableable, h_flex};

use super::ui::icon_small_button;
use crate::i18n::{t, t_args};
use crate::theme::{CONTROL_HEIGHT, Palette};

/// The accelerator name for a key, or `None` for keys the shortcut parser does not know.
fn key_name(key: &str) -> Option<String> {
    let named = match key {
        "enter" => "Enter",
        "backspace" => "Backspace",
        "space" => "Space",
        "tab" => "Tab",
        "delete" => "Delete",
        "insert" => "Insert",
        "home" => "Home",
        "end" => "End",
        "pageup" => "PageUp",
        "pagedown" => "PageDown",
        "up" => "Up",
        "down" => "Down",
        "left" => "Left",
        "right" => "Right",
        _ => "",
    };
    if !named.is_empty() {
        return Some(named.to_owned());
    }
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(letter), None) if letter.is_ascii_alphabetic() => {
            Some(letter.to_ascii_uppercase().to_string())
        }
        (Some(digit), None) if digit.is_ascii_digit() => Some(digit.to_string()),
        (Some('f'), Some(_)) => {
            let number: String = key[1..].to_owned();
            matches!(number.parse::<u8>(), Ok(1..=24)).then(|| format!("F{number}"))
        }
        _ => None,
    }
}

/// Builds an accelerator such as `Ctrl+Shift+L` from a key press.
pub fn accelerator_from(keystroke: &Keystroke) -> Option<String> {
    accelerator(keystroke, crate::platform::keyboard::on_keypad)
}

/// [`accelerator_from`] with the keypad question passed in, so tests can answer it.
fn accelerator(keystroke: &Keystroke, on_keypad: impl Fn(u8) -> bool) -> Option<String> {
    let mut key = key_name(&keystroke.key)?;
    if let Some(digit) = key.parse::<u8>().ok().filter(|digit| on_keypad(*digit)) {
        key = format!("Num{digit}");
    }
    let modifiers = &keystroke.modifiers;
    let mut parts = Vec::new();
    if modifiers.control {
        parts.push("Ctrl".to_owned());
    }
    if modifiers.alt {
        parts.push("Alt".to_owned());
    }
    if modifiers.shift {
        parts.push("Shift".to_owned());
    }
    if modifiers.platform {
        parts.push("Super".to_owned());
    }
    parts.push(key);
    Some(parts.join("+"))
}

/// A saved shortcut as the user reads it: the OS's own name for the Super key.
fn shown(shortcut: &str) -> String {
    let super_key = if cfg!(target_os = "macos") {
        "⌘"
    } else if cfg!(windows) {
        "Win"
    } else {
        "Super"
    };
    shortcut
        .split('+')
        .map(|part| if part == "Super" { super_key } else { part })
        .collect::<Vec<_>>()
        .join(" + ")
}

type OnChange = Rc<dyn Fn(Option<String>, &mut Window, &mut App)>;

struct Capture {
    focus: FocusHandle,
    listening: bool,
    unsupported: bool,
    _blur: Subscription,
}

impl Capture {
    fn stop(&mut self, cx: &mut Context<Self>) {
        if self.listening {
            self.listening = false;
            // Registered hotkeys give the keys back to the OS.
            crate::services::hotkeys::set_capturing(false, cx);
        }
        cx.notify();
    }

    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A clicked button is not always focused (WebKit did not), so the keys would never reach it.
        window.focus(&self.focus, cx);
        self.unsupported = false;
        if !self.listening {
            self.listening = true;
            // Registered hotkeys are taken by the OS before the window sees them, so they step
            // aside while recording one, whatever "Ignore hotkeys while I'm typing" says.
            crate::services::hotkeys::set_capturing(true, cx);
        }
        cx.notify();
    }

    fn key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_change: &OnChange,
    ) {
        // The key that started listening repeats while held; only a fresh press is the shortcut.
        if !self.listening || event.is_held {
            return;
        }
        cx.stop_propagation();
        if event.keystroke.key == "escape" {
            self.stop(cx);
            return;
        }
        match accelerator_from(&event.keystroke) {
            None => {
                self.unsupported = true;
                cx.notify();
            }
            Some(accelerator) => {
                self.unsupported = false;
                self.stop(cx);
                on_change(Some(accelerator), window, cx);
            }
        }
    }
}

/// One action's key: the button that records and the one that clears. `key` identifies the
/// control across frames; `describe` is a note about the action, such as why it cannot run.
pub fn key_capture(
    window: &mut Window,
    cx: &mut App,
    key: SharedString,
    label: SharedString,
    shortcut: Option<String>,
    on_change: impl Fn(Option<String>, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let on_change: OnChange = Rc::new(on_change);
    let capture = window.use_keyed_state(
        SharedString::from(format!("capture-{key}")),
        cx,
        |window, cx| {
            let focus = cx.focus_handle();
            Capture {
                _blur: cx.on_blur(&focus, window, |capture: &mut Capture, _, cx| {
                    capture.stop(cx)
                }),
                focus,
                listening: false,
                unsupported: false,
            }
        },
    );
    let p = *Palette::global(cx);
    let (listening, unsupported, focus) = {
        let state = capture.read(cx);
        (state.listening, state.unsupported, state.focus.clone())
    };
    let text: SharedString = if listening {
        t(
            cx,
            if unsupported {
                "settings.hotkeys.unsupported"
            } else {
                "settings.hotkeys.listening"
            },
        )
    } else {
        match &shortcut {
            Some(shortcut) => shown(shortcut).into(),
            None => t(cx, "settings.hotkeys.notSet"),
        }
    };
    let (press, typed, clear) = (capture.clone(), capture.clone(), on_change.clone());
    let selector = key.clone();
    h_flex()
        .gap(px(4.))
        .items_center()
        .child(
            div()
                .id(SharedString::from(format!("key-{key}")))
                .debug_selector(move || format!("key-{selector}"))
                .track_focus(&focus)
                .tab_stop(true)
                .h(px(CONTROL_HEIGHT))
                .min_w(px(168.))
                .px(px(12.))
                .flex()
                .items_center()
                .border_1()
                .border_color(if listening { p.accent } else { p.border_strong })
                .bg(p.ground)
                .text_size(px(12.))
                .cursor_pointer()
                // The accent ring of every keyboard stop, drawn outside the box.
                .focus_visible(move |style| {
                    style.shadow(vec![gpui::BoxShadow {
                        color: p.accent,
                        offset: gpui::point(px(0.), px(0.)),
                        blur_radius: px(0.),
                        spread_radius: px(2.),
                        inset: false,
                    }])
                })
                .child(text)
                .on_click(move |_, window, cx| {
                    press.update(cx, |capture, cx| capture.start(window, cx))
                })
                .on_key_down({
                    let on_change = on_change.clone();
                    move |event, window, cx| {
                        let listening = typed.read(cx).listening;
                        // Enter and Space start listening from the keyboard.
                        if !listening && matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            typed.update(cx, |capture, cx| capture.start(window, cx));
                            cx.stop_propagation();
                            return;
                        }
                        typed.update(cx, |capture, cx| {
                            capture.key_down(event, window, cx, &on_change)
                        });
                    }
                }),
        )
        .child(
            icon_small_button(
                format!("clear-{key}"),
                "close",
                t_args(cx, "settings.hotkeys.clear", &[("action", &label)]),
                move |window, cx| clear(None, window, cx),
            )
            .disabled(shortcut.is_none()),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use gpui::Keystroke;

    use super::accelerator_from;

    fn accelerator(source: &'static str) -> Option<String> {
        accelerator_from(&Keystroke::parse(source).expect("a keystroke"))
    }

    #[test]
    fn shows_the_super_key_by_the_os_name_and_leaves_the_saved_text_alone() {
        let shown = super::shown("Ctrl+Super+Z");
        assert!(shown.starts_with("Ctrl + "));
        assert!(!shown.contains("Super") || cfg!(not(any(target_os = "macos", windows))));
        assert!(shown.ends_with(" + Z"));
    }

    #[test]
    fn names_keys_the_way_the_backends_shortcut_parser_expects() {
        assert_eq!(accelerator("ctrl-shift-l").as_deref(), Some("Ctrl+Shift+L"));
        assert_eq!(accelerator("alt-enter").as_deref(), Some("Alt+Enter"));
        assert_eq!(accelerator("f5").as_deref(), Some("F5"));
        assert_eq!(accelerator("3").as_deref(), Some("3"));
        assert_eq!(accelerator("up").as_deref(), Some("Up"));
        assert_eq!(
            accelerator("cmd-pagedown").as_deref(),
            Some("Super+PageDown")
        );
    }

    #[test]
    fn a_keypad_digit_records_as_its_num_key_and_the_parser_takes_it() {
        let keypad = |source: &'static str| {
            super::accelerator(&Keystroke::parse(source).unwrap(), |digit| digit == 1)
        };
        assert_eq!(keypad("1").as_deref(), Some("Num1"));
        assert_eq!(keypad("ctrl-1").as_deref(), Some("Ctrl+Num1"));
        assert_eq!(
            keypad("2").as_deref(),
            Some("2"),
            "only the keypad's own key"
        );
        assert!("Ctrl+Num1".parse::<global_hotkey::hotkey::HotKey>().is_ok());
    }

    #[test]
    fn leaves_keys_it_cannot_name() {
        assert_eq!(accelerator("escape"), None);
        assert_eq!(accelerator("f99"), None);
        assert_eq!(accelerator("-"), None);
    }
}
