//! The filter chain of one source and the list that adds filters to it. The Mixer's Audio filters
//! page and, for the video part of a source's chain, the Studio's Advanced filters dialog both
//! mount [`FilterChain`].
//!
//! The engine keeps audio and video filters in one list; `audio` picks the part shown. Nothing is
//! kept here as truth: a click asks the engine and the chain follows the scene mirror.

use std::collections::HashMap;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AppContext as _, Context, Entity, EventEmitter, InteractiveElement as _, IntoElement,
    ParentElement, Render, SharedString, StatefulInteractiveElement as _, Styled, Subscription,
    Window, div, px,
};
use gpui_component::Disableable as _;
use gpui_component::button::Button;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_component::slider::{Slider, SliderEvent, SliderState, SliderValue};
use gpui_component::switch::Switch;
use gpui_component::tooltip::Tooltip;
use gpui_component::{Icon, h_flex, v_flex};
use serde_json::Value;
use streamgg_engine::{
    Filter, FilterId, FilterKind, NewFilter, Settings, Source, SourceId, SourceKind,
};

use super::plugins::PluginList;
use super::ui::{attempt, icon_button};
use crate::components::confirm::{self, Confirm};
use crate::components::{ErrorLine, MonoTag, icon, is_press, keyboard_stop, unique_name};
use crate::i18n::{t, t_args};
use crate::screens::studio::source_file::FileKind;
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, Palette};

/// The built-in filters the UI offers to add; plugins have a list of their own ([`PluginList`]).
pub const ADDABLE_AUDIO: [FilterKind; 6] = [
    FilterKind::NoiseSuppression,
    FilterKind::Gain,
    FilterKind::Compressor,
    FilterKind::Limiter,
    FilterKind::NoiseGate,
    FilterKind::Eq,
];
/// Without Crop, which is done on the canvas, and without Video delay, which is in the source's
/// properties. The ones a collection has keep working.
const ADDABLE_VIDEO: [FilterKind; 5] = [
    FilterKind::ColorCorrection,
    FilterKind::ChromaKey,
    FilterKind::Lut,
    FilterKind::Sharpen,
    FilterKind::Mask,
];

/// The filters that read an image file, in their `image_path` setting.
fn reads_image(kind: FilterKind) -> bool {
    matches!(kind, FilterKind::Lut | FilterKind::Mask)
}

/// The engine allows a video delay only on these sources.
pub const VIDEO_DELAY_SOURCES: [SourceKind; 3] = [
    SourceKind::Camera,
    SourceKind::CaptureCard,
    SourceKind::Media,
];

fn is_plugin(kind: FilterKind) -> bool {
    matches!(
        kind,
        FilterKind::Vst2 | FilterKind::Vst3 | FilterKind::AudioUnit
    )
}

/// The name of a kind in the catalogues (`scenes.filters.kinds.<name>`), and so in the UI.
pub fn kind_key(kind: FilterKind) -> &'static str {
    match kind {
        FilterKind::ColorCorrection => "colorCorrection",
        FilterKind::Crop => "crop",
        FilterKind::ChromaKey => "chromaKey",
        FilterKind::Mask => "mask",
        FilterKind::Sharpen => "sharpen",
        FilterKind::Lut => "lut",
        FilterKind::VideoDelay => "videoDelay",
        FilterKind::NoiseSuppression => "noiseSuppression",
        FilterKind::Gain => "gain",
        FilterKind::Compressor => "compressor",
        FilterKind::Limiter => "limiter",
        FilterKind::NoiseGate => "noiseGate",
        FilterKind::Eq => "eq",
        FilterKind::Vst2 => "vst2",
        FilterKind::Vst3 => "vst3",
        FilterKind::AudioUnit => "audioUnit",
        FilterKind::Unknown => "unknown",
    }
}

/// One setting of a filter: the key the engine reads, its range and its default.
#[derive(Debug, Clone, Copy)]
pub struct Param {
    pub key: &'static str,
    /// The name in the catalogues (`scenes.filters.params.<label>`).
    pub label: &'static str,
    pub min: f64,
    pub max: f64,
    pub step: f64,
    pub fallback: f64,
    pub unit: &'static str,
}

const fn plain(
    key: &'static str,
    label: &'static str,
    min: f64,
    max: f64,
    step: f64,
    fallback: f64,
) -> Param {
    Param {
        key,
        label,
        min,
        max,
        step,
        fallback,
        unit: "",
    }
}

const fn db(key: &'static str, label: &'static str, min: f64, max: f64, fallback: f64) -> Param {
    Param {
        key,
        label,
        min,
        max,
        step: 0.5,
        fallback,
        unit: "dB",
    }
}

const fn ms(
    key: &'static str,
    label: &'static str,
    min: f64,
    max: f64,
    step: f64,
    fallback: f64,
) -> Param {
    Param {
        key,
        label,
        min,
        max,
        step,
        fallback,
        unit: "ms",
    }
}

/// The settings keys the engine reads for a filter kind, with its defaults (the engine's
/// `Params::parse` for audio, libobs' for video). The ranges are the engine's clamps, narrowed
/// for times to what a mixer needs. Every other key is left alone: there is no schema yet, so
/// nothing else is offered.
pub fn params(kind: FilterKind) -> Vec<Param> {
    match kind {
        FilterKind::Gain => vec![db("db", "gain", -30., 30., 0.)],
        FilterKind::NoiseGate => vec![
            db("open_threshold", "openThreshold", -96., 0., -26.),
            db("close_threshold", "closeThreshold", -96., 0., -32.),
            ms("attack_time", "attack", 0., 500., 1., 25.),
            ms("hold_time", "hold", 0., 1000., 10., 200.),
            ms("release_time", "release", 0., 1000., 10., 150.),
        ],
        FilterKind::Compressor => vec![
            Param {
                key: "ratio",
                label: "ratio",
                min: 1.,
                max: 32.,
                step: 0.5,
                fallback: 10.,
                unit: ":1",
            },
            db("threshold", "threshold", -60., 0., -18.),
            ms("attack_time", "attack", 0., 500., 1., 6.),
            ms("release_time", "release", 0., 1000., 10., 60.),
            db("output_gain", "outputGain", -32., 32., 0.),
        ],
        FilterKind::Limiter => vec![
            db("threshold", "threshold", -60., 0., -6.),
            ms("release_time", "release", 1., 1000., 1., 60.),
        ],
        FilterKind::Eq => vec![
            db("low", "low", -20., 20., 0.),
            db("mid", "mid", -20., 20., 0.),
            db("high", "high", -20., 20., 0.),
        ],
        // At libobs' strongest level and below it is RNNoise at full strength.
        FilterKind::NoiseSuppression => vec![db("suppress_level", "suppressLevel", -60., 0., -60.)],
        FilterKind::VideoDelay => vec![ms("delay_ms", "delay", 0., 5000., 10., 0.)],
        FilterKind::ChromaKey => vec![
            plain("similarity", "similarity", 1., 1000., 1., 400.),
            plain("smoothness", "smoothness", 1., 1000., 1., 80.),
            plain("spill", "spill", 1., 1000., 1., 100.),
            plain("opacity", "opacity", 0., 1., 0.01, 1.),
        ],
        // The ranges and defaults `streamgg_engine`'s filter reader (media/filters.rs) uses.
        FilterKind::ColorCorrection => vec![
            plain("gamma", "gamma", -3., 3., 0.01, 0.),
            plain("contrast", "contrast", -4., 4., 0.01, 0.),
            plain("brightness", "brightness", -1., 1., 0.01, 0.),
            plain("saturation", "saturation", -1., 5., 0.01, 0.),
            Param {
                unit: "°",
                ..plain("hue_shift", "hueShift", -180., 180., 1., 0.)
            },
            plain("opacity", "opacity", 0., 1., 0.01, 1.),
        ],
        FilterKind::Crop => ["left", "top", "right", "bottom"]
            .map(|side| Param {
                unit: "px",
                ..plain(side, side, 0., 4096., 1., 0.)
            })
            .to_vec(),
        FilterKind::Sharpen => vec![plain("sharpness", "sharpness", 0., 1., 0.01, 0.08)],
        FilterKind::Lut => vec![plain("clut_amount", "amount", 0., 1., 0.01, 1.)],
        FilterKind::Mask => vec![plain("opacity", "opacity", 0., 1., 0.01, 1.)],
        _ => Vec::new(),
    }
}

/// The stored value of a setting, or the engine's default when it is missing or not a number.
pub fn stored(filter: &Filter, param: &Param) -> f64 {
    let settings = &filter.settings;
    // libobs' speex method saves no level at its default of -30 dB.
    let speex = settings.get("method").and_then(Value::as_str) == Some("speex");
    let fallback = if param.key == "suppress_level" && speex {
        -30.
    } else {
        param.fallback
    };
    settings
        .get(param.key)
        .and_then(Value::as_f64)
        .unwrap_or(fallback)
}

/// A number the way the field shows it: no trailing zeros.
pub fn number(value: f64) -> String {
    let text = format!("{value:.3}");
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// The kinds the user may add to an audio or a video chain.
pub fn addable(audio: bool) -> &'static [FilterKind] {
    if audio {
        &ADDABLE_AUDIO
    } else {
        &ADDABLE_VIDEO
    }
}

fn source_of(id: SourceId, cx: &gpui::App) -> Option<Source> {
    let mirror = EngineState::global(cx).scenes.read(cx);
    mirror
        .sources
        .iter()
        .find(|source| source.id == id)
        .cloned()
}

fn kind_label(cx: &gpui::App, kind: FilterKind) -> SharedString {
    t(cx, &format!("scenes.filters.kinds.{}", kind_key(kind)))
}

/// Creates a filter of `kind` at the end of the source's chain, called `name` or, when that is
/// taken, something the engine accepts.
pub(super) fn add_filter(
    source: SourceId,
    kind: FilterKind,
    name: &str,
    settings: Settings,
    cx: &gpui::App,
) -> Result<FilterId, SharedString> {
    let name = {
        let current = source_of(source, cx);
        let taken = current
            .iter()
            .flat_map(|source| source.filters.iter().map(|filter| filter.name.as_str()));
        unique_name(name, taken)
    };
    attempt(cx, |engine| {
        engine.add_filter(
            source,
            NewFilter {
                kind,
                name,
                settings,
            },
        )
    })
}

// ---- One setting -------------------------------------------------------------------------------------

/// A filter setting: a slider for the range and a field for an exact value, both committing once
/// (on release or Enter).
struct ParamState {
    slider: Entity<SliderState>,
    /// The engine value the slider and the field were last set from.
    seen: f64,
    input: Entity<InputState>,
    _subscriptions: [Subscription; 2],
}

// ---- The chain -----------------------------------------------------------------------------------------

/// The filter chain of one source: order, bypass, remove and the settings the engine knows. Unless
/// `flat` it is a list to select in, with the selected filter's settings under it, and adds
/// built-in filters.
pub struct FilterChain {
    pub(super) source: SourceId,
    audio: bool,
    /// The Audio filters page: rows without boxes, and no add control (the page shows an
    /// [`AddFilterPanel`] beside it).
    flat: bool,
    /// A filter just added from the panel: its row is marked.
    added: Option<FilterId>,
    /// The filter whose settings show, unless `flat`; the first one when it is gone.
    selected: Option<FilterId>,
    /// The dialog around the chain is closing: a field that loses the focus then sends nothing.
    closed: bool,
    params: HashMap<(FilterId, &'static str), ParamState>,
    pub(super) error: Option<SharedString>,
    _mirror: Subscription,
}

impl FilterChain {
    pub fn new(
        source: SourceId,
        audio: bool,
        flat: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let scenes = EngineState::global(cx).scenes.clone();
        Self {
            source,
            audio,
            flat,
            added: None,
            selected: None,
            closed: false,
            params: HashMap::new(),
            error: None,
            _mirror: cx.observe(&scenes, |_, _, cx| cx.notify()),
        }
    }

    /// Marks the row of a filter just added from an [`AddFilterPanel`].
    pub fn mark_added(&mut self, filter: FilterId, cx: &mut Context<Self>) {
        self.added = Some(filter);
        // The mark says "this is the one you added"; it fades after a moment.
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(2))
                .await;
            this.update(cx, |chain, cx| {
                if chain.added == Some(filter) {
                    chain.added = None;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Commits `value` to the setting `key` of a filter of `kind`; returns the message shown, if
    /// any.
    #[cfg(test)]
    pub fn commit_for_test(
        &mut self,
        filter: FilterId,
        kind: FilterKind,
        key: &str,
        value: f64,
        cx: &mut Context<Self>,
    ) -> Option<SharedString> {
        let param = params(kind)
            .into_iter()
            .find(|param| param.key == key)
            .expect("a setting of the kind");
        self.commit(filter, param, value, cx);
        self.error.clone()
    }

    #[cfg(test)]
    pub fn added_for_test(&self) -> Option<FilterId> {
        self.added
    }

    /// Adds a filter of `kind` at the end of the chain and shows its settings.
    fn add(&mut self, kind: FilterKind, cx: &mut Context<Self>) {
        let name = kind_label(cx, kind);
        match add_filter(self.source, kind, &name, Settings::new(), cx) {
            Ok(filter) => (self.selected, self.error) = (Some(filter), None),
            Err(error) => self.error = Some(error),
        }
        cx.notify();
    }

    /// Sends the values typed but not yet sent, for the dialog's Apply. Whether nothing was
    /// refused: if not, the reason shows.
    pub fn apply(&mut self, cx: &mut Context<Self>) -> bool {
        self.error = None;
        let typed: Vec<_> = self
            .params
            .iter()
            .filter_map(|((filter, key), state)| {
                let text = state.input.read(cx).value().trim().replace(',', ".");
                let value = text.parse::<f64>().ok()?;
                // As the field shows it: a stored value may have more digits.
                (text != number(state.seen)).then_some((*filter, *key, value))
            })
            .collect();
        for (filter, key, value) in typed {
            let kind = source_of(self.source, cx)
                .and_then(|source| source.filters.into_iter().find(|each| each.id == filter))
                .map(|filter| filter.kind);
            let param = kind.and_then(|kind| params(kind).into_iter().find(|each| each.key == key));
            if let Some(param) = param {
                self.commit(filter, param, value, cx);
                if self.error.is_some() {
                    return false;
                }
            }
        }
        self.closed = true;
        true
    }

    /// Sends nothing from now on: the dialog puts the chain back.
    pub fn discard(&mut self) {
        self.closed = true;
    }

    fn move_filter(&mut self, filter: FilterId, offset: isize, cx: &mut Context<Self>) {
        let Some(source) = source_of(self.source, cx) else {
            return;
        };
        let audio = self.audio;
        let chain: Vec<_> = source
            .filters
            .iter()
            .filter(|each| {
                each.kind.is_audio() == Some(audio) || (each.kind.is_audio().is_none() && !audio)
            })
            .collect();
        let Some(at) = chain.iter().position(|each| each.id == filter) else {
            return;
        };
        let Some(neighbour) = at.checked_add_signed(offset).and_then(|to| chain.get(to)) else {
            return;
        };
        // The engine's index counts the whole list, not just this part of it.
        let Some(to) = source
            .filters
            .iter()
            .position(|each| each.id == neighbour.id)
        else {
            return;
        };
        let (id, filter) = (self.source, filter);
        self.error = attempt(cx, |engine| engine.move_filter(id, filter, to as u32)).err();
        cx.notify();
    }

    fn set_enabled(&mut self, filter: FilterId, enabled: bool, cx: &mut Context<Self>) {
        let source = self.source;
        self.error = attempt(cx, |engine| {
            engine.set_filter_enabled(source, filter, enabled)
        })
        .err();
        cx.notify();
    }

    fn ask_remove(
        &mut self,
        filter: FilterId,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let spec = Confirm {
            title: t_args(cx, "scenes.filters.confirmRemove.title", &[("name", &name)]),
            body: t(cx, "scenes.filters.confirmRemove.body"),
            confirm: t(cx, "scenes.filters.confirmRemove.confirm"),
            cancel: t(cx, "scenes.filters.confirmRemove.cancel"),
            destructive: true,
        };
        let this = cx.entity();
        confirm::open(window, cx, spec, move |_, cx| {
            this.update(cx, |chain, cx| chain.remove(filter, cx))
        });
    }

    fn remove(&mut self, filter: FilterId, cx: &mut Context<Self>) {
        let source = self.source;
        self.error = attempt(cx, |engine| engine.remove_filter(source, filter)).err();
        self.params.retain(|(id, _), _| *id != filter);
        cx.notify();
    }

    /// Commits one setting: the value kept inside the range, and only when it is a change.
    pub(super) fn commit(
        &mut self,
        filter: FilterId,
        param: Param,
        value: f64,
        cx: &mut Context<Self>,
    ) {
        if self.closed {
            return;
        }
        let Some(source) = source_of(self.source, cx) else {
            return;
        };
        let Some(current) = source.filters.iter().find(|each| each.id == filter) else {
            return;
        };
        if !value.is_finite() || value == stored(current, &param) {
            cx.notify();
            return;
        }
        let value = value.clamp(param.min, param.max);
        // A gate that closes above where it opens chatters or never closes: refuse it and put the
        // control back to the engine's value.
        let crossed = current.kind == FilterKind::NoiseGate
            && match param.key {
                "open_threshold" => {
                    value
                        < current
                            .settings
                            .get("close_threshold")
                            .and_then(Value::as_f64)
                            .unwrap_or(-32.)
                }
                "close_threshold" => {
                    value
                        > current
                            .settings
                            .get("open_threshold")
                            .and_then(Value::as_f64)
                            .unwrap_or(-26.)
                }
                _ => false,
            };
        if crossed {
            self.params.remove(&(filter, param.key));
            self.error = Some(t(cx, "scenes.filters.gateOrder"));
            cx.notify();
            return;
        }
        let mut patch = Settings::new();
        // Whole numbers as integers: the crop's pixel settings are read as integers only.
        let stored = if value.fract() == 0. {
            Value::from(value as i64)
        } else {
            Value::from(value)
        };
        patch.insert(param.key.to_string(), stored);
        let id = self.source;
        self.error = attempt(cx, |engine| {
            engine.update_filter_settings(id, filter, patch)
        })
        .err();
        cx.notify();
    }

    /// Asks for the image a LUT or mask reads, in the system's open panel; a cancelled panel
    /// changes nothing.
    fn choose_image(&mut self, filter: FilterId, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |chain, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths
                .first()
                .and_then(|path| path.to_str())
                .map(str::to_string)
            else {
                return;
            };
            chain
                .update(cx, |chain, cx| chain.set_image(filter, path, cx))
                .ok();
        })
        .detach();
    }

    fn set_image(&mut self, filter: FilterId, path: String, cx: &mut Context<Self>) {
        // gpui's open panel takes no file-type filter: a file the engine cannot read is refused.
        if !FileKind::Image.accepts(&path) {
            self.error = Some(t(cx, "scenes.filters.imageRefused"));
            cx.notify();
            return;
        }
        let mut patch = Settings::new();
        patch.insert("image_path".into(), Value::String(path));
        let id = self.source;
        self.error = attempt(cx, |engine| {
            engine.update_filter_settings(id, filter, patch)
        })
        .err();
        cx.notify();
    }

    /// The state of one setting, created on first use and following the engine's value while
    /// nobody edits it.
    fn param_state(
        &mut self,
        filter: FilterId,
        param: Param,
        value: f64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Entity<SliderState>, Entity<InputState>) {
        if let Some(state) = self.params.get_mut(&(filter, param.key)) {
            let (slider, input) = (state.slider.clone(), state.input.clone());
            // Only when the engine's value changed: a redraw mid-drag must not snap the slider back.
            if state.seen != value {
                state.seen = value;
                slider.update(cx, |slider, cx| slider.set_value(value as f32, window, cx));
                input.update(cx, |input, cx| input.set_value(number(value), window, cx));
            }
            return (slider, input);
        }
        let slider = cx.new(|_| {
            SliderState::new()
                .min(param.min as f32)
                .max(param.max as f32)
                .step(param.step as f32)
                .default_value(value as f32)
        });
        let input = cx.new(|cx| InputState::new(window, cx).default_value(number(value)));
        let on_slider = cx.subscribe(&slider, move |chain, _, event: &SliderEvent, cx| {
            if let SliderEvent::Release(SliderValue::Single(value)) = event {
                chain.commit(filter, param, f64::from(*value), cx);
            }
        });
        let on_input = cx.subscribe(&input, move |chain, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                let typed = input.read(cx).value().trim().replace(',', ".");
                match typed.parse::<f64>() {
                    Ok(value) => chain.commit(filter, param, value, cx),
                    // Not a number: put the stored value back.
                    Err(_) => cx.notify(),
                }
            }
        });
        self.params.insert(
            (filter, param.key),
            ParamState {
                seen: value,
                slider: slider.clone(),
                input: input.clone(),
                _subscriptions: [on_slider, on_input],
            },
        );
        (slider, input)
    }
}

impl FilterChain {
    /// A filter's name, with its kind and that it is bypassed where the name does not say it.
    fn filter_name(filter: &Filter, cx: &gpui::App) -> gpui::Div {
        let p = Palette::global(cx);
        let name: SharedString = filter.name.clone().into();
        let kind: SharedString = if filter.kind == FilterKind::Unknown {
            filter.obs_id.clone().into()
        } else {
            kind_label(cx, filter.kind)
        };
        v_flex()
            .flex_1()
            .min_w_0()
            // Names can come from an imported collection: text only.
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(name.clone()),
            )
            .when(kind != name || !filter.enabled, |this| {
                this.child(
                    h_flex()
                        .gap(px(8.))
                        .text_size(px(12.))
                        .text_color(p.text_2)
                        .when(kind != name, |this| {
                            this.child(MonoTag::new(kind.clone(), None))
                        })
                        .when(!filter.enabled, |this| {
                            this.child(t(cx, "scenes.filters.bypassed"))
                        }),
                )
            })
    }

    /// The row of the filter at `index` of `count`: its number, `name`, and the buttons that turn
    /// it on or off, move and remove it.
    fn filter_row(
        filter: &Filter,
        (index, count): (usize, usize),
        name_area: impl IntoElement,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let p = Palette::global(cx);
        let id = filter.id;
        let name: SharedString = filter.name.clone().into();
        h_flex()
            .gap(px(8.))
            .items_center()
            .child(
                div()
                    .w(px(20.))
                    .text_size(px(12.))
                    .text_color(p.text_2)
                    .child((index + 1).to_string()),
            )
            .child(name_area)
            .child(
                div()
                    .debug_selector(move || format!("enabled-{}", id.0))
                    .child(
                        Switch::new(gpui::ElementId::Name(format!("enabled-{}", id.0).into()))
                            .checked(filter.enabled)
                            .accessibility_label(t_args(
                                cx,
                                "scenes.filters.enabled",
                                &[("name", &name)],
                            ))
                            .on_click(cx.listener(move |chain, enabled: &bool, _, cx| {
                                chain.set_enabled(id, *enabled, cx);
                            })),
                    ),
            )
            .child(
                icon_button(
                    gpui::ElementId::Name(format!("filter-up-{}", id.0).into()),
                    "chevron-up",
                    t_args(cx, "scenes.filters.moveUp", &[("name", &name)]),
                )
                .disabled(index == 0)
                .debug_selector(move || format!("filter-up-{}", id.0))
                .on_click(cx.listener(move |chain, _, _, cx| {
                    chain.move_filter(id, -1, cx);
                })),
            )
            .child(
                icon_button(
                    gpui::ElementId::Name(format!("filter-down-{}", id.0).into()),
                    "chevron-down",
                    t_args(cx, "scenes.filters.moveDown", &[("name", &name)]),
                )
                .disabled(index + 1 == count)
                .debug_selector(move || format!("filter-down-{}", id.0))
                .on_click(cx.listener(move |chain, _, _, cx| {
                    chain.move_filter(id, 1, cx);
                })),
            )
            .child(
                icon_button(
                    gpui::ElementId::Name(format!("filter-remove-{}", id.0).into()),
                    "trash",
                    t_args(cx, "scenes.filters.remove", &[("name", &name)]),
                )
                .debug_selector(move || format!("filter-remove-{}", id.0))
                .on_click(cx.listener({
                    let name_for_remove = name.clone();
                    move |chain, _, window, cx| chain.ask_remove(id, &name_for_remove, window, cx)
                })),
            )
    }

    /// Adds what `filter` has to set to `this`: its plugin, its image and its values.
    fn settings(
        &mut self,
        this: gpui::Div,
        filter: &Filter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let p = *Palette::global(cx);
        let id = filter.id;
        let flat = self.flat;
        let inset = px(if flat { 28. } else { 0. });
        let settings: Vec<_> = params(filter.kind)
            .iter()
            .map(|param| {
                let value = stored(filter, param);
                let (slider, input) = self.param_state(id, *param, value, window, cx);
                let key = param.key;
                let label = t(cx, &format!("scenes.filters.params.{}", param.label));
                let name = div()
                    .text_size(px(13.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(label.clone());
                // The dialog's column has no room for the name beside the slider.
                let (above, beside) = match flat {
                    true => (None, Some(name.w(px(120.)).flex_none())),
                    false => (Some(name), None),
                };
                let control = h_flex()
                    .gap(px(16.))
                    .items_center()
                    .children(beside)
                    .child(
                        div().flex_1().min_w(px(96.)).child(
                            Slider::new(&slider)
                                .horizontal()
                                .accessibility_label(label.clone()),
                        ),
                    )
                    .child(
                        h_flex()
                            .w(px(140.))
                            .flex_none()
                            .gap(px(6.))
                            .items_center()
                            .child(
                                div()
                                    .flex_1()
                                    .debug_selector(move || format!("filter-{}-{key}", id.0))
                                    .child(
                                        Input::new(&input)
                                            .aria_label(label)
                                            .min_h(px(CONTROL_HEIGHT)),
                                    ),
                            )
                            .child(
                                div()
                                    .w(px(24.))
                                    .text_size(px(12.))
                                    .text_color(p.text_2)
                                    .child(param.unit),
                            ),
                    );
                v_flex().children(above).child(control).into_any_element()
            })
            .collect();

        this.when(is_plugin(filter.kind), |this| {
            this.child(self.plugin_row(filter, cx))
        })
        .when(reads_image(filter.kind), |this| {
            let path = filter
                .settings
                .get("image_path")
                .and_then(Value::as_str)
                .filter(|path| !path.is_empty())
                .map(str::to_string);
            let shown = path.unwrap_or_else(|| t(cx, "scenes.filters.noImage").into());
            this.child(
                h_flex()
                    .pl(inset)
                    .gap(px(16.))
                    .items_center()
                    .child(
                        div()
                            .w(px(120.))
                            .flex_none()
                            .text_size(px(13.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(t(cx, "scenes.filters.params.image")),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.))
                            .text_color(p.text_2)
                            .child(shown),
                    )
                    .child(
                        Button::new(gpui::ElementId::Name(
                            format!("filter-image-{}", id.0).into(),
                        ))
                        .label(t(cx, "scenes.filters.chooseImage"))
                        .h(px(CONTROL_HEIGHT))
                        .debug_selector(move || format!("filter-image-{}", id.0))
                        .on_click(cx.listener(move |chain, _, _, cx| chain.choose_image(id, cx))),
                    ),
            )
        })
        .when(filter.kind == FilterKind::NoiseSuppression, |this| {
            this.child(
                div()
                    .pl(inset)
                    .text_size(px(12.))
                    .text_color(p.text_2)
                    .child(t(cx, "scenes.filters.params.suppressHint")),
            )
        })
        .when(!settings.is_empty(), |this| {
            this.child(v_flex().gap(px(8.)).pl(inset).children(settings))
        })
    }

    /// "Add filter", which opens the list of what can be added.
    fn add_button(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let kinds = addable(self.audio);
        let this = cx.entity().downgrade();
        div().text_color(Palette::global(cx).text).child(
            Button::new("add-filter")
                .label(t(cx, "scenes.filters.add"))
                .icon(Icon::empty().path("icons/plus.svg"))
                .h(px(CONTROL_HEIGHT))
                .debug_selector(|| "add-filter".into())
                .dropdown_menu_with_anchor(gpui::Anchor::TopRight, move |menu, _, cx| {
                    kinds.iter().fold(menu, |menu, kind| {
                        let (this, kind) = (this.clone(), *kind);
                        menu.item(PopupMenuItem::new(kind_label(cx, kind)).on_click(
                            move |_, _, cx| {
                                this.update(cx, |chain, cx| chain.add(kind, cx)).ok();
                            },
                        ))
                    })
                }),
        )
    }

    /// The dialog's form: "Add filter", the list, and the settings of the filter selected in it.
    fn list(&mut self, chain: &[Filter], window: &mut Window, cx: &mut Context<Self>) -> gpui::Div {
        let p = *Palette::global(cx);
        let chosen = chain.iter().find(|each| Some(each.id) == self.selected);
        let chosen = chosen.or(chain.first());
        let mut rows = Vec::new();
        for (index, filter) in chain.iter().enumerate() {
            let id = filter.id;
            let on = chosen.is_some_and(|chosen| chosen.id == id);
            let name = div()
                .id(gpui::ElementId::Name(
                    format!("filter-select-{}", id.0).into(),
                ))
                .debug_selector(move || format!("filter-select-{}", id.0))
                .role(gpui::Role::ListBoxOption)
                .aria_label(SharedString::from(filter.name.clone()))
                .aria_selected(on)
                .flex()
                .items_center()
                .flex_1()
                .min_w_0()
                .min_h(px(CONTROL_HEIGHT))
                .cursor_pointer()
                .on_key_down(cx.listener(move |chain, event, _, cx| {
                    if is_press(event) {
                        chain.selected = Some(id);
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(move |chain, _, _, cx| {
                    chain.selected = Some(id);
                    cx.notify();
                }))
                .child(Self::filter_name(filter, cx));
            let focus = SharedString::from(format!("filter-focus-{}", id.0));
            let name = keyboard_stop(name, focus, p.accent, window, cx);
            rows.push(
                Self::filter_row(filter, (index, chain.len()), name, cx)
                    .debug_selector(move || format!("filter-{}", id.0))
                    .px(px(8.))
                    .py(px(4.))
                    .border_l_4()
                    .border_color(if on {
                        p.accent
                    } else {
                        gpui::transparent_black()
                    })
                    .when(on, |this| this.bg(p.surface_raised)),
            );
        }
        let settings = chosen.map(|filter| {
            let heading = div()
                .text_size(px(12.))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(p.text_2)
                .truncate()
                .child(filter.name.to_uppercase());
            let panel = v_flex()
                .debug_selector(|| "filter-settings".into())
                .gap(px(12.))
                .p(px(16.))
                .border_t_1()
                .border_color(p.border)
                .child(heading);
            self.settings(panel, filter, window, cx)
        });
        let about = t(cx, "scenes.filters.videoNote");
        let header = h_flex()
            .flex_none()
            .gap(px(8.))
            .text_color(p.text_2)
            .child(t(cx, "studio.menu.filters"))
            .child(
                div()
                    .id("filters-about")
                    .role(gpui::Role::Image)
                    .aria_label(about.clone())
                    .child(icon("info", 16.))
                    .tooltip(move |window, cx| Tooltip::new(about.clone()).build(window, cx)),
            )
            .child(div().flex_1())
            .child(self.add_button(cx));
        let list = if rows.is_empty() {
            let none = t(cx, "scenes.filters.emptyVideo");
            let none = div().p(px(16.)).text_color(p.text_2).child(none);
            none.into_any_element()
        } else {
            v_flex()
                .id("filter-list")
                .role(gpui::Role::ListBox)
                .aria_label(t(cx, "scenes.sourceProperties.filters.title"))
                .flex_none()
                .children(rows)
                .into_any_element()
        };
        v_flex().size_full().gap(px(12.)).child(header).child(
            v_flex()
                .id("filter-panel")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .border_1()
                .border_color(p.border)
                .bg(p.surface)
                .child(list)
                .children(settings),
        )
    }
}

impl Render for FilterChain {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let Some(source) = source_of(self.source, cx) else {
            return div().into_any_element();
        };
        let audio = self.audio;
        let chain: Vec<Filter> = source
            .filters
            .iter()
            .filter(|filter| match filter.kind.is_audio() {
                Some(is_audio) => is_audio == audio,
                None => !audio,
            })
            .cloned()
            .collect();
        let error = self.error.clone().map(ErrorLine);
        if !self.flat {
            let list = self.list(&chain, window, cx);
            return list.children(error).into_any_element();
        }
        let count = chain.len();
        let rows: Vec<_> = chain
            .iter()
            .enumerate()
            .map(|(index, filter)| {
                let id = filter.id;
                let marked = self.added == Some(id);
                let name = Self::filter_name(filter, cx);
                let row = v_flex()
                    .debug_selector(move || format!("filter-{}", id.0))
                    .gap(px(12.))
                    .px(px(16.))
                    .py(px(16.))
                    .border_b_1()
                    .border_color(p.border)
                    .when(marked, |this| this.border_l_4().border_color(p.accent))
                    .child(Self::filter_row(filter, (index, count), name, cx));
                self.settings(row, filter, window, cx)
                    .id(gpui::ElementId::Name(format!("filter-{}", id.0).into()))
            })
            .collect();
        v_flex()
            .gap(px(12.))
            .child(if rows.is_empty() {
                div()
                    .py(px(16.))
                    .text_color(p.text_2)
                    .child(t(cx, "scenes.filters.emptyAudioFlat"))
            } else {
                v_flex().children(rows)
            })
            .children(error)
            .into_any_element()
    }
}

// ---- The list that adds filters -------------------------------------------------------------------------

/// A filter was added from the panel: the page marks its row in the chain.
pub struct FilterAdded(pub FilterId);

impl EventEmitter<FilterAdded> for AddFilterPanel {}

/// The Audio filters side panel: a searchable list of the built-in filters, each with what it does
/// and whether the channel already has one, and of the user's plugins; picking one adds it at the
/// end of the chain and reports its id as a [`FilterAdded`] event.
pub struct AddFilterPanel {
    source: SourceId,
    query: Entity<InputState>,
    pub(super) plugins: Entity<PluginList>,
    error: Option<SharedString>,
    _subscriptions: [Subscription; 3],
}

impl AddFilterPanel {
    pub fn new(source: SourceId, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let query = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(cx, "scenes.filters.panel.search"))
        });
        let scenes = EngineState::global(cx).scenes.clone();
        let plugins = cx.new(|cx| PluginList::new(source, query.clone(), cx));
        Self {
            source,
            _subscriptions: [
                cx.subscribe(&plugins, |_, _, added: &FilterAdded, cx| {
                    cx.emit(FilterAdded(added.0));
                }),
                cx.observe(&scenes, |_, _, cx| cx.notify()),
                cx.subscribe(&query, |_, _, _: &InputEvent, cx| cx.notify()),
            ],
            query,
            plugins,
            error: None,
        }
    }

    fn add(&mut self, kind: FilterKind, cx: &mut Context<Self>) {
        let name = kind_label(cx, kind);
        match add_filter(self.source, kind, &name, Settings::new(), cx) {
            Ok(id) => {
                self.error = None;
                cx.emit(FilterAdded(id));
            }
            Err(error) => self.error = Some(error),
        }
        cx.notify();
    }
}

impl Render for AddFilterPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let Some(source) = source_of(self.source, cx) else {
            return div().into_any_element();
        };
        let query = self.query.read(cx).value().trim().to_string();
        let needle = query.to_lowercase();
        let kinds: Vec<_> = ADDABLE_AUDIO
            .iter()
            .copied()
            .filter(|kind| {
                let key = kind_key(*kind);
                format!(
                    "{} {}",
                    kind_label(cx, *kind),
                    t(cx, &format!("scenes.filters.about.{key}"))
                )
                .to_lowercase()
                .contains(&needle)
            })
            .collect();
        let rows: Vec<_> = kinds
            .iter()
            .map(|kind| {
                let kind = *kind;
                let key = kind_key(kind);
                let present = source.filters.iter().any(|filter| filter.kind == kind);
                let row = h_flex().id(gpui::ElementId::Name(format!("add-{key}").into()));
                keyboard_stop(
                    row,
                    SharedString::from(format!("add-focus-{key}")),
                    p.accent,
                    window,
                    cx,
                )
                .on_key_down(cx.listener(move |panel, event, _, cx| {
                    if is_press(event) {
                        panel.add(kind, cx);
                    }
                }))
                .debug_selector(move || format!("add-{key}"))
                .min_h(px(56.))
                .gap(px(12.))
                .px(px(16.))
                .py(px(12.))
                .items_center()
                .cursor_pointer()
                .border_b_1()
                .border_color(p.border)
                .hover(|this| this.bg(p.surface_raised))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(
                            h_flex()
                                .gap(px(8.))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(kind_label(cx, kind))
                                .when(present, |this| {
                                    this.child(MonoTag::new(
                                        t(cx, "scenes.filters.panel.inChain"),
                                        None,
                                    ))
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(p.text_2)
                                .child(t(cx, &format!("scenes.filters.about.{key}"))),
                        ),
                )
                .child(icon("plus", 16.).text_color(p.text_2))
                .on_click(cx.listener(move |panel, _, _, cx| panel.add(kind, cx)))
                .into_any_element()
            })
            .collect();

        v_flex()
            .id("add-filter-panel")
            .debug_selector(|| "add-filter-panel".into())
            .border_1()
            .border_color(p.border)
            .bg(p.surface)
            .child(
                v_flex()
                    .gap(px(12.))
                    .p(px(16.))
                    .border_b_1()
                    .border_color(p.border)
                    // The source name can come from an import: text only.
                    .child(
                        div()
                            .text_size(px(14.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(t_args(
                                cx,
                                "scenes.filters.panel.title",
                                &[("name", &source.name)],
                            )),
                    )
                    .child(
                        Input::new(&self.query)
                            .aria_label(t(cx, "scenes.filters.panel.search"))
                            .min_h(px(CONTROL_HEIGHT)),
                    ),
            )
            .child(
                if rows.is_empty() && self.plugins.read(cx).matching(cx).is_empty() {
                    div()
                        .p(px(16.))
                        .text_size(px(13.))
                        .text_color(p.text_2)
                        .child(t_args(
                            cx,
                            "scenes.filters.panel.noMatch",
                            &[("query", &query)],
                        ))
                        .into_any_element()
                } else {
                    v_flex().children(rows).into_any_element()
                },
            )
            .child(self.plugins.clone())
            .children(
                self.error
                    .clone()
                    .map(|error| div().px(px(16.)).pb(px(16.)).child(ErrorLine(error))),
            )
            .into_any_element()
    }
}
