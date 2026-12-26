//! Long-lived services. They share an [`AppHandle`] (`handle.rs`): their state, their tokio runtime and the way
//! to the UI thread, where [`ServiceEvents`] emits their events to the views.
//!
//! A view reads a service's state through `AppHandle::global(cx).state::<T>()` and calls its
//! functions; what changes later arrives as that service's event (`cx.subscribe(app.events(), …)`).

// shortcut: the screens that call these services are not all wired yet; until they
// are wired, much of each service has no caller yet. Remove once the screens use them.
#![allow(dead_code)]

pub mod db;
pub mod decks;
pub mod deep_link;
pub mod engine;
pub mod engine_status;
pub mod error;
pub mod handle;
pub mod hotkeys;
pub mod keychain;
pub mod library;
pub mod live_chat;
pub mod logging;
pub mod meters;
pub mod outputs;
pub mod platforms;
pub mod screenshot;
pub mod session;
pub mod settings;
pub mod stats;
pub mod tipgg_alerts;
pub mod tipgg_api;
pub mod tipgg_auth;
pub mod tipgg_config;
pub mod tipgg_realtime;
pub mod tipgg_widgets;
pub mod updater;
pub mod upload_test;

pub use handle::{AppHandle, ServiceEvents};

use gpui::App;
use streamgg_engine::ChangeSet;

/// Starts the services: after `engine::start`, before
/// `engine::start_media` (which reads the settings). Returns the handle the media start-up needs.
pub fn start(cx: &mut App) -> Result<AppHandle, Box<dyn std::error::Error>> {
    let app = AppHandle::init(cx);
    app.manage(engine::EngineService::global(cx).clone());
    app.manage(engine_status::EngineStatusStore::default());
    app.manage(meters::MeterSwitch::default());
    app.manage(hotkeys::Talking::default());
    db::init(&app)?;
    decks::init(&app);
    tipgg_auth::start(&app)?;
    platforms::start(&app);
    platforms::broadcast::start(&app);
    tipgg_auth::restore(&app);
    app.manage(tipgg_alerts::TipggAlerts::default());
    tipgg_realtime::start(&app);
    tipgg_widgets::start(&app);
    live_chat::start(&app);
    Ok(app)
}

/// After `engine::start_media`: what follows the media backend, and whether it runs.
pub fn media_started(app: &AppHandle, media_failure: Option<String>) {
    #[cfg(media)]
    {
        meters::start(app);
        stats::start(app);
    }
    if let Err(error) = engine_status::start(app, media_failure) {
        log::error!("the engine status was not published: {error}");
    }
}

/// The services that follow the engine, on the UI thread after the mirrors in `crate::state` took
/// the change set.
pub fn engine_changed(set: &ChangeSet, cx: &mut App) {
    hotkeys::engine_changed(set, cx);
    decks::engine_changed(set, cx);
    live_chat::engine_changed(set, cx);
    platforms::broadcast::engine_changed(set, cx);
    tipgg_widgets::engine_changed(set, cx);
    // Another collection (switched, created or imported) gets the global audio devices too.
    let replaced =
        |change: &streamgg_engine::Change| matches!(change, streamgg_engine::Change::Snapshot(_));
    if set.changes.iter().any(replaced) {
        settings::sync_global_audio(None, cx);
    }
}
