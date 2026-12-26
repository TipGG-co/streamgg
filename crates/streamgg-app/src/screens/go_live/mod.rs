//! Go Live: the go-live setup and the stream recap.

mod broadcast;
mod outputs;
mod recap;
mod session;
mod setup;

pub use outputs::{Output, save_clip, stop_output, stop_stream_now};
#[cfg(test)]
pub use session::Span;
pub use session::{Session, TICK, is_running};
pub use setup::{Problem, problem, service_key};

use gpui::{
    AnyView, App, AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement,
    Render, Styled, Window,
};

use crate::app::{Chrome, HeaderSlots, Router};

/// The screen's pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Setup,
    Recap,
}

impl Page {
    pub const ALL: [Self; 2] = [Self::Setup, Self::Recap];

    /// The route's path, for deep links and the app menu.
    pub fn path(self) -> &'static str {
        match self {
            Self::Setup => "/go-live",
            Self::Recap => "/go-live/recap",
        }
    }

    /// The app frame around the page.
    pub fn chrome(self) -> Chrome {
        match self {
            Self::Setup => Chrome::Focus { back: true },
            Self::Recap => Chrome::Plain { back: true },
        }
    }
}

pub struct GoLiveScreen {
    setup: Entity<setup::SetupView>,
    recap: Entity<recap::RecapView>,
}

/// The screen's view. It reads its page from the router on every render.
pub fn view(_header: &Entity<HeaderSlots>, _window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| GoLiveScreen {
        setup: cx.new(setup::SetupView::new),
        recap: cx.new(recap::RecapView::new),
    })
    .into()
}

impl Render for GoLiveScreen {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = match Router::route_in(window, cx) {
            crate::app::Route::GoLive(page) => page,
            _ => Page::Setup,
        };
        gpui::div()
            .id("screen-go_live")
            .debug_selector(|| "screen-go_live".into())
            .size_full()
            .child(match page {
                Page::Setup => self.setup.clone().into_any_element(),
                Page::Recap => self.recap.clone().into_any_element(),
            })
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use streamgg_engine::OutputState;

    use super::{Page, Session, Span};
    use crate::app::{Route, Router, navigate};
    use crate::components::testing::{start, window};
    use crate::services::db::Store;
    use crate::services::handle::AppHandle;
    use crate::services::settings::{DestinationInput, StreamDestination, StreamService};
    use crate::state::EngineState;

    fn route(cx: &mut VisualTestContext) -> Route {
        cx.read(|cx| Router::global(cx).read(cx).main_route())
    }

    /// Adds a destination to the store; `key` marks it as holding a stream key (the key itself
    /// lives in the keychain, which tests leave alone).
    fn add_destination(cx: &mut TestAppContext, service: StreamService, key: bool) {
        cx.update(|cx| {
            let store = AppHandle::global(cx).state::<Store>();
            let destination = store
                .save_destination(DestinationInput {
                    id: None,
                    service,
                    // A YouTube destination takes one of YouTube's own servers, not a custom one.
                    server_url: if service == StreamService::Youtube {
                        String::new()
                    } else {
                        "rtmp://live.example/app".into()
                    },
                })
                .unwrap();
            if key {
                store
                    .conn()
                    .unwrap()
                    .execute(
                        "UPDATE stream_destinations SET has_key = 1 WHERE id = ?1",
                        [destination.id],
                    )
                    .unwrap();
            }
        });
    }

    fn set_stream(cx: &mut VisualTestContext, state: OutputState) {
        cx.update(|_, cx| {
            let outputs = EngineState::global(cx).outputs.clone();
            outputs.update(cx, |mirror, cx| {
                mirror.outputs.stream = state;
                cx.notify();
            });
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    fn lists_the_destinations_and_what_this_stream_will_use(cx: &mut TestAppContext) {
        let dir = start(cx, "go-live-list");
        add_destination(cx, StreamService::CustomRtmp, true);
        add_destination(cx, StreamService::CustomRtmp, false);
        let (_shell, cx) = window(cx, Route::GoLive(Page::Setup));
        assert!(cx.debug_bounds("go-live").is_some(), "the setup is drawn");
        assert!(cx.debug_bounds("go-live-summary").is_some());
        assert!(cx.debug_bounds("start-stream").is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn without_a_linked_youtube_channel_the_title_is_left_to_each_platform(
        cx: &mut TestAppContext,
    ) {
        let dir = start(cx, "go-live-no-youtube");
        add_destination(cx, StreamService::Youtube, true);
        let (_shell, cx) = window(cx, Route::GoLive(Page::Setup));
        assert!(cx.debug_bounds("stream-info-note").is_some());
        assert!(cx.debug_bounds("youtube-broadcast").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn the_youtube_broadcast_is_set_up_here_and_saved_for_the_next_stream(cx: &mut TestAppContext) {
        use crate::services::platforms::broadcast::{self, Choice};
        use crate::services::settings::BroadcastPrivacy;

        let dir = start(cx, "go-live-broadcast");
        add_destination(cx, StreamService::Youtube, true);
        cx.update(|cx| crate::services::platforms::link_youtube_for_tests(AppHandle::global(cx)));
        let (_shell, cx) = window(cx, Route::GoLive(Page::Setup));
        assert!(cx.debug_bounds("youtube-broadcast").is_some());
        assert!(cx.debug_bounds("stream-info-note").is_none());
        let saved = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                let store = AppHandle::global(cx).state::<Store>();
                store.settings().unwrap().stream.youtube
            })
        };
        let managed = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                broadcast::managed(AppHandle::global(cx), &Choice::New { thumbnail: None })
            })
        };
        assert!(
            !managed(cx),
            "without a title the broadcast is left to YouTube"
        );

        let title = cx.debug_bounds("input-broadcast-title").unwrap();
        cx.simulate_click(title.center(), Modifiers::none());
        cx.simulate_input("Ranked climb");
        cx.simulate_keystrokes("enter");
        assert_eq!(saved(cx).title, "Ranked climb");
        assert!(managed(cx), "with a title StreamGG makes the broadcast");

        let kids = cx.debug_bounds("switch-made-for-kids").unwrap();
        cx.simulate_click(kids.center(), Modifiers::none());
        let info = saved(cx);
        assert!(info.made_for_kids);
        assert_eq!(info.privacy, BroadcastPrivacy::Public);
        assert_eq!(info.title, "Ranked climb", "one change keeps the others");

        // The description is a text area: Enter starts a new line, leaving it saves. Focus
        // events reach only an active window.
        cx.update(|window, _| window.activate_window());
        let description = cx.debug_bounds("input-broadcast-description").unwrap();
        cx.simulate_click(description.center(), Modifiers::none());
        cx.simulate_input("Line one");
        cx.simulate_keystrokes("enter");
        cx.simulate_input("Line two");
        assert_eq!(saved(cx).description, "", "nothing is saved while typing");
        cx.simulate_click(title.center(), Modifiers::none());
        assert_eq!(saved(cx).description, "Line one\nLine two");

        // A title YouTube would refuse is not saved, and the card says why.
        cx.simulate_click(title.center(), Modifiers::none());
        cx.simulate_input(&"x".repeat(120));
        cx.simulate_keystrokes("enter");
        assert!(cx.debug_bounds("broadcast-error").is_some());
        assert_eq!(saved(cx).title, "Ranked climb");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn refuses_to_start_without_a_destination_and_says_how_to_fix_it(cx: &mut TestAppContext) {
        let dir = start(cx, "go-live-none");
        let (_shell, cx) = window(cx, Route::GoLive(Page::Setup));
        assert!(cx.debug_bounds("go-live-failure").is_none());
        let start = cx.debug_bounds("start-stream").unwrap();
        cx.simulate_click(start.center(), Modifiers::none());
        // The confirmation is on by default; Settings › General › "Ask before going live".
        if let Some(ok) = cx.debug_bounds("confirm-ok") {
            cx.simulate_click(ok.center(), Modifiers::none());
        }
        assert!(
            cx.debug_bounds("error-state").is_some(),
            "the problem is shown"
        );
        assert!(
            cx.debug_bounds("open-stream-settings").is_some(),
            "with the way to fix it"
        );
        assert_eq!(route(cx), Route::GoLive(Page::Setup), "nothing started");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn refuses_to_start_when_no_destination_has_a_stream_key(cx: &mut TestAppContext) {
        let dir = start(cx, "go-live-nokey");
        add_destination(cx, StreamService::CustomRtmp, false);
        let (_shell, cx) = window(cx, Route::GoLive(Page::Setup));
        let start = cx.debug_bounds("start-stream").unwrap();
        cx.simulate_click(start.center(), Modifiers::none());
        assert!(cx.debug_bounds("error-state").is_some());
        assert_eq!(route(cx), Route::GoLive(Page::Setup));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Every translation at the main window's minimum size, with a destination.
    #[gpui::test]
    fn translated_copy_fits_the_minimum_window(cx: &mut TestAppContext) {
        let dir = start(cx, "go-live-id");
        add_destination(cx, StreamService::CustomRtmp, true);
        cx.update(|cx| {
            let store = AppHandle::global(cx).state::<Store>();
            store.set_destination_output(1, true, true, true).unwrap();
        });
        for locale in crate::i18n::Locale::TRANSLATED {
            cx.update(|cx| crate::i18n::init(locale, cx));
            let (_shell, cx) = window(cx, Route::GoLive(Page::Setup));
            cx.simulate_resize(gpui::size(gpui::px(720.), gpui::px(480.)));
            cx.run_until_parked();
            let names = crate::screens::settings::testing::selectors_in("go_live");
            let bad = crate::screens::settings::testing::past_the_edge(cx, &names, 720.);
            assert!(bad.is_empty(), "{locale:?} past the edge: {bad:#?}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    fn saved(cx: &mut VisualTestContext) -> StreamDestination {
        cx.run_until_parked();
        cx.update(|_, cx| {
            let store = AppHandle::global(cx).state::<Store>();
            store.destinations().unwrap().remove(0)
        })
    }

    fn click(cx: &mut VisualTestContext, selector: &'static str) {
        let bounds = cx.debug_bounds(selector).expect(selector);
        cx.simulate_click(bounds.center(), Modifiers::none());
        cx.run_until_parked();
    }

    /// A whole press of the space bar: a control acts when the key comes up.
    fn space(cx: &mut VisualTestContext) {
        cx.simulate_keystrokes("space");
        cx.simulate_event(gpui::KeyUpEvent {
            keystroke: gpui::Keystroke::parse("space").unwrap(),
        });
        cx.run_until_parked();
    }

    fn chosen(cx: &mut VisualTestContext) -> (bool, bool, bool) {
        let d = saved(cx);
        (d.enabled, d.horizontal, d.vertical)
    }

    #[gpui::test]
    fn the_canvases_and_the_switch_of_a_destination_work_from_the_keyboard(
        cx: &mut TestAppContext,
    ) {
        use gpui::AppContext as _;
        let dir = start(cx, "go-live-keyboard");
        add_destination(cx, StreamService::Youtube, true);
        // The page alone: its first Tab stop is the destination's switch.
        let (_root, cx) = cx.add_window_view(|window, cx| {
            let setup = cx.new(super::setup::SetupView::new);
            gpui_component::Root::new(setup, window, cx)
        });
        cx.run_until_parked();
        cx.update(|window, _| window.activate_window());

        cx.simulate_keystrokes("tab");
        space(cx);
        assert_eq!(chosen(cx), (false, true, false), "the switch");
        space(cx);
        assert_eq!(chosen(cx), (true, true, false));
        // Horizontal is the only canvas, so it cannot be cleared and Tab passes it.
        cx.simulate_keystrokes("tab");
        space(cx);
        assert_eq!(chosen(cx), (true, true, true), "Vertical");
        cx.simulate_keystrokes("shift-tab");
        space(cx);
        assert_eq!(chosen(cx), (true, false, true), "Horizontal");
        space(cx);
        assert_eq!(chosen(cx), (true, true, true));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn vertical_turns_its_canvas_on_and_asks_for_a_second_key(cx: &mut TestAppContext) {
        let dir = start(cx, "go-live-canvases");
        add_destination(cx, StreamService::Youtube, true);
        let (_shell, cx) = window(cx, Route::GoLive(Page::Setup));
        let vertical_canvas = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                crate::services::engine::EngineService::global(cx)
                    .with(|engine| Ok(engine.snapshot().canvases.vertical.is_some()))
                    .unwrap()
            })
        };
        assert!(!vertical_canvas(cx));
        assert!(cx.debug_bounds("vertical-key-needed-1").is_none());

        // The only canvas chosen cannot be cleared.
        click(cx, "output-horizontal-1");
        assert_eq!(chosen(cx), (true, true, false));

        click(cx, "output-vertical-1");
        assert_eq!(chosen(cx), (true, true, true));
        assert!(vertical_canvas(cx));
        assert!(
            cx.debug_bounds("vertical-key-needed-1").is_some(),
            "two streams cannot share the one key: it says so"
        );
        // Vertical alone may use that key.
        click(cx, "output-horizontal-1");
        assert_eq!(chosen(cx), (true, false, true));
        assert!(cx.debug_bounds("vertical-key-needed-1").is_none());
        click(cx, "output-horizontal-1");

        // All off: Start says so, and the switches are here.
        click(cx, "switch-destination-1");
        assert_eq!(chosen(cx), (false, true, true));
        click(cx, "start-stream");
        assert!(cx.debug_bounds("error-state").is_some());
        assert!(cx.debug_bounds("open-stream-settings").is_none());
        assert!(cx.debug_bounds("confirm-ok").is_none());
        click(cx, "switch-destination-1");
        assert!(cx.debug_bounds("error-state").is_none());

        assert!(
            cx.debug_bounds("add-vertical-key-1").is_some(),
            "with the way to add it"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn the_outputs_are_locked_while_the_stream_runs(cx: &mut TestAppContext) {
        let dir = start(cx, "go-live-locked");
        add_destination(cx, StreamService::CustomRtmp, true);
        let (_shell, cx) = window(cx, Route::GoLive(Page::Setup));
        for state in [OutputState::Starting, OutputState::Active] {
            set_stream(cx, state);
            click(cx, "output-vertical-1");
            click(cx, "switch-destination-1");
            let d = saved(cx);
            assert!(d.enabled && !d.vertical, "{state:?}");
        }
        set_stream(cx, OutputState::Idle);
        click(cx, "output-vertical-1");
        assert!(saved(cx).vertical);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_destination_without_a_key_is_skipped_not_a_reason_to_refuse() {
        use super::setup::{Problem, problem};
        let destination = |has_key| StreamDestination {
            id: 1,
            service: StreamService::CustomRtmp,
            server_url: "rtmp://live.example/app".into(),
            has_key,
            enabled: true,
            horizontal: true,
            vertical: false,
            has_vertical_key: false,
            ingest: None,
        };
        assert_eq!(problem(&[]), Some(Problem::NoDestination));
        assert_eq!(problem(&[destination(false)]), Some(Problem::NoKey));
        assert_eq!(problem(&[destination(true), destination(false)]), None);
        let off = StreamDestination {
            enabled: false,
            ..destination(true)
        };
        assert_eq!(
            problem(&[off.clone(), destination(false)]),
            Some(Problem::NoKey)
        );
        assert_eq!(problem(&[off]), Some(Problem::NoDestination));
    }

    #[gpui::test]
    fn asks_before_going_live_then_shows_the_engine_error_instead_of_pretending(
        cx: &mut TestAppContext,
    ) {
        let dir = start(cx, "go-live-ask");
        add_destination(cx, StreamService::CustomRtmp, true);
        let (_shell, cx) = window(cx, Route::GoLive(Page::Setup));
        let start = cx.debug_bounds("start-stream").unwrap();
        cx.simulate_click(start.center(), Modifiers::none());
        assert!(cx.debug_bounds("confirm-ok").is_some(), "it asks first");
        assert!(
            cx.debug_bounds("go-live-failure").is_none(),
            "and has not tried yet"
        );
        let cancel = cx.debug_bounds("confirm-cancel").unwrap();
        cx.simulate_click(cancel.center(), Modifiers::none());
        assert!(
            cx.debug_bounds("confirm-ok").is_none(),
            "Cancel closes the question"
        );
        assert!(cx.debug_bounds("go-live-failure").is_none());

        cx.simulate_click(start.center(), Modifiers::none());
        let ok = cx.debug_bounds("confirm-ok").unwrap();
        cx.simulate_click(ok.center(), Modifiers::none());
        // These tests run without a media backend: the engine's answer is what shows.
        assert!(
            cx.debug_bounds("go-live-failure").is_some(),
            "the engine's answer is shown"
        );
        assert_eq!(route(cx), Route::GoLive(Page::Setup), "no live studio");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn does_not_offer_a_second_start_while_a_stream_runs(cx: &mut TestAppContext) {
        let dir = start(cx, "go-live-running");
        let (_shell, cx) = window(cx, Route::GoLive(Page::Setup));
        assert!(cx.debug_bounds("already-live").is_none());
        set_stream(cx, OutputState::Starting);
        assert!(
            cx.debug_bounds("stream-connecting").is_some(),
            "it says it is connecting"
        );
        set_stream(cx, OutputState::Active);
        assert!(cx.debug_bounds("stream-connecting").is_none());
        assert!(cx.debug_bounds("already-live").is_some(), "it says so");
        let start = cx.debug_bounds("start-stream").unwrap();
        cx.simulate_click(start.center(), Modifiers::none());
        assert!(
            cx.debug_bounds("confirm-ok").is_none(),
            "the disabled button asks nothing"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn the_countdown_is_announced_once_and_a_second_press_cancels_it(cx: &mut TestAppContext) {
        let dir = start(cx, "go-live-countdown");
        add_destination(cx, StreamService::CustomRtmp, true);
        cx.update(|cx| {
            let store = AppHandle::global(cx).state::<Store>();
            let mut general = store.settings().unwrap().general;
            general.confirm_go_live = false;
            general.go_live_countdown_seconds = 3;
            store
                .update_settings(crate::services::settings::SectionSettings::General(general))
                .unwrap();
        });
        let (_shell, cx) = window(cx, Route::GoLive(Page::Setup));
        let start = cx.debug_bounds("start-stream").unwrap();
        cx.simulate_click(start.center(), Modifiers::none());
        assert!(
            cx.debug_bounds("countdown-status").is_some(),
            "counting down"
        );
        assert!(cx.debug_bounds("go-live-failure").is_none());
        cx.simulate_click(start.center(), Modifiers::none());
        assert!(
            cx.debug_bounds("countdown-status").is_none(),
            "pressing again cancels"
        );
        // The countdown ends at zero by starting the stream: the engine answers.
        cx.simulate_click(start.center(), Modifiers::none());
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(4));
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("go-live-failure").is_some(),
            "at zero it asks the engine"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn the_recap_waits_for_a_stream_and_for_its_end(cx: &mut TestAppContext) {
        let dir = start(cx, "go-live-recap");
        let (_shell, cx) = window(cx, Route::GoLive(Page::Recap));
        assert!(
            cx.debug_bounds("recap-empty").is_some(),
            "nothing to recap before a stream was seen"
        );
        set_stream(cx, OutputState::Active);
        assert!(
            cx.debug_bounds("recap-empty").is_some(),
            "still live: the recap waits for the end"
        );
        assert!(cx.debug_bounds("open-live").is_some());
        set_stream(cx, OutputState::Idle);
        assert!(
            cx.debug_bounds("recap").is_some(),
            "a stream ended: the recap shows"
        );
        assert!(cx.debug_bounds("recap-tip-count").is_some());
        assert!(
            cx.debug_bounds("recap-chart").is_none(),
            "no tips, no chart"
        );
        let session = cx.update(|_, cx| Session::global(cx));
        assert!(session.read_with(cx, |session, _| session.stream.ended_at.is_some()));
        let _ = Span::default();
        let _ = navigate;
        let _ = std::fs::remove_dir_all(dir);
    }
}
