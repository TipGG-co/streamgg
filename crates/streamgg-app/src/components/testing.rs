//! What the screens' tests share: an app with the engine on a temporary folder, the services'
//! handle with an in-memory settings store, and a window with gpui-component's `Root` (the layer
//! the dialogs open in) around the app shell.

use std::path::PathBuf;

use gpui::{AppContext, Entity, TestAppContext, VisualTestContext};
use gpui_component::Root;

use crate::app::{Route, Shell};
use crate::i18n::{self, Locale};
use crate::services::{self, AppHandle, db::Store};

/// A fresh engine folder per call.
pub fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "streamgg-app-{name}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// The app, the engine and the services' handle with a store in memory.
pub fn start(cx: &mut TestAppContext, name: &str) -> PathBuf {
    let dir = temp_dir(name);
    cx.update(|cx| {
        crate::app::init(cx);
        i18n::init(Locale::En, cx);
        crate::services::updater::init(cx);
        services::engine::start(dir.clone(), cx).expect("the engine opens");
        let app = AppHandle::init(cx);
        app.manage(Store::open_in_memory(dir.join("media")));
    });
    dir
}

/// The main window on `route`, the way the app builds it.
pub fn window(cx: &mut TestAppContext, route: Route) -> (Entity<Shell>, &mut VisualTestContext) {
    cx.update(|cx| crate::app::navigate(route, cx));
    let mut shell = None;
    let (_root, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| Shell::new(window, cx));
        shell = Some(view.clone());
        Root::new(view, window, cx)
    });
    (shell.expect("the shell is built"), cx)
}
