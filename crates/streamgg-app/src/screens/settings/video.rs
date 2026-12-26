//! Settings › Video.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, Context, Entity, IntoElement, ParentElement, Render, SharedString, Styled, Subscription,
    Window, div, px,
};
use gpui_component::{h_flex, v_flex};
use serde_json::{Value, json};
use streamgg_engine::{CanvasKind, CanvasSize, SourceKind};

use super::form::Form;
use super::general::engine;
use super::page::Page;
use super::rows::{
    engine_select_row, engine_toggle_row, help, plain, select_row, select_row_without, toggle_row,
};
use super::ui::{column, columns, group, note};
use crate::i18n::{t, t_args};
use crate::services::settings::{Size, VideoSettings};
use crate::state::EngineState;
use crate::theme::Palette;

pub struct Video {
    form: Entity<Form>,
    _subscriptions: Vec<Subscription>,
}

impl Video {
    pub fn new(form: Entity<Form>, cx: &mut Context<Self>) -> Self {
        let scenes = EngineState::global(cx).scenes.clone();
        let outputs = EngineState::global(cx).outputs.clone();
        Self {
            _subscriptions: vec![
                cx.observe(&form, |_, _, cx| cx.notify()),
                cx.observe(&scenes, |_, _, cx| cx.notify()),
                cx.observe(&outputs, |_, _, cx| cx.notify()),
            ],
            form,
        }
    }
}

fn size_text(width: u32, height: u32) -> SharedString {
    format!("{width}×{height}").into()
}

/// A saved size such as `{"width": 1920, "height": 1080}`.
fn saved_size(value: &Value) -> SharedString {
    let side = |key| value.get(key).and_then(Value::as_u64).unwrap_or_default() as u32;
    size_text(side("width"), side("height"))
}

/// The output sizes offered for `canvas`, as OBS lists them: the canvas' own size, then its
/// downscales by these ratios, in even pixels. None is larger than the canvas.
pub(super) fn output_sizes(canvas: CanvasSize) -> Vec<(u32, u32)> {
    const RATIOS: [f64; 7] = [1.25, 1.5, 1.67, 2.0, 2.25, 2.5, 3.0];
    let even = |side: u32, ratio: f64| ((f64::from(side) / ratio / 2.0).round() as u32 * 2).max(2);
    let mut list = vec![(even(canvas.width, 1.0), even(canvas.height, 1.0))];
    for ratio in RATIOS {
        let size = (even(canvas.width, ratio), even(canvas.height, ratio));
        if !list.contains(&size) {
            list.push(size);
        }
    }
    list
}

/// The size the outputs encode at with `video`: its output size fitted to the horizontal canvas
/// the engine has, as the engine fits it.
pub(crate) fn encoded_size(video: &VideoSettings, cx: &App) -> CanvasSize {
    let canvas = EngineState::global(cx).scenes.read(cx).canvases.horizontal;
    let Size { width, height } = video.output_size;
    streamgg_engine::output_size(canvas, CanvasSize { width, height })
}

/// The saved output size, as `{"width": …, "height": …}`.
fn size_of(value: &Value) -> Option<CanvasSize> {
    let side = |key| u32::try_from(value.get(key)?.as_u64()?).ok();
    Some(CanvasSize {
        width: side("width")?,
        height: side("height")?,
    })
}

fn sizes(list: &[(u32, u32)]) -> Vec<(Value, SharedString)> {
    list.iter()
        .map(|&(width, height)| {
            (
                json!({ "width": width, "height": height }),
                size_text(width, height),
            )
        })
        .collect()
}

/// A box that stands for a canvas, with the vertical crop drawn in it when `crop` is set.
fn canvas_box(width: f32, height: f32, crop: Option<f32>, cx: &App) -> gpui::Div {
    let p = Palette::global(cx);
    div()
        .relative()
        .w(px(width))
        .h(px(height))
        .border_1()
        .border_color(p.border_strong)
        .bg(p.surface_raised)
        .children(crop.map(|left| {
            div()
                .absolute()
                .top(px(-1.))
                .left(px(left))
                .w(px(81.))
                .h(px(height))
                .border_2()
                .border_color(p.accent)
        }))
}

impl Render for Video {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let form = self.form.clone();
        Page::new(t(cx, "settings.video.title")).render(
            &self.form,
            window,
            cx,
            Vec::new(),
            move |_, cx| {
                let p = *Palette::global(cx);
                let v = |cx: &App, key: &str| t(cx, &format!("settings.video.{key}"));
                let fps =
                    |cx: &App, count: u8| t_args(cx, "settings.video.fps", &[("count", &count)]);
                let canvases = EngineState::global(cx).scenes.read(cx).canvases;
                let horizontal = canvases.horizontal;

                let mut canvas_choices: Vec<(SharedString, SharedString)> =
                    [(1920, 1080), (2560, 1440), (1280, 720)]
                        .iter()
                        .map(|&(w, h)| (size_text(w, h), size_text(w, h)))
                        .collect();
                let current = size_text(horizontal.width, horizontal.height);
                if !canvas_choices.iter().any(|(id, _)| *id == current) {
                    canvas_choices.push((current.clone(), current.clone()));
                }
                let vertical = canvases.vertical.unwrap_or(CanvasSize {
                    width: horizontal.height,
                    height: horizontal.width,
                });
                let preview = vec![
                    (json!(30), fps(cx, 30)),
                    (json!(48), fps(cx, 48)),
                    (json!(60), fps(cx, 60)),
                ];
                // Whether the outputs scale at all: the engine encodes a size that does not fit
                // below the canvas at the canvas' own.
                let saved_output = form.read(cx).get("outputSize", cx);
                let wanted = saved_output.as_ref().and_then(size_of);
                let unscaled = wanted.is_none_or(|wanted| {
                    streamgg_engine::output_size(horizontal, wanted) == horizontal
                });
                let larger = move |value: &Value| {
                    size_of(value).is_some_and(|size| {
                        size.width > horizontal.width || size.height > horizontal.height
                    })
                };
                let filters = vec![
                    (json!("lanczos"), v(cx, "canvas.filter.lanczos")),
                    (json!("bicubic"), v(cx, "canvas.filter.bicubic")),
                    (json!("bilinear"), v(cx, "canvas.filter.bilinear")),
                ];
                let layouts = vec![
                    (
                        json!("cropHorizontal"),
                        v(cx, "vertical.layout.cropHorizontal"),
                    ),
                    (
                        json!("separateScenes"),
                        v(cx, "vertical.layout.separateScenes"),
                    ),
                    (json!("fitBlurred"), v(cx, "vertical.layout.fitBlurred")),
                    (json!("splitCamera"), v(cx, "vertical.layout.splitCamera")),
                ];
                // The split layout's bottom half: a camera or capture card of the collection.
                let split = form.read(cx).get("verticalLayout", cx) == Some(json!("splitCamera"));
                let cameras = {
                    let scenes = EngineState::global(cx).scenes.read(cx);
                    let cameras = scenes.sources.iter().filter(|source| {
                        matches!(source.kind, SourceKind::Camera | SourceKind::CaptureCard)
                    });
                    let cameras =
                        cameras.map(|source| (json!(source.uuid), source.name.clone().into()));
                    let mut choices = vec![(Value::Null, v(cx, "vertical.camera.none"))];
                    choices.extend(cameras);
                    choices
                };
                let missing_camera = v(cx, "vertical.camera.missing");
                let vertical_fps = vec![(json!(30), fps(cx, 30)), (json!(60), fps(cx, 60))];
                let illustration = h_flex()
                    .flex_wrap()
                    .items_center()
                    .justify_center()
                    .gap_x(px(24.))
                    .gap_y(px(16.))
                    .px(px(16.))
                    .py(px(24.))
                    .border_t_1()
                    .border_color(p.border)
                    .bg(p.ground)
                    .child(
                        v_flex()
                            .items_center()
                            .gap(px(8.))
                            .child(canvas_box(256., 144., Some(87.), cx))
                            .child(note(
                                t_args(
                                    cx,
                                    "settings.video.vertical.horizontal",
                                    &[("size", &current)],
                                ),
                                cx,
                            )),
                    )
                    .child(crate::components::icon("arrow-right", 16.).text_color(p.text_2))
                    .child(
                        v_flex()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                canvas_box(81., 144., None, cx)
                                    .border_2()
                                    .border_color(p.accent),
                            )
                            .child(note(
                                t_args(
                                    cx,
                                    "settings.video.vertical.vertical",
                                    &[("size", &size_text(vertical.width, vertical.height))],
                                ),
                                cx,
                            )),
                    );
                columns()
                    .child(
                        column()
                            .child(
                                group(v(cx, "canvas.title"), false, cx)
                                    .child(engine_select_row(
                                        &form,
                                        "canvas-size",
                                        v(cx, "canvas.size.label"),
                                        help(v(cx, "canvas.size.help")),
                                        canvas_choices,
                                        Some(current.clone()),
                                        |picked, cx| {
                                            let (width, height) = picked
                                                .split_once('×')
                                                .and_then(|(w, h)| {
                                                    Some((w.parse().ok()?, h.parse().ok()?))
                                                })
                                                .unwrap_or_default();
                                            engine(
                                                |engine| {
                                                    engine.set_canvas_size(
                                                        CanvasKind::Horizontal,
                                                        CanvasSize { width, height },
                                                    )
                                                },
                                                cx,
                                            )
                                        },
                                        cx,
                                    ))
                                    // A saved size not in the list stays listed; one larger
                                    // than the canvas cannot be picked again.
                                    .child(select_row_without(
                                        &form,
                                        "outputSize",
                                        v(cx, "canvas.output.label"),
                                        help(v(cx, "canvas.output.help")),
                                        sizes(&output_sizes(horizontal)),
                                        &saved_size,
                                        false,
                                        false,
                                        &larger,
                                        cx,
                                    ))
                                    .child(select_row(
                                        &form,
                                        "fps",
                                        v(cx, "canvas.fps"),
                                        None,
                                        preview,
                                        &plain,
                                        false,
                                        false,
                                        cx,
                                    ))
                                    .child(select_row(
                                        &form,
                                        "downscaleFilter",
                                        v(cx, "canvas.filter.label"),
                                        help(if unscaled {
                                            v(cx, "canvas.filter.unused")
                                        } else {
                                            v(cx, "canvas.filter.help")
                                        }),
                                        filters,
                                        &plain,
                                        unscaled,
                                        false,
                                        cx,
                                    )),
                            )
                            .child(
                                group(v(cx, "preview.title"), false, cx)
                                    .child(toggle_row(
                                        &form,
                                        "pausePreviewWhenMinimized",
                                        v(cx, "preview.pause.label"),
                                        help(v(cx, "preview.pause.help")),
                                        false,
                                        cx,
                                    ))
                                    .child(toggle_row(
                                        &form,
                                        "virtualCamera",
                                        v(cx, "preview.vcam.label"),
                                        help(v(cx, "preview.vcam.help")),
                                        false,
                                        cx,
                                    )),
                            ),
                    )
                    .child(
                        column().child(
                            group(v(cx, "vertical.title"), false, cx)
                                .child(engine_toggle_row(
                                    &form,
                                    "vertical-canvas",
                                    v(cx, "vertical.enable.label"),
                                    help(v(cx, "vertical.enable.help")),
                                    Some(canvases.vertical.is_some()),
                                    |enabled, cx| {
                                        engine(
                                            |engine| {
                                                engine.set_vertical_canvas(enabled);
                                                // It stays on while a stream takes it.
                                                let on =
                                                    engine.snapshot().canvases.vertical.is_some();
                                                if on == enabled {
                                                    Ok(())
                                                } else {
                                                    Err(streamgg_engine::Error::OutputActive)
                                                }
                                            },
                                            cx,
                                        )
                                    },
                                    cx,
                                ))
                                .child(illustration)
                                .child(select_row(
                                    &form,
                                    "verticalLayout",
                                    v(cx, "vertical.layout.label"),
                                    None,
                                    layouts,
                                    &plain,
                                    false,
                                    false,
                                    cx,
                                ))
                                .when(split, |this| {
                                    this.child(select_row(
                                        &form,
                                        "verticalCamera",
                                        v(cx, "vertical.camera.label"),
                                        help(v(cx, "vertical.camera.help")),
                                        cameras,
                                        &move |_| missing_camera.clone(),
                                        false,
                                        false,
                                        cx,
                                    ))
                                })
                                .child(toggle_row(
                                    &form,
                                    "keepAlertsInCrop",
                                    v(cx, "vertical.alerts.label"),
                                    help(v(cx, "vertical.alerts.help")),
                                    false,
                                    cx,
                                ))
                                .child(select_row(
                                    &form,
                                    "verticalFps",
                                    v(cx, "vertical.fps"),
                                    None,
                                    vertical_fps,
                                    &plain,
                                    false,
                                    false,
                                    cx,
                                )),
                        ),
                    )
                    .into_any_element()
            },
        )
    }
}
