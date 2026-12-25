//! StreamGG Desktop on GPUI (ADR 0014): one process, native windows, no WebView for app UI.
//!
//! The engine (`streamgg-engine`) is the source of truth. The UI mirrors it in one gpui entity per
//! engine domain (`state`), fed by engine events on the UI thread. See `README.md` for the
//! patterns the code follows.
#![deny(unsafe_code)]

mod app;
mod assets;
mod components;
mod i18n;
mod platform;
mod preview;
#[cfg(any(test, feature = "signer"))]
pub mod release_signing;
mod screens;
mod services;
mod state;
mod theme;

/// When the process started, for `STREAMGG_BENCH_STARTUP`.
static STARTED: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// With `STREAMGG_BENCH_STARTUP` set, reports "UI ready" (the main window's first frame) once on
/// stderr, and quits when the value is `exit`. Local only, off by default; `bench/` reads the line.
pub(crate) fn bench_startup(cx: &mut gpui::App) {
    static REPORTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    let (Some(mode), Some(started)) = (std::env::var_os("STREAMGG_BENCH_STARTUP"), STARTED.get())
    else {
        return;
    };
    if REPORTED.set(()).is_ok() {
        eprintln!(
            "streamgg-bench startup_ms={}",
            started.elapsed().as_millis()
        );
        if mode == "exit" {
            cx.quit();
        }
    }
}

/// Builds and runs the app. Panics if the app cannot start, because nothing can run without it.
pub fn run() {
    // This process may be the host of a VST3 plugin, which is not an instance of the app.
    streamgg_engine::run_plugin_host_if_asked();
    STARTED.get_or_init(std::time::Instant::now);
    // Before anything else can panic or log.
    services::logging::init();
    services::logging::install_panic_hook();
    services::logging::log_startup();
    let Some(instance) = platform::single_instance::claim() else {
        // Another StreamGG runs and has this launch's arguments; it comes forward.
        return;
    };
    let (arrivals, arrived) = services::deep_link::channel();
    let application = gpui_platform::application().with_assets(assets::Assets);
    services::deep_link::listen(&application, arrivals.clone());
    // The Dock icon brings the main window back, also after it was closed to the tray.
    application.on_reopen(app::show_main_window);
    application.run(move |cx| {
        app::init(cx);
        platform::motion::init(cx);
        services::session::start(cx);
        services::updater::init(cx);
        platform::app_menu::init(cx);
        instance.serve(arrivals, cx);
        services::deep_link::start(arrived, cx);
        let collections = platform::paths::app_data_dir()
            .expect("no app data folder on this system")
            .join("scene-collections");
        services::engine::start(collections, cx).expect("failed to open the scene collections");
        screens::scenes::ask_for_loaded_sources(cx);
        let services = services::start(cx).expect("failed to start the services");
        screens::settings::apply_saved_language(cx);
        // On the main thread, which is where the media backend has to start and stop.
        #[cfg(media)]
        let media_failure = services::engine::start_media(cx);
        #[cfg(not(media))]
        let media_failure = None;
        services::media_started(&services, media_failure);
        // Follows window focus, so before the first window opens.
        services::hotkeys::init(cx);
        preview::follow_capture_setting(cx);
        platform::tray::init(cx);
        cx.on_app_quit(|cx| {
            // Cmd+Q, the app menu's Quit and closing the main window all end here.
            services::engine::flush(cx);
            services::engine::stop_media(cx);
            services::session::end();
            async {}
        })
        .detach();
        // SIGTERM, SIGINT and console Ctrl+C end here too, once the hooks above are in.
        platform::termination::init(cx);
        screens::first_run::open_on_first_launch(cx);
        // Started at login with the tray on, StreamGG waits in the tray.
        if !(platform::login_item::started_at_login() && platform::tray::is_shown(cx)) {
            app::open_main_window(cx);
        }
        app::bench_motion(cx);
    });
    // The quit hooks above saved, stopped the media engine and ended the session. Exit now, as
    // macOS does when it terminates the app: dropping the app's state waits for threads still at
    // work, and on Windows a quit right after start-up left the process running without windows.
    log::logger().flush();
    std::process::exit(0);
}
