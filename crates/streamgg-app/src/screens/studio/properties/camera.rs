//! What only a camera or a capture card has in the properties dialog: the three lists that choose
//! its mode, and turning and mirroring its item on the canvas.

use std::fmt::Write as _;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Context, Entity, EventEmitter, InteractiveElement as _, IntoElement, ParentElement, Render,
    SharedString, Styled, Subscription, Window, div, px,
};
use gpui_component::button::Button;
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::{IndexPath, v_flex};
use streamgg_engine::{
    CameraChoice, CameraMode, FrameRate, camera_modes, recommended_rate, recommended_size,
};

use super::row;
use crate::components::settings_mirror::SettingsMirror;
use crate::i18n::{t, t_args};
use crate::screens::mixer::ui::{Choice, choice_state};
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, Palette};

/// The user chose a mode; `None` is automatic.
pub(super) struct ModeChosen(pub Option<CameraChoice>);

/// The option of each list that leaves the choice to the engine.
const AUTOMATIC: &str = "auto";

/// What is known of the device's modes.
enum Modes {
    /// The media engine is not running; the device picker above says so.
    Off,
    Loading,
    /// Empty when the device is not there or does not say.
    Known(Vec<CameraMode>),
}

/// Resolution, FPS and video format. Each list offers what the device has with the choices above
/// it, so no combination it lacks can be picked.
pub(super) struct CameraModes {
    /// The device's id, empty for the default one.
    device: String,
    choice: Option<CameraChoice>,
    modes: Modes,
    /// A round counts one search; an answer of an older round is dropped.
    round: u32,
    size: Entity<SelectState<Vec<Choice>>>,
    rate: Entity<SelectState<Vec<Choice>>>,
    format: Entity<SelectState<Vec<Choice>>>,
    _subscriptions: [Subscription; 3],
}

impl EventEmitter<ModeChosen> for CameraModes {}

fn size_id((width, height): (u32, u32)) -> String {
    format!("{width}x{height}")
}

/// `values` without the ones already seen, in their order.
fn distinct<T: PartialEq>(values: impl Iterator<Item = T>) -> Vec<T> {
    values.fold(Vec::new(), |mut seen, value| {
        if !seen.contains(&value) {
            seen.push(value);
        }
        seen
    })
}

fn sizes(modes: &[CameraMode]) -> Vec<(u32, u32)> {
    distinct(modes.iter().map(|mode| mode.size))
}

fn rates(modes: &[CameraMode], size: (u32, u32)) -> Vec<FrameRate> {
    let sized = modes.iter().filter(|mode| mode.size == size);
    distinct(sized.map(|mode| mode.rate))
}

/// The formats settings can name that come in `size`, and at `rate` when one is chosen.
fn formats(modes: &[CameraMode], size: (u32, u32), rate: Option<FrameRate>) -> Vec<&'static str> {
    let fitting = modes
        .iter()
        .filter(|mode| mode.size == size && rate.is_none_or(|rate| mode.rate == rate));
    distinct(fitting.filter_map(|mode| mode.format))
}

/// `choice` with the frame rate and the format its size does not come in back to automatic.
fn settled(modes: &[CameraMode], mut choice: CameraChoice) -> CameraChoice {
    if !sizes(modes).contains(&choice.size) {
        return choice;
    }
    let has_rate = |rate: &FrameRate| rates(modes, choice.size).contains(rate);
    choice.rate = choice.rate.filter(has_rate);
    let offered = formats(modes, choice.size, choice.rate);
    choice.format = choice.format.filter(|format| offered.contains(format));
    choice
}

/// Frames a second as people write them: 30, 29.97.
fn rate_label(rate: FrameRate) -> String {
    let hundredths = rate.hundredths();
    let mut label = (hundredths / 100).to_string();
    if !hundredths.is_multiple_of(100) {
        let _ = write!(label, ".{:02}", hundredths % 100);
    }
    label
}

impl CameraModes {
    pub fn new(
        device: String,
        choice: Option<CameraChoice>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let [size, rate, format] = [(); 3].map(|()| choice_state(Vec::new(), None, window, cx));
        let mut follow = |state: &Entity<SelectState<Vec<Choice>>>, choose: fn(&mut Self, &str)| {
            cx.subscribe_in(
                state,
                window,
                move |this, _, event: &SelectEvent<Vec<Choice>>, window, cx| {
                    if let SelectEvent::Confirm(Some(id)) = event {
                        let before = this.choice;
                        choose(this, id);
                        if this.choice != before {
                            cx.emit(ModeChosen(this.choice));
                        }
                        this.fill(window, cx);
                    }
                },
            )
        };
        let subscriptions = [
            follow(&size, Self::choose_size),
            follow(&rate, Self::choose_rate),
            follow(&format, Self::choose_format),
        ];
        let mut this = Self {
            device,
            choice,
            modes: Modes::Off,
            round: 0,
            size,
            rate,
            format,
            _subscriptions: subscriptions,
        };
        this.load(window, cx);
        this
    }

    /// Asks the device for its modes, off the UI thread: it can take a moment.
    fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.round += 1;
        let runs = EngineState::global(cx).outputs.read(cx).media_backend;
        self.modes = if runs { Modes::Loading } else { Modes::Off };
        self.fill(window, cx);
        if !runs {
            return;
        }
        let (round, device) = (self.round, self.device.clone());
        cx.spawn_in(window, async move |this, cx| {
            let modes = cx
                .background_executor()
                .spawn(async move { camera_modes(&device) })
                .await;
            this.update_in(cx, |this, window, cx| {
                if this.round == round {
                    this.set_modes(modes, window, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    pub fn set_modes(
        &mut self,
        modes: Vec<CameraMode>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.modes = Modes::Known(modes);
        self.fill(window, cx);
    }

    /// Follows the source: another device is asked for its own modes.
    pub fn follow(
        &mut self,
        device: String,
        choice: Option<CameraChoice>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let changed = self.choice != choice;
        self.choice = choice;
        if self.device != device {
            self.device = device;
            self.load(window, cx);
        } else if changed {
            self.fill(window, cx);
        }
    }

    fn known(&self) -> &[CameraMode] {
        match &self.modes {
            Modes::Known(modes) => modes,
            Modes::Off | Modes::Loading => &[],
        }
    }

    fn choose_size(&mut self, id: &str) {
        let stored = self.choice;
        let offered = sizes(self.known())
            .into_iter()
            .chain(stored.map(|choice| choice.size));
        let size = offered.into_iter().find(|size| size_id(*size) == id);
        self.choice = size.map(|size| {
            let wanted = CameraChoice {
                size,
                rate: stored.and_then(|choice| choice.rate),
                format: stored.and_then(|choice| choice.format),
            };
            settled(self.known(), wanted)
        });
    }

    fn choose_rate(&mut self, id: &str) {
        let Some(mut choice) = self.choice else {
            return;
        };
        let offered = rates(self.known(), choice.size)
            .into_iter()
            .chain(choice.rate);
        choice.rate = offered
            .into_iter()
            .find(|rate| rate.hundredths().to_string() == id);
        self.choice = Some(settled(self.known(), choice));
    }

    fn choose_format(&mut self, id: &str) {
        let Some(mut choice) = self.choice else {
            return;
        };
        let offered = formats(self.known(), choice.size, choice.rate)
            .into_iter()
            .chain(choice.format);
        choice.format = offered.into_iter().find(|format| *format == id);
        self.choice = Some(choice);
    }

    /// Puts what can be chosen now, and what is, into the three lists. They are kept, so the one
    /// just used keeps the keyboard.
    fn fill(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let settings = SettingsMirror::global(cx);
        let settings = settings.read(cx).settings.as_ref();
        let fps = settings.map_or(60, |settings| u32::from(settings.video.fps));
        let automatic = || Choice {
            id: AUTOMATIC.into(),
            label: t(cx, "studio.properties.camera.automatic"),
        };
        // What the settings ask for stays in sight when the device does not offer it.
        let list = |offered: Vec<(String, String)>, stored: Option<(String, String)>| {
            let missing = stored
                .clone()
                .filter(|(id, _)| !offered.iter().any(|(each, _)| each == id));
            let mut options = vec![automatic()];
            options.extend(offered.into_iter().map(|(id, label)| Choice {
                id,
                label: label.into(),
            }));
            options.extend(missing.map(|(id, label)| Choice {
                id,
                label: match self.modes {
                    Modes::Known(_) => t_args(cx, "scenes.capture.missing", &[("id", &label)]),
                    Modes::Off | Modes::Loading => label.into(),
                },
            }));
            let selected = stored.map_or(AUTOMATIC.into(), |(id, _)| id);
            (options, selected)
        };
        let modes = self.known();
        let canvas = EngineState::global(cx).scenes.read(cx).canvases.horizontal;
        let best_size = recommended_size(modes, canvas, fps);
        let best_rate = |size| recommended_rate(modes, size, fps);
        let advised = |label: String, best: bool| match best {
            true => t_args(
                cx,
                "studio.properties.camera.recommended",
                &[("value", &label)],
            )
            .to_string(),
            false => label,
        };
        let size = |size: (u32, u32)| {
            let label = format!("{} × {}", size.0, size.1);
            (size_id(size), advised(label, best_size == Some(size)))
        };
        let rate = |rate: FrameRate| {
            let best = self.choice.and_then(|choice| best_rate(choice.size));
            let label = advised(rate_label(rate), best == Some(rate));
            (rate.hundredths().to_string(), label)
        };
        let format = |format: &'static str| (format.to_string(), format.to_string());
        let choice = self.choice;
        let (offered_rates, offered_formats) = choice.map_or_else(Default::default, |choice| {
            (
                rates(modes, choice.size),
                formats(modes, choice.size, choice.rate),
            )
        });
        let lists = [
            list(
                sizes(modes).into_iter().map(size).collect(),
                choice.map(|choice| size(choice.size)),
            ),
            list(
                offered_rates.into_iter().map(rate).collect(),
                choice.and_then(|choice| choice.rate).map(rate),
            ),
            list(
                offered_formats.into_iter().map(format).collect(),
                choice.and_then(|choice| choice.format).map(format),
            ),
        ];
        for (state, (options, selected)) in [&self.size, &self.rate, &self.format]
            .into_iter()
            .zip(lists)
        {
            let index = options.iter().position(|option| option.id == selected);
            state.update(cx, |state, cx| {
                state.set_items(options, window, cx);
                let index = index.map(|index| IndexPath::default().row(index));
                state.set_selected_index(index, window, cx);
            });
        }
        cx.notify();
    }

    #[cfg(test)]
    pub fn choice(&self) -> Option<CameraChoice> {
        self.choice
    }
}

impl Render for CameraModes {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let label = |key: &str| t(cx, &format!("studio.properties.camera.{key}"));
        let select = |id: &'static str, label: SharedString, state, disabled: bool| {
            row(
                label.clone(),
                div().debug_selector(move || id.into()).child(
                    Select::new(state)
                        .min_h(px(CONTROL_HEIGHT))
                        .accessibility_label(label)
                        .disabled(disabled),
                ),
                cx,
            )
        };
        let loading = matches!(self.modes, Modes::Loading);
        // A device takes a frame rate and a format only for a resolution.
        let automatic = loading || self.choice.is_none();
        let unknown = matches!(&self.modes, Modes::Known(modes) if modes.is_empty());
        let note = |text: SharedString| div().text_size(px(12.)).text_color(p.text_2).child(text);
        v_flex()
            .gap(px(12.))
            .child(select(
                "camera-resolution",
                label("resolution"),
                &self.size,
                loading,
            ))
            .child(select("camera-fps", label("fps"), &self.rate, automatic))
            .child(select(
                "camera-format",
                label("format"),
                &self.format,
                automatic,
            ))
            .when(loading, |this| this.child(note(label("loading"))))
            .when(unknown, |this| {
                this.child(
                    v_flex()
                        .debug_selector(|| "camera-modes-unknown".into())
                        .items_start()
                        .gap(px(8.))
                        .child(note(label("unknown")))
                        .child(
                            Button::new("refresh-modes")
                                .label(t(cx, "scenes.capture.refresh"))
                                .h(px(CONTROL_HEIGHT))
                                .on_click(cx.listener(|this, _, window, cx| this.load(window, cx))),
                        ),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use streamgg_engine::{CameraChoice, CameraMode, FrameRate};

    use super::{CameraModes, formats, rate_label, rates, settled, sizes};
    use crate::screens::mixer::testing::setup;

    const fn rate(num: u32, den: u32) -> FrameRate {
        FrameRate { num, den }
    }

    fn modes() -> Vec<CameraMode> {
        let mode = |size, rate, format| CameraMode { size, rate, format };
        vec![
            mode((1920, 1080), rate(60, 1), Some("MJPEG")),
            mode((1920, 1080), rate(30, 1), Some("MJPEG")),
            mode((1920, 1080), rate(30, 1), Some("NV12")),
            mode((1280, 720), rate(30_000, 1001), Some("NV12")),
            mode((1280, 720), rate(30_000, 1001), None),
        ]
    }

    #[test]
    fn each_list_offers_only_what_goes_with_the_choices_before_it() {
        let modes = modes();
        assert_eq!(sizes(&modes), [(1920, 1080), (1280, 720)]);
        assert_eq!(rates(&modes, (1920, 1080)), [rate(60, 1), rate(30, 1)]);
        assert_eq!(formats(&modes, (1920, 1080), None), ["MJPEG", "NV12"]);
        assert_eq!(formats(&modes, (1920, 1080), Some(rate(60, 1))), ["MJPEG"]);
        assert_eq!(formats(&modes, (1280, 720), None), ["NV12"]);
        assert_eq!(rate_label(rate(30_000, 1001)), "29.97");
        assert_eq!(rate_label(rate(60, 1)), "60");

        // What the new size or rate does not come in goes back to automatic.
        let choice = |size, rate, format| CameraChoice { size, rate, format };
        assert_eq!(
            settled(&modes, choice((1280, 720), Some(rate(60, 1)), Some("NV12"))),
            choice((1280, 720), None, Some("NV12"))
        );
        assert_eq!(
            settled(
                &modes,
                choice((1920, 1080), Some(rate(60, 1)), Some("NV12"))
            ),
            choice((1920, 1080), Some(rate(60, 1)), None)
        );
        // A size the device lacks says nothing about the rest.
        let gone = choice((640, 480), Some(rate(15, 1)), Some("YUY2"));
        assert_eq!(settled(&modes, gone), gone);
    }

    #[gpui::test]
    fn the_lists_follow_each_other_and_wait_for_a_resolution(cx: &mut TestAppContext) {
        let _fixture = setup(cx);
        let (lists, cx) =
            cx.add_window_view(|window, cx| CameraModes::new(String::new(), None, window, cx));
        cx.update(|window, cx| {
            lists.update(cx, |lists, cx| lists.set_modes(modes(), window, cx));
        });
        // Opens a list and moves down to an option.
        let pick = |cx: &mut VisualTestContext, list: &'static str, keys: &str| {
            cx.run_until_parked();
            let at = cx.debug_bounds(list).expect(list).center();
            cx.simulate_click(at, Modifiers::none());
            cx.run_until_parked();
            cx.simulate_keystrokes(keys);
            cx.run_until_parked();
            lists.read_with(cx, |lists, _| lists.choice())
        };
        // Automatic: a frame rate and a format wait for a resolution.
        assert_eq!(pick(cx, "camera-fps", "down enter"), None);
        assert_eq!(pick(cx, "camera-format", "down enter"), None);
        let choice = |size, rate, format| Some(CameraChoice { size, rate, format });
        let chosen = pick(cx, "camera-resolution", "down enter");
        assert_eq!(chosen, choice((1920, 1080), None, None));
        let chosen = pick(cx, "camera-fps", "down enter");
        assert_eq!(chosen, choice((1920, 1080), Some(rate(60, 1)), None));
        // Only MJPEG comes at 60: the second option is not there.
        let chosen = pick(cx, "camera-format", "down enter");
        assert_eq!(
            chosen,
            choice((1920, 1080), Some(rate(60, 1)), Some("MJPEG"))
        );
        // The smaller size has neither.
        let chosen = pick(cx, "camera-resolution", "down enter");
        assert_eq!(chosen, choice((1280, 720), None, None));
        assert_eq!(pick(cx, "camera-resolution", "up up enter"), None);
    }

    #[gpui::test]
    fn a_device_that_does_not_say_its_modes_can_be_asked_again(cx: &mut TestAppContext) {
        let _fixture = setup(cx);
        let stored = CameraChoice {
            size: (640, 480),
            rate: None,
            format: None,
        };
        let (lists, cx) = cx
            .add_window_view(|window, cx| CameraModes::new("cam".into(), Some(stored), window, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("camera-modes-unknown").is_none());
        cx.update(|window, cx| {
            lists.update(cx, |lists, cx| lists.set_modes(Vec::new(), window, cx));
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("camera-modes-unknown").is_some());
        let kept = lists.read_with(cx, |lists, _| lists.choice());
        assert_eq!(kept, Some(stored), "what the source asks for stays");
    }
}
