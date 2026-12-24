//! Header slot: the status badge and, while streaming, the viewers. The badge follows
//! the stream and recording output states (SGG-STUDIO-004), then the engine status. Viewers are
//! those of the stream's YouTube broadcast, "—" without one. The clock, bitrate and dropped frames
//! live in the status bar only.

use gpui::InteractiveElement as _;
use gpui::{
    App, Context, Entity, IntoElement, ParentElement, Render, SharedString, Styled, Subscription,
    Task, Window, div, px,
};
use gpui_component::h_flex;
use streamgg_engine::{OutputState, Outputs};

use crate::components::settings_mirror::SettingsMirror;
use crate::i18n::{t, t_args};
use crate::screens::go_live::{TICK, is_running};
use crate::services::engine_status::{EngineState as Status, EngineStatusStore};
use crate::services::handle::{AppHandle, ServiceEvents};
use crate::services::platforms::broadcast::{BroadcastChanged, Broadcasts};
use crate::state::EngineState;
use crate::theme::Palette;

pub struct StatusReadouts {
    settings: Entity<SettingsMirror>,
    /// Who is watching the stream's YouTube broadcast; `None` without a broadcast or a count.
    viewers: Option<u32>,
    /// Repaints once a second while an output runs, for the LIVE dot's pulse.
    ticker: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl StatusReadouts {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let settings = SettingsMirror::global(cx);
        let outputs = EngineState::global(cx).outputs.clone();
        let mut subscriptions = vec![
            cx.observe(&settings, |_, _, cx| cx.notify()),
            cx.observe(&outputs, |this, _, cx| {
                this.follow_outputs(cx);
                cx.notify();
            }),
        ];
        if let Some(app) = AppHandle::try_global(cx).cloned() {
            let events = app.events().clone();
            subscriptions.push(cx.subscribe(
                &events,
                |this, _: Entity<ServiceEvents>, event: &BroadcastChanged, cx| {
                    this.viewers = event.0.as_ref().and_then(|broadcast| broadcast.viewers);
                    cx.notify();
                },
            ));
        }
        let viewers = AppHandle::try_global(cx)
            .and_then(|app| app.try_state::<Broadcasts>())
            .and_then(|broadcasts| broadcasts.current())
            .and_then(|broadcast| broadcast.viewers);
        let mut readouts = Self {
            settings,
            viewers,
            ticker: None,
            _subscriptions: subscriptions,
        };
        readouts.follow_outputs(cx);
        readouts
    }

    /// The pulse ticks only while an output runs.
    fn follow_outputs(&mut self, cx: &mut Context<Self>) {
        let outputs = EngineState::global(cx).outputs.read(cx).outputs;
        let running = is_running(outputs.stream) || is_running(outputs.recording);
        if !running {
            self.ticker = None;
        } else if self.ticker.is_none() {
            self.ticker = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(TICK).await;
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        return;
                    }
                }
            }));
        }
    }
}

/// The LIVE dot's step: dim on odd seconds.
fn pulse_dim(now: std::time::SystemTime) -> bool {
    now.duration_since(std::time::UNIX_EPOCH)
        .is_ok_and(|since| since.as_secs() % 2 == 1)
}

/// The badge while the stream runs: its text, whether it is live and whether it warns. `delay` is
/// the stream delay in the settings.
pub(super) fn stream_badge(outputs: Outputs, delay: u8, cx: &App) -> (SharedString, bool, bool) {
    match outputs.stream {
        OutputState::Active => (t(cx, "common.header.live"), true, false),
        OutputState::Starting if delay > 0 => (
            t_args(cx, "common.header.stream.delayed", &[("count", &delay)]),
            false,
            false,
        ),
        OutputState::Reconnecting => (t(cx, "common.header.stream.reconnecting"), false, true),
        OutputState::Stopping if outputs.stream_finishing_seconds > 0 => (
            t_args(
                cx,
                "common.header.stream.finishing",
                &[("count", &outputs.stream_finishing_seconds)],
            ),
            false,
            false,
        ),
        OutputState::Stopping => (t(cx, "common.header.stream.stopping"), false, false),
        _ => (t(cx, "common.header.stream.starting"), false, false),
    }
}

impl Render for StatusReadouts {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let mirror = EngineState::global(cx).outputs.read(cx).clone();
        let outputs = mirror.outputs;
        let streaming = is_running(outputs.stream);
        let recording = !streaming && is_running(outputs.recording);
        let delay = self
            .settings
            .read(cx)
            .settings
            .as_ref()
            .map_or(0, |settings| settings.stream.delay_seconds);

        let (text, live, warn): (SharedString, bool, bool) = if streaming {
            stream_badge(outputs, delay, cx)
        } else if recording {
            (t(cx, "common.header.recording"), false, false)
        } else {
            // Until the engine status arrives the engine is, as far as the UI knows, starting.
            let state = AppHandle::try_global(cx)
                .and_then(|app| app.try_state::<EngineStatusStore>())
                .and_then(|store| store.get().ok())
                .map(|status| status.state)
                .unwrap_or(if mirror.media_backend {
                    Status::Ready
                } else {
                    Status::Unavailable
                });
            let key = match state {
                Status::Starting => "starting",
                Status::Ready => "ready",
                Status::Unavailable => "unavailable",
            };
            (
                t(cx, &format!("common.engine.{key}")),
                false,
                state == Status::Unavailable,
            )
        };
        let badge = div()
            .id("status-badge")
            .debug_selector(|| "status-badge".into())
            .flex()
            .items_center()
            .gap(px(8.))
            .px(px(8.))
            .py(px(4.))
            .text_size(px(12.));
        let badge = if live {
            // A 6px dot that pulses in steps, only with motion allowed. It steps on the
            // clock's own one-second repaint, so the pulse adds no frames while live.
            let dim = !cx.reduce_motion() && pulse_dim(std::time::SystemTime::now());
            badge.bg(p.live).text_color(p.on_accent).child(
                div()
                    .id("live-dot")
                    .debug_selector(|| "live-dot".into())
                    .size(px(6.))
                    .rounded_full()
                    .bg(p.on_accent)
                    .opacity(if dim { 0.5 } else { 1. }),
            )
        } else {
            badge
                .border_1()
                .border_color(if warn { p.pending } else { p.border_strong })
                .text_color(p.text_soft)
        };
        // A readout the engine has no number for yet: a dash.
        let unavailable = |label: SharedString| {
            div()
                .id("no-data")
                .child(format!("{label} —"))
                .debug_selector(|| "no-data".into())
        };
        let (streams, label) = (streaming, |key: &str| t(cx, key));
        h_flex()
            .gap(px(16.))
            .text_size(px(12.))
            .text_color(p.text_soft)
            .child(badge.child(text))
            .when(streams, |this| match self.viewers {
                Some(viewers) => this.child(
                    div()
                        .id("viewers")
                        .debug_selector(|| "viewers".into())
                        .child(format!("{} {viewers}", label("common.header.viewers"))),
                ),
                None => this.child(unavailable(label("common.header.viewers"))),
            })
    }
}

use gpui::prelude::FluentBuilder as _;

#[cfg(test)]
mod pulse_tests {
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn the_live_dot_dims_on_odd_seconds() {
        assert!(!super::pulse_dim(UNIX_EPOCH + Duration::from_secs(10)));
        assert!(super::pulse_dim(UNIX_EPOCH + Duration::from_millis(11_400)));
    }
}
