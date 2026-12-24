//! Header slot: the primary action. Becomes "End stream" (`live` outline)
//! while on air. While only a recording runs, a secondary "Stop recording" sits beside Go Live, so
//! the stream can still start from the header. Stopping asks first (SGG-STUDIO-005, unless "Ask
//! before ending the stream" is off); ending the stream then opens the recap. While a recording
//! runs, Pause recording (Resume once paused) sits next to the action.
//! A stream with a stream delay still sends what the delay holds after the stop: meanwhile
//! "Stop now" takes the button's place and drops the rest.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Context, Entity, InteractiveElement, IntoElement, ParentElement, Render, SharedString, Styled,
    Subscription, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{Disableable as _, h_flex};
use streamgg_engine::OutputState;

use super::go_live_link;
use crate::app::{Route, navigate};
use crate::components::confirm::{self, Confirm};
use crate::components::error_text::error_text;
use crate::components::settings_mirror::SettingsMirror;
use crate::i18n::{t, t_args};
use crate::screens::go_live::{self, Output, is_running, stop_output, stop_stream_now};
use crate::services::engine::EngineService;
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, Palette};

pub struct GoLiveButton {
    settings: Entity<SettingsMirror>,
    error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

impl GoLiveButton {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let settings = SettingsMirror::global(cx);
        let outputs = EngineState::global(cx).outputs.clone();
        Self {
            _subscriptions: vec![
                cx.observe(&settings, |_, _, cx| cx.notify()),
                cx.observe(&outputs, |_, _, cx| cx.notify()),
            ],
            settings,
            error: None,
        }
    }

    /// Stops `what` through the engine; the stream's end opens the recap. A failure keeps the
    /// output on air and says why.
    pub fn end(&mut self, what: Output, cx: &mut Context<Self>) {
        self.error = None;
        match stop_output(what, cx) {
            Ok(()) if what == Output::Stream => navigate(Route::GoLive(go_live::Page::Recap), cx),
            Ok(()) => {}
            Err(error) => {
                let key = if what == Output::Stream {
                    "common.header.endFailedWith"
                } else {
                    "common.header.stopRecordingFailedWith"
                };
                self.error = Some(t_args(cx, key, &[("message", &error_text(cx, &error))]));
            }
        }
        cx.notify();
    }

    /// Pauses the recording, or resumes it when `paused`. A failure says why.
    fn toggle_pause(&mut self, paused: bool, cx: &mut Context<Self>) {
        self.error = None;
        let engine = EngineService::global(cx).clone();
        let done = match paused {
            true => engine.with(|engine| engine.resume_recording()),
            false => engine.with(|engine| engine.pause_recording()),
        };
        if let Err(error) = done {
            let message = error_text(cx, &error.into());
            let key = "common.header.pauseRecordingFailedWith";
            self.error = Some(t_args(cx, key, &[("message", &message)]));
        }
    }

    fn stop_now(&mut self, cx: &mut Context<Self>) {
        self.error = stop_stream_now(cx).err().map(|error| {
            t_args(
                cx,
                "common.header.endFailedWith",
                &[("message", &error_text(cx, &error))],
            )
        });
        cx.notify();
    }

    fn ask(&mut self, what: Output, window: &mut Window, cx: &mut Context<Self>) {
        let ask = self
            .settings
            .read(cx)
            .settings
            .as_ref()
            .is_none_or(|settings| settings.general.confirm_end_stream);
        if !ask {
            return self.end(what, cx);
        }
        let (title, body, cancel, action) = match what {
            Output::Stream => (
                "endConfirmTitle",
                "endConfirmBody",
                "endConfirmCancel",
                "endStream",
            ),
            Output::Recording => (
                "stopRecordingConfirmTitle",
                "stopRecordingConfirmBody",
                "stopRecordingConfirmCancel",
                "stopRecording",
            ),
        };
        let this = cx.entity();
        let spec = Confirm {
            title: t(cx, &format!("common.header.{title}")),
            body: t(cx, &format!("common.header.{body}")),
            confirm: t(cx, &format!("common.header.{action}")),
            cancel: t(cx, &format!("common.header.{cancel}")),
            destructive: true,
        };
        confirm::open(window, cx, spec, move |_, cx| {
            this.update(cx, |this, cx| this.end(what, cx))
        });
    }
}

impl Render for GoLiveButton {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let outputs = EngineState::global(cx).outputs.read(cx).outputs;
        let what = if is_running(outputs.stream) {
            Some((Output::Stream, outputs.stream))
        } else if is_running(outputs.recording) {
            Some((Output::Recording, outputs.recording))
        } else {
            None
        };
        let Some((what, state)) = what else {
            return go_live_link(cx, "header-action").into_any_element();
        };
        // Sending what the stream delay held after the stop: the status badge counts it down.
        let finishing = what == Output::Stream && outputs.stream_finishing_seconds > 0;
        let label = t(
            cx,
            if what == Output::Stream {
                "common.header.endStream"
            } else {
                "common.header.stopRecording"
            },
        );
        h_flex()
            .gap(px(8.))
            .items_center()
            .children(self.error.clone().map(|error| {
                h_flex()
                    .id("header-error")
                    .debug_selector(|| "header-error".into())
                    .max_w(px(300.))
                    .items_center()
                    .gap(px(4.))
                    .text_size(px(12.))
                    .text_color(p.danger)
                    .child(div().min_w_0().child(error))
                    .child(
                        Button::new("header-error-dismiss")
                            .ghost()
                            .child(crate::components::icon("close", 16.))
                            .size(px(CONTROL_HEIGHT))
                            .tooltip(t(cx, "common.header.dismissError"))
                            .accessibility_label(t(cx, "common.header.dismissError"))
                            .debug_selector(|| "header-error-dismiss".into())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.error = None;
                                cx.notify();
                            })),
                    )
            }))
            .when(outputs.recording == OutputState::Active, |this| {
                let paused = outputs.recording_paused;
                let label = match paused {
                    true => "common.header.resumeRecording",
                    false => "common.header.pauseRecording",
                };
                this.child(
                    Button::new("header-pause-recording")
                        .label(t(cx, label))
                        .h(px(CONTROL_HEIGHT))
                        .debug_selector(|| "header-pause-recording".into())
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle_pause(paused, cx))),
                )
            })
            .when(finishing, |this| {
                let hint = t(cx, "common.header.stopNowHint");
                this.child(
                    Button::new("header-stop-now")
                        .label(t(cx, "common.header.stopNow"))
                        .h(px(CONTROL_HEIGHT))
                        .text_color(p.live)
                        .border_color(p.live)
                        .tooltip(hint.clone())
                        .accessibility_label(hint)
                        .debug_selector(|| "header-stop-now".into())
                        .on_click(cx.listener(|this, _, _, cx| this.stop_now(cx))),
                )
            })
            .when(!finishing, |this| {
                this.child(
                    Button::new("header-action")
                        .label(label)
                        .h(px(CONTROL_HEIGHT))
                        .when(what == Output::Stream, |button| {
                            button.text_color(p.live).border_color(p.live)
                        })
                        .disabled(state == OutputState::Stopping)
                        .debug_selector(|| "header-action".into())
                        .on_click(
                            cx.listener(move |this, _, window, cx| this.ask(what, window, cx)),
                        ),
                )
            })
            .when(what == Output::Recording, |this| {
                this.child(go_live_link(cx, "header-go-live"))
            })
            .into_any_element()
    }
}
