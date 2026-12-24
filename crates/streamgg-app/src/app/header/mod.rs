//! The header: the wordmark, the slots the screen on show
//! fills, the output status and Go Live (or "Return to studio" on `back` routes). Studio routes get
//! the studio header: the scene-collection menu and the TipGG chip. Every other route gets the plain
//! one: the collection name as text. A screen fills the plain header through [`HeaderSlots`].

mod go_live_button;
mod notices;
mod scene_collection;
mod status_readouts;
mod tipgg_chip;

pub use tipgg_chip::TipGGChip;

use gpui::{
    AnyView, App, InteractiveElement, IntoElement, ParentElement, RenderOnce, SharedString, Styled,
    Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::{h_flex, v_flex};

use super::{Chrome, Route, navigate};
use crate::components::Wordmark;
use crate::i18n::t;
use crate::screens::go_live;
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, Palette};

/// Which status readouts the header keeps for the screen on show.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Readouts {
    #[default]
    Always,
    Never,
}

/// What the header's action is for the screen on show.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// What the route asks for: Go Live, or "Return to studio" on `back` routes.
    #[default]
    Route,
    /// The screen brings its own.
    None,
}

/// What the screen on show puts in the header: controls before the
/// label, a label instead of the scene collection's name, its own controls on the right, and which
/// status readouts and action stay. A screen gets the slots when its view is built and may change
/// them any time; they are cleared when another screen is shown.
#[derive(Default, Clone)]
pub struct HeaderSlots {
    pub before: Option<AnyView>,
    pub label: Option<SharedString>,
    pub after: Option<AnyView>,
    pub readouts: Readouts,
    pub action: Action,
}

impl HeaderSlots {
    /// A screen filled the header: it replaces the studio part of it. Controls before the label
    /// alone keep the studio header.
    fn active(&self) -> bool {
        self.label.is_some()
            || self.after.is_some()
            || self.readouts != Readouts::Always
            || self.action != Action::Route
    }
}

#[derive(IntoElement)]
pub struct Header {
    route: Route,
    slots: HeaderSlots,
}

impl Header {
    pub fn new(route: Route, slots: HeaderSlots) -> Self {
        Self { route, slots }
    }
}

/// The primary action while no output runs.
fn go_live_link(cx: &App, selector: &'static str) -> impl IntoElement {
    Button::new(selector)
        .primary()
        .label(t(cx, "common.header.goLive"))
        .h(px(CONTROL_HEIGHT))
        .debug_selector(move || selector.to_string())
        .on_click(|_, _, cx| navigate(Route::GoLive(go_live::Page::Setup), cx))
}

impl RenderOnce for Header {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let p = *Palette::global(cx);
        let studio = self.route.chrome() == Chrome::Studio && !self.slots.active();
        let collection = {
            let collections = &EngineState::global(cx).scenes.read(cx).collections;
            collections
                .list
                .iter()
                .find(|collection| collection.id == collections.active)
                .map(|collection| SharedString::from(collection.name.clone()))
        };
        let label = self.slots.label.clone().or(collection).unwrap_or_default();
        let readouts = studio
            || match self.slots.readouts {
                Readouts::Always => true,
                Readouts::Never => false,
            };
        let status = readouts.then(|| {
            window.use_keyed_state("header-status", cx, |_, cx| {
                status_readouts::StatusReadouts::new(cx)
            })
        });
        let notices = window.use_keyed_state("header-notices", cx, |_, cx| {
            notices::OutputNotices::new(cx)
        });
        let wordmark = Button::new("home")
            .ghost()
            .child(Wordmark)
            .tooltip(t(cx, "common.header.home"))
            .accessibility_label(t(cx, "common.header.home"))
            .debug_selector(|| "home".into())
            .on_click(|_, _, cx| navigate(Route::HOME, cx));
        let action = match (studio, self.slots.action) {
            (true, _) => Some(
                window
                    .use_keyed_state("header-go-live", cx, |_, cx| {
                        go_live_button::GoLiveButton::new(cx)
                    })
                    .into_any_element(),
            ),
            (_, Action::None) => None,
            (false, Action::Route) if self.route.chrome().back() => Some(
                Button::new("return-to-studio")
                    .label(t(cx, "common.header.returnToStudio"))
                    .h(px(CONTROL_HEIGHT))
                    .debug_selector(|| "header-action".into())
                    .on_click(|_, _, cx| navigate(Route::HOME, cx))
                    .into_any_element(),
            ),
            (false, Action::Route) => Some(
                window
                    .use_keyed_state("header-go-live", cx, |_, cx| {
                        go_live_button::GoLiveButton::new(cx)
                    })
                    .into_any_element(),
            ),
        };

        let row =
            h_flex()
                .h(px(56.))
                .flex_none()
                .px(px(16.))
                .gap(px(16.))
                .items_center()
                .border_b_1()
                .border_color(p.border)
                .bg(p.ground)
                .child(wordmark)
                .when(studio, |this| {
                    this.child(window.use_keyed_state("header-collections", cx, |_, cx| {
                        scene_collection::SceneCollectionSlot::new(cx)
                    }))
                })
                .children(self.slots.before)
                .when(!studio, |this| {
                    this.child(div().min_w_0().truncate().text_color(p.text_2).child(label))
                })
                .child(div().flex_1())
                .children(status)
                .when(studio, |this| {
                    this.child(window.use_keyed_state("header-tipgg", cx, |_, cx| {
                        tipgg_chip::TipGGChip::new(cx)
                    }))
                })
                .children(self.slots.after)
                .children(action);
        v_flex()
            .flex_none()
            .w_full()
            .min_w_0()
            .child(row)
            .child(notices)
    }
}

use gpui::prelude::FluentBuilder as _;

#[cfg(test)]
mod tests {
    use gpui::{AppContext as _, Entity, Modifiers, TestAppContext, VisualTestContext};
    use streamgg_engine::OutputState;

    use super::scene_collection::SceneCollectionSlot;
    use crate::app::{Route, Router};
    use crate::components::testing::{start, window};
    use crate::screens::go_live::{self, Session, Span};
    use crate::services::engine::EngineService;
    use crate::services::settings::SectionSettings;
    use crate::state::EngineState;

    fn route(cx: &mut VisualTestContext) -> Route {
        cx.read(|cx| Router::global(cx).read(cx).main_route())
    }

    fn set_outputs(cx: &mut VisualTestContext, stream: OutputState, recording: OutputState) {
        cx.update(|_, cx| {
            let outputs = EngineState::global(cx).outputs.clone();
            outputs.update(cx, |mirror, cx| {
                mirror.outputs.stream = stream;
                mirror.outputs.recording = recording;
                cx.notify();
            });
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    fn output_notices_sit_in_a_full_width_strip_under_the_header(cx: &mut TestAppContext) {
        let dir = start(cx, "header-notices");
        let (_shell, cx) = window(cx, Route::HOME);
        cx.update(|_, cx| {
            let outputs = EngineState::global(cx).outputs.clone();
            outputs.update(cx, |mirror, cx| {
                mirror.report.notices = vec![streamgg_engine::OutputNotice::RecordingFailed {
                    reason: streamgg_engine::OutputFailure::NoSpace,
                }];
                cx.notify();
            });
        });
        cx.run_until_parked();
        let notices = cx.debug_bounds("output-notices").expect("notices");
        assert!(
            f32::from(notices.size.width) > 400.,
            "not squeezed into 320px"
        );
        assert!(f32::from(notices.origin.y) >= 56., "below the header row");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn offers_go_live_while_off_air(cx: &mut TestAppContext) {
        let dir = start(cx, "header-off-air");
        let (_shell, cx) = window(cx, Route::HOME);
        assert!(cx.debug_bounds("header-action").is_some());
        assert!(cx.debug_bounds("clock").is_none(), "no clock off air");
        assert!(cx.debug_bounds("status-badge").is_some());
        assert!(
            cx.debug_bounds("scene-collections").is_some(),
            "the studio header has the collection menu"
        );
        assert!(
            cx.debug_bounds("tipgg-chip").is_some(),
            "and the TipGG chip"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn shows_only_the_viewers_while_live_and_leaves_the_rest_to_the_status_bar(
        cx: &mut TestAppContext,
    ) {
        let dir = start(cx, "header-live");
        let (_shell, cx) = window(cx, Route::HOME);
        set_outputs(cx, OutputState::Active, OutputState::Idle);
        assert!(cx.debug_bounds("status-badge").is_some());
        assert!(
            cx.debug_bounds("no-data").is_some(),
            "viewers are not known yet: a dash"
        );
        assert!(
            cx.debug_bounds("clock").is_none(),
            "the clock is in the status bar"
        );
        let session = cx.update(|_, cx| Session::global(cx));
        let ticking: Span = session.read_with(cx, |session, _| session.stream);
        assert!(
            ticking.started_at.is_some(),
            "the session saw the stream start"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn asks_before_ending_and_keeps_the_stream_on_air_when_the_engine_cannot_stop_it(
        cx: &mut TestAppContext,
    ) {
        let dir = start(cx, "header-end");
        let (_shell, cx) = window(cx, Route::HOME);
        set_outputs(cx, OutputState::Active, OutputState::Idle);
        let end = cx.debug_bounds("header-action").unwrap();
        cx.simulate_click(end.center(), Modifiers::none());
        assert!(cx.debug_bounds("confirm-ok").is_some(), "it asks first");
        assert!(cx.debug_bounds("header-error").is_none());
        let ok = cx.debug_bounds("confirm-ok").unwrap();
        cx.simulate_click(ok.center(), Modifiers::none());
        // No media backend here: the engine says no, and the header says why.
        assert!(cx.debug_bounds("header-error").is_some());
        let dismiss = cx.debug_bounds("header-error-dismiss").unwrap();
        cx.simulate_click(dismiss.center(), Modifiers::none());
        assert!(cx.debug_bounds("header-error").is_none(), "dismissed");
        assert_eq!(
            route(cx),
            Route::HOME,
            "the recap opens only once the stream ended"
        );
        let live = cx.read(|cx| EngineState::global(cx).outputs.read(cx).outputs.stream);
        assert_eq!(live, OutputState::Active);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn while_the_stream_delay_is_still_sent_after_a_stop_offers_stop_now_and_counts_down(
        cx: &mut TestAppContext,
    ) {
        let dir = start(cx, "header-finishing");
        let (_shell, cx) = window(cx, Route::HOME);
        let finishing = |cx: &mut VisualTestContext, seconds| {
            cx.update(|_, cx| {
                let outputs = EngineState::global(cx).outputs.clone();
                outputs.update(cx, |mirror, cx| {
                    mirror.outputs.stream = OutputState::Stopping;
                    mirror.outputs.stream_finishing_seconds = seconds;
                    cx.notify();
                });
            });
            cx.run_until_parked();
        };
        finishing(cx, 12);
        let (badge, ..) = cx.update(|_, cx| {
            let outputs = EngineState::global(cx).outputs.read(cx).outputs;
            super::status_readouts::stream_badge(outputs, 0, cx)
        });
        assert_eq!(badge.as_ref(), "ENDING · 12 S LEFT", "counts down");
        assert!(cx.debug_bounds("header-action").is_none());
        let stop_now = cx.debug_bounds("header-stop-now").expect("Stop now");
        cx.simulate_click(stop_now.center(), Modifiers::none());
        assert!(
            cx.debug_bounds("confirm-ok").is_none(),
            "it does not ask again"
        );
        // No media backend here: the engine says no, and the header says why.
        assert!(cx.debug_bounds("header-error").is_some());

        // Quitting meanwhile asks, as while live.
        let ready = cx.update(crate::app::router::request_quit);
        cx.run_until_parked();
        assert!(!ready);
        assert!(cx.debug_bounds("confirm-ok").is_some());
        cx.simulate_keystrokes("escape");

        // Without a delay a stopping stream has nothing to drop: the disabled End stream again.
        finishing(cx, 0);
        assert!(cx.debug_bounds("header-stop-now").is_none());
        assert!(cx.debug_bounds("header-action").is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn ends_without_asking_when_the_setting_is_off(cx: &mut TestAppContext) {
        let dir = start(cx, "header-end-no-ask");
        cx.update(|cx| {
            let store = crate::services::handle::AppHandle::global(cx)
                .state::<crate::services::db::Store>();
            let mut general = store.settings().unwrap().general;
            general.confirm_end_stream = false;
            store
                .update_settings(SectionSettings::General(general))
                .unwrap();
        });
        let (_shell, cx) = window(cx, Route::HOME);
        set_outputs(cx, OutputState::Active, OutputState::Idle);
        let end = cx.debug_bounds("header-action").unwrap();
        cx.simulate_click(end.center(), Modifiers::none());
        assert!(cx.debug_bounds("confirm-ok").is_none());
        assert!(
            cx.debug_bounds("header-error").is_some(),
            "straight to the engine's answer"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn offers_stop_recording_next_to_go_live_while_only_a_recording_runs(cx: &mut TestAppContext) {
        let dir = start(cx, "header-recording");
        let (_shell, cx) = window(cx, Route::HOME);
        set_outputs(cx, OutputState::Idle, OutputState::Active);
        assert!(cx.debug_bounds("header-action").is_some(), "Stop recording");
        let go = cx
            .debug_bounds("header-go-live")
            .expect("the stream can still start");
        cx.simulate_click(go.center(), Modifiers::none());
        assert_eq!(route(cx), Route::GoLive(go_live::Page::Setup));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn pauses_and_resumes_a_running_recording_from_the_header(cx: &mut TestAppContext) {
        let dir = start(cx, "header-pause");
        let (_shell, cx) = window(cx, Route::HOME);
        assert!(cx.debug_bounds("header-pause-recording").is_none());
        set_outputs(cx, OutputState::Active, OutputState::Starting);
        assert!(
            cx.debug_bounds("header-pause-recording").is_none(),
            "only a recording that runs pauses"
        );
        set_outputs(cx, OutputState::Active, OutputState::Active);
        let pause = cx
            .debug_bounds("header-pause-recording")
            .expect("next to End stream too");
        cx.simulate_click(pause.center(), Modifiers::none());
        cx.run_until_parked();
        // The engine of the tests records nothing: it says so, and nothing is paused.
        assert!(cx.debug_bounds("header-error").is_some());
        let paused = |cx: &mut VisualTestContext| {
            cx.read(|cx| {
                EngineState::global(cx)
                    .outputs
                    .read(cx)
                    .outputs
                    .recording_paused
            })
        };
        assert!(!paused(cx));
        // A paused recording (the engine says so) is resumed by the same button.
        cx.update(|_, cx| {
            let outputs = EngineState::global(cx).outputs.clone();
            outputs.update(cx, |mirror, cx| {
                mirror.outputs.recording_paused = true;
                cx.notify();
            });
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("header-pause-recording").is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn switches_collections_through_the_engine_and_asks_first_on_air(cx: &mut TestAppContext) {
        let dir = start(cx, "header-collections");
        let (_shell, cx) = window(cx, Route::HOME);
        let first = cx.read(|cx| {
            EngineState::global(cx)
                .scenes
                .read(cx)
                .collections
                .active
                .clone()
        });
        cx.update(|_, cx| {
            EngineService::global(cx)
                .with(|engine| engine.create_collection("Chill", "Chill scene").map(drop))
                .unwrap();
        });
        cx.run_until_parked();
        let active = |cx: &mut VisualTestContext| {
            cx.read(|cx| {
                EngineState::global(cx)
                    .scenes
                    .read(cx)
                    .collections
                    .active
                    .clone()
            })
        };
        let chill = active(cx);
        assert_ne!(chill, first);
        let slot: Entity<SceneCollectionSlot> = cx.update(|_, cx| cx.new(SceneCollectionSlot::new));

        // Off air a switch goes straight to the engine.
        slot.update_in(cx, |slot, window, cx| {
            slot.choose(first.clone(), "First".into(), window, cx)
        });
        cx.run_until_parked();
        assert_eq!(active(cx), first);
        assert!(cx.debug_bounds("confirm-ok").is_none());

        // On air it asks, and only a confirmation switches.
        set_outputs(cx, OutputState::Active, OutputState::Idle);
        slot.update_in(cx, |slot, window, cx| {
            slot.choose(chill.clone(), "Chill".into(), window, cx)
        });
        assert!(cx.debug_bounds("confirm-ok").is_some());
        let cancel = cx.debug_bounds("confirm-cancel").unwrap();
        cx.simulate_click(cancel.center(), Modifiers::none());
        cx.run_until_parked();
        assert_eq!(active(cx), first, "cancel keeps the collection");
        slot.update_in(cx, |slot, window, cx| {
            slot.choose(chill.clone(), "Chill".into(), window, cx)
        });
        let ok = cx.debug_bounds("confirm-ok").unwrap();
        cx.simulate_click(ok.center(), Modifiers::none());
        cx.run_until_parked();
        assert_eq!(active(cx), chill);

        // A new scene takes a name the engine accepts.
        let before = cx.read(|cx| EngineState::global(cx).scenes.read(cx).scenes.len());
        slot.update(cx, |slot, cx| slot.new_scene(cx));
        cx.run_until_parked();
        slot.update(cx, |slot, cx| slot.new_scene(cx));
        cx.run_until_parked();
        let after = cx.read(|cx| EngineState::global(cx).scenes.read(cx).scenes.len());
        assert_eq!(after, before + 2);
        let _ = std::fs::remove_dir_all(dir);
    }
}
