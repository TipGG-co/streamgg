//! Settings › Audio.

use crate::components::keyboard::{is_press, keyboard_stop};
use gpui::{
    App, AppContext, Context, Entity, InteractiveElement as _, IntoElement, ParentElement, Render,
    SharedString, StatefulInteractiveElement as _, Styled, Subscription, Window, div, px,
};
use gpui_component::button::ButtonVariants;
use gpui_component::{Disableable, h_flex, v_flex};
use serde_json::{Value, json};
use streamgg_engine::{CaptureDevice, ChannelLayout, SourceKind};

use super::form::Form;
use super::page::Page;
use super::rows::{help, plain, select_row, slider_row, toggle_row};
use super::ui::{
    Commit, Row, band, button, column, columns, field, group, icon_small_button, input, note,
};
use crate::app::{Route, navigate};
use crate::i18n::{t, t_args};
use crate::screens::mixer;
use crate::services::engine::EngineService;
use crate::theme::Palette;

fn layout_name(layout: ChannelLayout, cx: &App) -> SharedString {
    match layout {
        ChannelLayout::Mono => t(cx, "settings.audio.format.channels.mono"),
        ChannelLayout::Stereo => t(cx, "settings.audio.format.channels.stereo"),
        ChannelLayout::TwoPointOne => "2.1".into(),
        ChannelLayout::Four => "4.0".into(),
        ChannelLayout::FourPointOne => "4.1".into(),
        ChannelLayout::FivePointOne => "5.1".into(),
        ChannelLayout::SevenPointOne => "7.1".into(),
    }
}

/// What to know about a layout: that platforms want stereo, what it goes out as when the system's
/// encoder does not have it, and the bitrate Windows' encoder takes for it.
pub(super) fn channels_help(chosen: ChannelLayout, cx: &App) -> String {
    let encoded = chosen.encoded();
    let mut help = t(cx, "settings.audio.format.channels.help").to_string();
    if encoded != chosen {
        help.push(' ');
        help.push_str(&t_args(
            cx,
            "settings.audio.format.channels.encoded",
            &[
                ("chosen", &layout_name(chosen, cx)),
                ("encoded", &layout_name(encoded, cx)),
            ],
        ));
    }
    if cfg!(windows) && encoded.channels() > 2 {
        help.push(' ');
        help.push_str(&t(cx, "settings.audio.format.channels.windowsBitrate"));
    }
    help
}

pub struct Audio {
    form: Entity<Form>,
    /// What the engine lists as output and input devices; empty until listed, or when the media
    /// backend is unavailable (the lists then offer only Default and Off).
    outputs: Vec<CaptureDevice>,
    inputs: Vec<CaptureDevice>,
    _form: Subscription,
}

impl Audio {
    pub fn new(form: Entity<Form>, cx: &mut Context<Self>) -> Self {
        // Listing devices can block (on Windows it runs COM calls that pump the UI thread's
        // messages), so it runs off the UI thread.
        let service = EngineService::global(cx).clone();
        cx.spawn(async move |audio, cx| {
            let listed = cx
                .background_executor()
                .spawn(async move {
                    service.with(|engine| {
                        Ok((
                            engine.capture_devices(SourceKind::AudioOutput)?,
                            engine.capture_devices(SourceKind::AudioInput)?,
                        ))
                    })
                })
                .await;
            audio
                .update(cx, |audio, cx| {
                    match listed {
                        Ok((outputs, inputs)) => (audio.outputs, audio.inputs) = (outputs, inputs),
                        Err(error) => log::warn!("listing audio devices failed: {error}"),
                    }
                    cx.notify();
                })
                .ok();
        })
        .detach();
        Self {
            _form: cx.observe(&form, |_, _, cx| cx.notify()),
            form,
            outputs: Vec::new(),
            inputs: Vec::new(),
        }
    }
}

/// The name of a saved device: `"default"`, `"off"` or `{"device": name}`.
fn device_name(value: &Value) -> SharedString {
    match value {
        Value::String(text) => text.clone().into(),
        Value::Object(map) => map
            .get("device")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
            .into(),
        other => other.to_string().into(),
    }
}

fn folders(form: &Form, cx: &App) -> Vec<String> {
    form.get("vstPluginFolders", cx)
        .and_then(|value| value.as_array().cloned())
        .map(|list| {
            list.into_iter()
                .filter_map(|folder| folder.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Adds `typed` to the plugin folders; true when it was saved (and the field should empty).
fn add_folder(form: &Entity<Form>, typed: &str, cx: &mut impl AppContext) -> bool {
    let typed = typed.trim();
    if typed.is_empty() {
        return false;
    }
    form.update(cx, |form, cx| {
        let mut all = folders(form, cx);
        all.push(typed.to_owned());
        form.save(vec![("vstPluginFolders", json!(all))], cx)
    })
}

impl Render for Audio {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let form = self.form.clone();
        let (outputs, inputs) = (self.outputs.clone(), self.inputs.clone());
        Page::new(t(cx, "settings.audio.title")).render(
            &self.form,
            window,
            cx,
            Vec::new(),
            move |window, cx| {
                let p = *Palette::global(cx);
                let a = |cx: &App, key: &str| t(cx, &format!("settings.audio.{key}"));
                // Default and Off, then the engine's devices (its own "default" entry is ours).
                let devices = |cx: &App, listed: &[CaptureDevice], off: bool| {
                    let mut all = vec![(json!("default"), a(cx, "devices.default"))];
                    // Monitoring cannot be off (the settings service rejects it).
                    all.extend(off.then(|| (json!("off"), a(cx, "devices.off"))));
                    all.extend(listed.iter().filter(|device| device.id != "default").map(
                        |device| (json!({ "device": device.id }), device.name.clone().into()),
                    ));
                    all
                };
                let current = folders(form.read(cx), cx);
                let add = field(
                    window,
                    cx,
                    "field-vst-add",
                    "",
                    Some(a(cx, "vst.placeholder")),
                    false,
                    Commit::OnEnter,
                    {
                        let form = form.clone();
                        move |typed, _, cx| add_folder(&form, typed, cx)
                    },
                );
                let list = v_flex()
                    .w_full()
                    .gap(px(8.))
                    .children(current.is_empty().then(|| note(a(cx, "vst.none"), cx)))
                    .children(current.iter().map(|path| {
                        let (target, remove) = (form.clone(), path.clone());
                        h_flex()
                            .min_h(px(44.))
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .px(px(12.))
                            .border_1()
                            .border_color(p.border_strong)
                            .bg(p.ground)
                            .text_size(px(12.))
                            .child(div().min_w(px(0.)).child(path.clone()))
                            .child(
                                icon_small_button(
                                    format!("vst-remove-{path}"),
                                    "close",
                                    crate::i18n::t_args(
                                        cx,
                                        "settings.audio.vst.remove",
                                        &[("path", &path)],
                                    ),
                                    move |_, cx| {
                                        let kept: Vec<String> = folders(target.read(cx), cx)
                                            .into_iter()
                                            .filter(|existing| *existing != remove)
                                            .collect();
                                        target.update(cx, |form, cx| {
                                            form.save(vec![("vstPluginFolders", json!(kept))], cx);
                                        });
                                    },
                                )
                                .ghost(),
                            )
                    }))
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .items_end()
                            .child(div().flex_1().child(input(&add, "vst-add", cx)))
                            .child(
                                button("vst-add-button", a(cx, "vst.add"), {
                                    let (form, add) = (form.clone(), add.clone());
                                    move |window, cx| {
                                        let typed = add.read(cx).text(cx);
                                        if add_folder(&form, &typed, cx) {
                                            add.update(cx, |field, cx| field.clear(window, cx));
                                        }
                                    }
                                })
                                .disabled(add.read(cx).text(cx).trim().is_empty()),
                            ),
                    );
                let sample_rates = vec![
                    (json!(48000), "48 kHz".into()),
                    (json!(44100), "44.1 kHz".into()),
                ];
                let channels = ChannelLayout::ALL.map(|it| (json!(it), layout_name(it, cx)));
                let chosen = form.read(cx).get("channels", cx);
                let chosen = chosen.and_then(|value| serde_json::from_value(value).ok());
                let channels_help = channels_help(chosen.unwrap_or_default(), cx);
                columns()
                    .child(
                        column()
                            .child(
                                group(a(cx, "devices.title"), false, cx)
                                    .child(band(cx).child(note(a(cx, "devices.note"), cx)))
                                    .child(select_row(
                                        &form,
                                        "desktopDevice",
                                        a(cx, "devices.desktop"),
                                        None,
                                        devices(cx, &outputs, true),
                                        &device_name,
                                        false,
                                        false,
                                        cx,
                                    ))
                                    .child(select_row(
                                        &form,
                                        "microphoneDevice",
                                        a(cx, "devices.microphone"),
                                        None,
                                        devices(cx, &inputs, true),
                                        &device_name,
                                        false,
                                        false,
                                        cx,
                                    ))
                                    .child(select_row(
                                        &form,
                                        "secondInputDevice",
                                        a(cx, "devices.second"),
                                        None,
                                        devices(cx, &inputs, true),
                                        &device_name,
                                        false,
                                        false,
                                        cx,
                                    ))
                                    .child(select_row(
                                        &form,
                                        "monitorDevice",
                                        a(cx, "devices.monitor.label"),
                                        help(a(cx, "devices.monitor.help")),
                                        devices(cx, &outputs, false),
                                        &device_name,
                                        false,
                                        false,
                                        cx,
                                    )),
                            )
                            .child(
                                group(a(cx, "microphone.title"), false, cx)
                                    .child(toggle_row(
                                        &form,
                                        "noiseSuppression",
                                        a(cx, "microphone.noise.label"),
                                        help(a(cx, "microphone.noise.help")),
                                        false,
                                        cx,
                                    ))
                                    // The catalogue's link tag is dropped (the crate's README.md): the
                                    // whole line is the link to Settings › Hotkeys.
                                    .child(toggle_row(
                                        &form,
                                        "pushToTalk",
                                        a(cx, "microphone.ptt.label"),
                                        Some(
                                            keyboard_stop(
                                                div().id("ptt-help"),
                                                "ptt-help-stop",
                                                p.accent,
                                                window,
                                                cx,
                                            )
                                            .debug_selector(|| "ptt-help".into())
                                            .cursor_pointer()
                                            .text_color(p.accent)
                                            .underline()
                                            .child(a(cx, "microphone.ptt.help"))
                                            .on_key_down(|event, _, cx| {
                                                if is_press(event) {
                                                    crate::app::navigate(
                                                        crate::app::Route::Settings(
                                                            super::Page::Hotkeys,
                                                        ),
                                                        cx,
                                                    )
                                                }
                                            })
                                            .on_click(|_, _, cx| {
                                                crate::app::navigate(
                                                    crate::app::Route::Settings(
                                                        super::Page::Hotkeys,
                                                    ),
                                                    cx,
                                                )
                                            })
                                            .into_any_element(),
                                        ),
                                        false,
                                        cx,
                                    ))
                                    .child(
                                        Row::new("filters", a(cx, "microphone.filters.label"))
                                            .help(help(a(cx, "microphone.filters.help")))
                                            .fit()
                                            .control(button(
                                                "filters-action",
                                                a(cx, "microphone.filters.action"),
                                                |_, cx| {
                                                    navigate(Route::Mixer(mixer::Page::Filters), cx)
                                                },
                                            )),
                                    ),
                            )
                            .child(
                                group(a(cx, "format.title"), false, cx)
                                    .child(select_row(
                                        &form,
                                        "sampleRateHz",
                                        a(cx, "format.sampleRate"),
                                        None,
                                        sample_rates,
                                        &plain,
                                        false,
                                        false,
                                        cx,
                                    ))
                                    .child(select_row(
                                        &form,
                                        "channels",
                                        a(cx, "format.channels.label"),
                                        help(channels_help),
                                        channels.to_vec(),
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
                                group(a(cx, "tipgg.title"), true, cx)
                                    .child(slider_row(
                                        &form,
                                        "tipAlertVolume",
                                        a(cx, "tipgg.alerts"),
                                        window,
                                        cx,
                                    ))
                                    .child(slider_row(
                                        &form,
                                        "mediashareVolume",
                                        a(cx, "tipgg.mediashare"),
                                        window,
                                        cx,
                                    ))
                                    .child(slider_row(
                                        &form,
                                        "soundboardVolume",
                                        a(cx, "tipgg.soundboard"),
                                        window,
                                        cx,
                                    ))
                                    .child(toggle_row(
                                        &form,
                                        "duckGameDuringAlerts",
                                        a(cx, "tipgg.duck"),
                                        None,
                                        false,
                                        cx,
                                    ))
                                    .child(toggle_row(
                                        &form,
                                        "hearAlerts",
                                        a(cx, "tipgg.hear.label"),
                                        help(a(cx, "tipgg.hear.help")),
                                        false,
                                        cx,
                                    )),
                            )
                            .child(
                                group(a(cx, "vst.title"), false, cx).child(
                                    Row::new("vstPluginFolders", a(cx, "vst.folders"))
                                        .help(help(a(cx, "vst.help")))
                                        .error(
                                            form.read(cx).errors.get("vstPluginFolders").cloned(),
                                        )
                                        .stack()
                                        .control(list),
                                ),
                            ),
                    )
                    .into_any_element()
            },
        )
    }
}
