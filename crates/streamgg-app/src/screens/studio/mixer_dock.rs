//! The Studio's Mixer dock: every channel shown in the mixer, each with its name, its
//! state in words (monitored, muted), the volume on a dB fader and in dB, and a square mute button.
//! The heading's layout button shows them as rows or, like OBS' vertical mixer, as columns.
//! A channel's context menu opens its audio filters; the heading's expand button opens the full mixer.
//! One meter canvas paints every row's level (`mixer::Meters`), on the fader's dB scale. Mute and
//! volume are engine state; this only asks for them. A muted microphone that hears a voice while
//! live or recording is marked on its row, in words as well as colour.

use std::collections::HashMap;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, AppContext as _, Context, ElementId, Entity, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement, Pixels, Render, ScrollHandle, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled, Subscription, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputState};
use gpui_component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_component::scroll::{Scrollbar, ScrollbarMode};
use gpui_component::slider::{Slider, SliderEvent, SliderState, SliderValue};
use gpui_component::tooltip::Tooltip;
use gpui_component::{h_flex, v_flex};
use streamgg_engine::{Monitoring, Source, SourceId};

use super::dock::{dock, icon_button};
use super::ui::StudioUi;
use super::{engine, layout, narrow};
use crate::app::forgotten_mics;
use crate::app::{Route, navigate};
use crate::components::error_text::error_text as service_error_text;
use crate::components::settings_mirror::SettingsMirror;
use crate::components::{EmptyState, MonoTag, error_text, icon, is_press, keyboard_stop};
use crate::i18n::{t, t_args};
use crate::screens::mixer;
use crate::screens::mixer::gain::{
    MAX_DB, MIN_DB, db_to_gain, format_volume, gain_to_db, key_delta, step_db,
};
use crate::screens::mixer::ui::{VolumeTyped, volume_db, volume_field};
use crate::screens::mixer::{HiddenChannels, Meters, ReadoutsChanged, Shape};
use crate::services::db::Store;
use crate::services::handle::{AppHandle, ServiceEvents};
use crate::services::settings::{self, GeneralSettings, SectionSettings};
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
    columns_scroll: ScrollHandle,
}

/// The room of the horizontal scrollbar under the columns.
const SCROLLBAR: f32 = 16.;
/// The shortest fader of a column; in a lower dock the columns scroll.
const MIN_FADER: f32 = 72.;

/// The fader's height that fills the dock with a column: what its heading, the line of hidden
/// channels, the scrollbar and the column's other parts leave (`MixerDock::column`).
fn fader_height(hidden: bool, window: &Window, cx: &gpui::App) -> Pixels {
    let dock = if narrow(window) {
        layout::DOCK_HEIGHT
    } else {
        layout::dock_height(window, cx)
    };
    let lines = if hidden { 2. } else { 1. } * CONTROL_HEIGHT;
    let column = 4. + 20. + 16. + CONTROL_HEIGHT + 3. * 6.;
    (dock - px(lines + column + SCROLLBAR)).max(px(MIN_FADER))
}

impl MixerDock {
    pub fn new(ui: Entity<StudioUi>, cx: &mut Context<Self>) -> Self {
        let scenes = EngineState::global(cx).scenes.clone();
        cx.observe(&scenes, |_, _, cx| cx.notify()).detach();
        let settings = SettingsMirror::global(cx);
        cx.observe(&settings, |_, _, cx| cx.notify()).detach();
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
            columns_scroll: ScrollHandle::new(),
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

    /// The box of a fader. The slider's own keys move 0.1 dB and 1 dB: these are 1 dB and 6 dB.
    fn fader_keys(&self, source: &Source, cx: &mut Context<Self>) -> gpui::Div {
        let id = source.id;
        div()
            .debug_selector(move || format!("fader-{}", id.0))
            .capture_key_down(cx.listener(move |dock, event: &KeyDownEvent, _, cx| {
                if let Some(delta) = key_delta(&event.keystroke) {
                    cx.stop_propagation();
                    dock.step_volume(id, delta, cx);
                }
            }))
    }

    /// The volume in dB, `width` wide, or its field while it is typed.
    fn volume(
        &self,
        source: &Source,
        width: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (id, name) = (source.id, &source.name);
        let db = gain_to_db(source.audio.unwrap_or_default().volume);
        let p = *Palette::global(cx);
        match self.typing.as_ref().filter(|(typed, ..)| *typed == id) {
            Some((_, input, _)) => div()
                .w(px(88.))
                .flex_none()
                .debug_selector(move || format!("volume-field-{}", id.0))
                .capture_key_down(cx.listener(|dock, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        cx.stop_propagation();
                        dock.typing = None;
                        cx.notify();
                    }
                }))
                .child(
                    Input::new(input)
                        .aria_label(t_args(cx, "mixer.expanded.volume", &[("name", &name)]))
                        .min_h(px(CONTROL_HEIGHT)),
                )
                .into_any_element(),
            // The volume in dB; a click (or Enter, Space) types a value.
            None => {
                keyboard_stop(
                    div()
                        .id(gpui::ElementId::Name(format!("volume-{}", id.0).into()))
                        .debug_selector(move || format!("volume-{}", id.0))
                        .w(width)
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
                        .on_key_down(cx.listener(move |dock, event: &KeyDownEvent, window, cx| {
                            if is_press(event) {
                                cx.stop_propagation();
                                dock.start_typing(id, db, window, cx);
                            }
                        })),
                    gpui::ElementId::Name(format!("volume-stop-{}", id.0).into()),
                    p.accent,
                    window,
                    cx,
                )
                .into_any_element()
            }
        }
    }

    fn mute(&self, source: &Source, cx: &mut Context<Self>) -> Button {
        let (id, name) = (source.id, &source.name);
        let audio = source.audio.unwrap_or_default();
        let label = t_args(cx, "studio.mixer.mute", &[("name", name)]);
        let muted = audio.muted;
        let button = Button::new(gpui::ElementId::Name(format!("mute-{}", id.0).into()))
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
    }

    /// One channel as a column: its name, one word on its state (else its level), the meter beside
    /// a fader `tall` high, then the volume and mute.
    fn column(
        &mut self,
        source: &Source,
        unavailable: bool,
        heard: bool,
        tall: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<gpui::Div> {
        let p = *Palette::global(cx);
        let audio = source.audio.unwrap_or_default();
        let id = source.id;
        let name: SharedString = source.name.clone().into();
        let fader = self.fader(id, gain_to_db(audio.volume), window, cx);
        let typing = self.typing.as_ref().is_some_and(|(typed, ..)| *typed == id);
        let meters = self.meters.read(cx);
        let clipped = meters.clipped(id);
        let meter = meters.slot(id, Shape::Column);
        // The one that matters most: a column has room for one.
        let (state, color) = if heard {
            (t(cx, "studio.mixer.mutedHeard"), p.danger)
        } else if unavailable {
            (t(cx, "common.sourceUnavailable.tag"), p.pending)
        } else if audio.muted {
            (t(cx, "mixer.compact.muted"), p.danger)
        } else if audio.monitoring == Monitoring::MonitorOnly {
            (t(cx, "mixer.compact.offStream"), p.pending)
        } else {
            let level = meters.readout(id);
            (
                level.unwrap_or_else(|| t(cx, "mixer.meter.idle")),
                if clipped { p.danger } else { p.text_2 },
            )
        };
        let full_state = state.clone();
        v_flex()
            .id(ElementId::Name(format!("channel-{}", id.0).into()))
            .debug_selector(move || format!("channel-{}", id.0))
            .w(px(120.))
            .flex_none()
            .items_center()
            .gap(px(6.))
            .pt(px(4.))
            .px(px(8.))
            .border_r_1()
            .border_color(p.border)
            // Names can come from imports or TipGG: text only.
            .child(
                div()
                    .id("name")
                    .max_w_full()
                    .h(px(20.))
                    .flex_none()
                    .truncate()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .when(audio.muted, |this| this.text_color(p.text_3))
                    .tooltip({
                        let name = name.clone();
                        move |window, cx| Tooltip::new(name.clone()).build(window, cx)
                    })
                    .child(name),
            )
            .child(
                h_flex()
                    .max_w_full()
                    .h(px(16.))
                    .flex_none()
                    .gap(px(4.))
                    .text_size(px(12.))
                    .when(audio.monitoring != Monitoring::Off, |this| {
                        this.child(monitored_mark(cx))
                    })
                    .when(heard, |this| {
                        this.child(icon("warning", 14.).text_color(p.danger))
                    })
                    .child(
                        div()
                            .id("state")
                            .debug_selector(move || format!("state-{}", id.0))
                            .min_w_0()
                            .truncate()
                            .text_color(color)
                            .tooltip(move |window, cx| {
                                Tooltip::new(full_state.clone()).build(window, cx)
                            })
                            .child(state),
                    ),
            )
            .child(
                h_flex()
                    .gap(px(12.))
                    .items_end()
                    // They share one scale, on which the meter ends at the fader's 0 dB.
                    .child(meter.w(px(8.)).h(tall * (-MIN_DB / (MAX_DB - MIN_DB))))
                    .child(
                        self.fader_keys(source, cx).child(
                            Slider::new(&fader)
                                .vertical()
                                .w(px(20.))
                                .h(tall)
                                .accessibility_label(volume_label(source, cx)),
                        ),
                    ),
            )
            .child(
                h_flex()
                    .h(px(CONTROL_HEIGHT))
                    .flex_none()
                    .child(self.volume(source, px(60.), window, cx))
                    // The field takes the button's room.
                    .when(!typing, |this| this.child(self.mute(source, cx))),
            )
    }

    /// Shows the channels as columns or as rows, and keeps that for the next start.
    fn set_columns(&mut self, columns: bool, cx: &mut Context<Self>) {
        let Some(app) = AppHandle::try_global(cx) else {
            return;
        };
        let saved = app.state::<Store>().settings().and_then(|settings| {
            let general = GeneralSettings {
                mixer_columns: columns,
                ..settings.general
            };
            settings::update(app, SectionSettings::General(general))
        });
        self.error = saved
            .err()
            .map(|error| service_error_text(cx, &error).into());
        cx.notify();
    }
}

fn volume_label(source: &Source, cx: &gpui::App) -> SharedString {
    t_args(cx, "mixer.expanded.volume", &[("name", &source.name)])
}

/// The headphones of a monitored channel, with their meaning for a screen reader.
fn monitored_mark(cx: &gpui::App) -> impl IntoElement {
    let p = Palette::global(cx);
    div()
        .flex_none()
        .child(icon("headphones", 14.).text_color(p.text_2))
        .child(
            div()
                .absolute()
                .size_0()
                .overflow_hidden()
                .child(t(cx, "mixer.compact.monitored")),
        )
}

/// The right-click menu of a channel, in either layout.
fn with_menu(channel: Stateful<gpui::Div>, id: SourceId, name: String) -> AnyElement {
    channel
        .context_menu(move |menu, _, cx| {
            menu.label(name.clone()).item(
                PopupMenuItem::new(t(cx, "studio.menu.editFilters"))
                    .on_click(move |_, _, cx| mixer::open_filters(id, cx)),
            )
        })
        .into_any_element()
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
        let columns = SettingsMirror::global(cx)
            .read(cx)
            .settings
            .as_ref()
            .is_some_and(|settings| settings.general.mixer_columns);
        let tall = fader_height(all.len() > shown.len(), window, cx);

        let rows = shown
            .iter()
            .map(|source| {
                let audio = source.audio.unwrap_or_default();
                let (id, name) = (source.id, source.name.clone());
                let unavailable = mirror.unavailable_sources.contains(&id);
                let heard = forgotten.contains(&id);
                if columns {
                    let column = self.column(source, unavailable, heard, tall, window, cx);
                    return with_menu(column, id, name);
                }
                let fader = self.fader(id, gain_to_db(audio.volume), window, cx);
                let monitored = audio.monitoring != Monitoring::Off;
                let off_stream = audio.monitoring == Monitoring::MonitorOnly && !audio.muted;
                let meters = self.meters.read(cx);
                let readout = meters
                    .readout(id)
                    .unwrap_or_else(|| t(cx, "mixer.meter.idle"));
                let clipped = meters.clipped(id);
                let meter = meters.slot(id, Shape::Row).w_full().h(px(8.));
                let row = h_flex()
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
                                    .when(monitored, |this| this.child(monitored_mark(cx)))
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
                                self.fader_keys(source, cx).child(
                                    Slider::new(&fader)
                                        .horizontal()
                                        .accessibility_label(volume_label(source, cx)),
                                ),
                            ),
                    )
                    .child(self.volume(source, px(72.), window, cx))
                    .child(self.mute(source, cx));
                with_menu(row, id, name)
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
        } else if columns {
            div()
                .relative()
                .child(
                    div()
                        .id("mixer-columns")
                        .debug_selector(|| "mixer-columns".into())
                        .flex()
                        .overflow_x_scroll()
                        .track_scroll(&self.columns_scroll)
                        .pb(px(SCROLLBAR))
                        .child(
                            // As wide as the columns, or there is nothing to scroll.
                            div()
                                .flex_none()
                                .relative()
                                .child(h_flex().items_start().children(rows))
                                .child(self.meters.clone()),
                        ),
                )
                .child(
                    div().absolute().inset_0().child(
                        Scrollbar::horizontal(&self.columns_scroll)
                            .id("mixer-columns-scrollbar")
                            .mode(ScrollbarMode::Always)
                            .viewport_from_layout(),
                    ),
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
        // The button shows and names the layout it leads to.
        let (picture, label) = if columns {
            ("rows", "studio.mixer.asRows")
        } else {
            ("columns", "studio.mixer.asColumns")
        };
        let layout = icon_button("mixer-layout", picture, t(cx, label))
            .debug_selector(|| "mixer-layout".into())
            .on_click(cx.listener(move |dock, _, _, cx| dock.set_columns(!columns, cx)));
        div().h_full().flex_1().min_w_0().child(dock(
            "mixer-dock",
            t(cx, "mixer.compact.title"),
            Some(h_flex().child(layout).child(expand).into_any_element()),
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

    #[gpui::test]
    fn the_channels_show_as_columns_that_scroll_and_the_choice_is_saved(cx: &mut TestAppContext) {
        let dir = start(cx, "mixer-dock-columns");
        let ids: Vec<_> = cx.update(|cx| {
            let add = |n| {
                EngineService::global(cx).with(|engine| {
                    let new = NewSource {
                        kind: SourceKind::AudioInput,
                        name: format!("Mic {n}"),
                        settings: Settings::new(),
                        tipgg_widget: None,
                    };
                    engine.create_source(None, new)
                })
            };
            (0..8).map(|n| add(n).expect("a channel")).collect()
        });
        let ui = cx.update(|cx| cx.new(|_| StudioUi::default()));
        let (_dock, cx) = cx.add_window_view(|_, cx| MixerDock::new(ui, cx));
        // As wide as three columns and as tall as the docks are.
        cx.simulate_resize(gpui::size(px(800.), px(1000.)));
        let bounds = |cx: &mut gpui::VisualTestContext, name: String| {
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.debug_bounds(Box::leak(name.into_boxed_str()))
        };
        let click = |cx: &mut gpui::VisualTestContext, name: String| {
            let center = bounds(cx, name).expect("drawn").center();
            cx.simulate_click(center, gpui::Modifiers::none());
        };
        let channel = |id: SourceId| format!("channel-{}", id.0);
        let first = bounds(cx, channel(ids[0])).unwrap();
        let second = bounds(cx, channel(ids[1])).unwrap();
        assert!(second.top() > first.top(), "rows at first");

        click(cx, "mixer-layout".into());
        let first = bounds(cx, channel(ids[0])).unwrap();
        let second = bounds(cx, channel(ids[1])).unwrap();
        assert_eq!(second.top(), first.top());
        assert_eq!(second.left(), first.right(), "side by side");
        // Heading, column and scrollbar are as tall as the docks: nothing is cut off or scrolls.
        let area = bounds(cx, "mixer-columns".into()).unwrap();
        assert_eq!(area.bottom(), layout::DOCK_HEIGHT);
        let store = cx.update(|_, cx| AppHandle::global(cx).state::<Store>());
        assert!(store.settings().unwrap().general.mixer_columns);

        // Mute and a typed volume work there as well.
        click(cx, format!("mute-{}", ids[0].0));
        click(cx, format!("volume-{}", ids[1].0));
        assert!(bounds(cx, format!("volume-field-{}", ids[1].0)).is_some());
        cx.simulate_keystrokes("escape");
        let muted = cx.update(|_, cx| {
            let scenes = EngineState::global(cx).scenes.read(cx);
            scenes
                .sources
                .iter()
                .map(|s| s.audio.unwrap().muted)
                .collect::<Vec<_>>()
        });
        assert_eq!(muted.iter().filter(|muted| **muted).count(), 1);

        // More columns than fit: the wheel moves them sideways.
        cx.simulate_event(gpui::ScrollEvent {
            position: first.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-50.))),
            ..Default::default()
        });
        assert!(bounds(cx, channel(ids[0])).unwrap().left() < first.left());

        click(cx, "mixer-layout".into());
        assert!(!store.settings().unwrap().general.mixer_columns);
        let _ = std::fs::remove_dir_all(dir);
    }
}
