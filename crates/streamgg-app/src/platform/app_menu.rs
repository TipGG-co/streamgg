//! The macOS app menu: the app menu with Settings… (⌘,) after About,
//! an Edit menu for text fields and a Window menu. Windows has no app menu, so Settings stays in
//! the nav rail there.

use gpui::{
    App, KeyBinding, Menu, MenuItem, OsAction, PromptLevel, SystemMenuType, Window, actions,
};
use gpui_component::input::{Copy, Cut, Paste, Redo, SelectAll, Undo};

use crate::app::{Route, navigate, quit, request_close};
use crate::i18n::{t, t_args};
use crate::screens::settings;

actions!(
    app_menu,
    [
        About,
        OpenSettings,
        Hide,
        HideOthers,
        ShowAll,
        Quit,
        Minimize,
        Zoom,
        CloseWindow
    ]
);

/// Installs the menu bar and its shortcuts. Call it once the UI copy is loaded; on other systems
/// it does nothing.
pub fn init(cx: &mut App) {
    if !cfg!(target_os = "macos") {
        return;
    }
    cx.bind_keys([
        KeyBinding::new("cmd-,", OpenSettings, None),
        KeyBinding::new("cmd-h", Hide, None),
        KeyBinding::new("alt-cmd-h", HideOthers, None),
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-m", Minimize, None),
        KeyBinding::new("cmd-w", CloseWindow, None),
    ]);
    cx.on_action(|_: &About, cx| with_window(cx, about));
    cx.on_action(|_: &OpenSettings, cx| navigate(Route::Settings(settings::Page::General), cx));
    cx.on_action(|_: &Hide, cx| cx.hide());
    cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
    // Also with no window open, while the tray keeps StreamGG running.
    cx.on_action(|_: &Quit, cx| quit(cx));
    cx.on_action(|_: &Minimize, cx| with_window(cx, |window, _| window.minimize_window()));
    cx.on_action(|_: &Zoom, cx| with_window(cx, |window, _| window.zoom_window()));
    // Closing the main window quits the app, or hides it to the tray (`app::router`).
    cx.on_action(|_: &CloseWindow, cx| {
        with_window(cx, |window, cx| {
            if request_close(window, cx) {
                window.remove_window();
            }
        })
    });
    cx.set_menus(menus(cx));
}

fn menus(cx: &App) -> Vec<Menu> {
    let item = |key: &str, action: Box<dyn gpui::Action>| MenuItem::Action {
        name: t(cx, key),
        action,
        os_action: None,
        checked: false,
        disabled: false,
    };
    let edit = |key: &str, action: Box<dyn gpui::Action>, os: OsAction| MenuItem::Action {
        name: t(cx, key),
        action,
        os_action: Some(os),
        checked: false,
        disabled: false,
    };
    vec![
        // macOS names the first menu after the app, whatever it is called here.
        Menu::new("StreamGG").items([
            item("common.menu.about", Box::new(About)),
            MenuItem::separator(),
            item("common.menu.settings", Box::new(OpenSettings)),
            MenuItem::separator(),
            MenuItem::os_submenu(t(cx, "common.menu.services"), SystemMenuType::Services),
            MenuItem::separator(),
            item("common.menu.hide", Box::new(Hide)),
            item("common.menu.hideOthers", Box::new(HideOthers)),
            item("common.menu.showAll", Box::new(ShowAll)),
            MenuItem::separator(),
            item("common.menu.quit", Box::new(Quit)),
        ]),
        Menu::new(t(cx, "common.menu.edit")).items([
            edit("common.menu.undo", Box::new(Undo), OsAction::Undo),
            edit("common.menu.redo", Box::new(Redo), OsAction::Redo),
            MenuItem::separator(),
            edit("common.menu.cut", Box::new(Cut), OsAction::Cut),
            edit("common.menu.copy", Box::new(Copy), OsAction::Copy),
            edit("common.menu.paste", Box::new(Paste), OsAction::Paste),
            edit(
                "common.menu.selectAll",
                Box::new(SelectAll),
                OsAction::SelectAll,
            ),
        ]),
        Menu::new(t(cx, "common.menu.window")).items([
            item("common.menu.minimize", Box::new(Minimize)),
            item("common.menu.zoom", Box::new(Zoom)),
            MenuItem::separator(),
            item("common.menu.close", Box::new(CloseWindow)),
        ]),
    ]
}

/// Runs `f` on the window that has the keyboard focus, if one has it.
fn with_window(cx: &mut App, f: impl FnOnce(&mut Window, &mut App)) {
    if let Some(window) = cx.active_window() {
        let _ = window.update(cx, |_, window, cx| f(window, cx));
    }
}

/// The version this build runs, in a plain dialog: the standard About panel of AppKit is out of
/// reach without unsafe code here.
fn about(window: &mut Window, cx: &mut App) {
    let version = t_args(
        cx,
        "common.menu.aboutVersion",
        &[("version", &env!("CARGO_PKG_VERSION"))],
    );
    let ok: &str = &t(cx, "common.menu.ok");
    // Shown at once; nothing waits for the answer.
    drop(window.prompt(PromptLevel::Info, "StreamGG", Some(&version), &[ok], cx));
}
