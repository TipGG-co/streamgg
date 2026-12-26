//! Go live setup (SGG-STUDIO-003). Checks that a destination with a stream key
//! exists, then asks the engine to start. Whatever the engine answers is shown: nothing here
//! pretends a stream started.

use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, InteractiveElement, IntoElement,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Task,
    Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::checkbox::Checkbox;
use gpui_component::{Disableable as _, h_flex, v_flex};
use streamgg_engine::CanvasKind;

use super::broadcast::BroadcastCard;
use super::outputs::{Output, start_output};
use super::session::is_running;
use crate::app::{Route, navigate};
use crate::components::confirm::{self, Confirm};
use crate::components::error_text::{error_text, media_cause};
use crate::components::settings_mirror::SettingsMirror;
use crate::components::states::{empty, error_state, loading};
use crate::components::tipgg::{TipggSession, run_async};
use crate::i18n::{t, t_args};
use crate::screens::{settings, studio};
use crate::services::engine::EngineService;
use crate::services::error::ServiceError;
use crate::services::handle::{AppHandle, ServiceEvents};
use crate::services::platforms::broadcast::{
    self, BroadcastChanged, BroadcastFailure, Broadcasts, Choice, LiveBroadcast,
};
use crate::services::settings::{
    self as saved_settings, StreamDestination, StreamService, TipLinkSchedule, VideoEncoder,
};
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, Palette};

/// Why a stream cannot start with what Settings › Stream holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    NoDestination,
    NoKey,
}

/// At least one destination that is on, and at least one output with a stream key: the others are
/// skipped (the page lists them under Start).
pub fn problem(destinations: &[StreamDestination]) -> Option<Problem> {
    let mut on = destinations.iter().filter(|d| d.enabled).peekable();
    if on.peek().is_none() {
        Some(Problem::NoDestination)
    } else if on.flat_map(|d| d.outputs()).all(|(_, key)| key.is_none()) {
        Some(Problem::NoKey)
    } else {
        None
    }
}

pub fn service_key(service: StreamService) -> &'static str {
    match service {
        StreamService::Youtube => "youtube",
        StreamService::Twitch => "twitch",
        StreamService::Tiktok => "tiktok",
        StreamService::Facebook => "facebook",
        StreamService::Kick => "kick",
        StreamService::Restream => "restream",
        StreamService::CustomRtmp => "customRtmp",
    }
}

fn service_name(cx: &App, service: StreamService) -> SharedString {
    let key = service_key(service);
    t(cx, &format!("settings.stream.destinations.services.{key}"))
}

fn encoder_key(encoder: VideoEncoder) -> &'static str {
    match encoder {
        VideoEncoder::HardwareH264 => "hardwareH264",
        VideoEncoder::HardwareHevc => "hardwareHevc",
        VideoEncoder::HardwareAv1 => "hardwareAv1",
        VideoEncoder::X264 => "x264",
    }
}

fn tip_link_key(schedule: TipLinkSchedule) -> &'static str {
    match schedule {
        TipLinkSchedule::Every15Minutes => "every15Minutes",
        TipLinkSchedule::Every30Minutes => "every30Minutes",
        TipLinkSchedule::OnGoLive => "onGoLive",
        TipLinkSchedule::Never => "never",
    }
}

enum Failure {
    Problem(Problem),
    Error(Output, ServiceError),
    /// The YouTube broadcast could not be made, so the stream did not start.
    Broadcast(BroadcastFailure),
}

pub struct SetupView {
    settings: Entity<SettingsMirror>,
    tipgg: Entity<TipggSession>,
    failure: Option<Failure>,
    /// Why a destination's switch or canvas could not be saved.
    choice_error: Option<SharedString>,
    /// Seconds left before the stream starts (Settings › General › Countdown before going live);
    /// `None` when not counting.
    remaining: Option<u32>,
    countdown_from: u32,
    countdown: Option<Task<()>>,
    broadcast: Entity<BroadcastCard>,
    /// The YouTube broadcast is being made; the stream starts when it is.
    preparing: Option<Task<()>>,
    /// The running stream's YouTube broadcast.
    live: Option<LiveBroadcast>,
    _subscriptions: Vec<Subscription>,
}

impl SetupView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let settings = SettingsMirror::global(cx);
        let tipgg = TipggSession::global(cx);
        let state = EngineState::global(cx);
        let (scenes, outputs) = (state.scenes.clone(), state.outputs.clone());
        let app = AppHandle::try_global(cx).cloned();
        let live = app
            .as_ref()
            .and_then(|app| app.try_state::<Broadcasts>())
            .and_then(|broadcasts| broadcasts.current());
        let followed = app.map(|app| {
            let events = app.events().clone();
            cx.subscribe(
                &events,
                |this, _: Entity<ServiceEvents>, event: &BroadcastChanged, cx| {
                    this.live = event.0.clone();
                    cx.notify();
                },
            )
        });
        let mut subscriptions: Vec<Subscription> = followed.into_iter().collect();
        subscriptions.extend([
            cx.observe(&settings, |_, _, cx| cx.notify()),
            cx.observe(&tipgg, |_, _, cx| cx.notify()),
            cx.observe(&scenes, |_, _, cx| cx.notify()),
            cx.observe(&outputs, |this, outputs, cx| {
                // A stream started another way (a hotkey, a deck key) ends the countdown: its
                // button is disabled now, so it could neither be cancelled nor start anything.
                if is_running(outputs.read(cx).outputs.stream) {
                    this.stop_countdown();
                }
                cx.notify();
            }),
        ]);
        Self {
            _subscriptions: subscriptions,
            broadcast: cx.new(BroadcastCard::new),
            preparing: None,
            live,
            settings,
            tipgg,
            failure: None,
            choice_error: None,
            remaining: None,
            countdown_from: 0,
            countdown: None,
        }
    }

    /// Saves a destination's switch and canvases, and turns the vertical canvas on when it is needed.
    fn choose(
        &mut self,
        id: u32,
        enabled: bool,
        horizontal: bool,
        vertical: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(app) = AppHandle::try_global(cx).cloned() else {
            return;
        };
        let saved = saved_settings::set_destination_output(&app, id, enabled, horizontal, vertical)
            .and_then(|saved| {
                if saved.enabled && saved.vertical {
                    EngineService::global(cx).with(|engine| {
                        engine.set_vertical_canvas(true);
                        Ok(())
                    })?;
                }
                Ok(())
            });
        self.failure = None;
        self.choice_error = saved.err().map(|error| error_text(cx, &error).into());
        cx.notify();
    }

    /// One destination: its mark, name, status and switch, then the canvases it takes.
    fn destination_card(
        &self,
        destination: &StreamDestination,
        locked: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = *Palette::global(cx);
        let StreamDestination {
            id,
            enabled,
            horizontal,
            vertical,
            ..
        } = *destination;
        let name = service_name(cx, destination.service);
        let ready = destination.outputs().iter().any(|(_, key)| key.is_some());
        let (status, colour) = match (enabled, ready) {
            (false, _) => ("goLive.setup.off", p.text_2),
            (true, true) => ("goLive.setup.ready", p.accent),
            (true, false) => ("goLive.setup.noKey", p.pending),
        };
        let canvas = |key: &'static str, on: bool, other: bool, cx: &mut Context<Self>| {
            let label = t(cx, &format!("goLive.setup.{key}"));
            div()
                .debug_selector(move || format!("output-{key}-{id}"))
                .child(
                    Checkbox::new(SharedString::from(format!("output-{key}-{id}")))
                        .checked(on)
                        .accessibility_label(format!("{name}: {label}"))
                        .label(label)
                        .h(px(CONTROL_HEIGHT))
                        .items_center()
                        // The last canvas of a destination cannot be cleared: its switch turns it off.
                        .disabled(locked || !enabled || (on && !other))
                        .on_click(cx.listener(move |this, on: &bool, _, cx| {
                            let (horizontal, vertical) = match key {
                                "horizontal" => (*on, vertical),
                                _ => (horizontal, *on),
                            };
                            this.choose(id, enabled, horizontal, vertical, cx);
                        })),
                )
        };
        let canvases = [
            canvas("horizontal", horizontal, vertical, cx),
            canvas("vertical", vertical, horizontal, cx),
        ];
        let toggle = cx.entity();
        v_flex()
            .id(("destination", id))
            .debug_selector(move || format!("destination-{id}"))
            .p(px(16.))
            .gap(px(8.))
            .border_1()
            .border_color(p.border)
            .child(
                h_flex()
                    .gap(px(12.))
                    .items_center()
                    .child(crate::components::platform_mark(
                        settings::service_tag(destination.service),
                        44.,
                        cx,
                    ))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w(px(0.))
                            .child(
                                div()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(name.clone()),
                            )
                            // The server address is saved text: shown as is.
                            .when(!destination.server_url.is_empty(), |this| {
                                this.child(
                                    div()
                                        .truncate()
                                        .text_size(px(12.))
                                        .text_color(p.text_2)
                                        .child(destination.server_url.clone()),
                                )
                            })
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(colour)
                                    .child(t(cx, status)),
                            ),
                    )
                    .child(settings::ui::switch(
                        format!("destination-{id}"),
                        enabled,
                        locked,
                        t_args(cx, "goLive.setup.streamTo", &[("name", &name)]),
                        move |on, _, cx| {
                            toggle.update(cx, |this, cx| {
                                this.choose(id, on, horizontal, vertical, cx)
                            })
                        },
                    )),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x(px(16.))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.text_2)
                            .child(t(cx, "goLive.setup.output")),
                    )
                    .children(canvases),
            )
            .when(enabled && destination.needs_vertical_key(), |this| {
                let text = match destination.service {
                    StreamService::Youtube => "goLive.setup.verticalKey.youtube",
                    StreamService::Twitch => "goLive.setup.verticalKey.twitch",
                    _ => "goLive.setup.verticalKey.other",
                };
                this.child(
                    v_flex()
                        .debug_selector(move || format!("vertical-key-needed-{id}"))
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(p.pending)
                                .child(t(cx, text)),
                        )
                        .child(
                            div().child(
                                Button::new(("add-vertical-key", id))
                                    .label(t(cx, "goLive.setup.failure.openStream"))
                                    .h(px(CONTROL_HEIGHT))
                                    .debug_selector(move || format!("add-vertical-key-{id}"))
                                    .on_click(|_, _, cx| {
                                        navigate(Route::Settings(settings::Page::Stream), cx)
                                    }),
                            ),
                        ),
                )
            })
            .into_any_element()
    }

    fn stop_countdown(&mut self) {
        self.remaining = None;
        self.countdown = None;
    }

    /// Starts the output. A stream with a YouTube broadcast to make waits for it: the broadcast
    /// has to be bound to the stream before any video arrives.
    fn attempt(&mut self, what: Output, cx: &mut Context<Self>) {
        self.failure = None;
        let choice = self.broadcast.read(cx).choice();
        match AppHandle::try_global(cx).cloned() {
            Some(app) if what == Output::Stream && broadcast::managed(&app, &choice) => {
                self.prepare(app, choice, cx);
            }
            _ => self.start_now(what, cx),
        }
        cx.notify();
    }

    fn prepare(&mut self, app: AppHandle, choice: Choice, cx: &mut Context<Self>) {
        let answer = run_async(async move { broadcast::prepare(&app, choice).await });
        self.preparing = Some(cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| {
                this.preparing = None;
                match answer {
                    Ok(Ok(())) => this.start_now(Output::Stream, cx),
                    Ok(Err(failure)) => this.failure = Some(Failure::Broadcast(failure)),
                    Err(_) => this.failure = Some(Failure::Broadcast(BroadcastFailure::Failed)),
                }
                cx.notify();
            });
        }));
    }

    fn start_now(&mut self, what: Output, cx: &mut Context<Self>) {
        match start_output(what, cx) {
            Ok(()) => navigate(
                match what {
                    Output::Stream => Route::Studio(studio::Page::Live),
                    Output::Recording => Route::HOME,
                },
                cx,
            ),
            Err(error) => {
                if what == Output::Stream
                    && let Some(app) = AppHandle::try_global(cx)
                {
                    // No stream follows the broadcast that was just made.
                    broadcast::abandon(app);
                }
                self.failure = Some(Failure::Error(what, error));
            }
        }
        cx.notify();
    }

    fn go_live(&mut self, seconds: u32, cx: &mut Context<Self>) {
        if seconds == 0 {
            return self.attempt(Output::Stream, cx);
        }
        self.countdown_from = seconds;
        self.remaining = Some(seconds);
        self.countdown = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let Ok(done) = this.update(cx, |this, cx| {
                    let left = this.remaining.unwrap_or(1).saturating_sub(1);
                    this.remaining = (left > 0).then_some(left);
                    if left == 0 {
                        this.countdown = None;
                        this.attempt(Output::Stream, cx);
                    }
                    cx.notify();
                    left == 0
                }) else {
                    return;
                };
                if done {
                    return;
                }
            }
        }));
        cx.notify();
    }

    /// The Start button: cancels a countdown, refuses with a reason, asks first or goes.
    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.remaining.is_some() {
            self.stop_countdown();
            return cx.notify();
        }
        if self.preparing.is_some() {
            return;
        }
        let settings = self.settings.read(cx);
        let (Some(values), Some(destinations)) = (&settings.settings, &settings.destinations)
        else {
            return;
        };
        if let Some(problem) = problem(destinations) {
            self.failure = Some(Failure::Problem(problem));
            return cx.notify();
        }
        let seconds = u32::from(values.general.go_live_countdown_seconds);
        if values.general.confirm_go_live {
            let this = cx.entity();
            let spec = Confirm {
                title: t(cx, "goLive.setup.confirmTitle"),
                body: t(cx, "goLive.setup.confirmBody"),
                confirm: t(cx, "goLive.setup.start"),
                cancel: t(cx, "goLive.setup.cancel"),
                destructive: false,
            };
            confirm::open(window, cx, spec, move |_, cx| {
                this.update(cx, |this, cx| this.go_live(seconds, cx))
            });
        } else {
            self.go_live(seconds, cx);
        }
    }

    fn failure_view(&self, cx: &App) -> Option<AnyElement> {
        let failure = self.failure.as_ref()?;
        let fix = Button::new("open-stream-settings")
            .label(t(cx, "goLive.setup.failure.openStream"))
            .h(px(CONTROL_HEIGHT))
            .debug_selector(|| "open-stream-settings".into())
            .on_click(|_, _, cx| navigate(Route::Settings(settings::Page::Stream), cx))
            .into_any_element();
        Some(match failure {
            Failure::Broadcast(failure) => {
                let key = match failure {
                    BroadcastFailure::NotLinked => "notLinked",
                    BroadcastFailure::Relink => "relink",
                    BroadcastFailure::LiveStreamingNotEnabled => "liveStreamingNotEnabled",
                    BroadcastFailure::Limited => "limited",
                    BroadcastFailure::Rejected => "rejected",
                    BroadcastFailure::Thumbnail => "thumbnail",
                    BroadcastFailure::Failed => "failed",
                };
                let relink = matches!(
                    failure,
                    BroadcastFailure::NotLinked | BroadcastFailure::Relink
                )
                .then(|| {
                    Button::new("open-tipgg")
                        .label(t(cx, "goLive.broadcast.failure.openTipgg"))
                        .h(px(CONTROL_HEIGHT))
                        .debug_selector(|| "open-tipgg".into())
                        .on_click(|_, _, cx| {
                            let _ = crate::services::platforms::open_tipgg(AppHandle::global(cx));
                        })
                        .into_any_element()
                });
                error_state(
                    cx,
                    t(cx, "goLive.broadcast.failure.title"),
                    t(cx, &format!("goLive.broadcast.failure.{key}")),
                    relink,
                )
                .into_any_element()
            }
            // There are destinations, and all of them are off: their switches are on this page.
            Failure::Problem(Problem::NoDestination)
                if (self.settings.read(cx).destinations.as_ref())
                    .is_some_and(|destinations| !destinations.is_empty()) =>
            {
                error_state(
                    cx,
                    t(cx, "goLive.setup.failure.allOffTitle"),
                    t(cx, "goLive.setup.failure.allOffBody"),
                    None,
                )
                .into_any_element()
            }
            Failure::Problem(Problem::NoDestination) => error_state(
                cx,
                t(cx, "goLive.setup.failure.noDestinationTitle"),
                t(cx, "goLive.setup.failure.noDestinationBody"),
                Some(fix),
            )
            .into_any_element(),
            Failure::Problem(Problem::NoKey) => error_state(
                cx,
                t(cx, "goLive.setup.failure.noKeyTitle"),
                t(cx, "goLive.setup.failure.noKeyBody"),
                Some(fix),
            )
            .into_any_element(),
            Failure::Error(what, error) => {
                let what = if *what == Output::Recording {
                    "recording"
                } else {
                    "stream"
                };
                match error {
                    ServiceError::MediaBackendUnavailable { reason } => error_state(
                        cx,
                        t_args(cx, "goLive.setup.failure.backendTitle", &[("what", &what)]),
                        format!(
                            "{} {}",
                            t(cx, "goLive.setup.failure.backendBody"),
                            media_cause(cx, *reason)
                        ),
                        None,
                    )
                    .into_any_element(),
                    other => error_state(
                        cx,
                        t_args(cx, "goLive.setup.failure.failedTitle", &[("what", &what)]),
                        error_text(cx, other),
                        None,
                    )
                    .into_any_element(),
                }
            }
        })
    }
}

impl Render for SetupView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let mirror = self.settings.read(cx);
        let (Some(values), Some(destinations)) =
            (mirror.settings.clone(), mirror.destinations.clone())
        else {
            return div()
                .id("go-live")
                .debug_selector(|| "go-live".into())
                .child(loading(cx, t(cx, "goLive.setup.loading")))
                .into_any_element();
        };
        let state = EngineState::global(cx);
        let outputs = state.outputs.read(cx).outputs;
        let program = {
            let scenes = state.scenes.read(cx);
            scenes
                .scenes
                .iter()
                .find(|scene| scene.id == scenes.studio.program_scene)
                .map(|scene| scene.name.clone())
        };
        let streaming = is_running(outputs.stream);
        let running = streaming || is_running(outputs.recording);
        // Preparing the YouTube broadcast, or between "Start" and the first answer of the engine.
        let busy =
            self.preparing.is_some() || outputs.stream == streamgg_engine::OutputState::Starting;
        // What the outputs encode: the output size, never above the canvas.
        let encoded = settings::encoded_size(&values.video, cx);
        let summary = [
            t_args(
                cx,
                "goLive.setup.sceneLine",
                &[("scene", &program.unwrap_or_else(|| "—".into()))],
            ),
            format!("{}p{}", encoded.height, values.video.fps).into(),
            t_args(
                cx,
                "goLive.setup.kbps",
                &[("value", &values.output.video_bitrate_kbps)],
            ),
            t(
                cx,
                &format!(
                    "goLive.setup.encoders.{}",
                    encoder_key(values.output.video_encoder)
                ),
            ),
        ]
        .join(" · ");
        // Each output of the destinations that are on; the canvas is named where one takes the vertical canvas.
        let (mut going, mut skipped) = (Vec::new(), Vec::new());
        for destination in &destinations {
            for (canvas, key) in destination.outputs() {
                let mut name = service_name(cx, destination.service).to_string();
                if destination.vertical {
                    let canvas = match canvas {
                        CanvasKind::Horizontal => "goLive.setup.horizontal",
                        CanvasKind::Vertical => "goLive.setup.vertical",
                    };
                    name = format!("{name} · {}", t(cx, canvas));
                }
                match key {
                    Some(_) => going.push(name),
                    None => skipped.push(name),
                }
            }
        }
        let handle = self.tipgg.read(cx).handle().map(str::to_owned);
        let signed_in =
            self.tipgg.read(cx).state() == crate::components::tipgg::SessionState::SignedIn;
        let start_label: SharedString = match self.remaining {
            None if busy => t(cx, "goLive.broadcast.preparing"),
            None => t(cx, "goLive.setup.start"),
            Some(seconds) => t_args(cx, "goLive.setup.countdown", &[("seconds", &seconds)]),
        };
        let destination_rows = if destinations.is_empty() {
            empty(
                cx,
                t(cx, "goLive.setup.noDestinationTitle"),
                t(cx, "goLive.setup.noDestinationBody"),
                Some(
                    Button::new("add-destination")
                        .label(t(cx, "goLive.setup.addDestination"))
                        .h(px(CONTROL_HEIGHT))
                        .on_click(|_, _, cx| navigate(Route::Settings(settings::Page::Stream), cx))
                        .into_any_element(),
                ),
            )
            .into_any_element()
        } else {
            let locked = streaming || busy;
            v_flex()
                .p(px(16.))
                .gap(px(12.))
                .children(
                    destinations
                        .iter()
                        .map(|destination| self.destination_card(destination, locked, cx)),
                )
                .when(locked, |this| {
                    this.child(settings::ui::note(t(cx, "goLive.setup.outputsLocked"), cx))
                })
                .children(self.choice_error.clone().map(|error| {
                    div()
                        .debug_selector(|| "destination-error".into())
                        .child(settings::ui::alert(error, cx))
                }))
                .child(
                    Button::new("manage-destinations")
                        .ghost()
                        .label(t(cx, "goLive.setup.manageDestinations"))
                        .h(px(CONTROL_HEIGHT))
                        .on_click(|_, _, cx| navigate(Route::Settings(settings::Page::Stream), cx)),
                )
                .into_any_element()
        };
        let facts = [
            (
                t(cx, "goLive.setup.recording"),
                t(
                    cx,
                    if values.general.record_every_stream {
                        "goLive.setup.recordingOn"
                    } else {
                        "goLive.setup.recordingOff"
                    },
                ),
            ),
            (
                t(cx, "goLive.setup.tipLink"),
                t(
                    cx,
                    &format!(
                        "goLive.setup.tipLinks.{}",
                        tip_link_key(values.stream.post_tip_link)
                    ),
                ),
            ),
        ];
        let failure = self.failure_view(&*cx);
        v_flex()
            .id("go-live")
            .debug_selector(|| "go-live".into())
            .size_full()
            .overflow_y_scroll()
            .mx_auto()
            .max_w(px(1180.))
            .px(px(24.))
            .pt(px(32.))
            .pb(px(40.))
            .gap(px(20.))
            .child(
                h_flex()
                    .justify_between()
                    .items_end()
                    .flex_wrap()
                    .gap_x(px(16.))
                    .child(
                        div()
                            .text_size(px(30.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(t(cx, "goLive.setup.title")),
                    )
                    .child(
                        div()
                            .id("go-live-summary")
                            .debug_selector(|| "go-live-summary".into())
                            .min_w(px(0.))
                            .text_size(px(12.))
                            .text_color(p.text_2)
                            .child(summary),
                    ),
            )
            .when(streaming, |this| {
                this.child(
                    h_flex()
                        .id("already-live")
                        .debug_selector(|| "already-live".into())
                        .gap(px(12.))
                        .p(px(12.))
                        .border_1()
                        .border_color(p.border_strong)
                        .items_center()
                        .child(t(cx, "goLive.setup.alreadyLive"))
                        // The broadcast's title is untrusted text from YouTube.
                        .children(self.live.as_ref().map(|live| {
                            div()
                                .id("live-broadcast")
                                .debug_selector(|| "live-broadcast".into())
                                .text_size(px(12.))
                                .text_color(p.text_2)
                                .child(if live.thumbnail_failed {
                                    format!(
                                        "YouTube: {} · {}",
                                        live.title,
                                        t(cx, "goLive.broadcast.thumbnailFailed")
                                    )
                                } else {
                                    format!("YouTube: {}", live.title)
                                })
                        }))
                        .child(
                            Button::new("open-live")
                                .ghost()
                                .label(t(cx, "goLive.setup.openLive"))
                                .on_click(|_, _, cx| {
                                    navigate(Route::Studio(studio::Page::Live), cx)
                                }),
                        ),
                )
            })
            .when(running && !streaming, |this| {
                this.child(
                    div()
                        .id("already-recording")
                        .p(px(12.))
                        .border_1()
                        .border_color(p.border_strong)
                        .child(t(cx, "goLive.setup.alreadyRecording")),
                )
            })
            .child(
                h_flex()
                    .gap(px(20.))
                    .items_start()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w(px(0.))
                            .gap(px(20.))
                            .child(
                                v_flex()
                                    .border_1()
                                    .border_color(p.border)
                                    .bg(p.surface)
                                    .child(
                                        div()
                                            .p(px(16.))
                                            .border_b_1()
                                            .border_color(p.border)
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .child(t(cx, "goLive.setup.destinations")),
                                    )
                                    .child(destination_rows),
                            )
                            .child(self.broadcast.clone()),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            // Long lists of outputs wrap here instead of squeezing the cards away.
                            .min_w(px(0.))
                            .border_1()
                            .border_color(p.accent_border)
                            .bg(p.surface)
                            .child(
                                h_flex()
                                    .justify_between()
                                    .p(px(16.))
                                    .bg(p.accent_tint)
                                    .border_b_1()
                                    .border_color(p.accent_border)
                                    .child(format!("TipGG {}", t(cx, "goLive.setup.tipggOnStream")))
                                    // The handle is untrusted text from TipGG.
                                    .when_some(handle.filter(|_| signed_in), |this, handle| {
                                        this.child(
                                            div()
                                                .text_size(px(12.))
                                                .text_color(p.accent)
                                                .child(format!("@{handle}")),
                                        )
                                    }),
                            )
                            .children(facts.into_iter().map(|(label, value)| {
                                v_flex()
                                    .min_h(px(64.))
                                    .justify_center()
                                    .px(px(16.))
                                    .py(px(12.))
                                    .border_b_1()
                                    .border_color(p.border)
                                    .child(
                                        div().font_weight(gpui::FontWeight::SEMIBOLD).child(label),
                                    )
                                    .child(
                                        div().text_size(px(12.)).text_color(p.text_2).child(value),
                                    )
                            }))
                            .child(
                                v_flex()
                                    .gap(px(12.))
                                    .p(px(16.))
                                    .child(
                                        Button::new("start-stream")
                                            .primary()
                                            .label(start_label)
                                            .w_full()
                                            .h(px(CONTROL_HEIGHT))
                                            .disabled(streaming || busy)
                                            .debug_selector(|| "start-stream".into())
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.start(window, cx)
                                            })),
                                    )
                                    .when(busy, |this| {
                                        this.child(
                                            div()
                                                .id("stream-connecting")
                                                .debug_selector(|| "stream-connecting".into())
                                                .text_size(px(12.))
                                                .text_color(p.text_2)
                                                .child(t(cx, "goLive.setup.connecting")),
                                        )
                                    })
                                    .when(self.remaining.is_some(), |this| {
                                        // Announced once when the countdown starts, not every second.
                                        this.child(
                                            div()
                                                .id("countdown-status")
                                                .debug_selector(|| "countdown-status".into())
                                                .text_size(px(12.))
                                                .child(t_args(
                                                    cx,
                                                    "goLive.setup.countdownStarted",
                                                    &[("seconds", &self.countdown_from)],
                                                )),
                                        )
                                    })
                                    .when(!going.is_empty(), |this| {
                                        let mut text = t_args(
                                            cx,
                                            "goLive.setup.goingOn",
                                            &[("where", &going.join(", "))],
                                        )
                                        .to_string();
                                        if !skipped.is_empty() {
                                            text.push(' ');
                                            text.push_str(&t_args(
                                                cx,
                                                "goLive.setup.skipped",
                                                &[("where", &skipped.join(", "))],
                                            ));
                                        }
                                        this.child(
                                            div()
                                                .text_size(px(12.))
                                                .text_color(p.text_2)
                                                .child(text),
                                        )
                                    })
                                    .child(
                                        Button::new("record-only")
                                            .label(t(cx, "goLive.setup.recordOnly"))
                                            .w_full()
                                            .h(px(CONTROL_HEIGHT))
                                            .disabled(running || busy || self.remaining.is_some())
                                            .debug_selector(|| "record-only".into())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.attempt(Output::Recording, cx)
                                            })),
                                    )
                                    .when(running, |this| {
                                        this.child(
                                            div()
                                                .text_size(px(12.))
                                                .text_color(p.text_3)
                                                .child(t(cx, "goLive.setup.disabledLive")),
                                        )
                                    }),
                            ),
                    ),
            )
            .children(failure.map(|failure| {
                div()
                    .id("go-live-failure")
                    .debug_selector(|| "go-live-failure".into())
                    .child(failure)
            }))
            .into_any_element()
    }
}
