//! First run: welcome, platforms, auto-setup and layout.

mod auto_setup;
mod build;
mod frame;
mod layout;
mod platforms;
mod welcome;

use gpui::{
    AnyView, App, AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement,
    Render, Styled, Window,
};

use crate::app::{Chrome, HeaderSlots, Route, Router};

/// The screen's pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Welcome,
    Platforms,
    AutoSetup,
    Layout,
}

impl Page {
    pub const ALL: [Self; 4] = [
        Self::Welcome,
        Self::Platforms,
        Self::AutoSetup,
        Self::Layout,
    ];

    /// The route's path, for deep links and the app menu.
    pub fn path(self) -> &'static str {
        match self {
            Self::Welcome => "/first-run/welcome",
            Self::Platforms => "/first-run/platforms",
            Self::AutoSetup => "/first-run/auto-setup",
            Self::Layout => "/first-run/layout",
        }
    }

    /// The app frame around the page.
    pub fn chrome(self) -> Chrome {
        match self {
            Self::Welcome | Self::Platforms | Self::AutoSetup | Self::Layout => Chrome::None,
        }
    }
}

/// Opens the first-run welcome once per launch, when the saved settings say first run was never
/// finished or skipped. Call it before the main window opens, once the services have started.
pub fn open_on_first_launch(cx: &mut App) {
    let settings = crate::components::settings_mirror::SettingsMirror::global(cx);
    let done = settings
        .read(cx)
        .settings
        .as_ref()
        .map(|settings| settings.general.first_run_completed);
    if done == Some(false) {
        crate::app::navigate(Route::FirstRun(Page::Welcome), cx);
    }
}

pub struct FirstRunScreen {
    welcome: Entity<welcome::Welcome>,
    platforms: Entity<platforms::Platforms>,
    auto_setup: Entity<auto_setup::AutoSetup>,
    layout: Entity<layout::Layout>,
}

/// The screen's view. It reads its page from the router on every render; first run draws its own
/// frame, so the header has nothing to show.
pub fn view(_header: &Entity<HeaderSlots>, _window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| FirstRunScreen {
        welcome: cx.new(welcome::Welcome::new),
        platforms: cx.new(platforms::Platforms::new),
        auto_setup: cx.new(auto_setup::AutoSetup::new),
        layout: cx.new(layout::Layout::new),
    })
    .into()
}

impl Render for FirstRunScreen {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = match Router::route_in(window, cx) {
            Route::FirstRun(page) => page,
            _ => Page::Welcome,
        };
        gpui::div()
            .id("screen-first_run")
            .debug_selector(|| "screen-first_run".into())
            .size_full()
            .child(match page {
                Page::Welcome => self.welcome.clone().into_any_element(),
                Page::Platforms => self.platforms.clone().into_any_element(),
                Page::AutoSetup => self.auto_setup.clone().into_any_element(),
                Page::Layout => self.layout.clone().into_any_element(),
            })
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Modifiers, TestAppContext, VisualTestContext};

    use super::Page;
    use crate::app::{Route, Router};
    use crate::components::platform_rows::PlatformsMirror;
    use crate::components::testing::{start, window};
    use crate::components::tipgg::TipggSession;
    use crate::services::db::Store;
    use crate::services::handle::AppHandle;
    use crate::services::platforms::{Platform, PlatformAccount, PlatformStatus, StreamSetup};
    use crate::services::tipgg_auth::{AccountStatus, TipggAccount};

    fn route(cx: &mut VisualTestContext) -> Route {
        cx.read(|cx| Router::global(cx).read(cx).main_route())
    }

    fn click(cx: &mut VisualTestContext, selector: &'static str) {
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("no {selector}"));
        cx.simulate_click(bounds.center(), Modifiers::none());
    }

    fn sources(cx: &mut VisualTestContext) -> Vec<String> {
        cx.run_until_parked();
        cx.read(|cx| {
            let scenes = crate::state::EngineState::global(cx).scenes.read(cx);
            scenes.sources.iter().map(|s| s.name.clone()).collect()
        })
    }

    fn first_run_done(cx: &mut VisualTestContext) -> bool {
        cx.update(|_, cx| {
            AppHandle::global(cx)
                .state::<Store>()
                .settings()
                .unwrap()
                .general
                .first_run_completed
        })
    }

    #[gpui::test]
    fn welcome_offers_sign_in_or_to_carry_on_and_leaves_first_run_open_until_it_is_skipped_or_finished(
        cx: &mut TestAppContext,
    ) {
        let dir = start(cx, "first-run-welcome");
        let (_shell, cx) = window(cx, Route::FirstRun(Page::Welcome));
        assert!(cx.debug_bounds("first-run-welcome").is_some());
        assert!(
            cx.debug_bounds("tipgg-sign-in").is_some(),
            "TipGG sign-in is the primary choice"
        );
        assert!(
            cx.debug_bounds("header-action").is_none(),
            "no app frame on first run"
        );
        assert!(cx.debug_bounds("first-run-steps").is_some());
        assert!(
            cx.debug_bounds("welcome-preview-example").is_some(),
            "the sample says it is one"
        );
        assert!(!first_run_done(cx));
        click(cx, "continue-without");
        assert_eq!(
            route(cx),
            Route::FirstRun(Page::Platforms),
            "on to the platforms"
        );
        cx.run_until_parked();
        assert!(!first_run_done(cx), "quitting here shows first run again");
        // The header's Skip leaves for the studio and counts as done.
        click(cx, "skip-setup");
        cx.run_until_parked();
        assert_eq!(route(cx), Route::HOME);
        assert!(first_run_done(cx));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn the_server_and_key_step_opens_the_stream_settings(cx: &mut TestAppContext) {
        let dir = start(cx, "first-run-manual");
        let (_shell, cx) = window(cx, Route::FirstRun(Page::Platforms));
        cx.simulate_resize(gpui::size(gpui::px(1400.), gpui::px(3000.)));
        click(cx, "platforms-manual");
        assert!(cx.read(|cx| {
            Router::global(cx)
                .read(cx)
                .is_open(crate::app::ChildWindow::Settings)
        }));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Every translation at the main window's minimum size, on every step.
    #[gpui::test]
    fn translated_copy_fits_every_step_at_the_minimum_window(cx: &mut TestAppContext) {
        let dir = start(cx, "first-run-id-fit");
        let mut bad = Vec::new();
        for locale in crate::i18n::Locale::TRANSLATED {
            cx.update(|cx| crate::i18n::init(locale, cx));
            let (_shell, cx) = window(cx, Route::FirstRun(Page::Welcome));
            cx.simulate_resize(gpui::size(gpui::px(720.), gpui::px(480.)));
            let names = crate::screens::settings::testing::selectors_in("first_run");
            for page in Page::ALL {
                cx.update(|_, cx| crate::app::navigate(Route::FirstRun(page), cx));
                cx.run_until_parked();
                bad.extend(
                    crate::screens::settings::testing::past_the_edge(cx, &names, 720.)
                        .into_iter()
                        .map(|name| format!("{locale:?} {page:?}: {name}")),
                );
            }
        }
        assert!(bad.is_empty(), "past the edge: {bad:#?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn the_platforms_footer_fits_its_row_in_every_translation(cx: &mut TestAppContext) {
        let dir = start(cx, "first-run-id");
        for locale in crate::i18n::Locale::TRANSLATED {
            cx.update(|cx| crate::i18n::init(locale, cx));
            let (_shell, cx) = window(cx, Route::FirstRun(Page::Platforms));
            cx.simulate_resize(gpui::size(gpui::px(1400.), gpui::px(3000.)));
            let back = cx.debug_bounds("platforms-back").unwrap();
            let manual = cx.debug_bounds("platforms-manual").unwrap();
            let summary = cx.debug_bounds("platforms-summary").unwrap();
            let next = cx.debug_bounds("platforms-next").unwrap();
            assert!(back.right() <= manual.left(), "{locale:?}");
            assert!(manual.right() <= summary.left(), "{locale:?}");
            assert!(summary.right() <= next.left(), "{locale:?}");
            // The labels do not wrap onto a second line of the 44 px buttons.
            for button in [back, manual, next] {
                assert_eq!(
                    f32::from(button.size.height),
                    crate::theme::CONTROL_HEIGHT,
                    "{locale:?}"
                );
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn welcome_signed_in_shows_the_account_and_skip_goes_straight_to_the_studio(
        cx: &mut TestAppContext,
    ) {
        let dir = start(cx, "first-run-skip");
        let (_shell, cx) = window(cx, Route::FirstRun(Page::Welcome));
        let session = cx.update(|_, cx| TipggSession::global(cx));
        session.update(cx, |session, cx| {
            session.account = Some(TipggAccount {
                status: AccountStatus::SignedIn,
                handle: Some("raka".into()),
                display_name: None,
                page_url: None,
                page_published: false,
                pairing: None,
                sign_in_failure: None,
                offline: false,
            });
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("welcome-signed-in").is_some());
        assert!(cx.debug_bounds("tipgg-sign-in").is_none());
        assert!(cx.debug_bounds("continue-without").is_none());
        click(cx, "welcome-skip");
        assert_eq!(route(cx), Route::HOME);
        cx.run_until_parked();
        assert!(first_run_done(cx));
        assert_eq!(sources(cx), ["Desktop Audio"]);
        // Once: removed later, it stays away.
        cx.update(|_, cx| {
            let desktop = streamgg_engine::GlobalAudio::Desktop;
            crate::services::settings::remove_global_audio(desktop, cx).unwrap();
            super::frame::finish(cx);
        });
        assert!(sources(cx).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn platforms_count_what_is_connected_and_lead_on(cx: &mut TestAppContext) {
        let dir = start(cx, "first-run-platforms");
        let (_shell, cx) = window(cx, Route::FirstRun(Page::Platforms));
        assert!(
            cx.debug_bounds("loading").is_some(),
            "checking the platforms"
        );
        let mirror = cx.update(|_, cx| PlatformsMirror::global(cx));
        let linked = |platform, name: &str| PlatformAccount {
            platform,
            status: PlatformStatus::Linked {
                account_name: name.into(),
                stream: StreamSetup::PasteKey,
            },
        };
        mirror.update(cx, |mirror, cx| {
            mirror.accounts = Some(vec![
                PlatformAccount {
                    platform: Platform::Twitch,
                    status: PlatformStatus::NotLinked,
                },
                linked(Platform::Youtube, "<b>Raka</b>"),
                linked(Platform::Tiktok, "raka.tt"),
            ]);
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("platform-youtube").is_some());
        assert!(cx.debug_bounds("platform-twitch").is_some());
        assert!(cx.debug_bounds("platform-tiktok").is_some());
        assert!(cx.debug_bounds("platforms-summary").is_some());
        // TikTok gives apps no key: its row leads to the page that shows one. YouTube's does not.
        assert_eq!(
            cx.debug_bounds("key-page").map(|_| ()),
            Some(()),
            "one LIVE Center button, on TikTok's row"
        );
        click(cx, "key-page");
        assert_eq!(
            cx.opened_url().as_deref(),
            Some("https://livecenter.tiktok.com/producer")
        );
        click(cx, "platforms-next");
        assert_eq!(route(cx), Route::FirstRun(Page::AutoSetup));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn opens_the_welcome_on_launch_until_first_run_is_done(cx: &mut TestAppContext) {
        let dir = start(cx, "first-run-launch");
        cx.update(super::open_on_first_launch);
        assert_eq!(
            cx.read(|cx| Router::global(cx).read(cx).main_route()),
            Route::FirstRun(Page::Welcome)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn does_not_open_the_welcome_once_first_run_is_done(cx: &mut TestAppContext) {
        let dir = start(cx, "first-run-launch-done");
        cx.update(|cx| {
            let store = AppHandle::global(cx).state::<Store>();
            let mut general = store.settings().unwrap().general;
            general.first_run_completed = true;
            store
                .update_settings(crate::services::settings::SectionSettings::General(general))
                .unwrap();
        });
        cx.update(super::open_on_first_launch);
        assert_eq!(
            cx.read(|cx| Router::global(cx).read(cx).main_route()),
            Route::HOME
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn desktop_audio_that_is_off_in_the_settings_is_not_added(cx: &mut TestAppContext) {
        use crate::services::settings::{AudioDevice, AudioSettings, SectionSettings};
        let dir = start(cx, "first-run-desktop-off");
        cx.update(|cx| {
            let audio = AudioSettings {
                desktop_device: AudioDevice::Off,
                ..AudioSettings::default()
            };
            let store = AppHandle::global(cx).state::<Store>();
            store
                .update_settings(SectionSettings::Audio(audio))
                .unwrap();
        });
        let (_shell, cx) = window(cx, Route::FirstRun(Page::Welcome));
        cx.update(|_, cx| super::frame::finish(cx));
        assert!(sources(cx).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A new install walks through setup without an account and opens
    /// the studio with one empty scene.
    #[gpui::test]
    fn a_new_install_walks_through_setup_without_an_account_and_opens_the_studio(
        cx: &mut TestAppContext,
    ) {
        let dir = start(cx, "first-run-walk");
        let (_shell, cx) = window(cx, Route::FirstRun(Page::Welcome));
        cx.simulate_resize(gpui::size(gpui::px(1400.), gpui::px(3000.)));
        click(cx, "continue-without");
        assert_eq!(route(cx), Route::FirstRun(Page::Platforms));
        click(cx, "platforms-next");
        assert_eq!(route(cx), Route::FirstRun(Page::AutoSetup));
        click(cx, "auto-setup-next");
        assert_eq!(route(cx), Route::FirstRun(Page::Layout));
        click(cx, "layout-blank");
        click(cx, "layout-open");
        assert_eq!(route(cx), Route::HOME);
        let scenes = cx.read(|cx| {
            crate::state::EngineState::global(cx)
                .scenes
                .read(cx)
                .scenes
                .len()
        });
        assert_eq!(scenes, 1, "an empty canvas is one empty scene");
        assert_eq!(sources(cx), ["Desktop Audio"], "a game is heard");
        assert!(first_run_done(cx));
        assert!(
            cx.debug_bounds("screen-studio").is_some(),
            "the studio opens"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
