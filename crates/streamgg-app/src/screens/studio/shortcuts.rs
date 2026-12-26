//! The Studio's own keyboard shortcuts, in a dialog the bar over the canvas opens. The hotkeys the
//! user sets (Settings › Hotkeys) are one click away from it.

use gpui::{App, InteractiveElement, ParentElement, SharedString, Styled, Window, div, px};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{WindowExt as _, h_flex, v_flex};

use crate::app::{Route, navigate};
use crate::components::MonoTag;
use crate::i18n::t;
use crate::screens::settings;
use crate::theme::{CONTROL_HEIGHT, Palette};

/// The keys and what they do, as `bind_keys` and the docks' and canvas' key handlers have them.
fn rows(cx: &App) -> Vec<(SharedString, SharedString)> {
    let (undo, redo) = if cfg!(target_os = "macos") {
        ("Cmd+Z", "Cmd+Shift+Z")
    } else {
        ("Ctrl+Z", "Ctrl+Shift+Z / Ctrl+Y")
    };
    [
        (undo.into(), "undo"),
        (redo.into(), "redo"),
        (t(cx, "studio.shortcuts.keys.arrows"), "nudge"),
        (t(cx, "studio.shortcuts.keys.delete"), "remove"),
        ("F2".into(), "rename"),
        ("Alt+Up / Alt+Down".into(), "reorder"),
        ("Shift+F10".into(), "menu"),
        (super::source_tools::crop_keys(cx), "crop"),
        ("Esc".into(), "cancelDrag"),
    ]
    .into_iter()
    .map(|(keys, what)| (keys, t(cx, &format!("studio.shortcuts.{what}"))))
    .collect()
}

pub fn open(window: &mut Window, cx: &mut App) {
    let rows = rows(cx);
    let p = *Palette::global(cx);
    let (title, hotkeys, close) = (
        t(cx, "studio.shortcuts.title"),
        t(cx, "studio.shortcuts.hotkeys"),
        t(cx, "studio.shortcuts.close"),
    );
    window.open_dialog(cx, move |dialog, _, cx| {
        let rows = rows.clone();
        crate::i18n::script_fonts(dialog, cx)
            .title(title.clone())
            .content(move |content, _, _| {
                content.child(
                    v_flex()
                        .debug_selector(|| "shortcuts".into())
                        .gap(px(8.))
                        .text_size(px(13.))
                        .children(rows.iter().map(|(keys, what)| {
                            h_flex()
                                .items_start()
                                .gap(px(16.))
                                .child(
                                    div()
                                        .w(px(176.))
                                        .flex_none()
                                        .child(MonoTag::new(keys.clone(), Some(p.text))),
                                )
                                .child(
                                    // A long one wraps instead of running out of the dialog.
                                    div()
                                        .debug_selector(|| format!("shortcut-{keys}"))
                                        .flex_1()
                                        .min_w_0()
                                        .text_color(p.text_soft)
                                        .child(what.clone()),
                                )
                        })),
                )
            })
            .footer(
                h_flex()
                    .gap(px(8.))
                    .justify_end()
                    .child(
                        Button::new("shortcuts-hotkeys")
                            .label(hotkeys.clone())
                            .h(px(CONTROL_HEIGHT))
                            .debug_selector(|| "shortcuts-hotkeys".into())
                            .on_click(|_, window, cx| {
                                window.close_dialog(cx);
                                navigate(Route::Settings(settings::Page::Hotkeys), cx);
                            }),
                    )
                    .child(
                        Button::new("shortcuts-close")
                            .primary()
                            .label(close.clone())
                            .h(px(CONTROL_HEIGHT))
                            .debug_selector(|| "shortcuts-close".into())
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
            )
    });
}
