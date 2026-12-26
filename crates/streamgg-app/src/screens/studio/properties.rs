//! The settings of one source, the scrolling column of the source properties dialog
//! (`source_dialog.rs`): its name, its device or file, how it looks and how it is kept running.
//! Every change goes to the engine at once; the dialog keeps it or puts it back.

mod camera;
mod shape;
mod text;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, InteractiveElement, IntoElement,
    ParentElement, PathPromptOptions, Render, SharedString, StatefulInteractiveElement as _,
    Styled, Subscription, Window, div, px,
};
use gpui_component::button::Button;
use gpui_component::checkbox::Checkbox;
use gpui_component::color_picker::{ColorPicker, ColorPickerEvent, ColorPickerState};
use gpui_component::input::{Input, InputEvent, InputState, TextareaState};
use gpui_component::select::{SelectEvent, SelectState};
use gpui_component::slider::{SliderEvent, SliderState, SliderValue};
use gpui_component::switch::Switch;
use gpui_component::tooltip::Tooltip;
use gpui_component::{Disableable as _, IndexPath, h_flex, v_flex};
use serde_json::{Value, json};
use streamgg_engine::{
    CanvasKind, Engine, Error, FilterKind, ItemId, KEEP_ACTIVE, NewFilter, SceneId, SceneItem,
    Settings, Shape, Source, SourceKind, Transform, camera_choice, camera_mode_settings,
};

use self::camera::{CameraModes, ModeChosen};
pub use self::shape::Form;
use self::shape::FormChoice;
use self::text::{
    OUTLINE_COLOR, OUTLINE_KEYS, TEXT_DEFAULTS, color_with_opacity, font_choices, font_setting,
    stored_color_with_opacity, stored_text_color, text_color,
};
use super::engine;
use super::history::{Edit, Look};
use super::source_file::{FileKind, draws_nothing, file_key};
use super::ui::{StudioUi, placement};
use crate::app::{Route, navigate};
use crate::components::{ErrorLine, MonoTag, error_text, unique_name};
use crate::i18n::t;
use crate::screens::mixer::VIDEO_DELAY_SOURCES;
use crate::screens::mixer::ui::Choice;
use crate::screens::scenes::transform::{flip, flips, item_size, turn};
use crate::screens::scenes::{CAPTURE, CaptureDevicePicker, DeviceChosen};
use crate::screens::settings;
use crate::services::engine::EngineService;
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, Palette};

/// The number fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Opacity,
    Delay,
    /// A text source's font size.
    FontSize,
    /// The width of a text source's outline.
    OutlineWidth,
    /// The item's corner radius, each corner's own, clockwise from the top left, and border width
    /// (`Shape`), in canvas pixels; and how far its edge fades out, in %.
    CornerRadius,
    Corner(usize),
    BorderWidth,
    Feather,
}

/// A number field and the value it was last filled with or sent.
struct Number {
    field: Field,
    state: Entity<InputState>,
    sent: f64,
}

/// The controls that start from the source's settings and are built again by a reset.
struct Controls {
    /// A colour source's fill, or a text source's colour.
    color: Option<Entity<ColorPickerState>>,
    /// The item's shape, how far its edge fades out, and the colour of its border.
    form: Entity<SelectState<Vec<FormChoice>>>,
    feather: Entity<SliderState>,
    border: Entity<ColorPickerState>,
    /// A text source's font family.
    font: Option<Entity<SelectState<Vec<Choice>>>>,
    /// The colour of a text source's outline.
    outline: Option<Entity<ColorPickerState>>,
    numbers: Vec<Number>,
    _subscriptions: Vec<Subscription>,
}

/// What this column changed that is not in a copy of the source from before.
#[derive(Default)]
pub struct Changed {
    /// The item's place on a canvas and its shape as they were.
    pub transform: Option<(CanvasKind, Transform)>,
    pub shape: Option<Shape>,
    /// The source's name before the dialog renamed it.
    pub name: Option<String>,
    /// A setting took the source's mixer channel away, so its volume went with it.
    pub channel_lost: bool,
}

pub struct PropertiesPanel {
    ui: Entity<StudioUi>,
    scene: SceneId,
    item: ItemId,
    /// The canvas the Studio edited when the dialog opened: Rotate and Flip act on it.
    canvas: CanvasKind,
    name: Entity<InputState>,
    url: Entity<InputState>,
    /// A text source's text; every change goes to the engine as typed.
    text: Option<Entity<TextareaState>>,
    controls: Controls,
    /// A capture source's device or window.
    device: Option<Entity<CaptureDevicePicker>>,
    /// A camera's or capture card's modes.
    modes: Option<Entity<CameraModes>>,
    /// Whether a camera's "More settings" are open.
    more: bool,
    /// The item's place and its shape before this dialog first changed them.
    transform_before: Option<Transform>,
    shape_before: Option<Shape>,
    /// See [`Changed::name`].
    name_before: Option<String>,
    /// The name as last given to the field or taken from it. The Mixer can rename the source
    /// meanwhile; a field nobody typed in does not undo that.
    named: String,
    /// See [`Changed::channel_lost`].
    channel_lost: bool,
    /// The dialog is closing: a field that loses the focus then sends nothing.
    closed: bool,
    pick_failed: bool,
    error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

/// A colour source's fill when its settings have none: libobs' default grey.
const GREY: u64 = 0xFFD1_D1D1;

/// `0xAABBGGRR`, as the scene collection format stores a colour.
fn unpack(packed: u64) -> gpui::Hsla {
    let channel = |shift: u32| ((packed >> shift) & 0xFF) as f32 / 255.;
    gpui::Rgba {
        r: channel(0),
        g: channel(8),
        b: channel(16),
        a: channel(24),
    }
    .into()
}

fn pack(color: gpui::Hsla) -> u64 {
    let rgba = color.to_rgb();
    let channel = |value: f32, shift: u32| ((value.clamp(0., 1.) * 255.).round() as u64) << shift;
    channel(rgba.r, 0) | channel(rgba.g, 8) | channel(rgba.b, 16) | channel(rgba.a, 24)
}

/// The device id stored in `source`'s settings under the key the engine names for its kind.
fn stored_device(source: &Source, cx: &App) -> Option<String> {
    let key = EngineService::global(cx)
        .with(|engine| {
            Ok(engine
                .capture_device_key(source.kind, Some(source.id))?
                .map(str::to_owned))
        })
        .ok()
        .flatten()?;
    match source.settings.get(&key)? {
        Value::Null => None,
        Value::String(value) => Some(value.clone()),
        other => Some(other.to_string()),
    }
}

fn number(value: f64) -> String {
    if value.fract() == 0. {
        format!("{value:.0}")
    } else {
        format!("{value}")
    }
}

fn setting_bool(settings: &Settings, key: &str, fallback: bool) -> bool {
    settings
        .get(key)
        .and_then(Value::as_bool)
        .unwrap_or(fallback)
}

/// Whether `kind` has modes to choose, a picture to turn and a device to keep open.
fn is_camera(kind: SourceKind) -> bool {
    matches!(kind, SourceKind::Camera | SourceKind::CaptureCard)
}

/// The setting that says whether a screen capture shows the pointer; `None` for another source.
fn cursor_key(source: &Source, cx: &App) -> Option<&'static str> {
    EngineService::global(cx)
        .with(|engine| engine.capture_cursor_key(source.kind, Some(source.id)))
        .ok()
        .flatten()
}

/// The patch that puts what the dialog offers back to how a new source of the kind starts. The
/// device, the file, the address and the text stay: without them the source shows nothing.
fn default_settings(source: &Source, cursor: Option<&'static str>) -> Settings {
    let mut patch = Settings::new();
    let mut clear = |keys: &[&str]| {
        patch.extend(keys.iter().map(|key| ((*key).to_owned(), Value::Null)));
    };
    clear(cursor.as_slice());
    match source.kind {
        SourceKind::Window | SourceKind::Game => clear(&["capture_audio"]),
        SourceKind::Color => clear(&["color"]),
        SourceKind::Media => clear(&["looping", "restart_on_activate"]),
        SourceKind::Browser => clear(&["reroute_audio"]),
        SourceKind::Text => clear(&[
            "font",
            "color",
            "opacity",
            "color1",
            "color2",
            "outline",
            "outline_size",
            OUTLINE_KEYS.0,
            OUTLINE_KEYS.1,
            "drop_shadow",
        ]),
        SourceKind::Camera | SourceKind::CaptureCard => {
            clear(&[KEEP_ACTIVE]);
            patch.extend(camera_mode_settings(None));
        }
        _ => {}
    }
    // Music loops from the start, and an alert's sound has a channel in the mixer.
    if source.kind == SourceKind::Media && draws_nothing(source.kind, &source.settings) {
        patch.insert("looping".into(), Value::Bool(true));
    }
    if source.tipgg_widget.is_some_and(|widget| widget.has_audio()) {
        patch.insert("reroute_audio".into(), Value::Bool(true));
    }
    patch
}

/// A label over its control.
fn row(label: SharedString, control: impl IntoElement, cx: &App) -> gpui::Div {
    v_flex()
        .gap(px(4.))
        .child(
            div()
                .text_size(px(12.))
                .text_color(Palette::global(cx).text_2)
                .child(label),
        )
        .child(control)
}

/// A line of explanation under a control.
fn note(text: SharedString, cx: &App) -> gpui::Div {
    div()
        .text_size(px(12.))
        .text_color(Palette::global(cx).text_2)
        .child(text)
}

impl Controls {
    fn new(
        source: &Source,
        shape: Shape,
        window: &mut Window,
        cx: &mut Context<PropertiesPanel>,
    ) -> Self {
        let mut subscriptions = Vec::new();
        let is_text = source.kind == SourceKind::Text;
        let color = matches!(source.kind, SourceKind::Color | SourceKind::Text).then(|| {
            let packed = if is_text {
                stored_text_color(&source.settings)
            } else {
                let packed = source.settings.get("color").and_then(Value::as_u64);
                packed.unwrap_or(GREY)
            };
            let state =
                cx.new(|cx| ColorPickerState::new(window, cx).default_value(unpack(packed)));
            subscriptions.push(cx.subscribe(
                &state,
                move |panel, _, ColorPickerEvent::Change(chosen): &ColorPickerEvent, cx| {
                    let Some(chosen) = chosen else { return };
                    let packed = pack(*chosen);
                    if is_text {
                        panel.patch_settings(text_color(packed), cx);
                    } else {
                        panel.patch("color", Value::from(packed), cx);
                    }
                },
            ));
            state
        });
        let font = is_text.then(|| {
            let face = font_setting(&source.settings, "face").and_then(Value::as_str);
            let face = face
                .filter(|face| !face.is_empty())
                .unwrap_or(TEXT_DEFAULTS.0);
            let choices = font_choices(face, cx);
            let row = choices.iter().position(|choice| choice.id == face);
            let state = cx.new(|cx| {
                SelectState::new(
                    choices,
                    row.map(|row| IndexPath::default().row(row)),
                    window,
                    cx,
                )
                .searchable(true)
            });
            subscriptions.push(cx.subscribe(
                &state,
                |panel, _, event: &SelectEvent<Vec<Choice>>, cx| {
                    if let SelectEvent::Confirm(Some(face)) = event {
                        panel.patch_font("face", Value::String(face.clone()), cx);
                    }
                },
            ));
            state
        });
        let outline = is_text.then(|| {
            let packed = stored_color_with_opacity(&source.settings, OUTLINE_KEYS, OUTLINE_COLOR);
            let state =
                cx.new(|cx| ColorPickerState::new(window, cx).default_value(unpack(packed)));
            subscriptions.push(cx.subscribe(
                &state,
                |panel, _, ColorPickerEvent::Change(chosen): &ColorPickerEvent, cx| {
                    if let Some(chosen) = chosen {
                        panel.patch_settings(color_with_opacity(pack(*chosen), OUTLINE_KEYS), cx);
                    }
                },
            ));
            state
        });
        let (opacity, delay) = look(source);
        let mut numbers = vec![(Field::Opacity, opacity), (Field::Delay, delay)];
        if is_text {
            let size = font_setting(&source.settings, "size").and_then(Value::as_f64);
            numbers.push((Field::FontSize, size.unwrap_or(TEXT_DEFAULTS.1)));
            let width = source.settings.get("outline_size").and_then(Value::as_f64);
            numbers.push((Field::OutlineWidth, width.unwrap_or(2.)));
        }
        numbers.extend(shape::fields(&shape));
        let forms = Form::ALL.map(|form| FormChoice {
            form,
            label: form.label(cx),
        });
        let row = forms.iter().position(|each| each.form == Form::of(&shape));
        let form = cx.new(|cx| {
            let row = row.map(|row| IndexPath::default().row(row));
            SelectState::new(forms.to_vec(), row, window, cx)
        });
        subscriptions.push(cx.subscribe_in(
            &form,
            window,
            |panel, _, event: &SelectEvent<Vec<FormChoice>>, window, cx| {
                if let SelectEvent::Confirm(Some(form)) = event {
                    let form = *form;
                    panel.reshape(|shape| *shape = form.applied_to(*shape), window, cx);
                }
            },
        ));
        let feather = cx.new(|_| {
            SliderState::new()
                .max(100.)
                .default_value(shape.feather as f32)
        });
        subscriptions.push(cx.subscribe_in(
            &feather,
            window,
            |panel, _, event: &SliderEvent, window, cx| {
                // The picture follows the drag.
                if let SliderEvent::Change(SliderValue::Single(value)) = event {
                    let value = f64::from(*value).round();
                    panel.reshape(|shape| shape.feather = value, window, cx);
                }
            },
        ));
        let border = cx.new(|cx| {
            ColorPickerState::new(window, cx).default_value(unpack(shape.border_color.into()))
        });
        subscriptions.push(cx.subscribe(
            &border,
            |panel, _, ColorPickerEvent::Change(chosen): &ColorPickerEvent, cx| {
                if let Some(chosen) = chosen {
                    let packed = pack(*chosen) as u32;
                    panel.apply_shape(cx, |shape| shape.border_color = packed);
                }
            },
        ));
        let numbers = numbers
            .into_iter()
            .map(|(field, value)| {
                let feathers = field == Field::Feather;
                let state = cx.new(|cx| {
                    let state = InputState::new(window, cx).default_value(number(value));
                    match feathers {
                        true => state.min(0.).max(100.).step(1.),
                        false => state,
                    }
                });
                subscriptions.push(cx.subscribe_in(
                    &state,
                    window,
                    move |panel, _, event: &InputEvent, window, cx| {
                        let done =
                            matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur);
                        // Its step buttons change the text and report nothing else.
                        if done || (feathers && matches!(event, InputEvent::Change)) {
                            panel.commit_number(field, cx);
                        }
                        if feathers {
                            panel.slide_feather(window, cx);
                        }
                    },
                ));
                Number {
                    field,
                    state,
                    sent: value,
                }
            })
            .collect();
        Self {
            color,
            form,
            feather,
            border,
            font,
            outline,
            numbers,
            _subscriptions: subscriptions,
        }
    }
}

/// The opacity (%) and video delay (ms) the source's filters hold.
fn look(source: &Source) -> (f64, f64) {
    let value = |kind, key| {
        source
            .filters
            .iter()
            .find(|filter| filter.kind == kind)
            .and_then(|filter| filter.settings.get(key).and_then(Value::as_f64))
    };
    let opacity = (value(FilterKind::ColorCorrection, "opacity").unwrap_or(1.) * 100.).round();
    (
        opacity,
        value(FilterKind::VideoDelay, "delay_ms").unwrap_or(0.),
    )
}

impl PropertiesPanel {
    pub fn new(
        ui: Entity<StudioUi>,
        scene: SceneId,
        item: ItemId,
        canvas: CanvasKind,
        source: &Source,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let url = source.settings.get("url").and_then(Value::as_str);
        let url = url.unwrap_or_default().to_string();
        let name = cx.new(|cx| InputState::new(window, cx).default_value(source.name.clone()));
        let url = cx.new(|cx| InputState::new(window, cx).default_value(url));
        let committed =
            |event: &InputEvent| matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur);
        let mut subscriptions = vec![
            cx.subscribe(&name, move |panel: &mut Self, _, event, cx| {
                if committed(event) {
                    panel.commit_name(cx);
                }
            }),
            cx.subscribe(&url, move |panel: &mut Self, _, event, cx| {
                if committed(event) {
                    panel.commit_url(cx);
                }
            }),
        ];
        let text = (source.kind == SourceKind::Text).then(|| {
            let typed = source.settings.get("text").and_then(Value::as_str);
            let typed = typed.unwrap_or_default().to_string();
            let state = cx.new(|cx| {
                TextareaState::new(window, cx)
                    .auto_grow(3, 8)
                    .placeholder(t(cx, "studio.properties.text.placeholder"))
                    .default_value(typed)
            });
            subscriptions.push(
                cx.subscribe(&state, |panel, state, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        let typed = state.read(cx).value().to_string();
                        panel.patch("text", Value::String(typed), cx);
                    }
                }),
            );
            state
        });
        let shape = item_of(scene, item, cx).map(|item| item.shape);
        let controls = Controls::new(source, shape.unwrap_or_default(), window, cx);
        let device = CAPTURE.contains(&source.kind).then(|| {
            let stored = stored_device(source, cx);
            let (kind, id) = (source.kind, source.id);
            let picker =
                cx.new(|cx| CaptureDevicePicker::new(kind, Some(id), false, stored, window, cx));
            subscriptions.push(cx.subscribe(
                &picker,
                move |panel, _, chosen: &DeviceChosen, cx| {
                    let mut patch = Settings::new();
                    patch.insert(
                        chosen.key.clone(),
                        chosen.device.clone().map_or(Value::Null, Value::String),
                    );
                    panel.patch_settings(patch, cx);
                    // Another device, perhaps of a collection made on another machine.
                    #[cfg(target_os = "macos")]
                    crate::platform::media_access::request_for(cx, kind);
                },
            ));
            picker
        });
        let modes = is_camera(source.kind).then(|| {
            let device = stored_device(source, cx).unwrap_or_default();
            let choice = camera_choice(source);
            let modes = cx.new(|cx| CameraModes::new(device, choice, window, cx));
            subscriptions.push(cx.subscribe(
                &modes,
                |panel, _, ModeChosen(choice): &ModeChosen, cx| {
                    panel.patch_settings(camera_mode_settings(choice.as_ref()), cx);
                },
            ));
            modes
        });
        // The lists follow what the engine has: a device and a mode chosen here or by a reset.
        let scenes = EngineState::global(cx).scenes.clone();
        subscriptions.push(
            cx.observe_in(&scenes, window, |panel: &mut Self, _, window, cx| {
                let Some(source) = panel.source(cx) else {
                    return;
                };
                let stored = stored_device(&source, cx);
                if let Some(modes) = &panel.modes {
                    let (device, choice) = (stored.clone(), camera_choice(&source));
                    modes.update(cx, |modes, cx| {
                        modes.follow(device.unwrap_or_default(), choice, window, cx)
                    });
                }
                if let Some(picker) = &panel.device {
                    picker.update(cx, |picker, cx| picker.set_value(stored, window, cx));
                }
                cx.notify();
            }),
        );
        Self {
            ui,
            scene,
            item,
            canvas,
            name,
            url,
            text,
            controls,
            device,
            modes,
            more: false,
            transform_before: None,
            shape_before: None,
            name_before: None,
            named: source.name.clone(),
            channel_lost: false,
            closed: false,
            pick_failed: false,
            error: None,
            _subscriptions: subscriptions,
        }
    }

    fn item(&self, cx: &App) -> Option<SceneItem> {
        item_of(self.scene, self.item, cx)
    }

    fn source(&self, cx: &App) -> Option<Source> {
        let id = self.item(cx)?.source;
        let mirror = EngineState::global(cx).scenes.read(cx);
        let mut sources = mirror.sources.iter();
        sources.find(|source| source.id == id).cloned()
    }

    /// Why the last change was refused, in words.
    pub fn error(&self) -> Option<SharedString> {
        self.error.clone()
    }

    fn run<T>(
        &mut self,
        cx: &mut Context<Self>,
        op: impl FnOnce(&mut Engine) -> Result<T, Error>,
    ) -> Option<T> {
        if self.closed {
            return None;
        }
        let result = engine(cx, op);
        self.error = result.as_ref().err().map(|error| error_text(cx, error));
        cx.notify();
        result.ok()
    }

    /// Sends the number typed into a field, if it is one and it changed. Whether nothing was
    /// refused.
    fn commit_number(&mut self, field: Field, cx: &mut Context<Self>) -> bool {
        let numbers = &mut self.controls.numbers;
        let Some(typed) = numbers.iter_mut().find(|each| each.field == field) else {
            return true;
        };
        let text = typed.state.read(cx).value().trim().replace(',', ".");
        let Some(value) = text.parse::<f64>().ok().filter(|value| value.is_finite()) else {
            return true;
        };
        let before = std::mem::replace(&mut typed.sent, value);
        if before == value {
            return true;
        }
        let pixels = value.clamp(0., 1000.).round();
        let done = match field {
            Field::Opacity | Field::Delay => self.apply_look(field, value, cx),
            Field::FontSize => self.patch_font("size", json!(value.clamp(1., 1024.).round()), cx),
            Field::OutlineWidth => {
                self.patch("outline_size", json!(value.clamp(1., 20.).round()), cx)
            }
            Field::CornerRadius => self.apply_shape(cx, |shape| shape.corner_radius = pixels),
            Field::Corner(corner) => self.apply_shape(cx, |shape| {
                let mut corners = shape.radii();
                corners[corner] = pixels;
                shape.corners = Some(corners);
            }),
            Field::BorderWidth => self.apply_shape(cx, |shape| shape.border_width = pixels),
            Field::Feather => {
                let percent = value.clamp(0., 100.).round();
                self.apply_shape(cx, |shape| shape.feather = percent)
            }
        };
        let numbers = &mut self.controls.numbers;
        if !done && let Some(typed) = numbers.iter_mut().find(|each| each.field == field) {
            typed.sent = before;
        }
        done
    }

    /// Has the slider follow the feathering typed beside it.
    fn slide_feather(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut numbers = self.controls.numbers.iter();
        let Some(typed) = numbers.find(|each| each.field == Field::Feather) else {
            return;
        };
        let value = typed.sent.clamp(0., 100.) as f32;
        self.controls.feather.update(cx, |slider, cx| {
            if slider.value() != SliderValue::Single(value) {
                slider.set_value(value, window, cx);
            }
        });
    }

    /// Opacity and video delay are filters of the source, so they apply at once to every scene
    /// that uses it. A filter is added the first time a value leaves its default.
    fn apply_look(&mut self, field: Field, value: f64, cx: &mut Context<Self>) -> bool {
        let Some(source) = self.source(cx) else {
            return false;
        };
        let (kind, key, value, default) = match field {
            Field::Opacity => (
                FilterKind::ColorCorrection,
                "opacity",
                json!(value.clamp(0., 100.) / 100.),
                value >= 100.,
            ),
            _ => (
                FilterKind::VideoDelay,
                "delay_ms",
                json!(value.clamp(0., 5000.).round()),
                value <= 0.,
            ),
        };
        let mut settings = Settings::new();
        settings.insert(key.into(), value);
        let existing = source
            .filters
            .iter()
            .find(|filter| filter.kind == kind)
            .map(|filter| filter.id);
        let id = source.id;
        match existing {
            Some(filter) => self
                .run(cx, |engine| {
                    engine.update_filter_settings(id, filter, settings)
                })
                .is_some(),
            None if !default => {
                let kind_key = match kind {
                    FilterKind::ColorCorrection => "colorCorrection",
                    _ => "videoDelay",
                };
                let name = unique_name(
                    &t(cx, &format!("scenes.filters.kinds.{kind_key}")),
                    source
                        .filters
                        .iter()
                        .map(|filter| filter.name.as_str())
                        .collect::<Vec<_>>(),
                );
                self.run(cx, |engine| {
                    engine.add_filter(
                        id,
                        NewFilter {
                            kind,
                            name,
                            settings,
                        },
                    )
                })
                .is_some()
            }
            None => true,
        }
    }

    /// Changes the item's corners or border. They belong to the item, not to a canvas: the
    /// same on both.
    fn apply_shape(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Shape)) -> bool {
        let Some(before) = self.item(cx).map(|item| item.shape) else {
            return false;
        };
        let mut shape = before;
        change(&mut shape);
        let (scene, item) = (self.scene, self.item);
        let done = self.run(cx, |engine| engine.set_item_shape(scene, item, shape));
        if done.is_some() {
            self.shape_before.get_or_insert(before);
        }
        done.is_some()
    }

    /// Where the item sits on the dialog's canvas, and its size there when it is
    /// known. `None` without a place there.
    fn placed(&self, cx: &App) -> Option<(Transform, Option<(f64, f64)>)> {
        let item = self.item(cx)?;
        let transform = placement(&item, self.canvas)?.transform;
        let size = EngineService::global(cx)
            .with(|engine| Ok(engine.source_size(item.source)))
            .ok()
            .flatten();
        let size = item_size(&transform, item.crop, size);
        Some((transform, size))
    }

    /// Puts the item at `after`, from `before`; undoing it is the dialog's Cancel, and the canvas'
    /// Undo once it was applied.
    fn place(&mut self, before: Transform, after: Transform, cx: &mut Context<Self>) {
        let (scene, item, canvas) = (self.scene, self.item, self.canvas);
        let placed = self.run(cx, |engine| {
            engine.set_item_transform(scene, item, canvas, after)
        });
        if placed.is_some() {
            self.transform_before.get_or_insert(before);
        }
    }

    fn commit_name(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(source) = self.source(cx) else {
            return true;
        };
        let name = self.name.read(cx).value().trim().to_string();
        if name.is_empty() || name == self.named {
            return true;
        }
        let renamed = self.run(cx, |engine| engine.rename_source(source.id, &name));
        if renamed.is_some() {
            self.name_before.get_or_insert(source.name);
            self.named = name;
        }
        renamed.is_some()
    }

    fn commit_url(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(source) = self.source(cx) else {
            return true;
        };
        // The address of a TipGG widget is never stored, so its field is not shown.
        if source.kind != SourceKind::Browser || source.tipgg_widget.is_some() {
            return true;
        }
        let stored = source.settings.get("url").and_then(Value::as_str);
        let url = self.url.read(cx).value().trim().to_string();
        if url == stored.unwrap_or_default() {
            return true;
        }
        let url = (!url.is_empty()).then_some(Value::String(url));
        self.patch("url", url.unwrap_or(Value::Null), cx)
    }

    /// Sends what is typed but not yet sent and keeps every change; turning, mirroring, the
    /// corners and the border become one step of the canvas' Undo. Whether nothing was refused: if not, the reason shows.
    pub fn apply(&mut self, cx: &mut Context<Self>) -> bool {
        let fields: Vec<Field> = self
            .controls
            .numbers
            .iter()
            .map(|each| each.field)
            .collect();
        let sent = self.commit_name(cx)
            && self.commit_url(cx)
            && fields
                .into_iter()
                .all(|field| self.commit_number(field, cx));
        if !sent {
            return false;
        }
        self.closed = true;
        let (scene, item) = (self.scene, self.item);
        let after = EngineService::global(cx).with(|engine| Look::of(engine, scene, item));
        if let Ok(after) = after {
            let transform = self.transform_before.map(|before| (self.canvas, before));
            let before = after.with(transform, self.shape_before);
            if let Some(edit) = Edit::between(scene, item, before, after) {
                self.ui.update(cx, |ui, _| ui.history.push(edit));
            }
        }
        true
    }

    /// Stops sending changes, and says what the dialog is to put back.
    pub fn discard(&mut self) -> Changed {
        self.closed = true;
        Changed {
            transform: self.transform_before.map(|before| (self.canvas, before)),
            shape: self.shape_before,
            name: self.name_before.clone(),
            channel_lost: self.channel_lost,
        }
    }

    /// Puts the source's settings, its opacity and delay, its shape and a camera's turn back to
    /// their defaults.
    pub fn reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(source) = self.source(cx) else {
            return;
        };
        self.pick_failed = false;
        self.patch_settings(default_settings(&source, cursor_key(&source, cx)), cx);
        for (kind, key) in [
            (FilterKind::ColorCorrection, "opacity"),
            (FilterKind::VideoDelay, "delay_ms"),
        ] {
            if let Some(filter) = source.filters.iter().find(|filter| filter.kind == kind) {
                let patch = Settings::from_iter([(key.to_owned(), Value::Null)]);
                self.run(cx, |engine| {
                    engine.update_filter_settings(source.id, filter.id, patch)
                });
            }
        }
        self.apply_shape(cx, |shape| *shape = Shape::default());
        let locked = self.item(cx).is_none_or(|item| item.locked);
        if is_camera(source.kind)
            && !locked
            && let Some((before, size)) = self.placed(cx)
        {
            let mut after = size.map_or(before, |size| turn(before, size, -before.rotation));
            let (across, down) = flips(&after);
            if across {
                after = flip(after, false);
            }
            if down {
                after = flip(after, true);
            }
            if after != before {
                self.place(before, after, cx);
            }
        }
        // The engine has the values now; its change set reaches the mirror a moment later.
        let service = EngineService::global(cx).clone();
        let now = service.with(|engine| {
            let mut sources = engine.sources().iter();
            Ok(sources.find(|each| each.id == source.id).cloned())
        });
        if let Ok(Some(now)) = now {
            self.controls = Controls::new(&now, Shape::default(), window, cx);
        }
    }

    /// Asks for a file in the system's open panel and stores it; a cancelled panel changes nothing.
    fn choose_file(&mut self, kind: FileKind, key: &'static str, cx: &mut Context<Self>) {
        self.pick_failed = false;
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |panel, cx| {
            let picked = paths.await;
            panel
                .update(cx, |panel, cx| match picked {
                    Ok(Ok(Some(paths))) => {
                        let Some(path) = paths
                            .first()
                            .and_then(|path| path.to_str())
                            .map(str::to_string)
                        else {
                            return;
                        };
                        // shortcut: gpui's open panel takes no file-type filter, so a file the
                        // engine cannot open is refused here instead of being hidden there.
                        if !kind.accepts(&path) {
                            panel.pick_failed = true;
                            cx.notify();
                            return;
                        }
                        panel.patch(key, Value::String(path), cx);
                    }
                    Ok(Ok(None)) => {}
                    _ => {
                        panel.pick_failed = true;
                        cx.notify();
                    }
                })
                .ok();
        })
        .detach();
    }

    /// A file's path and the button that chooses another. The path can come from an imported
    /// collection: text only.
    fn file_row(
        &self,
        path: &str,
        (shown, choose): (&'static str, &'static str),
        kind: FileKind,
        key: &'static str,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let p = Palette::global(cx);
        let file = |key: &str| t(cx, &format!("studio.properties.file.{key}"));
        let empty = path.is_empty();
        let full: SharedString = path.to_owned().into();
        h_flex()
            .gap(px(12.))
            .flex_wrap()
            .child(
                div()
                    .id(shown)
                    .debug_selector(move || shown.into())
                    .flex_1()
                    .min_w(px(200.))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis_start()
                    .text_color(if empty { p.text_2 } else { p.text })
                    // A long path starts with "…", so its file's name shows; the whole one shows on hover.
                    .when(!empty, |this| {
                        let full = full.clone();
                        this.tooltip(move |window, cx| Tooltip::new(full.clone()).build(window, cx))
                    })
                    .child(if empty { file("none") } else { full }),
            )
            .child(
                Button::new(choose)
                    .label(file(if empty { "choose" } else { "change" }))
                    .debug_selector(move || choose.into())
                    .h(px(CONTROL_HEIGHT))
                    .on_click(cx.listener(move |panel, _, _, cx| panel.choose_file(kind, key, cx))),
            )
    }

    fn patch(&mut self, key: &'static str, value: Value, cx: &mut Context<Self>) -> bool {
        self.patch_settings(Settings::from_iter([(key.to_owned(), value)]), cx)
    }

    fn patch_settings(&mut self, patch: Settings, cx: &mut Context<Self>) -> bool {
        let Some(id) = self.item(cx).map(|item| item.source) else {
            return false;
        };
        let lost = self.run(cx, |engine| {
            let has_channel = |engine: &Engine| {
                let mut sources = engine.sources().iter();
                sources.any(|source| source.id == id && source.audio.is_some())
            };
            let had = has_channel(engine);
            engine.update_source_settings(id, patch)?;
            Ok(had && !has_channel(engine))
        });
        self.channel_lost |= lost == Some(true);
        lost.is_some()
    }

    fn field(
        &self,
        which: Field,
        label: SharedString,
        unit: Option<&'static str>,
        disabled: bool,
        cx: &App,
    ) -> Option<AnyElement> {
        let p = Palette::global(cx);
        let mut numbers = self.controls.numbers.iter();
        let state = &numbers.find(|each| each.field == which)?.state;
        Some(
            v_flex()
                .debug_selector(move || format!("field-{which:?}"))
                .gap(px(4.))
                .min_w(px(100.))
                .flex_1()
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(p.text_2)
                        .child(label.clone()),
                )
                .child(
                    Input::new(state)
                        .aria_label(label)
                        .disabled(disabled)
                        .min_h(px(CONTROL_HEIGHT))
                        .when_some(unit, |input, unit| {
                            input.suffix(div().text_color(p.text_2).child(unit))
                        }),
                )
                .into_any_element(),
        )
    }
}

/// One card of the column: a bordered surface under an uppercase heading.
fn card(title: SharedString, tipgg: bool, cx: &App) -> gpui::Div {
    let p = Palette::global(cx);
    let border = if tipgg { p.accent_border } else { p.border };
    v_flex()
        .border_1()
        .border_color(border)
        .bg(p.surface)
        .child(
            div()
                .px(px(16.))
                .py(px(12.))
                .border_b_1()
                .border_color(border)
                .text_size(px(12.))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(if tipgg { p.accent } else { p.text_2 })
                .when(tipgg, |this| this.bg(p.accent_tint))
                .child(title.to_uppercase()),
        )
}

fn card_body() -> gpui::Div {
    v_flex().gap(px(12.)).p(px(16.))
}

fn item_of(scene: SceneId, item: ItemId, cx: &App) -> Option<SceneItem> {
    let mirror = EngineState::global(cx).scenes.read(cx);
    let scene = mirror.scenes.iter().find(|each| each.id == scene)?;
    scene.items.iter().find(|each| each.id == item).cloned()
}

impl PropertiesPanel {
    /// What a source of the kind has besides its device: its file, address, colour or text.
    fn page(&self, source: &Source, cx: &Context<Self>) -> Option<AnyElement> {
        let p = Palette::global(cx);
        let switched = |key: &str, fallback| setting_bool(&source.settings, key, fallback);
        Some(match source.kind {
            SourceKind::Unknown => div()
                .text_color(p.text_2)
                .child(format!(
                    "{} {}",
                    t(cx, "scenes.sourceProperties.properties.unknown"),
                    source.obs_id
                ))
                .into_any_element(),
            SourceKind::Browser => {
                let prop = |key: &str| t(cx, &format!("scenes.sourceProperties.properties.{key}"));
                v_flex()
                    .gap(px(12.))
                    .child(if source.tipgg_widget.is_some() {
                        div().text_color(p.text_2).child(prop("tipggAddress"))
                    } else {
                        let field = Input::new(&self.url)
                            .aria_label(prop("url"))
                            .min_h(px(CONTROL_HEIGHT));
                        row(prop("url"), field, cx).debug_selector(|| "url-field".into())
                    })
                    .child(
                        Switch::new("reroute")
                            .checked(switched("reroute_audio", false))
                            .label(prop("reroute"))
                            .on_click(cx.listener(|panel, on: &bool, _, cx| {
                                let value = if *on { Value::Bool(true) } else { Value::Null };
                                panel.patch("reroute_audio", value, cx);
                            })),
                    )
                    .into_any_element()
            }
            SourceKind::Color => {
                let label = t(cx, "studio.properties.color.label");
                div()
                    .debug_selector(|| "color-source-color".into())
                    .child(
                        ColorPicker::new(self.controls.color.as_ref()?)
                            .label(label.clone())
                            .accessibility_label(label),
                    )
                    .into_any_element()
            }
            SourceKind::Text => self.text_page(source, cx)?,
            SourceKind::Image | SourceKind::Media => {
                let key = file_key(source.kind);
                let media = source.kind == SourceKind::Media;
                let kind = if media {
                    FileKind::Media
                } else {
                    FileKind::Image
                };
                let path = source.settings.get(key).and_then(Value::as_str);
                let file = |key: &str| t(cx, &format!("studio.properties.file.{key}"));
                let switch = |id: &'static str, key: &'static str, fallback: bool| {
                    Switch::new(id)
                        .checked(switched(key, fallback))
                        .label(file(id))
                        .on_click(cx.listener(move |panel, on: &bool, _, cx| {
                            panel.patch(key, Value::Bool(*on), cx);
                        }))
                };
                let ids = ("file-path", "choose-file");
                v_flex()
                    .gap(px(12.))
                    .child(self.file_row(path.unwrap_or_default(), ids, kind, key, cx))
                    .when(self.pick_failed, |this| {
                        this.child(ErrorLine(file("failed")))
                    })
                    .when(media, |this| {
                        this.child(switch("loop", "looping", false)).child(switch(
                            "restart",
                            "restart_on_activate",
                            true,
                        ))
                    })
                    .into_any_element()
            }
            _ => return None,
        })
    }

    /// Rotate and Flip of a camera's item, around its middle. `None` without a place on the canvas.
    fn adjustments(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let (transform, size) = self.placed(cx)?;
        let adjust = |key: &str| t(cx, &format!("studio.properties.adjust.{key}"));
        let locked = self.item(cx).is_some_and(|item| item.locked);
        // The next quarter turn, from wherever the item was turned to.
        let next = ((transform.rotation / 90.).floor() + 1.) * 90.;
        let turned = size.map(|size| turn(transform, size, next - transform.rotation));
        let why = if locked {
            Some("studio.bar.locked")
        } else if turned.is_none() {
            Some("studio.bar.sizeFollowsSource")
        } else {
            None
        };
        let controls = h_flex()
            .gap(px(16.))
            .flex_wrap()
            .child(
                Button::new("rotate")
                    .debug_selector(|| "properties-rotate".into())
                    .label(adjust("rotate"))
                    .h(px(CONTROL_HEIGHT))
                    .disabled(locked || turned.is_none())
                    .on_click(cx.listener(move |panel, _, _, cx| {
                        if let Some(after) = turned {
                            panel.place(transform, after, cx);
                        }
                    })),
            )
            .child(div().child(format!("{}°", number(transform.rotation))))
            .child(
                div().debug_selector(|| "properties-flip".into()).child(
                    Switch::new("flip")
                        .checked(flips(&transform).0)
                        .disabled(locked)
                        .label(adjust("flip"))
                        .on_click(cx.listener(move |panel, _: &bool, _, cx| {
                            panel.place(transform, flip(transform, false), cx);
                        })),
                ),
            );
        Some(
            row(adjust("title"), controls, cx)
                .when_some(why, |this, why| this.child(note(t(cx, why), cx)))
                .into_any_element(),
        )
    }

    fn general(&self, source: &Source, cx: &Context<Self>) -> gpui::Div {
        let p = *Palette::global(cx);
        let mirror = EngineState::global(cx).scenes.read(cx);
        let cannot_run = mirror.unavailable_sources.contains(&source.id);
        let unavailable = |key: &str| t(cx, &format!("common.sourceUnavailable.{key}"));
        let window_like = matches!(source.kind, SourceKind::Window | SourceKind::Game);
        let cursor = cursor_key(source, cx);
        card(t(cx, "studio.properties.general"), false, cx).child(
            card_body()
                .when(source.tipgg_widget.is_some() || cannot_run, |this| {
                    this.child(
                        h_flex()
                            .gap(px(8.))
                            .when(source.tipgg_widget.is_some(), |this| {
                                this.child(MonoTag::new("TipGG", Some(p.accent)))
                            })
                            .when(cannot_run, |this| {
                                this.child(MonoTag::new(unavailable("tag"), Some(p.pending)))
                            }),
                    )
                })
                .when(cannot_run, |this| {
                    this.child(
                        div()
                            .border_l_2()
                            .border_color(p.pending)
                            .pl(px(12.))
                            .text_color(p.text_2)
                            .child(format!(
                                "{}. {} {}",
                                unavailable("tag"),
                                unavailable("why"),
                                unavailable("fix")
                            )),
                    )
                })
                .child({
                    let label = t(cx, "studio.properties.name");
                    let field = Input::new(&self.name)
                        .aria_label(label.clone())
                        .min_h(px(CONTROL_HEIGHT));
                    row(label, field, cx).debug_selector(|| "properties-name".into())
                })
                .when(is_camera(source.kind), |this| {
                    this.children(self.adjustments(cx))
                })
                .children(self.device.clone())
                .children(self.modes.clone())
                .when_some(cursor, |this, key| {
                    this.child(
                        h_flex().child(
                            div().debug_selector(|| "capture-cursor".into()).child(
                                Checkbox::new("capture-cursor")
                                    .checked(setting_bool(&source.settings, key, true))
                                    .label(t(cx, "studio.properties.cursor"))
                                    .on_click(cx.listener(move |panel, on: &bool, _, cx| {
                                        panel.patch(key, Value::Bool(*on), cx);
                                    })),
                            ),
                        ),
                    )
                })
                .when(window_like, |this| {
                    this.child(
                        div().debug_selector(|| "capture-audio".into()).child(
                            Switch::new("capture-audio")
                                .checked(setting_bool(&source.settings, "capture_audio", false))
                                .label(t(cx, "studio.properties.device.captureAudio"))
                                .on_click(cx.listener(|panel, on: &bool, _, cx| {
                                    panel.patch("capture_audio", Value::Bool(*on), cx);
                                })),
                        ),
                    )
                })
                .children(self.page(source, cx)),
        )
    }

    fn look(&self, source: &Source, cx: &Context<Self>) -> gpui::Div {
        let look = |key: &str| t(cx, &format!("studio.properties.look.{key}"));
        let delay = VIDEO_DELAY_SOURCES.contains(&source.kind);
        card(look("title"), false, cx).child(
            card_body()
                .children(self.field(Field::Opacity, look("opacity"), Some("%"), false, cx))
                .when(delay, |this| {
                    this.children(self.field(Field::Delay, look("delay"), Some("ms"), false, cx))
                })
                .child(note(look("note"), cx)),
        )
    }

    /// Whether a camera keeps its device open in scenes that do not show it.
    fn performance(source: &Source, cx: &Context<Self>) -> gpui::Div {
        let keep = |key: &str| t(cx, &format!("studio.properties.keepActive.{key}"));
        card(t(cx, "studio.properties.performance"), false, cx).child(
            card_body()
                .child(
                    div().debug_selector(|| "keep-active".into()).child(
                        Switch::new("keep-active")
                            .checked(setting_bool(&source.settings, KEEP_ACTIVE, false))
                            .label(keep("label"))
                            .on_click(cx.listener(|panel, on: &bool, _, cx| {
                                let value = if *on { Value::Bool(true) } else { Value::Null };
                                panel.patch(KEEP_ACTIVE, value, cx);
                            })),
                    ),
                )
                .child(note(keep("help"), cx)),
        )
    }
}

impl Render for PropertiesPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let Some(source) = self.source(cx) else {
            return div().into_any_element();
        };
        let camera = is_camera(source.kind);
        let draws = !draws_nothing(source.kind, &source.settings);
        let more = (camera && draws).then(|| {
            let icon = if self.more {
                "chevron-up"
            } else {
                "chevron-down"
            };
            Button::new("more-settings")
                .debug_selector(|| "more-settings".into())
                .label(t(cx, "studio.properties.more"))
                .icon(gpui_component::Icon::empty().path(format!("icons/{icon}.svg")))
                .aria_expanded(self.more)
                .h(px(CONTROL_HEIGHT))
                .on_click(cx.listener(|panel, _, _, cx| {
                    panel.more = !panel.more;
                    cx.notify();
                }))
        });
        let tipgg = source.tipgg_widget.is_some().then(|| {
            card(t(cx, "studio.properties.tipgg.title"), true, cx).child(
                card_body().child(
                    h_flex()
                        .gap(px(16.))
                        .flex_wrap()
                        .justify_between()
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(200.))
                                .child(t(cx, "studio.properties.tipgg.note")),
                        )
                        .child(
                            Button::new("open-tipgg")
                                .label(t(cx, "studio.properties.tipgg.open"))
                                .h(px(CONTROL_HEIGHT))
                                .on_click(|_, _, cx| {
                                    navigate(Route::Settings(settings::Page::Tipgg), cx);
                                }),
                        ),
                ),
            )
        });
        // A source that only sounds has its filters in the Mixer.
        let mixer = (!draws).then(|| {
            let id = source.id;
            let filters = |key: &str| t(cx, &format!("scenes.sourceProperties.filters.{key}"));
            card(filters("title"), false, cx).child(
                card_body()
                    .child(div().text_color(p.text_2).child(filters("audioOnly")))
                    .child(
                        Button::new("open-audio-filters")
                            .debug_selector(|| "open-audio-filters".into())
                            .h(px(CONTROL_HEIGHT))
                            .label(filters("openMixer"))
                            .on_click(move |_, _, cx| crate::screens::mixer::open_filters(id, cx)),
                    ),
            )
        });
        v_flex()
            .gap(px(16.))
            .child(self.general(&source, cx))
            .when(camera, |this| this.child(Self::performance(&source, cx)))
            .children(tipgg)
            .children(mixer)
            .children(more)
            .when(draws && (!camera || self.more), |this| {
                this.child(self.look(&source, cx)).child(self.shape(cx))
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::text::{stored_text_color, text_color};
    use super::{GREY, pack, unpack};

    #[test]
    fn a_colour_goes_through_the_picker_and_back_unchanged() {
        // Half-transparent orange, stored blue-green-red.
        for packed in [GREY, 0x80_00_80_FF, 0xFF_00_00_00, 0x00_FF_FF_FF] {
            assert_eq!(pack(unpack(packed)), packed, "{packed:#010x}");
        }
    }

    #[test]
    fn a_text_colour_goes_to_the_keys_the_engine_reads_and_back() {
        // Opaque red and half-transparent white, as `0xAABBGGRR`.
        for packed in [0xFF00_00FF_u64, 0x80FF_FFFF] {
            let settings = text_color(packed);
            let key = if cfg!(target_os = "windows") {
                "color"
            } else {
                "color1"
            };
            assert!(settings.contains_key(key), "{settings:?}");
            let back = stored_text_color(&settings);
            // Windows keeps the alpha as a whole percent.
            assert_eq!(back & 0xFF_FFFF, packed & 0xFF_FFFF);
            assert!(
                ((back >> 24) as i64 - (packed >> 24) as i64).abs() <= 2,
                "{back:#x}"
            );
        }
    }
}
