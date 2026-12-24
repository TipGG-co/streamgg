//! The app shell: start-up of the UI, the router, the windows and their frame (header, nav rail).

mod bench;
mod header;
mod nav_rail;
mod notices;
mod route;
mod router;
mod shell;
mod status_bar;

use gpui::App;
use gpui_component::ThemeMode;

pub use bench::bench_motion;
pub use header::{Action, Header, HeaderSlots, Readouts, TipGGChip};
pub use nav_rail::NavRail;
pub use notices::Notices;
pub use route::{ChildWindow, Chrome, Route, Screen};
pub use router::{Router, navigate, open_main_window, quit, request_close, show_main_window};
pub use shell::Shell;
pub use status_bar::{StatusBar, forgotten_mics};

use crate::{i18n, theme};

/// Installs everything the windows need: gpui-component, the theme, the UI copy and the router.
/// The engine service (`services::engine::start`) comes next, then [`open_main_window`].
pub fn init(cx: &mut App) {
    gpui_component::init(cx);
    theme::init(ThemeMode::Dark, cx);
    i18n::init(i18n::Locale::system(), cx);
    router::init(cx);
}

#[cfg(test)]
mod tests {
    use gpui::{Modifiers, TestAppContext, VisualTestContext};

    use super::{Route, Router, Screen, Shell, navigate};
    use crate::i18n::{self, Locale};
    use crate::screens::{clips, go_live, settings};

    #[gpui::test]
    fn opens_the_main_window_and_switches_screens(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("streamgg-app-shell-{}", std::process::id()));
        cx.update(|cx| {
            super::init(cx);
            i18n::init(Locale::En, cx);
            crate::services::engine::start(dir.clone(), cx).expect("the engine opens");
        });
        let (shell, cx) = cx.add_window_view(Shell::new);
        let route =
            |cx: &mut VisualTestContext| cx.read(|cx| Router::global(cx).read(cx).main_route());
        assert_eq!(route(cx), Route::HOME);
        assert_eq!(
            shell.read_with(cx, |shell, _| shell.screen()),
            Some(Screen::Studio)
        );
        assert!(
            cx.debug_bounds("screen-studio").is_some(),
            "the Studio is drawn"
        );

        // The nav rail's Clips item shows the Clips library in the main window.
        let clips = cx
            .debug_bounds("nav-clips")
            .expect("the nav rail has Clips");
        cx.simulate_click(clips.center(), Modifiers::none());
        assert_eq!(route(cx), Route::Clips(clips::Page::Library));
        assert_eq!(
            shell.read_with(cx, |shell, _| shell.screen()),
            Some(Screen::Clips)
        );
        assert!(cx.debug_bounds("screen-clips").is_some(), "Clips is drawn");
        assert!(
            cx.debug_bounds("screen-studio").is_none(),
            "the Studio is gone"
        );

        // Go Live in the header; then the plain header's "Return to studio" on a `back` route.
        let go_live = cx
            .debug_bounds("header-action")
            .expect("the header has its action");
        cx.simulate_click(go_live.center(), Modifiers::none());
        assert_eq!(route(cx), Route::GoLive(go_live::Page::Setup));
        let back = cx.debug_bounds("header-action").expect("Return to studio");
        cx.simulate_click(back.center(), Modifiers::none());
        assert_eq!(route(cx), Route::HOME);

        // Settings opens in a window of its own: the main window keeps its route.
        cx.update(|_, cx| navigate(Route::Settings(settings::Page::Video), cx));
        cx.run_until_parked();
        assert_eq!(route(cx), Route::HOME);
        assert_eq!(cx.windows().len(), 2, "the Settings window opened");

        // Escape in a child window closes it; in the main window it does nothing.
        let main = cx.update(|window, _| window.window_handle());
        let settings = cx
            .windows()
            .into_iter()
            .find(|window| *window != main)
            .expect("the Settings window");
        let mut settings = VisualTestContext::from_window(settings, cx);
        settings.run_until_parked();
        settings.simulate_keystrokes("escape");
        settings.run_until_parked();
        assert_eq!(cx.windows().len(), 1, "Escape closed the Settings window");
        cx.simulate_keystrokes("escape");
        assert_eq!(cx.windows().len(), 1, "the main window stays");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn quitting_while_live_asks_first_naming_what_stops(cx: &mut TestAppContext) {
        use crate::components::testing::{start, window};
        use crate::state::EngineState;
        use streamgg_engine::OutputState;

        let dir = start(cx, "app-quit-live");
        let (_shell, cx) = window(cx, Route::HOME);
        let ask = |cx: &mut VisualTestContext| {
            let ready = cx.update(super::router::request_quit);
            cx.run_until_parked();
            ready
        };
        assert!(ask(cx), "nothing runs: quit at once");
        assert!(cx.debug_bounds("confirm-ok").is_none());

        cx.update(|_, cx| {
            let outputs = EngineState::global(cx).outputs.clone();
            outputs.update(cx, |mirror, cx| {
                mirror.outputs.recording = OutputState::Active;
                cx.notify();
            });
        });
        assert!(!ask(cx), "a recording runs: the app waits for the answer");
        assert!(
            cx.debug_bounds("confirm-ok").is_some(),
            "the dialog is open"
        );
        let cancel = cx.debug_bounds("confirm-cancel").expect("cancel");
        cx.simulate_click(cancel.center(), Modifiers::none());
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("confirm-ok").is_none(),
            "Stay open closes it"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn closing_the_main_window_hides_it_to_the_tray_while_the_tray_is_shown(
        cx: &mut TestAppContext,
    ) {
        use crate::components::testing::start;
        use crate::platform::tray;
        use crate::services::AppHandle;
        use crate::services::db::Store;
        use crate::services::settings::{self, SectionSettings};
        use crate::state::EngineState;
        use streamgg_engine::OutputState;

        let dir = start(cx, "app-close-to-tray");
        let keep_in_tray = |on: bool, cx: &mut TestAppContext| {
            cx.update(|cx| {
                let app = AppHandle::try_global(cx).cloned().expect("the services");
                let mut general = app.state::<Store>().settings().unwrap().general;
                general.keep_running_in_tray = on;
                settings::update(&app, SectionSettings::General(general)).unwrap();
            });
            cx.run_until_parked();
        };
        cx.update(tray::init);
        keep_in_tray(true, cx);
        assert!(cx.update(|cx| tray::is_shown(cx)));
        cx.update(super::open_main_window);
        cx.run_until_parked();
        let main = cx.windows()[0];
        cx.update(|cx| {
            let outputs = EngineState::global(cx).outputs.clone();
            outputs.update(cx, |mirror, cx| {
                mirror.outputs.stream = OutputState::Active;
                cx.notify();
            });
        });

        // Live or not, the window goes to the tray at once: nothing stops.
        let mut window = VisualTestContext::from_window(main, cx);
        assert!(
            window.simulate_close(),
            "the main window closes without asking"
        );
        window.update(|window, _| window.remove_window());
        window.run_until_parked();
        assert!(cx.windows().is_empty(), "StreamGG waits in the tray");

        // Show StreamGG opens it again, once however often it is asked.
        cx.update(|cx| {
            super::show_main_window(cx);
            super::show_main_window(cx);
        });
        cx.run_until_parked();
        assert_eq!(cx.windows().len(), 1, "the main window is back");

        // Quit from the tray while live asks in the main window first.
        let main = cx.windows()[0];
        cx.update(super::quit);
        let mut window = VisualTestContext::from_window(main, cx);
        window.run_until_parked();
        assert!(window.debug_bounds("confirm-ok").is_some(), "it asks first");

        // With the tray off, closing the main window quits again, asking first while live.
        keep_in_tray(false, cx);
        assert!(!cx.update(|cx| tray::is_shown(cx)));
        let mut window = VisualTestContext::from_window(main, cx);
        assert!(
            !window.simulate_close(),
            "the main window waits for the answer"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn quitting_from_the_tray_with_no_window_asks_in_a_new_main_window_while_live(
        cx: &mut TestAppContext,
    ) {
        use crate::components::testing::start;
        use crate::state::EngineState;
        use streamgg_engine::OutputState;

        let dir = start(cx, "app-tray-quit");
        cx.update(|cx| {
            let outputs = EngineState::global(cx).outputs.clone();
            outputs.update(cx, |mirror, cx| {
                mirror.outputs.recording = OutputState::Active;
                cx.notify();
            });
        });
        assert!(cx.windows().is_empty());
        cx.update(super::quit);
        cx.run_until_parked();
        assert_eq!(cx.windows().len(), 1, "the main window opens to ask");
        let mut window = VisualTestContext::from_window(cx.windows()[0], cx);
        window.run_until_parked();
        assert!(window.debug_bounds("confirm-ok").is_some(), "it asks first");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn closing_a_child_window_while_live_does_not_ask(cx: &mut TestAppContext) {
        use crate::components::testing::start;
        use crate::state::EngineState;
        use streamgg_engine::OutputState;

        let dir = start(cx, "app-close-child-live");
        cx.update(super::open_main_window);
        cx.run_until_parked();
        let main = cx.windows()[0];
        cx.update(|cx| navigate(Route::Settings(settings::Page::Output), cx));
        cx.run_until_parked();
        let child = cx
            .windows()
            .into_iter()
            .find(|window| *window != main)
            .expect("the Settings window");
        cx.update(|cx| {
            let outputs = EngineState::global(cx).outputs.clone();
            outputs.update(cx, |mirror, cx| {
                mirror.outputs.stream = OutputState::Active;
                cx.notify();
            });
        });

        let mut settings = VisualTestContext::from_window(child, cx);
        assert!(settings.simulate_close(), "Settings closes at once");
        settings.run_until_parked();
        assert!(settings.debug_bounds("confirm-ok").is_none(), "no alert");
        // What the platform does when the handler says yes.
        settings.update(|window, _| window.remove_window());
        settings.run_until_parked();
        assert_eq!(cx.windows(), vec![main], "the Settings window is gone");

        let mut main = VisualTestContext::from_window(main, cx);
        assert!(
            !main.simulate_close(),
            "the main window waits for the answer"
        );
        main.run_until_parked();
        assert!(main.debug_bounds("confirm-ok").is_some(), "it asks first");
        let _ = std::fs::remove_dir_all(dir);
    }
}
