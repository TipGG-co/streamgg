//! The source properties popup over the Studio, opened from the source menu and a double-click on
//! a row. It is where position and size are typed in. A floating panel, so the preview and the
//! rest of the Studio stay in sight. A capture source's device
//! is chosen with the Scenes screen's `CaptureDevicePicker`, its video filters with the Mixer's
//! `FilterChain`; an audio-only source links to its audio filters in the Mixer.

use std::cell::Cell;
use std::rc::Rc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Context, DispatchPhase, Entity, FocusHandle,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, PathPromptOptions, Pixels, Point, Render, SharedString,
    StatefulInteractiveElement as _, Styled, Subscription, Window, div, point, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::color_picker::{ColorPicker, ColorPickerEvent, ColorPickerState};
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::switch::Switch;
use gpui_component::tooltip::Tooltip;
use gpui_component::{Disableable as _, IndexPath, h_flex, v_flex};
use serde_json::{Value, json};
use streamgg_engine::{
    CanvasKind, Engine, Error, FilterKind, ItemId, NewFilter, SceneId, Settings, Shape, Sizing,
    Source, SourceKind, Transform,
};

use super::canvas::{canvas_listener, measure};
use super::engine;
use super::history::Entry;
use super::source_file::{FileKind, draws_nothing, file_key};
use super::ui::{StudioUi, placement};
use crate::app::{Route, navigate};
use crate::components::{ErrorLine, MonoTag, error_text, keyboard_stop, unique_name};
use crate::i18n::{t, t_args};
use crate::screens::mixer::ui::Choice;
use crate::screens::mixer::{FilterChain, VIDEO_DELAY_SOURCES};
use crate::screens::scenes::transform::{center_on_canvas, fit_to_canvas};
use crate::screens::scenes::{CAPTURE, CaptureDevicePicker, DeviceChosen};
use crate::screens::settings;
use crate::services::engine::EngineService;
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, DISPLAY, MONO, Palette, SANS};

/// The number fields of the Position and Look cards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    X,
    Y,
    Width,
    Height,
    Rotation,
    Opacity,
    Delay,
    /// A text source's font size.
    FontSize,
    /// The width of a text source's outline.
    OutlineWidth,
    /// The item's corner radius and border width (`Shape`), in canvas pixels.
    CornerRadius,
    BorderWidth,
}

pub struct PropertiesPanel {
    ui: Entity<StudioUi>,
    pub scene: SceneId,
    pub item: ItemId,
    /// The canvas whose position the panel shows and saves: the one the Studio edits.
    pub canvas: CanvasKind,
    /// Whether the item has a place on `canvas`; an item not yet on the vertical canvas has none.
    placed: bool,
    name: Entity<InputState>,
    url: Entity<InputState>,
    /// A text source's text; every change goes to the engine as typed.
    text: Option<Entity<TextareaState>>,
    /// A colour source's fill, or a text source's colour.
    color: Option<Entity<ColorPickerState>>,
    /// The colour of the item's border.
    border: Entity<ColorPickerState>,
    /// A text source's font family.
    font: Option<Entity<SelectState<Vec<Choice>>>>,
    /// The colour of a text source's outline.
    outline: Option<Entity<ColorPickerState>>,
    numbers: Vec<(Field, Entity<InputState>)>,
    /// The position as typed; it goes to the engine on Enter or when its field loses focus.
    draft: Transform,
    current: Transform,
    pick_failed: bool,
    error: Option<SharedString>,
    /// A capture source's device or window.
    device: Option<Entity<CaptureDevicePicker>>,
    /// The video filters of a source that draws something.
    filters: Option<Entity<FilterChain>>,
    /// Focused when the panel opens, so Escape closes it before anything in it was clicked.
    focus: FocusHandle,
    /// The Studio area the panel floats in, as last drawn.
    area: Rc<Cell<gpui::Size<Pixels>>>,
    /// While the title bar drags the panel: where the pointer and the panel started.
    moving: Option<(Point<Pixels>, Point<Pixels>)>,
    /// While the corner resizes the panel: where the pointer started and the panel's size then.
    resizing: Option<(Point<Pixels>, gpui::Size<Pixels>)>,
    _subscriptions: Vec<Subscription>,
}

/// The panel's width at first; it starts as tall as the Studio lets it be.
const PANEL_WIDTH: f32 = 560.;
/// The smallest size the corner resizes it to.
const MIN_WIDTH: f32 = 320.;
const MIN_HEIGHT: f32 = 160.;
/// The panel keeps this far inside the Studio area.
const MARGIN: f32 = 16.;
/// How far an arrow key moves the focused title bar.
const KEY_STEP: f32 = 10.;

/// The panel's size in an `area`-sized Studio, the one asked for (the first size when `None`)
/// kept between the smallest size and the area less its margins.
fn panel_size(area: gpui::Size<Pixels>, asked: Option<gpui::Size<Pixels>>) -> gpui::Size<Pixels> {
    let room = gpui::size(area.width - px(2. * MARGIN), area.height - px(2. * MARGIN));
    let asked = asked.unwrap_or(gpui::size(px(PANEL_WIDTH), room.height));
    let fit = |value: Pixels, least: f32, room: Pixels| value.max(px(least)).min(room).max(px(0.));
    gpui::size(
        fit(asked.width, MIN_WIDTH, room.width),
        fit(asked.height, MIN_HEIGHT, room.height),
    )
}

/// Where a `size` panel asked to be `at` (centred when `None`) stays inside `area`.
fn panel_origin(
    at: Option<Point<Pixels>>,
    area: gpui::Size<Pixels>,
    size: gpui::Size<Pixels>,
) -> Point<Pixels> {
    let at = at.unwrap_or(point(
        (area.width - size.width) / 2.,
        (area.height - size.height) / 2.,
    ));
    let clamp = |value: Pixels, room: Pixels| value.min(room - px(MARGIN)).max(px(MARGIN));
    point(
        clamp(at.x, area.width - size.width),
        clamp(at.y, area.height - size.height),
    )
}

/// What an absent setting of a text source is: the engine's default face and size here.
#[cfg(target_os = "windows")]
const TEXT_DEFAULTS: (&str, f64) = ("Arial", 36.);
#[cfg(not(target_os = "windows"))]
const TEXT_DEFAULTS: (&str, f64) = ("Helvetica", 32.);

/// The bits of a text source's `font.flags`.
const BOLD: u64 = 1;
const ITALIC: u64 = 2;

/// The settings that make a text source show a file's text: the switch and the file, which the
/// source types of the two systems name differently.
#[cfg(target_os = "windows")]
const TEXT_FILE: (&str, &str) = ("read_from_file", "file");
#[cfg(not(target_os = "windows"))]
const TEXT_FILE: (&str, &str) = ("from_file", "text_file");

/// The outline's colour when the settings name none, as each system's source type draws it:
/// white in GDI+'s, black in FreeType's.
#[cfg(target_os = "windows")]
const OUTLINE_COLOR: u64 = 0xFF_FFFF;
#[cfg(not(target_os = "windows"))]
const OUTLINE_COLOR: u64 = 0;

/// A colour (`0xAABBGGRR`) as the settings `color` (`0xBBGGRR`) and `opacity` (%) keep it.
fn color_with_opacity(packed: u64, (color, opacity): (&str, &str)) -> Settings {
    let mut settings = Settings::new();
    settings.insert(color.into(), json!(packed & 0xFF_FFFF));
    let percent = ((packed >> 24) & 0xFF) as f64 / 255. * 100.;
    settings.insert(opacity.into(), json!(percent.round()));
    settings
}

/// The colour that `color` (`0xBBGGRR`, `fallback` when absent) and `opacity` (%) keep, as
/// `0xAABBGGRR`.
fn stored_color_with_opacity(
    settings: &Settings,
    (color, opacity): (&str, &str),
    fallback: u64,
) -> u64 {
    let rgb = settings
        .get(color)
        .and_then(Value::as_u64)
        .unwrap_or(fallback)
        & 0xFF_FFFF;
    let percent = settings.get(opacity).and_then(Value::as_f64);
    let alpha = (percent.unwrap_or(100.).clamp(0., 100.) / 100. * 255.).round() as u64;
    rgb | alpha << 24
}

/// The settings of a text source's outline colour, on both systems.
const OUTLINE_KEYS: (&str, &str) = ("outline_color", "outline_opacity");

/// The settings a text source's colour (`0xAABBGGRR`) is kept in on this system: the Windows
/// text source reads `color` (`0xBBGGRR`) and `opacity` (%).
#[cfg(target_os = "windows")]
fn text_color(packed: u64) -> Settings {
    color_with_opacity(packed, ("color", "opacity"))
}

/// The macOS text source reads the two ends of a gradient, `color1` and `color2`; one colour here.
#[cfg(not(target_os = "windows"))]
fn text_color(packed: u64) -> Settings {
    let mut settings = Settings::new();
    settings.insert("color1".into(), json!(packed));
    settings.insert("color2".into(), json!(packed));
    settings
}

/// A text source's colour as `0xAABBGGRR`, white when it has none.
#[cfg(target_os = "windows")]
fn stored_text_color(settings: &Settings) -> u64 {
    stored_color_with_opacity(settings, ("color", "opacity"), 0xFF_FFFF)
}

#[cfg(not(target_os = "windows"))]
fn stored_text_color(settings: &Settings) -> u64 {
    settings
        .get("color1")
        .and_then(Value::as_u64)
        .unwrap_or(0xFFFF_FFFF)
}

/// A key of a text source's `font` object.
fn font_setting<'a>(settings: &'a Settings, key: &str) -> Option<&'a Value> {
    settings.get("font")?.as_object()?.get(key)
}

/// The font families the engine can draw a text source in: the system's. The app's bundled fonts
/// are registered with gpui only, so the engine would not find them.
fn font_choices(stored: &str, cx: &App) -> Vec<Choice> {
    let mut names: Vec<String> = cx
        .text_system()
        .all_font_names()
        .into_iter()
        .filter(|name| ![SANS, MONO, DISPLAY].contains(&name.as_str()))
        .collect();
    if !names.iter().any(|name| name == stored) {
        names.insert(0, stored.to_owned());
    }
    names
        .into_iter()
        .map(|name| Choice {
            label: name.clone().into(),
            id: name,
        })
        .collect()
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

impl PropertiesPanel {
    pub fn new(
        ui: Entity<StudioUi>,
        scene: SceneId,
        item: ItemId,
        canvas: CanvasKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mirror = EngineState::global(cx).scenes.read(cx);
        let found = mirror
            .scenes
            .iter()
            .find(|each| each.id == scene)
            .and_then(|scene| scene.items.iter().find(|each| each.id == item))
            .and_then(|item| {
                Some((
                    placement(item, canvas).map(|placement| placement.transform),
                    item.horizontal.transform,
                    mirror.sources.iter().find(|s| s.id == item.source)?.clone(),
                    item.shape,
                ))
            });
        let (placed, horizontal, source, shape) =
            found.expect("the panel opens for an item that exists");
        // Unplaced, the position card is hidden; the horizontal transform only fills the fields.
        let current = placed.unwrap_or(horizontal);
        let url = source
            .settings
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let name = cx.new(|cx| InputState::new(window, cx).default_value(source.name.clone()));
        let url = cx.new(|cx| InputState::new(window, cx).default_value(url));
        let mut subscriptions = vec![
            cx.subscribe(&name, |panel, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    panel.commit_name(cx);
                }
                cx.notify()
            }),
            cx.subscribe(&url, |_, _, _: &InputEvent, cx| cx.notify()),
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
        let (opacity, delay) = Self::look(&source);
        let box_size = match current.sizing {
            Sizing::Box { width, height, .. } => Some((width, height)),
            Sizing::Scale { .. } => None,
        };
        let mut numbers = vec![(Field::X, current.x), (Field::Y, current.y)];
        if let Some((width, height)) = box_size {
            numbers.extend([(Field::Width, width), (Field::Height, height)]);
        }
        numbers.extend([
            (Field::Rotation, current.rotation),
            (Field::Opacity, opacity),
            (Field::Delay, delay),
        ]);
        if is_text {
            let size = font_setting(&source.settings, "size").and_then(Value::as_f64);
            numbers.push((Field::FontSize, size.unwrap_or(TEXT_DEFAULTS.1)));
            let width = source.settings.get("outline_size").and_then(Value::as_f64);
            numbers.push((Field::OutlineWidth, width.unwrap_or(2.)));
        }
        numbers.extend([
            (Field::CornerRadius, shape.corner_radius),
            (Field::BorderWidth, shape.border_width),
        ]);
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
                let state = cx.new(|cx| InputState::new(window, cx).default_value(number(value)));
                subscriptions.push(cx.subscribe(
                    &state,
                    move |panel, state, event: &InputEvent, cx| {
                        panel.typed(field, &state, event, cx)
                    },
                ));
                (field, state)
            })
            .collect();
        let device = CAPTURE.contains(&source.kind).then(|| {
            let stored = stored_device(&source, cx);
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
                    panel.run(cx, |engine| engine.update_source_settings(id, patch));
                    // Another device, perhaps of a collection made on another machine.
                    #[cfg(target_os = "macos")]
                    crate::platform::media_access::request_for(cx, kind);
                },
            ));
            picker
        });
        let filters = (!draws_nothing(source.kind, &source.settings)).then(|| {
            let id = source.id;
            cx.new(|cx| FilterChain::new(id, false, false, window, cx))
        });
        // A device chosen elsewhere (the engine, the Scenes screen) shows here too, and so does a
        // move on the canvas behind the panel: the fields follow it until the user types.
        let scenes = EngineState::global(cx).scenes.clone();
        subscriptions.push(
            cx.observe_in(&scenes, window, |panel: &mut Self, _, window, cx| {
                if let Some(moved) = panel.transform(cx).filter(|now| *now != panel.current) {
                    let untouched = panel.draft == panel.current;
                    panel.current = moved;
                    if untouched {
                        panel.set_draft(moved, window, cx);
                    }
                }
                let (Some(picker), Some(source)) = (panel.device.clone(), panel.source(cx)) else {
                    return;
                };
                let stored = stored_device(&source, cx);
                picker.update(cx, |picker, cx| picker.set_value(stored, window, cx));
            }),
        );
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        Self {
            ui,
            scene,
            item,
            canvas,
            placed: placed.is_some(),
            name,
            url,
            text,
            color,
            border,
            font,
            outline,
            numbers,
            draft: current,
            current,
            pick_failed: false,
            error: None,
            device,
            filters,
            focus,
            area: Rc::default(),
            moving: None,
            resizing: None,
            _subscriptions: subscriptions,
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

    fn source(&self, cx: &App) -> Option<Source> {
        let mirror = EngineState::global(cx).scenes.read(cx);
        let scene = mirror.scenes.iter().find(|scene| scene.id == self.scene)?;
        let item = scene.items.iter().find(|item| item.id == self.item)?;
        mirror
            .sources
            .iter()
            .find(|source| source.id == item.source)
            .cloned()
    }

    /// Where the item sits on the panel's canvas now.
    fn transform(&self, cx: &App) -> Option<Transform> {
        let mirror = EngineState::global(cx).scenes.read(cx);
        let scene = mirror.scenes.iter().find(|scene| scene.id == self.scene)?;
        let item = scene.items.iter().find(|item| item.id == self.item)?;
        placement(item, self.canvas).map(|placement| placement.transform)
    }

    fn locked(&self, cx: &App) -> bool {
        let mirror = EngineState::global(cx).scenes.read(cx);
        mirror
            .scenes
            .iter()
            .find(|scene| scene.id == self.scene)
            .and_then(|scene| scene.items.iter().find(|item| item.id == self.item))
            .is_some_and(|item| item.locked)
    }

    fn run<T>(
        &mut self,
        cx: &mut Context<Self>,
        op: impl FnOnce(&mut Engine) -> Result<T, Error>,
    ) -> Option<T> {
        let result = engine(cx, op);
        self.error = result.as_ref().err().map(|error| error_text(cx, error));
        cx.notify();
        result.ok()
    }

    /// A number typed into a field: the position goes into the draft as typed; the draft, the
    /// look and the font size apply on Enter or when the field loses focus.
    fn typed(
        &mut self,
        field: Field,
        state: &Entity<InputState>,
        event: &InputEvent,
        cx: &mut Context<Self>,
    ) {
        let commit = matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur);
        let text = state.read(cx).value();
        let Ok(value) = text.trim().replace(',', ".").parse::<f64>() else {
            return;
        };
        if !value.is_finite() {
            return;
        }
        let mut draft = self.draft;
        match (field, &mut draft.sizing) {
            (Field::X, _) => draft.x = value,
            (Field::Y, _) => draft.y = value,
            (Field::Rotation, _) => draft.rotation = value,
            (Field::Width, Sizing::Box { width, .. }) => *width = value.max(1.),
            (Field::Height, Sizing::Box { height, .. }) => *height = value.max(1.),
            (Field::Opacity | Field::Delay, _) => {
                if commit {
                    self.apply_look(field, value, cx);
                }
                return;
            }
            (Field::FontSize, _) => {
                if commit {
                    self.patch_font("size", json!(value.clamp(1., 1024.).round()), cx);
                }
                return;
            }
            (Field::OutlineWidth, _) => {
                if commit {
                    self.patch("outline_size", json!(value.clamp(1., 20.).round()), cx);
                }
                return;
            }
            (Field::CornerRadius | Field::BorderWidth, _) => {
                if commit {
                    let pixels = value.clamp(0., 1000.).round();
                    self.apply_shape(cx, |shape| match field {
                        Field::CornerRadius => shape.corner_radius = pixels,
                        _ => shape.border_width = pixels,
                    });
                }
                return;
            }
            _ => return,
        }
        if draft != self.draft {
            self.draft = draft;
            cx.notify();
        }
        if commit {
            self.commit_position(cx);
        }
    }

    /// Opacity and video delay are filters of the source, so they apply at once to every scene
    /// that uses it. A filter is added the first time a value leaves its default.
    fn apply_look(&mut self, field: Field, value: f64, cx: &mut Context<Self>) {
        let Some(source) = self.source(cx) else {
            return;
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
            Some(filter) => {
                self.run(cx, |engine| {
                    engine.update_filter_settings(id, filter, settings)
                });
            }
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
                });
            }
            None => {}
        }
    }

    /// The item's corners and border now.
    fn shape(&self, cx: &App) -> Option<Shape> {
        let mirror = EngineState::global(cx).scenes.read(cx);
        let scene = mirror.scenes.iter().find(|scene| scene.id == self.scene)?;
        let item = scene.items.iter().find(|item| item.id == self.item)?;
        Some(item.shape)
    }

    /// Changes the item's corners or border. They belong to the item, not to a canvas: the
    /// same on both.
    fn apply_shape(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Shape)) {
        let Some(mut shape) = self.shape(cx) else {
            return;
        };
        change(&mut shape);
        let (scene, item) = (self.scene, self.item);
        self.run(cx, |engine| engine.set_item_shape(scene, item, shape));
    }

    /// Puts `draft` into the draft and into the fields that show it.
    fn set_draft(&mut self, draft: Transform, window: &mut Window, cx: &mut Context<Self>) {
        self.draft = draft;
        for (field, state) in &self.numbers {
            let value = match (field, draft.sizing) {
                (Field::X, _) => draft.x,
                (Field::Y, _) => draft.y,
                (Field::Rotation, _) => draft.rotation,
                (Field::Width, Sizing::Box { width, .. }) => width,
                (Field::Height, Sizing::Box { height, .. }) => height,
                _ => continue,
            };
            state.update(cx, |state, cx| state.set_value(number(value), window, cx));
        }
        cx.notify();
    }

    fn name_changed(&self, source: &Source, cx: &App) -> Option<String> {
        let name = self.name.read(cx).value().trim().to_string();
        (!name.is_empty() && name != source.name).then_some(name)
    }

    /// Closes the panel once what is still typed has gone to the engine; a refused change keeps
    /// it open with the reason, so nothing typed is lost unseen.
    fn close(&mut self, cx: &mut Context<Self>) {
        if !self.commit_name(cx) || !self.commit_position(cx) {
            return;
        }
        self.ui.update(cx, |ui, cx| {
            ui.properties = None;
            cx.notify();
        });
    }

    /// Renames the source to the typed name, if it differs. Whether nothing was refused.
    fn commit_name(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(source) = self.source(cx) else {
            return true;
        };
        match self.name_changed(&source, cx) {
            Some(name) => self
                .run(cx, |engine| engine.rename_source(source.id, &name))
                .is_some(),
            None => true,
        }
    }

    /// Sends the draft position, if it differs, as one undoable edit. Whether nothing was refused.
    fn commit_position(&mut self, cx: &mut Context<Self>) -> bool {
        if self.draft == self.current {
            return true;
        }
        let (scene, item, canvas, draft) = (self.scene, self.item, self.canvas, self.draft);
        if self
            .run(cx, |engine| {
                engine.set_item_transform(scene, item, canvas, draft)
            })
            .is_none()
        {
            return false;
        }
        let entry = Entry {
            scene,
            item,
            canvas,
            before: self.current,
            after: draft,
        };
        self.current = draft;
        self.ui.update(cx, |ui, _| ui.history.push(entry));
        true
    }

    /// Moves the panel to `at` in the Studio area; it stays there for the next panel too.
    fn move_to(&mut self, at: Point<Pixels>, cx: &mut Context<Self>) {
        let area = self.area.get();
        let at = panel_origin(Some(at), area, self.size(cx));
        self.ui.update(cx, |ui, cx| {
            ui.properties_at = Some(at);
            cx.notify();
        });
    }

    /// Resizes the panel to `size`; the next panel opens at that size too.
    fn resize_to(&mut self, size: gpui::Size<Pixels>, cx: &mut Context<Self>) {
        let size = panel_size(self.area.get(), Some(size));
        self.ui.update(cx, |ui, cx| {
            ui.properties_size = Some(size);
            cx.notify();
        });
    }

    fn size(&self, cx: &App) -> gpui::Size<Pixels> {
        panel_size(self.area.get(), self.ui.read(cx).properties_size)
    }

    /// Where the panel is now in the Studio area.
    fn origin(&self, cx: &App) -> Point<Pixels> {
        let area = self.area.get();
        panel_origin(self.ui.read(cx).properties_at, area, self.size(cx))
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
                        let Some(source) = panel.source(cx) else {
                            return;
                        };
                        let mut patch = Settings::new();
                        patch.insert(key.into(), Value::String(path));
                        panel.run(cx, |engine| engine.update_source_settings(source.id, patch));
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

    fn patch(&mut self, key: &'static str, value: Value, cx: &mut Context<Self>) {
        let mut patch = Settings::new();
        patch.insert(key.into(), value);
        self.patch_settings(patch, cx);
    }

    fn patch_settings(&mut self, patch: Settings, cx: &mut Context<Self>) {
        let Some(source) = self.source(cx) else {
            return;
        };
        self.run(cx, |engine| engine.update_source_settings(source.id, patch));
    }

    /// Sets one key of a text source's `font`, keeping the others.
    fn patch_font(&mut self, key: &'static str, value: Value, cx: &mut Context<Self>) {
        let Some(source) = self.source(cx) else {
            return;
        };
        let font = source.settings.get("font").and_then(Value::as_object);
        let mut font = font.cloned().unwrap_or_default();
        font.insert(key.into(), value);
        self.patch("font", Value::Object(font), cx);
    }

    /// Turns one of a text source's switches on or off. An outline turned on with no colour of
    /// its own gets black, which shows on the white text a source starts with.
    fn set_text_switch(
        &mut self,
        key: &'static str,
        on: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(source) = self.source(cx) else {
            return;
        };
        let mut patch = Settings::new();
        patch.insert(key.into(), Value::Bool(on));
        if key == "outline" && on && !source.settings.contains_key(OUTLINE_KEYS.0) {
            patch.extend(color_with_opacity(0xFF00_0000, OUTLINE_KEYS));
            if let Some(outline) = &self.outline {
                outline.update(cx, |outline, cx| {
                    outline.set_value(unpack(0xFF00_0000), window, cx)
                });
            }
        }
        self.pick_failed = false;
        self.patch_settings(patch, cx);
    }

    /// The file a text source reads, and the button that chooses it.
    fn text_file_row(&self, path: String, cx: &Context<Self>) -> impl IntoElement {
        let p = Palette::global(cx);
        let file = |key: &str| t(cx, &format!("studio.properties.file.{key}"));
        let full: SharedString = path.clone().into();
        v_flex()
            .gap(px(4.))
            .child(
                h_flex()
                    .gap(px(12.))
                    .flex_wrap()
                    // A path from the settings or an imported collection: text only.
                    .child(
                        div()
                            .id("text-file-path")
                            .debug_selector(|| "text-file-path".into())
                            .flex_1()
                            .min_w(px(200.))
                            .truncate()
                            .text_color(if path.is_empty() { p.text_2 } else { p.text })
                            .when(!path.is_empty(), |this| {
                                this.tooltip(move |window, cx| {
                                    Tooltip::new(full.clone()).build(window, cx)
                                })
                            })
                            .child(if path.is_empty() {
                                file("none")
                            } else {
                                path.clone().into()
                            }),
                    )
                    .child(
                        Button::new("choose-text-file")
                            .label(if path.is_empty() {
                                file("choose")
                            } else {
                                file("change")
                            })
                            .debug_selector(|| "choose-text-file".into())
                            .h(px(CONTROL_HEIGHT))
                            .on_click(cx.listener(|panel, _, _, cx| {
                                panel.choose_file(FileKind::Text, TEXT_FILE.1, cx)
                            })),
                    ),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(p.text_2)
                    .child(t(cx, "studio.properties.text.fileNote")),
            )
    }

    /// Turns one bit of a text source's `font.flags` on or off.
    fn set_font_flag(&mut self, bit: u64, on: bool, cx: &mut Context<Self>) {
        let Some(source) = self.source(cx) else {
            return;
        };
        let flags = font_setting(&source.settings, "flags").and_then(Value::as_u64);
        let flags = flags.unwrap_or(0);
        let flags = if on { flags | bit } else { flags & !bit };
        self.patch_font("flags", json!(flags), cx);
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
        let (_, state) = self.numbers.iter().find(|(field, _)| *field == which)?;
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

/// One card of the popup: a bordered surface with an optional uppercase heading.
fn card(title: Option<SharedString>, tipgg: bool, cx: &App) -> gpui::Div {
    let p = Palette::global(cx);
    let border = if tipgg { p.accent_border } else { p.border };
    v_flex()
        .border_1()
        .border_color(border)
        .bg(p.surface)
        .when_some(title, |this, title| {
            this.child(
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
        })
}

fn card_body() -> gpui::Div {
    v_flex().gap(px(12.)).p(px(16.))
}

impl Render for PropertiesPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let Some(source) = self.source(cx) else {
            return div().into_any_element();
        };
        let mirror = EngineState::global(cx).scenes.read(cx);
        let scene_name = mirror
            .scenes
            .iter()
            .find(|scene| scene.id == self.scene)
            .map(|scene| scene.name.clone())
            .unwrap_or_default();
        let cannot_run = mirror.unavailable_sources.contains(&source.id);
        let canvas = match self.canvas {
            CanvasKind::Horizontal => Some(mirror.canvases.horizontal),
            CanvasKind::Vertical => mirror.canvases.vertical,
        };
        let locked = self.locked(cx);
        let is_box = matches!(self.draft.sizing, Sizing::Box { .. });
        let audio_only = draws_nothing(source.kind, &source.settings);
        let fitted = canvas.and_then(|canvas| fit_to_canvas(self.draft, canvas));
        let centered = canvas.and_then(|canvas| center_on_canvas(self.draft, canvas));

        let device = self.device.clone().map(|picker| {
            let id = source.id;
            let window_like = matches!(source.kind, SourceKind::Window | SourceKind::Game);
            let capture_audio = setting_bool(&source.settings, "capture_audio", false);
            card(Some(t(cx, "studio.properties.device.title")), false, cx).child(
                card_body().child(picker).when(window_like, |this| {
                    this.child(
                        Switch::new("capture-audio")
                            .checked(capture_audio)
                            .label(t(cx, "studio.properties.device.captureAudio"))
                            .on_click(cx.listener(move |panel, on: &bool, _, cx| {
                                let mut patch = Settings::new();
                                patch.insert("capture_audio".into(), Value::Bool(*on));
                                panel.run(cx, |engine| engine.update_source_settings(id, patch));
                            })),
                    )
                }),
            )
        });
        let identity = card(None, false, cx).child(
            card_body()
                .child(
                    h_flex()
                        .gap(px(8.))
                        .when(source.tipgg_widget.is_some(), |this| {
                            this.child(MonoTag::new("TipGG", Some(p.accent)))
                        })
                        .when(cannot_run, |this| {
                            this.child(MonoTag::new(
                                t(cx, "common.sourceUnavailable.tag"),
                                Some(p.pending),
                            ))
                        }),
                )
                .when(cannot_run, |this| {
                    this.child(
                        div()
                            .border_l_2()
                            .border_color(p.pending)
                            .pl(px(12.))
                            .text_color(p.text_2)
                            .child(format!(
                                "{}. {} {}",
                                t(cx, "common.sourceUnavailable.tag"),
                                t(cx, "common.sourceUnavailable.why"),
                                t(cx, "common.sourceUnavailable.fix")
                            )),
                    )
                })
                .child(
                    v_flex()
                        .gap(px(4.))
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(p.text_2)
                                .child(t(cx, "studio.properties.name")),
                        )
                        .child(
                            Input::new(&self.name)
                                .aria_label(t(cx, "studio.properties.name"))
                                .min_h(px(CONTROL_HEIGHT)),
                        ),
                ),
        );

        let position = (!audio_only && self.placed).then(|| {
            let sp = |key: &str| t(cx, &format!("scenes.sourceProperties.position.{key}"));
            card(Some(sp("title")), false, cx).child(
                card_body()
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap(px(12.))
                            .children(self.field(Field::X, "X".into(), None, locked, cx))
                            .children(self.field(Field::Y, "Y".into(), None, locked, cx))
                            .children(self.field(Field::Width, sp("width"), None, locked, cx))
                            .children(self.field(Field::Height, sp("height"), None, locked, cx))
                            .children(self.field(
                                Field::Rotation,
                                sp("rotation"),
                                Some("°"),
                                locked,
                                cx,
                            )),
                    )
                    .when(locked, |this| {
                        this.child(
                            div()
                                .text_size(px(12.))
                                .text_color(p.text_2)
                                .child(t(cx, "studio.bar.locked")),
                        )
                    })
                    .when(!is_box, |this| {
                        this.child(
                            div()
                                .text_size(px(12.))
                                .text_color(p.text_2)
                                .child(sp("scaleNote")),
                        )
                    })
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .child(
                                Button::new("fit")
                                    .label(sp("fitToCanvas"))
                                    .debug_selector(|| "properties-fit".into())
                                    .h(px(CONTROL_HEIGHT))
                                    .disabled(fitted.is_none() || locked)
                                    .on_click(cx.listener(move |panel, _, window, cx| {
                                        if let Some(fitted) = fitted {
                                            panel.set_draft(fitted, window, cx);
                                            panel.commit_position(cx);
                                        }
                                    })),
                            )
                            .child(
                                Button::new("center")
                                    .label(sp("center"))
                                    .debug_selector(|| "properties-center".into())
                                    .h(px(CONTROL_HEIGHT))
                                    .disabled(centered.is_none() || locked)
                                    .on_click(cx.listener(move |panel, _, window, cx| {
                                        if let Some(centered) = centered {
                                            panel.set_draft(centered, window, cx);
                                            panel.commit_position(cx);
                                        }
                                    })),
                            ),
                    )
                    .child(
                        Switch::new("flip")
                            .checked(self.draft.flip_horizontal)
                            .disabled(!is_box || locked)
                            .label(t(cx, "studio.properties.flip.label"))
                            .on_click(cx.listener(|panel, on: &bool, _, cx| {
                                panel.draft.flip_horizontal = *on;
                                panel.commit_position(cx);
                            })),
                    )
                    .when(!is_box, |this| {
                        this.child(
                            div()
                                .text_size(px(12.))
                                .text_color(p.text_2)
                                .child(t(cx, "studio.properties.flip.scaleNote")),
                        )
                    }),
            )
        });

        let look = (!audio_only).then(|| {
            card(Some(t(cx, "studio.properties.look.title")), false, cx).child(
                card_body()
                    .children(self.field(
                        Field::Opacity,
                        t(cx, "studio.properties.look.opacity"),
                        Some("%"),
                        false,
                        cx,
                    ))
                    .when(VIDEO_DELAY_SOURCES.contains(&source.kind), |this| {
                        this.children(self.field(
                            Field::Delay,
                            t(cx, "studio.properties.look.delay"),
                            Some("ms"),
                            false,
                            cx,
                        ))
                    })
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.text_2)
                            .child(t(cx, "studio.properties.look.note")),
                    ),
            )
        });

        let shape = self.shape(cx).unwrap_or_default();
        let corners = (!audio_only).then(|| {
            let sh = |key: &str| t(cx, &format!("studio.properties.shape.{key}"));
            card(Some(sh("title")), false, cx).child(
                card_body()
                    .child(
                        h_flex()
                            .gap(px(12.))
                            .children(self.field(
                                Field::CornerRadius,
                                sh("radius"),
                                Some("px"),
                                shape.circle,
                                cx,
                            ))
                            .children(self.field(
                                Field::BorderWidth,
                                sh("border"),
                                Some("px"),
                                false,
                                cx,
                            )),
                    )
                    .child(
                        div().debug_selector(|| "shape-circle".into()).child(
                            Switch::new("shape-circle")
                                .checked(shape.circle)
                                .label(sh("circle"))
                                .on_click(cx.listener(|panel, on: &bool, _, cx| {
                                    let on = *on;
                                    panel.apply_shape(cx, |shape| shape.circle = on);
                                })),
                        ),
                    )
                    .child(
                        div().debug_selector(|| "shape-border-color".into()).child(
                            ColorPicker::new(&self.border)
                                .label(sh("borderColor"))
                                .accessibility_label(sh("borderColor")),
                        ),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.text_2)
                            .child(sh("note")),
                    ),
            )
        });

        let page = match source.kind {
            SourceKind::Unknown => Some(
                div()
                    .text_color(p.text_2)
                    .child(format!(
                        "{} {}",
                        t(cx, "scenes.sourceProperties.properties.unknown"),
                        source.obs_id
                    ))
                    .into_any_element(),
            ),
            SourceKind::Browser => {
                let stored = source
                    .settings
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let typed = self.url.read(cx).value().trim().to_string();
                let reroute = setting_bool(&source.settings, "reroute_audio", false);
                let prop = |key: &str| t(cx, &format!("scenes.sourceProperties.properties.{key}"));
                Some(
                    card(Some(prop("title")), false, cx)
                        .child(
                            card_body()
                                .map(|this| {
                                    if source.tipgg_widget.is_some() {
                                        this.child(
                                            div().text_color(p.text_2).child(prop("tipggAddress")),
                                        )
                                    } else {
                                        this.child(
                                            h_flex()
                                                .gap(px(8.))
                                                .items_end()
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .debug_selector(|| "url-field".into())
                                                        .child(
                                                            Input::new(&self.url)
                                                                .aria_label(prop("url"))
                                                                .min_h(px(CONTROL_HEIGHT)),
                                                        ),
                                                )
                                                .child(
                                                    Button::new("apply-url")
                                                        .debug_selector(|| "apply-url".into())
                                                        .label(prop("apply"))
                                                        .disabled(typed == stored)
                                                        .h(px(CONTROL_HEIGHT))
                                                        .on_click(cx.listener(
                                                            move |panel, _, _, cx| {
                                                                let url = panel
                                                                    .url
                                                                    .read(cx)
                                                                    .value()
                                                                    .trim()
                                                                    .to_string();
                                                                let value = if url.is_empty() {
                                                                    Value::Null
                                                                } else {
                                                                    Value::String(url)
                                                                };
                                                                panel.patch("url", value, cx);
                                                            },
                                                        )),
                                                ),
                                        )
                                    }
                                })
                                .child(
                                    Switch::new("reroute")
                                        .checked(reroute)
                                        .label(prop("reroute"))
                                        .on_click(cx.listener(|panel, on: &bool, _, cx| {
                                            panel.patch(
                                                "reroute_audio",
                                                if *on { Value::Bool(true) } else { Value::Null },
                                                cx,
                                            )
                                        })),
                                ),
                        )
                        .into_any_element(),
                )
            }
            SourceKind::Color => self.color.as_ref().map(|state| {
                let color = |key: &str| t(cx, &format!("studio.properties.color.{key}"));
                card(Some(color("title")), false, cx)
                    .child(
                        card_body().child(
                            div().debug_selector(|| "color-source-color".into()).child(
                                ColorPicker::new(state)
                                    .label(color("label"))
                                    .accessibility_label(color("label")),
                            ),
                        ),
                    )
                    .into_any_element()
            }),
            SourceKind::Text => self.text.as_ref().map(|state| {
                let text = |key: &str| t(cx, &format!("studio.properties.text.{key}"));
                let flags = font_setting(&source.settings, "flags").and_then(Value::as_u64);
                let flags = flags.unwrap_or(0);
                let flag = |id: &'static str, bit: u64, label: SharedString| {
                    div().debug_selector(move || id.into()).child(
                        Switch::new(id)
                            .checked(flags & bit != 0)
                            .label(label)
                            .on_click(cx.listener(move |panel, on: &bool, _, cx| {
                                panel.set_font_flag(bit, *on, cx)
                            })),
                    )
                };
                let settings = &source.settings;
                let from_file = setting_bool(settings, TEXT_FILE.0, false);
                let outlined = setting_bool(settings, "outline", false);
                let switch =
                    |id: &'static str, key: &'static str, on: bool, label: SharedString| {
                        div().debug_selector(move || id.into()).child(
                            Switch::new(id)
                                .checked(on)
                                .label(label)
                                .on_click(cx.listener(move |panel, on: &bool, window, cx| {
                                    panel.set_text_switch(key, *on, window, cx)
                                })),
                        )
                    };
                let path = settings.get(TEXT_FILE.1).and_then(Value::as_str);
                let path = path.unwrap_or_default().to_string();
                card(Some(text("title")), false, cx)
                    .child(
                        card_body()
                            .child(switch(
                                "text-from-file",
                                TEXT_FILE.0,
                                from_file,
                                text("fromFile"),
                            ))
                            .when(!from_file, |this| {
                                this.child(
                                    div()
                                        .debug_selector(|| "text-source-text".into())
                                        .child(Textarea::new(state).aria_label(text("label"))),
                                )
                            })
                            .when(from_file, |this| {
                                this.child(self.text_file_row(path, cx)).when(
                                    self.pick_failed,
                                    |this| {
                                        this.child(ErrorLine(t(
                                            cx,
                                            "studio.properties.file.failed",
                                        )))
                                    },
                                )
                            })
                            .child(
                                h_flex()
                                    .gap(px(12.))
                                    .items_end()
                                    .children(self.font.as_ref().map(|font| {
                                        v_flex()
                                            .gap(px(4.))
                                            .flex_1()
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .text_size(px(12.))
                                                    .text_color(p.text_2)
                                                    .child(text("font")),
                                            )
                                            .child(
                                                div().debug_selector(|| "text-font".into()).child(
                                                    Select::new(font)
                                                        .search_placeholder(text("fontSearch"))
                                                        .min_h(px(CONTROL_HEIGHT)),
                                                ),
                                            )
                                    }))
                                    .child(
                                        div()
                                            .w(px(120.))
                                            .flex_none()
                                            .debug_selector(|| "text-font-size".into())
                                            .children(self.field(
                                                Field::FontSize,
                                                text("size"),
                                                Some("px"),
                                                false,
                                                cx,
                                            )),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap(px(16.))
                                    .child(flag("text-bold", BOLD, text("bold")))
                                    .child(flag("text-italic", ITALIC, text("italic"))),
                            )
                            .children(self.color.as_ref().map(|color| {
                                div().debug_selector(|| "text-source-color".into()).child(
                                    ColorPicker::new(color)
                                        .label(text("color"))
                                        .accessibility_label(text("color")),
                                )
                            }))
                            .child(
                                h_flex()
                                    .gap(px(16.))
                                    .child(switch(
                                        "text-outline",
                                        "outline",
                                        outlined,
                                        text("outline"),
                                    ))
                                    .child(switch(
                                        "text-shadow",
                                        "drop_shadow",
                                        setting_bool(settings, "drop_shadow", false),
                                        text("shadow"),
                                    )),
                            )
                            .when(outlined, |this| {
                                this.child(
                                    h_flex()
                                        .gap(px(12.))
                                        .items_end()
                                        .child(div().w(px(120.)).flex_none().children(self.field(
                                            Field::OutlineWidth,
                                            text("outlineWidth"),
                                            Some("px"),
                                            false,
                                            cx,
                                        )))
                                        .children(self.outline.as_ref().map(|outline| {
                                            div()
                                                .debug_selector(|| "text-outline-color".into())
                                                .child(
                                                    ColorPicker::new(outline)
                                                        .label(text("outlineColor"))
                                                        .accessibility_label(text("outlineColor")),
                                                )
                                        })),
                                )
                            }),
                    )
                    .into_any_element()
            }),
            SourceKind::Image | SourceKind::Media => {
                let key = file_key(source.kind);
                let kind = if source.kind == SourceKind::Image {
                    FileKind::Image
                } else {
                    FileKind::Media
                };
                let path = source
                    .settings
                    .get(key)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let file = |key: &str| t(cx, &format!("studio.properties.file.{key}"));
                let media = source.kind == SourceKind::Media;
                Some(
                    card(Some(file("title")), false, cx)
                        .child(
                            card_body()
                                .child(
                                    h_flex()
                                        .gap(px(12.))
                                        .flex_wrap()
                                        // A path from the settings or an imported collection: text only.
                                        .child({
                                            let full: SharedString = path.clone().into();
                                            div()
                                                .id("file-path")
                                                .debug_selector(|| "file-path".into())
                                                .flex_1()
                                                .min_w(px(200.))
                                                .truncate()
                                                .text_color(if path.is_empty() {
                                                    p.text_2
                                                } else {
                                                    p.text
                                                })
                                                // A long path ends in "…"; the whole one shows on hover.
                                                .when(!path.is_empty(), |this| {
                                                    this.tooltip(move |window, cx| {
                                                        Tooltip::new(full.clone()).build(window, cx)
                                                    })
                                                })
                                                .child(if path.is_empty() {
                                                    file("none")
                                                } else {
                                                    path.clone().into()
                                                })
                                        })
                                        .child(
                                            Button::new("choose-file")
                                                .label(if path.is_empty() {
                                                    file("choose")
                                                } else {
                                                    file("change")
                                                })
                                                .debug_selector(|| "choose-file".into())
                                                .h(px(CONTROL_HEIGHT))
                                                .on_click(cx.listener(move |panel, _, _, cx| {
                                                    panel.choose_file(kind, key, cx)
                                                })),
                                        ),
                                )
                                .when(media, |this| {
                                    this.child(
                                        Switch::new("loop")
                                            .checked(setting_bool(
                                                &source.settings,
                                                "looping",
                                                false,
                                            ))
                                            .label(file("loop"))
                                            .on_click(cx.listener(|panel, on: &bool, _, cx| {
                                                panel.patch("looping", Value::Bool(*on), cx)
                                            })),
                                    )
                                    .child(
                                        Switch::new("restart")
                                            .checked(setting_bool(
                                                &source.settings,
                                                "restart_on_activate",
                                                true,
                                            ))
                                            .label(file("restart"))
                                            .on_click(cx.listener(|panel, on: &bool, _, cx| {
                                                panel.patch(
                                                    "restart_on_activate",
                                                    Value::Bool(*on),
                                                    cx,
                                                )
                                            })),
                                    )
                                })
                                .when(self.pick_failed, |this| {
                                    this.child(ErrorLine(file("failed")))
                                }),
                        )
                        .into_any_element(),
                )
            }
            _ => None,
        };

        let tipgg = source.tipgg_widget.is_some().then(|| {
            let ui = self.ui.clone();
            card(Some(t(cx, "studio.properties.tipgg.title")), true, cx).child(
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
                                .on_click(move |_, _, cx| {
                                    ui.update(cx, |ui, cx| {
                                        ui.properties = None;
                                        cx.notify();
                                    });
                                    navigate(Route::Settings(settings::Page::Tipgg), cx);
                                }),
                        ),
                ),
            )
        });

        let (size, origin) = (self.size(cx), self.origin(cx));
        // While the title bar drags the panel or the corner resizes it, every move and the
        // release count, wherever the pointer is.
        let moving = (self.moving.is_some() || self.resizing.is_some()).then(|| {
            let this = cx.entity().downgrade();
            canvas_listener(move |window| {
                let moved = this.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }
                    moved
                        .update(cx, |panel, cx| {
                            if event.pressed_button != Some(MouseButton::Left) {
                                (panel.moving, panel.resizing) = (None, None);
                                cx.notify();
                                return;
                            }
                            if let Some((pointer, from)) = panel.moving {
                                panel.move_to(from + (event.position - pointer), cx);
                            } else if let Some((pointer, from)) = panel.resizing {
                                let by = event.position - pointer;
                                let size = gpui::size(from.width + by.x, from.height + by.y);
                                panel.resize_to(size, cx);
                            }
                        })
                        .ok();
                });
                let released = this.clone();
                window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                    if phase == DispatchPhase::Bubble {
                        released
                            .update(cx, |panel, cx| {
                                (panel.moving, panel.resizing) = (None, None);
                                cx.notify();
                            })
                            .ok();
                    }
                });
            })
        });
        let title_bar = h_flex()
            .id("properties-title")
            .debug_selector(|| "properties-title".into())
            .flex_none()
            .gap(px(16.))
            .px(px(20.))
            .py(px(12.))
            .bg(p.surface)
            .border_b_1()
            .border_color(p.border)
            .cursor(gpui::CursorStyle::OpenHand)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |panel, event: &MouseDownEvent, _, cx| {
                    panel.moving = Some((event.position, origin));
                    cx.notify();
                }),
            )
            // Focused, the arrow keys move the panel 10px.
            .on_key_down(cx.listener(move |panel, event: &KeyDownEvent, _, cx| {
                let keystroke = &event.keystroke;
                if keystroke.modifiers.modified() {
                    return;
                }
                let step = px(KEY_STEP);
                let by = match keystroke.key.as_str() {
                    "left" => point(-step, px(0.)),
                    "right" => point(step, px(0.)),
                    "up" => point(px(0.), -step),
                    "down" => point(px(0.), step),
                    _ => return,
                };
                cx.stop_propagation();
                panel.move_to(origin + by, cx);
            }));
        let title_bar = keyboard_stop(title_bar, "properties-title", p.accent, window, cx);

        let panel =
            v_flex()
                .id("properties")
                .debug_selector(|| "properties".into())
                .track_focus(&self.focus)
                .occlude()
                .absolute()
                .left(origin.x)
                .top(origin.y)
                .w(size.width)
                .h(size.height)
                .bg(p.ground)
                .border_1()
                .border_color(p.border_strong)
                .shadow_lg()
                .on_key_down(cx.listener(|panel, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        cx.stop_propagation();
                        panel.close(cx);
                    }
                }))
                .child(
                    title_bar
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .font_family(DISPLAY)
                                        .text_size(px(20.))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .truncate()
                                        .child(t_args(
                                            cx,
                                            "studio.properties.title",
                                            &[("name", &source.name)],
                                        )),
                                )
                                .child(div().text_color(p.text_2).child(t_args(
                                    cx,
                                    match self.canvas {
                                        CanvasKind::Horizontal => "studio.properties.inHorizontal",
                                        CanvasKind::Vertical => "studio.properties.inVertical",
                                    },
                                    &[("scene", &scene_name)],
                                ))),
                        )
                        .child(
                            super::dock::icon_button(
                                "close-properties",
                                "close",
                                t(cx, "studio.properties.close"),
                            )
                            .on_click(cx.listener(|panel, _, _, cx| panel.close(cx))),
                        ),
                )
                .child(
                    v_flex()
                        .id("properties-body")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .gap(px(16.))
                        .px(px(20.))
                        .py(px(16.))
                        .child(identity)
                        .children(position)
                        .children(look)
                        .children(device)
                        .children(page)
                        .children(tipgg)
                        .children(corners)
                        .child(
                            card(
                                Some(t(cx, "scenes.sourceProperties.filters.title")),
                                false,
                                cx,
                            )
                            .child(card_body().map(|body| {
                                match self.filters.clone() {
                                    Some(filters) => body.child(filters),
                                    None => {
                                        let id = source.id;
                                        body.child(div().text_color(p.text_2).child(t(
                                            cx,
                                            "scenes.sourceProperties.filters.audioOnly",
                                        )))
                                        .child(
                                            Button::new("open-audio-filters")
                                                .ghost()
                                                .h(px(CONTROL_HEIGHT))
                                                .label(t(
                                                    cx,
                                                    "scenes.sourceProperties.filters.openMixer",
                                                ))
                                                .on_click(cx.listener(move |panel, _, _, cx| {
                                                    panel.close(cx);
                                                    crate::screens::mixer::open_filters(id, cx);
                                                })),
                                        )
                                    }
                                }
                            })),
                        ),
                )
                .child(
                    h_flex()
                        .flex_none()
                        .justify_between()
                        .gap(px(8.))
                        .px(px(20.))
                        .py(px(12.))
                        .border_t_1()
                        .border_color(p.border)
                        .child(
                            Button::new("remove-item")
                                .debug_selector(|| "remove-item".into())
                                .danger()
                                // A fixed label: a long name would push Save out of the footer; the confirm names it.
                                .label(t(cx, "studio.properties.remove"))
                                .h(px(CONTROL_HEIGHT))
                                .on_click(cx.listener(|panel, _, _, cx| {
                                    // The Studio opens the confirmation (`StudioUi::removing`).
                                    let (scene, item) = (panel.scene, panel.item);
                                    panel.ui.update(cx, |ui, cx| {
                                        ui.removing = Some((scene, item));
                                        cx.notify();
                                    });
                                })),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .justify_end()
                                .text_size(px(12.))
                                .text_color(p.text_2)
                                .map(|this| match self.error.clone() {
                                    Some(error) => this.child(ErrorLine(error)),
                                    None => this.child(t(cx, "studio.properties.autosave")),
                                }),
                        ),
                )
                // The bottom-right corner resizes the panel.
                .child(
                    div()
                        .id("properties-resize")
                        .debug_selector(|| "properties-resize".into())
                        .absolute()
                        .right_0()
                        .bottom_0()
                        .size(px(16.))
                        .cursor(gpui::CursorStyle::ResizeUpLeftDownRight)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |panel, event: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                panel.resizing = Some((event.position, size));
                                cx.notify();
                            }),
                        ),
                );
        div()
            .absolute()
            .inset_0()
            .child(measure(&self.area))
            .child(panel)
            .children(moving)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{GREY, pack, stored_text_color, text_color, unpack};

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
