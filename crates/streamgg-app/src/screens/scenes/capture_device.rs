//! Chooses which display, window, camera or audio device a capture source uses.
//! The Studio's add-source and source properties popups mount
//! [`CaptureDevicePicker`] and write what it reports into the source's settings.
//!
//! The devices come from the media backend, listed off the UI thread (a window list can take a
//! moment); until they arrive the picker says it is looking. Names come from the OS and are shown
//! as text only.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Context, Entity, EventEmitter, InteractiveElement as _, IntoElement, ParentElement, Render,
    Styled, Subscription, Window, div, px,
};
use gpui_component::button::Button;
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::switch::Switch;
use gpui_component::{h_flex, v_flex};
use streamgg_engine::{CaptureDevice, Error, SourceId, SourceKind};

use crate::components::EmptyState;
use crate::i18n::{t, t_args};
use crate::screens::mixer::ui::{Choice, choice_state, source_kind_key};
use crate::services::engine::EngineService;
use crate::theme::{CONTROL_HEIGHT, Palette};

/// Kinds whose device or window comes from the media backend.
pub const CAPTURE: [SourceKind; 8] = [
    SourceKind::Display,
    SourceKind::Window,
    SourceKind::Game,
    SourceKind::Camera,
    SourceKind::CaptureCard,
    SourceKind::AudioInput,
    SourceKind::AudioOutput,
    SourceKind::AppAudio,
];
/// Kinds with no default to fall back on: the user must choose what to capture.
pub const NO_DEFAULT: [SourceKind; 3] =
    [SourceKind::Window, SourceKind::Game, SourceKind::AppAudio];
/// Kinds whose empty list may mean the OS has not allowed screen recording.
const SCREEN: [SourceKind; 3] = [SourceKind::Display, SourceKind::Window, SourceKind::Game];
const DEFAULT: &str = "default";

/// What listing the devices came to.
enum Devices {
    Loading,
    /// The media engine is not running here.
    Unavailable,
    /// The kind has nothing to choose.
    None,
    Failed,
    Ready {
        /// The settings key the choice is written under.
        key: String,
        list: Vec<CaptureDevice>,
    },
}

/// The user picked a device (or the default): write `device` under `key` in the source's
/// settings; `None` removes the key.
pub struct DeviceChosen {
    pub key: String,
    pub device: Option<String>,
}

pub struct CaptureDevicePicker {
    kind: SourceKind,
    source: Option<SourceId>,
    /// Picks the wording for when the media engine is not running.
    new_source: bool,
    /// The stored device id (`None`: the default, or nothing chosen yet).
    value: Option<String>,
    devices: Devices,
    /// A game source offers what looks like a game until the user asks for the rest.
    show_all: bool,
    /// A round counts one search; an answer of an older round is dropped.
    round: u32,
    select: Option<(Entity<SelectState<Vec<Choice>>>, Subscription)>,
}

impl EventEmitter<DeviceChosen> for CaptureDevicePicker {}

impl CaptureDevicePicker {
    /// `source` is the existing source whose own settings key is used, `None` for a new one.
    pub fn new(
        kind: SourceKind,
        source: Option<SourceId>,
        new_source: bool,
        value: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut picker = Self {
            kind,
            source,
            new_source,
            value,
            devices: if CAPTURE.contains(&kind) {
                Devices::Loading
            } else {
                Devices::None
            },
            show_all: false,
            round: 0,
            select: None,
        };
        picker.refresh(window, cx);
        picker
    }

    /// The stored choice changed elsewhere (the engine, or another popup).
    pub fn set_value(
        &mut self,
        value: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.value != value {
            self.value = value;
            self.rebuild(window, cx);
            cx.notify();
        }
    }

    /// Lists the devices again.
    pub fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !CAPTURE.contains(&self.kind) {
            return;
        }
        self.devices = Devices::Loading;
        self.select = None;
        self.round += 1;
        let (round, kind, source) = (self.round, self.kind, self.source);
        let service = EngineService::global(cx).clone();
        cx.spawn_in(window, async move |picker, cx| {
            let listed = cx
                .background_executor()
                .spawn(async move {
                    service.with(|engine| {
                        let key = engine.capture_device_key(kind, source)?.map(str::to_owned);
                        let list = engine.capture_devices(kind)?;
                        Ok((key, list))
                    })
                })
                .await;
            picker
                .update_in(cx, |picker, window, cx| {
                    if picker.round != round {
                        return;
                    }
                    picker.devices = match listed {
                        Ok((Some(key), list)) => Devices::Ready { key, list },
                        Ok((None, _)) => Devices::None,
                        Err(Error::MediaBackendUnavailable) => Devices::Unavailable,
                        Err(error) => {
                            log::warn!("listing capture devices failed: {error}");
                            Devices::Failed
                        }
                    };
                    picker.rebuild(window, cx);
                    cx.notify();
                })
                .ok();
        })
        .detach();
        cx.notify();
    }

    fn has_default(&self) -> bool {
        !NO_DEFAULT.contains(&self.kind)
    }

    /// The stored id, with the default as `None`.
    fn stored(&self) -> Option<&str> {
        self.value
            .as_deref()
            .filter(|value| !(self.has_default() && *value == DEFAULT))
    }

    /// Whether the picker offers `device`: for a game source only a game, or what it captures now.
    fn offers(&self, device: &CaptureDevice) -> bool {
        self.kind != SourceKind::Game
            || self.show_all
            || device.game
            || self.stored() == Some(device.id.as_str())
    }

    /// The options of the select: the default, the devices, and a stored id that is gone.
    fn options(&self, cx: &gpui::App) -> Vec<Choice> {
        let Devices::Ready { list, .. } = &self.devices else {
            return Vec::new();
        };
        let kind = source_kind_key(self.kind).unwrap_or_default();
        // The engine lists the system default audio device under the same id as our own default
        // option; keep only ours.
        let devices = list
            .iter()
            .filter(|device| !(self.has_default() && device.id == DEFAULT) && self.offers(device));
        let mut options = Vec::new();
        if self.has_default() {
            options.push(Choice {
                id: DEFAULT.into(),
                label: t_args(cx, "scenes.capture.default", &[("kind", &kind)]),
            });
        }
        options.extend(devices.clone().map(|device| Choice {
            id: device.id.clone(),
            label: device.name.clone().into(),
        }));
        if let Some(stored) = self.stored()
            && !devices.clone().any(|device| device.id == stored)
        {
            options.push(Choice {
                id: stored.into(),
                label: t_args(cx, "scenes.capture.missing", &[("id", &stored)]),
            });
        }
        options
    }

    fn rebuild(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let options = self.options(cx);
        let selected = self
            .stored()
            .map(str::to_owned)
            .or_else(|| self.has_default().then(|| DEFAULT.to_string()));
        let state = choice_state(options, selected.as_deref(), window, cx);
        let subscription =
            cx.subscribe(&state, |picker, _, event: &SelectEvent<Vec<Choice>>, cx| {
                let SelectEvent::Confirm(Some(id)) = event else {
                    return;
                };
                let Devices::Ready { key, .. } = &picker.devices else {
                    return;
                };
                let device = (id != DEFAULT).then(|| id.clone());
                picker.value = device
                    .clone()
                    .or_else(|| picker.has_default().then(|| DEFAULT.to_string()));
                cx.emit(DeviceChosen {
                    key: key.clone(),
                    device,
                });
                cx.notify();
            });
        self.select = Some((state, subscription));
    }
}

impl Render for CaptureDevicePicker {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let refresh = |cx: &mut Context<Self>| {
            Button::new("refresh-devices")
                .label(t(cx, "scenes.capture.refresh"))
                .h(px(CONTROL_HEIGHT))
                .debug_selector(|| "refresh-devices".into())
                .on_click(cx.listener(|picker, _, window, cx| picker.refresh(window, cx)))
        };
        match &self.devices {
            Devices::None => div().into_any_element(),
            Devices::Loading => div()
                .debug_selector(|| "devices-loading".into())
                .child(crate::components::states::loading(
                    cx,
                    t(cx, "scenes.capture.loading"),
                ))
                .into_any_element(),
            Devices::Unavailable => div()
                .debug_selector(|| "devices-unavailable".into())
                .border_1()
                .border_color(p.border_strong)
                .px(px(12.))
                .py(px(8.))
                .text_size(px(12.))
                .child(format!(
                    "{} {}",
                    t(
                        cx,
                        if self.new_source {
                            "scenes.capture.unavailableNew"
                        } else {
                            "scenes.capture.unavailable"
                        }
                    ),
                    t(cx, "common.mediaEngine.cause"),
                ))
                .into_any_element(),
            Devices::Failed => EmptyState::new(
                t(cx, "scenes.capture.errorTitle"),
                t(cx, "scenes.capture.errorBody"),
            )
            .action(refresh(cx))
            .into_any_element(),
            Devices::Ready { list, .. } => {
                let stored = self.stored().map(str::to_owned);
                let missing = stored
                    .as_deref()
                    .is_some_and(|stored| !list.iter().any(|device| device.id == stored));
                let kind = source_kind_key(self.kind).unwrap_or_default();
                if list.is_empty() && !missing {
                    let body = if SCREEN.contains(&self.kind) {
                        "scenes.capture.empty.screen"
                    } else {
                        "scenes.capture.empty.device"
                    };
                    return EmptyState::new(t(cx, "scenes.capture.empty.title"), t(cx, body))
                        .action(refresh(cx))
                        .into_any_element();
                }
                let show_all = (self.kind == SourceKind::Game).then(|| {
                    div().debug_selector(|| "show-all".into()).child(
                        Switch::new("show-all")
                            .checked(self.show_all)
                            .label(t(cx, "scenes.capture.showAll"))
                            .on_click(cx.listener(|picker, on: &bool, window, cx| {
                                picker.show_all = *on;
                                picker.rebuild(window, cx);
                                cx.notify();
                            })),
                    )
                });
                if !missing && !list.iter().any(|device| self.offers(device)) {
                    return v_flex()
                        .debug_selector(|| "no-games".into())
                        .child(
                            EmptyState::new(
                                t(cx, "scenes.capture.empty.gameTitle"),
                                t(cx, "scenes.capture.empty.game"),
                            )
                            .action(refresh(cx)),
                        )
                        .children(show_all)
                        .into_any_element();
                }
                if self.select.is_none() {
                    self.rebuild(window, cx);
                }
                let select = self.select.as_ref().map(|(state, _)| state.clone());
                v_flex()
                    .gap(px(8.))
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .items_end()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap(px(4.))
                                    .child(
                                        div()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .child(t(cx, "scenes.capture.label")),
                                    )
                                    // Device and window names come from the OS: text only.
                                    .children(select.map(|state| {
                                        div().debug_selector(|| "capture-select".into()).child(
                                            Select::new(&state)
                                                .h(px(CONTROL_HEIGHT))
                                                .placeholder(t_args(
                                                    cx,
                                                    "scenes.capture.placeholder",
                                                    &[("kind", &kind)],
                                                ))
                                                .accessibility_label(t(cx, "scenes.capture.label")),
                                        )
                                    })),
                            )
                            .child(refresh(cx)),
                    )
                    .children(show_all)
                    .when(missing, |this| {
                        this.child(
                            div()
                                .border_l_2()
                                .border_color(p.pending)
                                .pl(px(12.))
                                .text_size(px(12.))
                                .text_color(p.text_2)
                                .child(t(cx, "scenes.capture.missingNote")),
                        )
                    })
                    .into_any_element()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;
    use streamgg_engine::{CaptureDevice, SourceKind};

    use super::{CaptureDevicePicker, Devices};
    use crate::screens::mixer::testing::setup;
    use crate::theme::CONTROL_HEIGHT;

    #[gpui::test]
    fn the_device_select_is_as_tall_as_the_buttons_beside_it(cx: &mut TestAppContext) {
        let _fixture = setup(cx);
        let (picker, cx) = cx.add_window_view(|window, cx| {
            CaptureDevicePicker::new(SourceKind::Camera, None, true, None, window, cx)
        });
        cx.run_until_parked();
        picker.update(cx, |picker, cx| {
            picker.devices = Devices::Ready {
                key: "device".into(),
                list: vec![CaptureDevice {
                    id: "cam".into(),
                    name: "Camera".into(),
                    game: false,
                }],
            };
            cx.notify();
        });
        cx.run_until_parked();
        let select = cx.debug_bounds("capture-select").expect("the select");
        assert_eq!(f32::from(select.size.height), CONTROL_HEIGHT);
    }

    #[gpui::test]
    fn a_game_source_offers_games_until_everything_is_asked_for(cx: &mut TestAppContext) {
        let _fixture = setup(cx);
        let (picker, cx) = cx.add_window_view(|window, cx| {
            CaptureDevicePicker::new(SourceKind::Game, None, true, None, window, cx)
        });
        cx.run_until_parked();
        let device = |id: &str, game| CaptureDevice {
            id: id.into(),
            name: id.into(),
            game,
        };
        let list = |list: Vec<CaptureDevice>, cx: &mut gpui::VisualTestContext| {
            picker.update_in(cx, |picker, window, cx| {
                picker.devices = Devices::Ready {
                    key: "window".into(),
                    list,
                };
                picker.rebuild(window, cx);
                cx.notify();
            });
            cx.run_until_parked();
        };
        let offered = |cx: &mut gpui::VisualTestContext| {
            picker.read_with(cx, |picker, cx| {
                let options = picker.options(cx).into_iter();
                options.map(|option| option.id).collect::<Vec<_>>()
            })
        };

        list(vec![device("browser", false), device("game", true)], cx);
        assert_eq!(offered(cx), ["game"]);

        // What the source captures already stays, and is not called missing.
        picker.update_in(cx, |picker, window, cx| {
            picker.set_value(Some("browser".into()), window, cx);
        });
        assert_eq!(offered(cx), ["browser", "game"]);
        picker.update_in(cx, |picker, window, cx| picker.set_value(None, window, cx));

        // No game is open: the picker says so, and the switch still leads to the rest.
        list(vec![device("browser", false)], cx);
        assert!(cx.debug_bounds("no-games").is_some());
        let switch = cx.debug_bounds("show-all").expect("the switch");
        let knob = switch.origin + gpui::point(gpui::px(10.), switch.size.height / 2.);
        cx.simulate_click(knob, gpui::Modifiers::default());
        cx.run_until_parked();
        assert_eq!(offered(cx), ["browser"]);
        assert!(cx.debug_bounds("capture-select").is_some());
    }
}
