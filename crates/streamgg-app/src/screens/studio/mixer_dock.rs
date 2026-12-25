//! The Studio's Mixer dock: every channel shown in the mixer, each with its name, its
//! state in words (monitored, muted), the volume on a dB fader and in dB, and a square mute button.
//! A row's context menu opens its audio filters; the heading's expand button opens the full mixer.
//! One meter canvas paints every row's level (`mixer::Meters`), on the fader's dB scale. Mute and
//! volume are engine state; this only asks for them. A muted microphone that hears a voice while
//! live or recording is marked on its row, in words as well as colour.

use std::collections::HashMap;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AppContext as _, Context, Entity, InteractiveElement, IntoElement, KeyDownEvent, ParentElement,
    Render, SharedString, StatefulInteractiveElement as _, Styled, Subscription, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputState};
use gpui_component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_component::slider::{Slider, SliderEvent, SliderState, SliderValue};
use gpui_component::{h_flex, v_flex};
use streamgg_engine::{Monitoring, SourceId};

use super::dock::{dock, icon_button};
use super::engine;
use super::ui::StudioUi;
use crate::app::forgotten_mics;
use crate::app::{Route, navigate};
use crate::components::{EmptyState, MonoTag, error_text, icon, is_press, keyboard_stop};
use crate::i18n::{t, t_args};
use crate::screens::mixer;
use crate::screens::mixer::gain::{
    MAX_DB, MIN_DB, db_to_gain, format_volume, gain_to_db, key_delta, step_db,
};
use crate::screens::mixer::ui::{VolumeTyped, volume_db, volume_field};
use crate::screens::mixer::{HiddenChannels, Meters, ReadoutsChanged, Shape};
use crate::services::handle::{AppHandle, ServiceEvents};
use crate::services::stats::StudioStats;
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, Palette};

pub struct MixerDock {
    ui: Entity<StudioUi>,
    /// Each fader with the engine volume it last showed (dB).
    faders: HashMap<SourceId, (Entity<SliderState>, Subscription, f32)>,
    meters: Entity<Meters>,
    hidden: Entity<HiddenChannels>,
    error: Option<SharedString>,
    /// The channel whose volume is being typed, and its field (click to type).
    typing: Option<(SourceId, Entity<InputState>, Subscription)>,
    /// The last second's numbers, for the muted microphones that hear a voice.
    stats: Option<StudioStats>,
}

impl MixerDock {
    pub fn new(ui: Entity<StudioUi>, cx: &mut Context<Self>) -> Self {
        let scenes = EngineState::global(cx).scenes.clone();
        cx.observe(&scenes, |_, _, cx| cx.notify()).detach();
        let meters = cx.new(Meters::new);
        // The readouts change a few times a second, not per frame.
        cx.subscribe(&meters, |_, _, _: &ReadoutsChanged, cx| cx.notify())
            .detach();
        if let Some(events) = AppHandle::try_global(cx).map(|app| app.events().clone()) {
            cx.subscribe(
                &events,
                |dock, _: Entity<ServiceEvents>, stats: &StudioStats, cx| {
                    if dock.stats.as_ref().map(|stats| &stats.muted_mics) != Some(&stats.muted_mics)
                    {
                        cx.notify();
                    }
                    dock.stats = Some(stats.clone());
                },
            )
            .detach();
        }
        Self {
            ui,
            faders: HashMap::new(),
            meters,
            hidden: cx.new(HiddenChannels::new),
            error: None,
            typing: None,
            stats: None,
        }
    }

    /// Opens the volume of `source` for typing: Enter sets it, Escape or leaving the field keeps
    /// the old one, and a value the fader cannot take keeps it open with the reason.
    fn start_typing(
        &mut self,
        source: SourceId,
        db: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (input, subscription) = volume_field(db, window, cx, move |dock, typed, cx| {
            match typed {
                VolumeTyped::Set(db) => {
                    dock.typing = None;
                    if volume_db(source, cx) != db {
                        dock.set_volume(source, db, cx);
                    }
                }
                VolumeTyped::Invalid => dock.error = Some(t(cx, "mixer.fader.invalid")),
                VolumeTyped::Cancelled => dock.typing = None,
                VolumeTyped::Edited => {}
            }
            cx.notify();
        });
        self.typing = Some((source, input, subscription));
        cx.notify();
    }

    fn set_volume(&mut self, source: SourceId, db: f32, cx: &mut Context<Self>) {
        let result = engine(cx, |engine| engine.set_volume(source, db_to_gain(db)));
        self.error = result.err().map(|error| error_text(cx, &error));
        cx.notify();
    }

    /// Moves the volume `delta` dB from the engine's, if that changes it.
    fn step_volume(&mut self, source: SourceId, delta: f32, cx: &mut Context<Self>) {
        let current = volume_db(source, cx);
        let next = step_db(current, delta);
        if next != current {
            self.set_volume(source, next, cx);
        }
    }

    /// The fader of `source`, following the engine's volume when that changes, never while it is
    /// dragged: a redraw mid-drag must not snap it back to the engine's value.
    fn fader(
        &mut self,
        source: SourceId,
        db: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<SliderState> {
        if let Some((state, _, seen)) = self.faders.get_mut(&source) {
            let state = state.clone();
            if *seen != db {
                *seen = db;
                state.update(cx, |state, cx| state.set_value(db, window, cx));
            }
            return state;
        }
        let state = cx.new(|_| {
            SliderState::new()
                .min(MIN_DB)
                .max(MAX_DB)
                .step(0.1)
                .default_value(db)
        });
        // One engine call when the fader is let go (or stepped from the keyboard), not per move.
        let subscription = cx.subscribe(&state, move |dock, _, event: &SliderEvent, cx| {
            if let SliderEvent::Release(SliderValue::Single(db)) = event {
                dock.set_volume(source, *db, cx);
            }
        });
        self.faders
            .insert(source, (state.clone(), subscription, db));
        state
    }
}

impl Render for MixerDock {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let mirror = EngineState::global(cx).scenes.read(cx).clone();
        let all: Vec<_> = mirror
            .sources
            .iter()
            .filter(|source| source.audio.is_some())
            .collect();
        let shown: Vec<_> = all
            .iter()
            .filter(|source| source.audio.is_some_and(|audio| !audio.hidden_in_mixer))
            .collect();
        self.faders
            .retain(|id, _| shown.iter().any(|source| source.id == *id));
        let forgotten = forgotten_mics(self.stats.as_ref(), cx);

        let rows = shown
            .iter()
            .map(|source| {
                let audio = source.audio.unwrap_or_default();
                let (id, name) = (source.id, source.name.clone());
                let db = gain_to_db(audio.volume);
                let fader = self.fader(id, db, window, cx);
                let monitored = audio.monitoring != Monitoring::Off;
                let off_stream = audio.monitoring == Monitoring::MonitorOnly && !audio.muted;
                let unavailable = mirror.unavailable_sources.contains(&id);
                let meters = self.meters.read(cx);
                let readout = meters
                    .readout(id)
                    .unwrap_or_else(|| t(cx, "mixer.meter.idle"));
                let clipped = meters.clipped(id);
                let heard = forgotten.contains(&id);
                let meter = meters.slot(id, Shape::Row).w_full().h(px(8.));
                h_flex()
                    .id(gpui::ElementId::Name(format!("channel-{}", id.0).into()))
                    .debug_selector(move || format!("channel-{}", id.0))
                    .h(px(60.))
                    .gap(px(12.))
                    .pl(px(16.))
                    .pr(px(8.))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap(px(6.))
                            .child(
                                h_flex()
                                    .gap(px(8.))
                                    .min_w_0()
                                    // Names can come from imports or TipGG: text only.
                                    .child(
                                        div()
                                            .truncate()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .when(audio.muted, |this| this.text_color(p.text_3))
                                            .child(name.clone()),
                                    )
                                    .when(unavailable, |this| {
                                        this.child(MonoTag::new(
                                            t(cx, "common.sourceUnavailable.tag"),
                                            Some(p.pending),
                                        ))
                                    })
                                    .when(monitored, |this| {
                                        this.child(icon("headphones", 14.).text_color(p.text_2))
                                            .child(
                                                div()
                                                    .absolute()
                                                    .size_0()
                                                    .overflow_hidden()
                                                    .child(t(cx, "mixer.compact.monitored")),
                                            )
                                    })
                                    .when(off_stream, |this| {
                                        this.child(
                                            div()
                                                .debug_selector(move || {
                                                    format!("off-stream-{}", id.0)
                                                })
                                                .flex_none()
                                                .child(MonoTag::new(
                                                    t(cx, "mixer.compact.offStream"),
                                                    Some(p.pending),
                                                )),
                                        )
                                    })
                                    .when(audio.muted && !heard, |this| {
                                        this.child(MonoTag::new(
                                            t(cx, "mixer.compact.muted"),
                                            Some(p.danger),
                                        ))
                                    })
                                    .when(heard, |this| {
                                        this.child(
                                            h_flex()
                                                .debug_selector(move || format!("heard-{}", id.0))
                                                .gap(px(4.))
                                                .flex_none()
                                                .text_size(px(12.))
                                                .text_color(p.danger)
                                                .child(icon("warning", 14.))
                                                .child(t(cx, "studio.mixer.mutedHeard")),
                                        )
                                    })
                                    .child(
                                        div()
                                            .ml_auto()
                                            .w(px(64.))
                                            .flex_none()
                                            .text_right()
                                            .text_size(px(12.))
                                            .text_color(if clipped { p.danger } else { p.text_2 })
                                            .debug_selector(move || format!("readout-{}", id.0))
                                            .child(readout),
                                    ),
                            )
                            .child(meter)
                            .child(
                                div()
                                    .debug_selector(move || format!("fader-{}", id.0))
                                    // The slider's own keys move 0.1 dB and 1 dB: these are 1 dB and 6 dB.
                                    .capture_key_down(cx.listener(
                                        move |dock, event: &KeyDownEvent, _, cx| {
                                            if let Some(delta) = key_delta(&event.keystroke) {
                                                cx.stop_propagation();
                                                dock.step_volume(id, delta, cx);
                                            }
                                        },
                                    ))
                                    .child(Slider::new(&fader).horizontal().accessibility_label(
                                        t_args(cx, "mixer.expanded.volume", &[("name", &name)]),
                                    )),
                            ),
                    )
                    .child(
                        match self.typing.as_ref().filter(|(typed, ..)| *typed == id) {
                            Some((_, input, _)) => div()
                                .w(px(88.))
                                .flex_none()
                                .debug_selector(move || format!("volume-field-{}", id.0))
                                .capture_key_down(cx.listener(
                                    |dock, event: &KeyDownEvent, _, cx| {
                                        if event.keystroke.key == "escape" {
                                            cx.stop_propagation();
                                            dock.typing = None;
                                            cx.notify();
                                        }
                                    },
                                ))
                                .child(
                                    Input::new(input)
                                        .aria_label(t_args(
                                            cx,
                                            "mixer.expanded.volume",
                                            &[("name", &name)],
                                        ))
                                        .min_h(px(CONTROL_HEIGHT)),
                                )
                                .into_any_element(),
                            // The volume in dB; a click (or Enter, Space) types a value.
                            None => keyboard_stop(
                                div()
                                    .id(gpui::ElementId::Name(format!("volume-{}", id.0).into()))
                                    .debug_selector(move || format!("volume-{}", id.0))
                                    .w(px(72.))
                                    .h(px(CONTROL_HEIGHT))
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .cursor_text()
                                    .font_family(crate::theme::MONO)
                                    .text_size(px(12.))
                                    .text_color(p.text_2)
                                    .child(format_volume(db))
                                    .on_click(cx.listener(move |dock, _, window, cx| {
                                        dock.start_typing(id, db, window, cx)
                                    }))
                                    .on_key_down(cx.listener(
                                        move |dock, event: &KeyDownEvent, window, cx| {
                                            if is_press(event) {
                                                cx.stop_propagation();
                                                dock.start_typing(id, db, window, cx);
                                            }
                                        },
                                    )),
                                gpui::ElementId::Name(format!("volume-stop-{}", id.0).into()),
                                p.accent,
                                window,
                                cx,
                            )
                            .into_any_element(),
                        },
                    )
                    .child({
                        let label = t_args(cx, "studio.mixer.mute", &[("name", &name)]);
                        let muted = audio.muted;
                        let button =
                            Button::new(gpui::ElementId::Name(format!("mute-{}", id.0).into()))
                                .label(t(cx, "mixer.expanded.muteShort"))
                                .tooltip(label.clone())
                                .accessibility_label(label)
                                .debug_selector(move || format!("mute-{}", id.0))
                                .w(px(CONTROL_HEIGHT))
                                .h(px(CONTROL_HEIGHT))
                                .on_click(cx.listener(move |dock, _, _, cx| {
                                    let result = engine(cx, |engine| engine.set_muted(id, !muted));
                                    dock.error = result.err().map(|error| error_text(cx, &error));
                                    cx.notify();
                                }));
                        if muted {
                            button.danger()
                        } else {
                            button.outline()
                        }
                    })
                    .context_menu(move |menu, _, cx| {
                        menu.label(name.clone()).item(
                            PopupMenuItem::new(t(cx, "studio.menu.editFilters"))
                                .on_click(move |_, _, cx| mixer::open_filters(id, cx)),
                        )
                    })
                    .into_any_element()
            })
            .collect::<Vec<_>>();

        let ui = self.ui.clone();
        let body = if all.is_empty() {
            EmptyState::new(
                t(cx, "mixer.compact.emptyTitle"),
                t(cx, "mixer.compact.emptyBody"),
            )
            .action(
                Button::new("mixer-add-source")
                    .label(t(cx, "mixer.compact.emptyAction"))
                    .h(px(CONTROL_HEIGHT))
                    .on_click(move |_, _, cx| {
                        ui.update(cx, |ui, cx| {
                            ui.adding = true;
                            cx.notify();
                        })
                    }),
            )
            .into_any_element()
        } else {
            // The meter canvas goes last in the rows' box: it paints every row's meter in one pass.
            v_flex()
                .relative()
                .children(rows)
                .child(self.meters.clone())
                .into_any_element()
        };
        let expand = icon_button(
            "open-mixer",
            "expand",
            t_args(cx, "studio.mixer.showAll", &[("count", &all.len())]),
        )
        .debug_selector(|| "open-mixer".into())
        .on_click(|_, _, cx| navigate(Route::Mixer(mixer::Page::Expanded), cx));
        div().h_full().flex_1().min_w_0().child(dock(
            "mixer-dock",
            t(cx, "mixer.compact.title"),
            Some(expand.into_any_element()),
            self.error.clone(),
            v_flex().child(body).child(self.hidden.clone()),
            cx,
        ))
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;
    use streamgg_engine::{NewSource, Settings, SourceKind};

    use super::*;
    use crate::components::testing::start;
    use crate::services::engine::EngineService;

    #[gpui::test]
    fn a_redraw_during_a_drag_does_not_snap_the_fader_back(cx: &mut TestAppContext) {
        let dir = start(cx, "mixer-dock-drag");
        let source = cx.update(|cx| {
            EngineService::global(cx)
                .with(|engine| {
                    let scene = engine.program_scene();
                    engine.create_source(
                        Some(scene),
                        NewSource {
                            kind: SourceKind::Media,
                            name: "Clip".into(),
                            settings: Settings::new(),
                            tipgg_widget: None,
                        },
                    )
                })
                .expect("a channel")
        });
        let ui = cx.update(|cx| cx.new(|_| StudioUi::default()));
        let (dock, cx) = cx.add_window_view(|_, cx| MixerDock::new(ui, cx));
        cx.run_until_parked();
        let fader = dock.read_with(cx, |dock, _| dock.faders[&source].0.clone());
        // Mid-drag: the slider moved, nothing is committed yet.
        cx.update(|window, cx| fader.update(cx, |state, cx| state.set_value(-10., window, cx)));
        // Anything that redraws the dock meanwhile (a meter readout, a mirror change).
        dock.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        assert_eq!(
            fader.read_with(cx, |state, _| state.value()),
            SliderValue::Single(-10.),
            "the drag keeps its place"
        );
        // A volume change from the engine still moves the fader.
        cx.update(|_, cx| {
            EngineService::global(cx)
                .with(|engine| engine.set_volume(source, db_to_gain(-20.)))
                .unwrap()
        });
        cx.run_until_parked();
        assert_eq!(
            fader.read_with(cx, |state, _| state.value()),
            SliderValue::Single(-20.)
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
