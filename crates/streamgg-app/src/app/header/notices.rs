//! What the outputs reported since they last started: a destination that dropped, a recording that
//! ended by itself, an encoder that was replaced. Each line says what failed
//! and what to do. Nothing when the engine has nothing to report.
//!
//! First of all, a muted microphone that hears a voice while live or recording: the most costly
//! thing to miss, so it sits where the eye goes, with the button that unmutes it.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Context, Entity, InteractiveElement, IntoElement, ParentElement, Render, SharedString, Styled,
    Subscription, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{h_flex, v_flex};
use streamgg_engine::{CanvasKind, OutputFailure, OutputNotice};

use crate::app::forgotten_mics;
use crate::components::settings_mirror::SettingsMirror;
use crate::components::{ErrorLine, error_text, icon};
use crate::i18n::{t, t_args};
use crate::services::engine::EngineService;
use crate::services::handle::{AppHandle, ServiceEvents};
use crate::services::settings::{StreamDestination, StreamService, VideoEncoder};
use crate::services::stats::StudioStats;
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, Palette};

pub struct OutputNotices {
    settings: Entity<SettingsMirror>,
    /// The last second's numbers, for the muted microphones that hear a voice.
    stats: Option<StudioStats>,
    /// Why unmuting failed, in words.
    error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

impl OutputNotices {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let settings = SettingsMirror::global(cx);
        let outputs = EngineState::global(cx).outputs.clone();
        let mut subscriptions = vec![
            cx.observe(&settings, |_, _, cx| cx.notify()),
            cx.observe(&outputs, |_, _, cx| cx.notify()),
        ];
        if let Some(events) = AppHandle::try_global(cx).map(|app| app.events().clone()) {
            subscriptions.push(cx.subscribe(
                &events,
                |this, _: Entity<ServiceEvents>, stats: &StudioStats, cx| {
                    if this.stats.as_ref().map(|stats| &stats.muted_mics) != Some(&stats.muted_mics)
                    {
                        cx.notify();
                    }
                    this.stats = Some(stats.clone());
                },
            ));
        }
        Self {
            settings,
            stats: None,
            error: None,
            _subscriptions: subscriptions,
        }
    }

    /// The muted microphones that hear a voice, by name, and the button that unmutes them all.
    fn muted_mics(&mut self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let p = *Palette::global(cx);
        let ids = forgotten_mics(self.stats.as_ref(), cx);
        if ids.is_empty() {
            self.error = None;
            return None;
        }
        // Source names come from imports or TipGG: plain text only.
        let names: Vec<String> = {
            let mirror = EngineState::global(cx).scenes.read(cx);
            ids.iter()
                .filter_map(|id| mirror.sources.iter().find(|source| source.id == *id))
                .map(|source| source.name.to_string())
                .collect()
        };
        let text = t_args(
            cx,
            "common.mutedMic.notice",
            &[("names", &names.join(", ")), ("count", &names.len())],
        );
        Some(
            h_flex()
                .debug_selector(|| "muted-mic-notice".into())
                .gap(px(8.))
                .text_size(px(13.))
                .text_color(p.danger)
                .child(icon("warning", 16.))
                .child(div().flex_1().min_w_0().child(text))
                .children(self.error.clone().map(ErrorLine))
                .child(
                    Button::new("unmute-mics")
                        .label(t(cx, "common.mutedMic.unmute"))
                        .danger()
                        .h(px(CONTROL_HEIGHT))
                        .debug_selector(|| "unmute-mics".into())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let engine = EngineService::global(cx).clone();
                            let done = engine.with(|engine| {
                                ids.iter().try_for_each(|id| engine.set_muted(*id, false))
                            });
                            this.error = done.err().map(|error| error_text(cx, &error));
                            cx.notify();
                        })),
                ),
        )
    }
}

fn reason_key(reason: OutputFailure) -> &'static str {
    use OutputFailure::*;
    match reason {
        TimedOut => "timedOut",
        ConnectionRefused => "connectionRefused",
        HostNotFound => "hostNotFound",
        Unreachable => "unreachable",
        TlsFailed => "tlsFailed",
        ConnectionReset => "connectionReset",
        InvalidStream => "invalidStream",
        Disconnected => "disconnected",
        BadPath => "badPath",
        NoSpace => "noSpace",
        DiskTooSlow => "diskTooSlow",
        Encoder => "encoder",
        Unsupported => "unsupported",
        Failed => "failed",
    }
}

/// Stream failures that a network or server problem caused: a YouTube destination gets the backup
/// ingest server hint.
fn network(reason: OutputFailure) -> bool {
    use OutputFailure::*;
    matches!(
        reason,
        TimedOut
            | ConnectionRefused
            | HostNotFound
            | Unreachable
            | TlsFailed
            | ConnectionReset
            | Disconnected
    )
}

impl Render for OutputNotices {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let muted_mics = self.muted_mics(cx);
        let notices = EngineState::global(cx)
            .outputs
            .read(cx)
            .report
            .notices
            .clone();
        let settings = self.settings.read(cx);
        let destinations = settings.destinations.clone().unwrap_or_default();
        let encoder = settings
            .settings
            .as_ref()
            .map(|settings| settings.output.video_encoder);
        let reason = |cx: &gpui::App, reason| {
            t(
                cx,
                &format!("common.outputs.reasons.{}", reason_key(reason)),
            )
        };
        // A strip under the header: three to six lines of reason and hint do not fit in its 56px.
        v_flex()
            .id("output-notices")
            .debug_selector(|| "output-notices".into())
            .w_full()
            .gap(px(4.))
            .text_size(px(12.))
            .text_color(p.pending)
            .when(!notices.is_empty() || muted_mics.is_some(), |this| {
                this.px(px(16.))
                    .py(px(8.))
                    .bg(p.surface)
                    .border_b_1()
                    .border_color(p.border)
            })
            .children(muted_mics)
            .children(notices.iter().map(|notice| {
                let text = match notice {
                    OutputNotice::StreamFailed {
                        destination,
                        canvas,
                        reason: why,
                        ..
                    } => {
                        let service = destinations
                            .iter()
                            .find(|d| d.id == *destination)
                            .map(|d| d.service);
                        let name = output_name(cx, &destinations, *destination, *canvas);
                        let hinted = network(*why) || *why == OutputFailure::InvalidStream;
                        let mut hint = if hinted {
                            t(
                                cx,
                                &format!("common.outputs.streamHints.{}", reason_key(*why)),
                            )
                            .to_string()
                        } else {
                            t(cx, "common.outputs.streamHints.other").to_string()
                        };
                        if service == Some(StreamService::Youtube) && network(*why) {
                            hint = format!("{hint} {}", t(cx, "common.outputs.youtubeBackup"));
                        }
                        t_args(
                            cx,
                            "common.outputs.streamFailed",
                            &[
                                ("name", &name),
                                ("reason", &reason(cx, *why)),
                                ("hint", &hint),
                            ],
                        )
                    }
                    OutputNotice::StreamReconnecting {
                        destination,
                        canvas,
                    } => t_args(
                        cx,
                        "common.outputs.streamReconnecting",
                        &[(
                            "name",
                            &output_name(cx, &destinations, *destination, *canvas),
                        )],
                    ),
                    OutputNotice::RecordingFailed { reason: why } => t_args(
                        cx,
                        "common.outputs.recordingFailed",
                        &[("reason", &reason(cx, *why))],
                    ),
                    OutputNotice::ReplayBufferFailed { reason: why } => t_args(
                        cx,
                        "common.outputs.replayBufferFailed",
                        &[("reason", &reason(cx, *why))],
                    ),
                    OutputNotice::EncoderFallback { used, .. } => {
                        let wanted = encoder.map_or_else(
                            || t(cx, "common.outputs.encoder"),
                            |encoder| {
                                t(
                                    cx,
                                    &format!("goLive.setup.encoders.{}", encoder_key(encoder)),
                                )
                            },
                        );
                        t_args(
                            cx,
                            "common.outputs.encoderFallback",
                            &[("wanted", &wanted), ("used", used)],
                        )
                    }
                };
                let code = match notice {
                    OutputNotice::StreamFailed {
                        code: Some(code), ..
                    } => Some(t_args(cx, "common.outputs.code", &[("code", code)])),
                    _ => None,
                };
                div().child(text).when_some(code, |this, code| {
                    this.child(div().text_color(p.text_3).child(code))
                })
            }))
    }
}

/// The destination a notice is about, with the canvas when it may send two: "YouTube · Vertical".
fn output_name(
    cx: &gpui::App,
    destinations: &[StreamDestination],
    id: u32,
    canvas: CanvasKind,
) -> SharedString {
    let destination = destinations.iter().find(|d| d.id == id);
    let name = match destination {
        Some(d) => t(
            cx,
            &format!(
                "settings.stream.destinations.services.{}",
                service_key(d.service)
            ),
        ),
        None => t(cx, "common.outputs.destination"),
    };
    let canvas = match canvas {
        CanvasKind::Vertical => "goLive.setup.vertical",
        CanvasKind::Horizontal if destination.is_some_and(|d| d.vertical) => {
            "goLive.setup.horizontal"
        }
        CanvasKind::Horizontal => return name,
    };
    format!("{name} · {}", t(cx, canvas)).into()
}

fn service_key(service: StreamService) -> &'static str {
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

fn encoder_key(encoder: VideoEncoder) -> &'static str {
    match encoder {
        VideoEncoder::HardwareH264 => "hardwareH264",
        VideoEncoder::HardwareHevc => "hardwareHevc",
        VideoEncoder::HardwareAv1 => "hardwareAv1",
        VideoEncoder::X264 => "x264",
    }
}

#[cfg(test)]
mod tests {
    use streamgg_engine::CanvasKind;

    use super::output_name;
    use crate::components::testing::start;
    use crate::services::db::Store;
    use crate::services::handle::AppHandle;
    use crate::services::settings::{DestinationInput, StreamService};

    #[gpui::test]
    fn a_notice_names_the_canvas_when_the_destination_may_send_two(cx: &mut gpui::TestAppContext) {
        let dir = start(cx, "notices-canvas");
        cx.update(|cx| {
            let store = AppHandle::global(cx).state::<Store>();
            let input = DestinationInput {
                id: None,
                service: StreamService::Youtube,
                server_url: String::new(),
            };
            let one = store.save_destination(input).unwrap();
            let id = one.id;
            let name =
                |destination, canvas| output_name(cx, &[destination], id, canvas).to_string();
            assert_eq!(name(one, CanvasKind::Horizontal), "YouTube");
            let both = store.set_destination_output(id, true, true, true).unwrap();
            assert_eq!(
                name(both.clone(), CanvasKind::Horizontal),
                "YouTube · Horizontal"
            );
            assert_eq!(name(both, CanvasKind::Vertical), "YouTube · Vertical");
        });
        let _ = std::fs::remove_dir_all(dir);
    }
}
