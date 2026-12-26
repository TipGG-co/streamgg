//! Settings › Output.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, Context, Entity, InteractiveElement, IntoElement, ParentElement, Render,
    Styled, Subscription, Window,
};
use serde_json::json;

use super::form::Form;
use super::page::Page;
use super::recommended_bitrate::youtube_minimum;
use super::rows::{help, number_row, path_row, plain, select_row, select_row_without, toggle_row};
use super::ui::{Row, button, column, columns, group};
use crate::app::{Route, navigate};
use crate::i18n::{t, t_args};
use crate::screens::clips;
use crate::services::settings::StreamService;
use crate::theme::Palette;

pub struct Output {
    form: Entity<Form>,
    /// Whether this computer has a hardware encoder; unknown until the probe answers (or when
    /// there is no media backend).
    pub(super) hardware: Option<bool>,
    _form: Subscription,
}

impl Output {
    pub fn new(form: Entity<Form>, cx: &mut Context<Self>) -> Self {
        // Off the UI thread: listing the encoders makes COM calls on Windows that pump the UI
        // thread's messages (see first run's auto-setup).
        if !cfg!(test) {
            let service = crate::services::engine::EngineService::global(cx).clone();
            let probe = cx
                .background_executor()
                .spawn(async move { service.with(|engine| engine.encoders()) });
            cx.spawn(async move |this, cx| {
                let found = probe.await;
                this.update(cx, |this, cx| {
                    this.hardware = found
                        .ok()
                        .map(|list| list.iter().any(|encoder| encoder.hardware));
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }
        Self {
            _form: cx.observe(&form, |_, _, cx| cx.notify()),
            form,
            hardware: None,
        }
    }
}

impl Render for Output {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let form = self.form.clone();
        let no_hardware = self.hardware == Some(false);
        Page::new(t(cx, "settings.output.title"))
            .note(t(cx, "settings.output.note"))
            .render(&self.form, window, cx, Vec::new(), move |window, cx| {
                let o = |cx: &App, key: &str| t(cx, &format!("settings.output.{key}"));
                let (video, services) = {
                    let store = form.read(cx).store().read(cx);
                    let services: Vec<StreamService> = store
                        .destinations
                        .iter()
                        .flatten()
                        .filter(|destination| destination.enabled)
                        .map(|destination| destination.service)
                        .collect();
                    (store.settings.as_ref().map(|s| s.video.clone()), services)
                };
                let bitrate = form
                    .read(cx)
                    .get("videoBitrateKbps", cx)
                    .and_then(|v| v.as_u64());
                let warning: Option<AnyElement> = video.and_then(|video| {
                    let height = super::encoded_size(&video, cx).height;
                    let minimum = youtube_minimum(&services, height, video.fps)?;
                    (bitrate.unwrap_or(u64::from(minimum)) < u64::from(minimum)).then(|| {
                        gpui_component::h_flex()
                            .items_start()
                            .gap(gpui::px(4.))
                            .debug_selector(|| "below-youtube".into())
                            .text_color(Palette::global(cx).pending)
                            .child(
                                crate::components::icon("warning", 14.)
                                    .flex_none()
                                    .text_color(Palette::global(cx).pending),
                            )
                            // Wraps inside the label column instead of running under the input.
                            .child(
                                gpui::div()
                                    .flex_1()
                                    .min_w(gpui::px(0.))
                                    .debug_selector(|| "below-youtube-text".into())
                                    .child(t_args(
                                        cx,
                                        "settings.output.belowYoutube",
                                        &[
                                            ("kbps", &minimum),
                                            ("height", &height),
                                            ("fps", &video.fps),
                                        ],
                                    )),
                            )
                            .into_any_element()
                    })
                });
                let seconds = |cx: &App, key: &str, count: u32| {
                    t_args(cx, &format!("settings.output.{key}"), &[("count", &count)])
                };
                let hardware_choice = |cx: &App, id: &str| {
                    let label = o(cx, &format!("videoEncoder.{id}"));
                    if no_hardware {
                        format!("{label} · {}", o(cx, "videoEncoder.missing")).into()
                    } else {
                        label
                    }
                };
                let encoders = vec![
                    (json!("hardwareH264"), hardware_choice(cx, "hardwareH264")),
                    (json!("hardwareHevc"), hardware_choice(cx, "hardwareHevc")),
                    (json!("hardwareAv1"), hardware_choice(cx, "hardwareAv1")),
                    (json!("x264"), o(cx, "videoEncoder.x264")),
                ];
                let rate = vec![
                    (json!("cbr"), o(cx, "rateControl.cbr")),
                    (json!("vbr"), o(cx, "rateControl.vbr")),
                ];
                let keyframes = vec![
                    (json!(0), o(cx, "keyframe.auto")),
                    (json!(1), seconds(cx, "keyframe.seconds", 1)),
                    (json!(2), seconds(cx, "keyframe.seconds", 2)),
                ];
                let presets = vec![
                    (json!("quality"), o(cx, "preset.quality")),
                    (json!("balanced"), o(cx, "preset.balanced")),
                    (json!("performance"), o(cx, "preset.performance")),
                ];
                let audio_rates: Vec<_> = [128, 160, 192, 320]
                    .into_iter()
                    .map(|kbps| (json!(kbps), format!("{kbps} kbps").into()))
                    .collect();
                let formats = vec![
                    (json!("mkv"), "MKV".into()),
                    (json!("mp4"), "MP4".into()),
                    (json!("mov"), "MOV".into()),
                ];
                let qualities = vec![
                    (
                        json!("sameAsStream"),
                        o(cx, "recording.quality.sameAsStream"),
                    ),
                    (json!("high"), o(cx, "recording.quality.high")),
                    (
                        json!("nearLossless"),
                        o(cx, "recording.quality.nearLossless"),
                    ),
                ];
                let splits = vec![
                    (json!("off"), o(cx, "recording.split.off")),
                    (json!("minutes"), o(cx, "recording.split.minutes")),
                    (json!("gigabytes"), o(cx, "recording.split.gigabytes")),
                ];
                let split = form.read(cx).get("splitRecording", cx);
                let every = match split.as_ref().and_then(|v| v.as_str()) {
                    Some("minutes") => Some("recording.split.everyMinutes"),
                    Some("gigabytes") => Some("recording.split.everyGigabytes"),
                    _ => None,
                };
                let lengths = vec![
                    (json!(15), seconds(cx, "clips.length.seconds", 15)),
                    (json!(30), seconds(cx, "clips.length.seconds", 30)),
                    (json!(60), seconds(cx, "clips.length.seconds", 60)),
                    (json!(120), seconds(cx, "clips.length.minutes", 2)),
                ];
                let auto = vec![
                    (json!("from100000"), o(cx, "clips.auto.from100000")),
                    (json!("from50000"), o(cx, "clips.auto.from50000")),
                    (json!("everyTip"), o(cx, "clips.auto.everyTip")),
                    (json!("off"), o(cx, "clips.auto.off")),
                ];
                columns()
                    .child(
                        column().child(
                            group(o(cx, "streaming.title"), false, cx)
                                .child(select_row_without(
                                    &form,
                                    "videoEncoder",
                                    o(cx, "videoEncoder.label"),
                                    help(o(cx, "videoEncoder.help")),
                                    encoders,
                                    &plain,
                                    false,
                                    false,
                                    &|value| {
                                        no_hardware
                                            && value
                                                .as_str()
                                                .is_some_and(|id| id.starts_with("hardware"))
                                    },
                                    cx,
                                ))
                                .child(select_row(
                                    &form,
                                    "rateControl",
                                    o(cx, "rateControl.label"),
                                    None,
                                    rate,
                                    &plain,
                                    false,
                                    false,
                                    cx,
                                ))
                                .child(number_row(
                                    &form,
                                    "videoBitrateKbps",
                                    o(cx, "videoBitrate"),
                                    warning,
                                    Some("kbps"),
                                    window,
                                    cx,
                                ))
                                .child(select_row(
                                    &form,
                                    "keyframeIntervalSeconds",
                                    o(cx, "keyframe.label"),
                                    None,
                                    keyframes,
                                    &plain,
                                    false,
                                    false,
                                    cx,
                                ))
                                .child(select_row(
                                    &form,
                                    "encoderPreset",
                                    o(cx, "preset.label"),
                                    None,
                                    presets,
                                    &plain,
                                    false,
                                    false,
                                    cx,
                                ))
                                .child(select_row(
                                    &form,
                                    "audioBitrateKbps",
                                    o(cx, "audioBitrate"),
                                    None,
                                    audio_rates,
                                    &plain,
                                    false,
                                    false,
                                    cx,
                                )),
                        ),
                    )
                    .child(
                        column()
                            .child(
                                group(o(cx, "recording.title"), false, cx)
                                    .child(path_row(
                                        &form,
                                        "recordingFolder",
                                        o(cx, "recording.folder"),
                                        window,
                                        cx,
                                    ))
                                    .child(select_row(
                                        &form,
                                        "recordingFormat",
                                        o(cx, "recording.format.label"),
                                        help(o(cx, "recording.format.help")),
                                        formats,
                                        &plain,
                                        false,
                                        false,
                                        cx,
                                    ))
                                    .child(select_row(
                                        &form,
                                        "recordingQuality",
                                        o(cx, "recording.quality.label"),
                                        None,
                                        qualities,
                                        &plain,
                                        false,
                                        false,
                                        cx,
                                    ))
                                    .child(toggle_row(
                                        &form,
                                        "separateAudioTracks",
                                        o(cx, "recording.tracks.label"),
                                        help(o(cx, "recording.tracks.help")),
                                        false,
                                        cx,
                                    ))
                                    .child(select_row(
                                        &form,
                                        "splitRecording",
                                        o(cx, "recording.split.label"),
                                        help(o(cx, "recording.split.help")),
                                        splits,
                                        &plain,
                                        false,
                                        false,
                                        cx,
                                    ))
                                    .when_some(every, |group, every| {
                                        group.child(number_row(
                                            &form,
                                            "splitEvery",
                                            o(cx, every),
                                            None,
                                            None,
                                            window,
                                            cx,
                                        ))
                                    }),
                            )
                            .child(
                                group(o(cx, "clips.title"), false, cx)
                                    .child(toggle_row(
                                        &form,
                                        "replayBuffer",
                                        o(cx, "clips.buffer.label"),
                                        help(o(cx, "clips.buffer.help")),
                                        false,
                                        cx,
                                    ))
                                    .child(select_row(
                                        &form,
                                        "clipLengthSeconds",
                                        o(cx, "clips.length.label"),
                                        None,
                                        lengths,
                                        &plain,
                                        false,
                                        false,
                                        cx,
                                    ))
                                    .child(select_row(
                                        &form,
                                        "autoClipTips",
                                        o(cx, "clips.auto.label"),
                                        help(o(cx, "clips.auto.help")),
                                        auto,
                                        &plain,
                                        false,
                                        false,
                                        cx,
                                    ))
                                    .child(toggle_row(
                                        &form,
                                        "autoClipMediashareAndGoals",
                                        o(cx, "clips.goals"),
                                        None,
                                        false,
                                        cx,
                                    ))
                                    .child(path_row(
                                        &form,
                                        "clipsFolder",
                                        o(cx, "clips.folder"),
                                        window,
                                        cx,
                                    ))
                                    .child(
                                        Row::new("clips-library", o(cx, "clips.library.label"))
                                            .fit()
                                            .control(button(
                                                "clips-library-action",
                                                o(cx, "clips.library.action"),
                                                |_, cx| {
                                                    navigate(Route::Clips(clips::Page::Library), cx)
                                                },
                                            )),
                                    ),
                            ),
                    )
                    .into_any_element()
            })
    }
}
