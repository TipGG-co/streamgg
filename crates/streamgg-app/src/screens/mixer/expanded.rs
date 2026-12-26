//! The full mixer: one 112 px strip per channel with its meter, dB scale, fader, volume, mute and
//! monitor, the stream mix beside them, and the selected channel's settings.
//!
//! Everything shown is the engine's state: a strip asks the engine for a new volume, mute or
//! monitoring and follows the scene mirror. The meters of the panel are one [`Meters`] element,
//! painted over the placeholders the strips lay out.
//!
//! The strips are in the engine's order of the sources, which is saved with the collection: a
//! strip's head is dragged onto another strip, or moved with Alt and an arrow key while focused.
//! The stream mix can be listened to on the monitor output, in place of the channels' own
//! monitoring (`Engine::set_stream_mix_monitored`).

use std::collections::HashMap;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AppContext as _, Context, ElementId, Entity, InteractiveElement as _, IntoElement,
    KeyDownEvent, Keystroke, MouseButton, ParentElement, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled, Subscription, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputState};
use gpui_component::scroll::{Scrollbar, ScrollbarMode};
use gpui_component::slider::{Slider, SliderEvent, SliderState, SliderValue};
use gpui_component::tooltip::Tooltip;
use gpui_component::{Selectable as _, h_flex, v_flex};
use streamgg_engine::{Monitoring, Source, SourceId, SourceKind};

use super::detail::Detail;
use super::gain::{MAX_DB, MIN_DB, db_to_gain, format_volume, gain_to_db, key_delta, step_db};
use super::hidden::{hidden_list, unhide};
use super::meters::{Meters, ReadoutsChanged, STREAM_MIX, Shape};
use super::ui::{VolumeTyped, attempt, panel, source_kind_label, volume_db, volume_field};
use crate::components::{
    DragLabel, EmptyState, ErrorLine, MonoTag, drop_line_x, is_press, keyboard_stop, reorder_step,
};
use crate::i18n::{t, t_args};
use crate::screens::scenes;
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, Palette};

/// The strip's width, and its meter and fader (the meter ends at the fader's 0 dB mark).
const STRIP_WIDTH: f32 = 112.;
const METER_HEIGHT: f32 = 240.;
const FADER_HEIGHT: f32 = 288.;
const SCALE_TICKS: [f32; 8] = [12., 0., -6., -12., -20., -30., -40., -60.];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    All,
    Voice,
    Game,
    Tipgg,
}

impl Group {
    const ALL: [Self; 4] = [Self::All, Self::Voice, Self::Game, Self::Tipgg];

    fn key(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Voice => "voice",
            Self::Game => "game",
            Self::Tipgg => "tipgg",
        }
    }

    /// Voice is what you speak or plug in, TipGG is its widgets' sound, everything else is game
    /// and media.
    fn of(source: &Source) -> Self {
        if source.tipgg_widget.is_some() {
            Self::Tipgg
        } else if source.kind == SourceKind::AudioInput {
            Self::Voice
        } else {
            Self::Game
        }
    }
}

/// The volume field of one strip while the user types a dB value.
struct Entry {
    source: SourceId,
    input: Entity<InputState>,
    invalid: bool,
    _subscription: Subscription,
}

pub struct Expanded {
    meters: Entity<Meters>,
    selected: Option<SourceId>,
    group: Group,
    show_hidden: bool,
    /// The slider of each channel, and the engine volume (dB) it was last set from.
    faders: HashMap<SourceId, (Entity<SliderState>, Subscription, f32)>,
    entry: Option<Entry>,
    detail: Option<(SourceId, Entity<Detail>)>,
    /// The strips of the last render, in their order: where Alt and an arrow key move one.
    shown: Vec<SourceId>,
    strips_scroll: ScrollHandle,
    error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

impl Expanded {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let meters = cx.new(Meters::new);
        let scenes = EngineState::global(cx).scenes.clone();
        let subscriptions = vec![
            cx.observe(&scenes, |_, _, cx| cx.notify()),
            // The readouts change a few times a second, not with every meter frame.
            cx.subscribe(&meters, |_, _, _: &ReadoutsChanged, cx| cx.notify()),
        ];
        Self {
            meters,
            selected: None,
            group: Group::All,
            show_hidden: false,
            faders: HashMap::new(),
            entry: None,
            detail: None,
            shown: Vec::new(),
            strips_scroll: ScrollHandle::new(),
            error: None,
            _subscriptions: subscriptions,
        }
    }

    /// The meters of the panel, for tests.
    #[cfg(test)]
    pub fn meters(&self) -> &Entity<Meters> {
        &self.meters
    }

    #[cfg(test)]
    pub fn selected_for_test(&self) -> Option<SourceId> {
        self.selected
    }

    #[cfg(test)]
    pub fn select_for_test(&mut self, source: SourceId, cx: &mut Context<Self>) {
        self.select(source, cx);
    }

    fn set_volume(&mut self, source: SourceId, db: f32, cx: &mut Context<Self>) {
        self.error = attempt(cx, |engine| engine.set_volume(source, db_to_gain(db))).err();
        if self.error.is_some() {
            // The engine refused: the fader goes back to the engine's volume.
            self.faders.remove(&source);
        }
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

    fn set_muted(&mut self, source: SourceId, muted: bool, cx: &mut Context<Self>) {
        self.error = attempt(cx, |engine| engine.set_muted(source, muted)).err();
        cx.notify();
    }

    fn set_monitoring(&mut self, source: SourceId, monitoring: Monitoring, cx: &mut Context<Self>) {
        self.error = attempt(cx, |engine| engine.set_monitoring(source, monitoring)).err();
        cx.notify();
    }

    /// The fader of `source`, following the engine's volume when that changes, never while it is
    /// being dragged (a redraw mid-drag must not snap it back). The volume is committed once, when
    /// the fader is let go (or stepped from the keyboard), not per move.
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
        let subscription = cx.subscribe(&state, move |expanded, _, event: &SliderEvent, cx| {
            if let SliderEvent::Release(SliderValue::Single(db)) = event {
                expanded.set_volume(source, *db, cx);
            }
        });
        self.faders
            .insert(source, (state.clone(), subscription, db));
        state
    }

    /// Opens the typed volume of a strip: the field takes Enter to commit and Escape or leaving
    /// to cancel; a value the fader cannot take keeps it open with a fix-it message.
    fn start_entry(
        &mut self,
        source: SourceId,
        db: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (input, subscription) = volume_field(db, window, cx, move |expanded, typed, cx| {
            match typed {
                VolumeTyped::Set(db) => {
                    expanded.entry = None;
                    if volume_db(source, cx) != db {
                        expanded.set_volume(source, db, cx);
                    }
                }
                VolumeTyped::Invalid | VolumeTyped::Edited => {
                    if let Some(entry) = &mut expanded.entry {
                        entry.invalid = matches!(typed, VolumeTyped::Invalid);
                    }
                }
                VolumeTyped::Cancelled => expanded.entry = None,
            }
            cx.notify();
        });
        self.entry = Some(Entry {
            source,
            input,
            invalid: false,
            _subscription: subscription,
        });
        cx.notify();
    }

    fn set_stream_mix_monitored(&mut self, monitored: bool, cx: &mut Context<Self>) {
        self.error = attempt(cx, |engine| {
            engine.set_stream_mix_monitored(monitored);
            Ok(())
        })
        .err();
        cx.notify();
    }

    /// Puts the channel `moved` where the strip of `target` is; the strips follow the engine's
    /// change set.
    fn move_channel(&mut self, moved: SourceId, target: SourceId, cx: &mut Context<Self>) {
        let sources = &EngineState::global(cx).scenes.read(cx).sources;
        let Some(to) = sources.iter().position(|source| source.id == target) else {
            return;
        };
        if moved != target {
            self.error = attempt(cx, |engine| engine.move_source(moved, to as u32)).err();
            cx.notify();
        }
    }

    /// Moves a strip `step` places among the strips shown, if there is one there.
    fn step_channel(&mut self, source: SourceId, step: isize, cx: &mut Context<Self>) {
        let at = self.shown.iter().position(|shown| *shown == source);
        let next = at.and_then(|at| at.checked_add_signed(step));
        if let Some(&target) = next.and_then(|next| self.shown.get(next)) {
            self.move_channel(source, target, cx);
        }
    }

    fn select(&mut self, source: SourceId, cx: &mut Context<Self>) {
        self.selected = Some(source);
        cx.notify();
    }

    fn strip(
        &mut self,
        channel: &Source,
        selected: bool,
        unavailable: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let p = *Palette::global(cx);
        let audio = channel.audio.unwrap_or_default();
        let (id, name): (SourceId, SharedString) = (channel.id, channel.name.clone().into());
        let db = gain_to_db(audio.volume);
        let fader = self.fader(id, db, window, cx);
        let monitored = audio.monitoring != Monitoring::Off;
        let off_stream = audio.monitoring == Monitoring::MonitorOnly && !audio.muted;
        let filters = channel.filters.len();
        let readout = self.meters.read(cx).readout(id);
        let clipped = self.meters.read(cx).clipped(id);
        let entry = self.entry.as_ref().filter(|entry| entry.source == id);
        let (head_bg, head_text) = if selected {
            (Some(p.text), p.ground)
        } else if channel.tipgg_widget.is_some() {
            (Some(p.accent_tint), p.text)
        } else {
            (None, p.text)
        };
        let sub_text = if selected { p.ground } else { p.text_2 };
        let slot = self.meters.read(cx).slot(id, Shape::Column);
        let volume_label = t_args(cx, "mixer.expanded.volume", &[("name", &name)]);
        let hint = t(cx, "mixer.fader.hint");

        let entry_view = match entry {
            None => Button::new(ElementId::Name(format!("volume-{}", id.0).into()))
                .outline()
                .label(format_volume(db))
                .w(px(72.))
                .h(px(CONTROL_HEIGHT))
                .text_size(px(12.))
                .accessibility_label(t_args(
                    cx,
                    "mixer.fader.edit",
                    &[
                        ("name", &name),
                        (
                            "value",
                            &if db <= MIN_DB {
                                t(cx, "mixer.fader.silent").to_string()
                            } else {
                                format_volume(db)
                            },
                        ),
                    ],
                ))
                .debug_selector(move || format!("volume-{}", id.0))
                .on_click(cx.listener(move |expanded, _, window, cx| {
                    expanded.start_entry(id, db, window, cx)
                }))
                .into_any_element(),
            Some(entry) => v_flex()
                .items_center()
                .on_key_down(cx.listener(|expanded, event: &gpui::KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        cx.stop_propagation();
                        expanded.entry = None;
                        cx.notify();
                    }
                }))
                .child(
                    div().w(px(88.)).child(
                        Input::new(&entry.input)
                            .aria_label(t_args(cx, "mixer.fader.entry", &[("name", &name)]))
                            .min_h(px(CONTROL_HEIGHT)),
                    ),
                )
                .when(entry.invalid, |this| {
                    this.child(
                        div()
                            .max_w(px(104.))
                            .text_size(px(12.))
                            .text_center()
                            .text_color(p.danger)
                            .child(t(cx, "mixer.fader.invalid")),
                    )
                })
                .into_any_element(),
        };

        v_flex()
            .w(px(STRIP_WIDTH))
            .flex_none()
            .items_center()
            .gap(px(8.))
            .pb(px(12.))
            .border_r_1()
            .border_color(p.border)
            .when(selected, |this| this.bg(p.surface_raised))
            .child(
                keyboard_stop(
                    div().id(ElementId::Name(format!("strip-{}", id.0).into())),
                    SharedString::from(format!("strip-focus-{}", id.0)),
                    if selected { p.ground } else { p.accent },
                    window,
                    cx,
                )
                .on_key_down(cx.listener(move |expanded, event: &KeyDownEvent, _, cx| {
                    if let Some(step) = strip_step(&event.keystroke) {
                        cx.stop_propagation();
                        expanded.step_channel(id, step, cx);
                    } else if is_press(event) {
                        expanded.select(id, cx);
                    }
                }))
                .on_drag(id, {
                    let name = name.clone();
                    move |_, _, _, cx| cx.new(|_| DragLabel(name.clone()))
                })
                .drag_over::<SourceId>(move |style, dragged, _, cx| {
                    let sources = &EngineState::global(cx).scenes.read(cx).sources;
                    let position = |id| sources.iter().position(|source| source.id == id);
                    drop_line_x(
                        style,
                        position(*dragged),
                        position(id).unwrap_or(0),
                        p.accent,
                    )
                })
                .on_drop(cx.listener(move |expanded, dragged: &SourceId, _, cx| {
                    expanded.move_channel(*dragged, id, cx);
                }))
                .debug_selector(move || format!("strip-{}", id.0))
                .h(px(76.))
                .w_full()
                .flex_none()
                .overflow_hidden()
                .cursor_pointer()
                .p(px(12.))
                .when_some(head_bg, |this, bg| this.bg(bg))
                .text_color(head_text)
                .on_click(cx.listener(move |expanded, _, _, cx| expanded.select(id, cx)))
                // Names can come from imports or TipGG: text children only.
                .child(
                    div()
                        .line_clamp(2)
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(name.clone()),
                )
                .child(
                    h_flex()
                        .gap(px(4.))
                        .text_size(px(12.))
                        .text_color(sub_text)
                        .overflow_hidden()
                        // In place of the kind: a strip has no room for both.
                        .when(off_stream, |this| {
                            this.child(
                                div()
                                    .debug_selector(move || format!("off-stream-{}", id.0))
                                    .child(MonoTag::new(
                                        t(cx, "mixer.compact.offStream"),
                                        Some(p.pending),
                                    )),
                            )
                        })
                        .when(channel.tipgg_widget.is_some() && !off_stream, |this| {
                            this.child(MonoTag::new("TipGG", None))
                        })
                        .when_some(
                            source_kind_label(cx, channel.kind)
                                .filter(|_| channel.tipgg_widget.is_none() && !off_stream),
                            |this, kind| this.child(kind),
                        )
                        .when(unavailable, |this| {
                            this.child(MonoTag::new(
                                t(cx, "common.sourceUnavailable.tag"),
                                Some(p.pending),
                            ))
                        })
                        .when(audio.muted, |this| {
                            this.child(MonoTag::new(t(cx, "mixer.compact.muted"), Some(p.danger)))
                        }),
                ),
            )
            .child(
                Button::new(ElementId::Name(format!("filters-{}", id.0).into()))
                    .link()
                    .label(if filters == 0 {
                        t(cx, "mixer.expanded.noFilters")
                    } else {
                        t_args(cx, "mixer.expanded.filterCount", &[("count", &filters)])
                    })
                    .text_size(px(12.))
                    .accessibility_label(t_args(
                        cx,
                        "mixer.expanded.editFilters",
                        &[("name", &name)],
                    ))
                    .debug_selector(move || format!("filters-{}", id.0))
                    .on_click(move |_, _, cx| super::open_filters(id, cx)),
            )
            // Meter (−60…0 dBFS) and fader (−60…+12 dB) share one scale: the meter ends at the
            // fader's 0 dB mark.
            .child(
                h_flex()
                    .mt(px(8.))
                    .gap(px(4.))
                    .items_end()
                    .child(slot.w(px(8.)).h(px(METER_HEIGHT)))
                    .child(db_scale(false, cx))
                    .child(
                        div()
                            .id(ElementId::Name(format!("fader-{}", id.0).into()))
                            .debug_selector(move || format!("fader-{}", id.0))
                            .tooltip(move |window, cx| Tooltip::new(hint.clone()).build(window, cx))
                            .w(px(20.))
                            .h(px(FADER_HEIGHT))
                            .flex_none()
                            // A double click puts the fader back to 0 dB; the wheel moves it a dB.
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(
                                    move |expanded, event: &gpui::MouseDownEvent, _, cx| {
                                        if event.click_count == 2 {
                                            expanded.set_volume(id, 0., cx);
                                        }
                                    },
                                ),
                            )
                            .capture_key_down(cx.listener(
                                move |expanded, event: &KeyDownEvent, _, cx| {
                                    // The slider's own keys move 0.1 dB and 1 dB: these are 1 dB and 6 dB.
                                    if let Some(delta) = key_delta(&event.keystroke) {
                                        cx.stop_propagation();
                                        expanded.step_volume(id, delta, cx);
                                    }
                                },
                            ))
                            .on_scroll(cx.listener(
                                move |expanded, event: &gpui::ScrollEvent, _, cx| {
                                    let delta = event.delta.pixel_delta(px(16.)).y;
                                    let steps = if event.modifiers.shift { 0.1 } else { 1. };
                                    if delta != px(0.) {
                                        let by = if delta > px(0.) { steps } else { -steps };
                                        // Or the strips scroll away under the pointer as well.
                                        cx.stop_propagation();
                                        expanded.step_volume(id, by, cx);
                                    }
                                },
                            ))
                            .child(
                                Slider::new(&fader)
                                    .vertical()
                                    .w(px(20.))
                                    .h(px(FADER_HEIGHT))
                                    .accessibility_label(volume_label),
                            ),
                    ),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(if clipped { p.danger } else { p.text_2 })
                    .child(readout.unwrap_or_else(|| t(cx, "mixer.meter.idle"))),
            )
            .child(entry_view)
            .child(
                h_flex()
                    .gap(px(4.))
                    .child({
                        let button = Button::new(ElementId::Name(format!("mute-{}", id.0).into()))
                            .label(t(cx, "mixer.expanded.muteShort"))
                            .w(px(CONTROL_HEIGHT))
                            .h(px(CONTROL_HEIGHT))
                            .accessibility_label(t_args(
                                cx,
                                "mixer.expanded.mute",
                                &[("name", &name)],
                            ))
                            .debug_selector(move || format!("mute-{}", id.0))
                            .on_click(cx.listener(move |expanded, _, _, cx| {
                                expanded.set_muted(id, !audio.muted, cx);
                            }));
                        if audio.muted {
                            button.danger()
                        } else {
                            button.outline()
                        }
                    })
                    .child({
                        let button =
                            Button::new(ElementId::Name(format!("monitor-{}", id.0).into()))
                                .icon(gpui_component::Icon::empty().path("icons/headphones.svg"))
                                .w(px(CONTROL_HEIGHT))
                                .h(px(CONTROL_HEIGHT))
                                .tooltip(t_args(
                                    cx,
                                    "mixer.expanded.monitorToggle",
                                    &[("name", &name)],
                                ))
                                .accessibility_label(t_args(
                                    cx,
                                    "mixer.expanded.monitorToggle",
                                    &[("name", &name)],
                                ))
                                .debug_selector(move || format!("monitor-{}", id.0))
                                .on_click(cx.listener(move |expanded, _, _, cx| {
                                    let next = if monitored {
                                        Monitoring::Off
                                    } else {
                                        // Never headphones only: listening must not take a
                                        // channel off the stream. The detail panel offers that.
                                        Monitoring::MonitorAndOutput
                                    };
                                    expanded.set_monitoring(id, next, cx);
                                }));
                        if monitored {
                            button.primary()
                        } else {
                            button.outline()
                        }
                    }),
            )
            .into_any_element()
    }
}

/// The keys that move a focused strip: Alt with Left or Up, Right or Down.
fn strip_step(keystroke: &Keystroke) -> Option<isize> {
    let m = &keystroke.modifiers;
    let alt = m.alt && !(m.control || m.platform || m.shift);
    match keystroke.key.as_str() {
        "left" if alt => Some(-1),
        "right" if alt => Some(1),
        _ => reorder_step(keystroke),
    }
}

/// The dB scale beside a strip's meter and fader: as tall as the fader, so 0 dB sits where the
/// meter ends. `meter_only` drops the marks above 0 dB, for a meter with no fader (the stream mix).
fn db_scale(meter_only: bool, cx: &gpui::App) -> impl IntoElement {
    let p = Palette::global(cx);
    let top = if meter_only { 0. } else { MAX_DB };
    let span = top - MIN_DB;
    let height = if meter_only {
        METER_HEIGHT
    } else {
        FADER_HEIGHT
    };
    div()
        .relative()
        .w(px(24.))
        .h(px(height))
        .flex_none()
        .children(SCALE_TICKS.iter().filter(|db| **db <= top).map(|db| {
            let text = if *db > 0. {
                format!("+{db}")
            } else if *db < 0. {
                format!("−{}", -db)
            } else {
                "0".to_string()
            };
            div()
                .absolute()
                .right_0()
                .top(px((top - db) / span * height - 5.))
                .text_size(px(10.))
                .text_color(p.text_3)
                .child(text)
        }))
}

impl Render for Expanded {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let mirror = EngineState::global(cx).scenes.read(cx).clone();
        let all: Vec<Source> = mirror
            .sources
            .iter()
            .filter(|source| source.audio.is_some())
            .cloned()
            .collect();
        self.faders
            .retain(|id, _| all.iter().any(|source| source.id == *id));

        if all.is_empty() {
            return div()
                .size_full()
                .p(px(24.))
                .child(
                    EmptyState::new(
                        t(cx, "mixer.expanded.emptyTitle"),
                        t(cx, "mixer.expanded.emptyBody"),
                    )
                    .action(
                        Button::new("add-audio-source")
                            .primary()
                            .label(t(cx, "mixer.expanded.add"))
                            .h(px(CONTROL_HEIGHT))
                            .debug_selector(|| "add-audio-source".into())
                            .on_click(|_, _, cx| scenes::open_add_source(cx)),
                    ),
                )
                .into_any_element();
        }

        let (visible, hidden): (Vec<_>, Vec<_>) = all
            .into_iter()
            .partition(|source| source.audio.is_some_and(|audio| !audio.hidden_in_mixer));
        let count = |group: Group| {
            visible
                .iter()
                .filter(|source| group == Group::All || Group::of(source) == group)
                .count()
        };
        // Groups only help when there is more than one; a single group would just repeat "All".
        let groups = Group::ALL[1..]
            .iter()
            .filter(|group| count(**group) > 0)
            .count()
            > 1;
        // A tab whose last channel was hidden is gone: show everything rather than an empty strip.
        let active = if groups && count(self.group) > 0 {
            self.group
        } else {
            Group::All
        };
        let shown: Vec<_> = visible
            .iter()
            .filter(|source| active == Group::All || Group::of(source) == active)
            .cloned()
            .collect();
        let selected = self
            .selected
            .and_then(|id| visible.iter().find(|source| source.id == id))
            .or_else(|| visible.first())
            .map(|source| source.id);

        // The panel for the selected channel is rebuilt when the selection changes.
        let detail = match selected {
            Some(id) => {
                if self.detail.as_ref().map(|(shown, _)| *shown) != Some(id) {
                    self.detail = Some((id, cx.new(|cx| Detail::new(id, window, cx))));
                }
                self.detail.as_ref().map(|(_, detail)| detail.clone())
            }
            None => {
                self.detail = None;
                None
            }
        };
        if self
            .entry
            .as_ref()
            .is_some_and(|entry| !shown.iter().any(|source| source.id == entry.source))
        {
            self.entry = None;
        }

        self.shown = shown.iter().map(|source| source.id).collect();
        let strips: Vec<_> = shown
            .iter()
            .map(|channel| {
                let unavailable = mirror.unavailable_sources.contains(&channel.id);
                self.strip(
                    channel,
                    Some(channel.id) == selected,
                    unavailable,
                    window,
                    cx,
                )
            })
            .collect();

        let tabs = groups.then(|| {
            h_flex()
                .gap(px(2.))
                .children(Group::ALL.iter().filter_map(|group| {
                    let group = *group;
                    let n = count(group);
                    if group != Group::All && n == 0 {
                        return None;
                    }
                    let on = active == group;
                    let key = group.key();
                    let button = Button::new(ElementId::Name(format!("group-{key}").into()))
                        .label(format!(
                            "{} {n}",
                            t(cx, &format!("mixer.expanded.groups.{key}"))
                        ))
                        .h(px(CONTROL_HEIGHT))
                        .debug_selector(move || format!("group-{key}"))
                        .on_click(cx.listener(move |expanded, _, _, cx| {
                            expanded.group = group;
                            cx.notify();
                        }));
                    Some(button.ghost().selected(on).when(on, |button| {
                        button
                            .bg(p.surface_raised)
                            .border_b_2()
                            .border_color(p.accent)
                    }))
                }))
        });

        let expanded = cx.entity();
        let mix_monitored = mirror.stream_mix_monitored;
        // Windows' desktop audio can hear the monitor back; see `records_monitor` in the engine.
        let loopback = cfg!(windows)
            && mirror
                .sources
                .iter()
                .any(|source| source.kind == SourceKind::AudioOutput && source.audio.is_some());
        let listen_label = t(cx, "mixer.expanded.streamMixListenLabel");
        let stream_mix = v_flex()
            .w(px(132.))
            .flex_none()
            .items_center()
            .gap(px(8.))
            .pb(px(12.))
            .bg(p.ground)
            .child(
                v_flex()
                    .h(px(76.))
                    .w_full()
                    .flex_none()
                    .p(px(12.))
                    .border_b_1()
                    .border_color(p.border)
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(t(cx, "mixer.expanded.streamMix")),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.text_2)
                            .child(t(cx, "mixer.expanded.streamMixNote")),
                    ),
            )
            // Level with the strips' meters: the fader's +12 dB headroom sits above, empty here.
            .child(
                h_flex()
                    .mt(px(32.))
                    .h(px(FADER_HEIGHT))
                    .gap(px(4.))
                    .items_end()
                    .child(
                        self.meters
                            .read(cx)
                            .slot(STREAM_MIX, Shape::Stereo)
                            .w(px(30.))
                            .h(px(METER_HEIGHT)),
                    )
                    .child(db_scale(true, cx)),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(if self.meters.read(cx).clipped(STREAM_MIX) {
                        p.danger
                    } else {
                        p.text_2
                    })
                    .child(
                        self.meters
                            .read(cx)
                            .readout(STREAM_MIX)
                            .unwrap_or_else(|| t(cx, "mixer.meter.idle")),
                    ),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(p.text_2)
                    .child(t(cx, "mixer.expanded.streamMixSides")),
            )
            .child({
                let button = Button::new("monitor-stream-mix")
                    .icon(gpui_component::Icon::empty().path("icons/headphones.svg"))
                    .label(t(cx, "mixer.expanded.streamMixListen"))
                    .h(px(CONTROL_HEIGHT))
                    .tooltip(listen_label.clone())
                    .accessibility_label(listen_label)
                    .selected(mix_monitored)
                    .debug_selector(|| "monitor-stream-mix".into())
                    .on_click(cx.listener(move |expanded, _, _, cx| {
                        expanded.set_stream_mix_monitored(!mix_monitored, cx);
                    }));
                if mix_monitored {
                    button.primary()
                } else {
                    button.outline()
                }
            });
        // Under the strips, as wide as the panel: in the stream mix's narrow column these would
        // run on for many lines.
        let listening = mix_monitored.then(|| {
            v_flex()
                .debug_selector(|| "stream-mix-monitor-note".into())
                .gap(px(4.))
                .px(px(16.))
                .py(px(8.))
                .border_t_1()
                .border_color(p.border)
                .text_size(px(12.))
                .text_color(p.text_2)
                .child(t(cx, "mixer.expanded.streamMixMonitorNote"))
                .when(loopback, |this| {
                    this.child(
                        div()
                            .debug_selector(|| "stream-mix-echo-warning".into())
                            .text_color(p.pending)
                            .child(t(cx, "mixer.expanded.streamMixEchoWarning")),
                    )
                })
        });

        div()
            .id("mixer-expanded")
            .debug_selector(|| "screen-mixer".into())
            .size_full()
            .overflow_y_scroll()
            .p(px(20.))
            .child(
                // Both panels stretch to the window's height; the settings keep a fixed width,
                // beside the strips or, in a narrow window, under them.
                h_flex()
                    .when(window.viewport_size().width < px(1100.), |this| {
                        this.flex_col()
                    })
                    .min_h(gpui::relative(1.))
                    .items_stretch()
                    .gap(px(20.))
                    .child(
                        panel(cx)
                            .flex_1()
                            .min_w(px(560.))
                            .child(
                                h_flex()
                                    .min_h(px(56.))
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(12.))
                                    .px(px(16.))
                                    .py(px(8.))
                                    .border_b_1()
                                    .border_color(p.border)
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(p.text_2)
                                            .child(t(cx, "mixer.expanded.title").to_uppercase()),
                                    )
                                    .children(tabs)
                                    .child(div().flex_1())
                                    .when(!hidden.is_empty(), |this| {
                                        let label = t_args(
                                            cx,
                                            if self.show_hidden {
                                                "mixer.expanded.hideHidden"
                                            } else {
                                                "mixer.expanded.showHidden"
                                            },
                                            &[("count", &hidden.len())],
                                        );
                                        this.child(
                                            Button::new("toggle-hidden")
                                                .label(label)
                                                .h(px(CONTROL_HEIGHT))
                                                .debug_selector(|| "toggle-hidden".into())
                                                .on_click(cx.listener(|expanded, _, _, cx| {
                                                    expanded.show_hidden = !expanded.show_hidden;
                                                    cx.notify();
                                                })),
                                        )
                                    })
                                    .child(
                                        Button::new("add-source")
                                            .icon(
                                                gpui_component::Icon::empty()
                                                    .path("icons/plus.svg"),
                                            )
                                            .label(t(cx, "mixer.expanded.add"))
                                            .h(px(CONTROL_HEIGHT))
                                            .debug_selector(|| "add-source".into())
                                            .on_click(|_, _, cx| scenes::open_add_source(cx)),
                                    ),
                            )
                            // The meters paint over the strips: they come last in this container.
                            .child(
                                div()
                                    .relative()
                                    .child(
                                        div()
                                            .id("strips")
                                            .debug_selector(|| "strips".into())
                                            .flex()
                                            .overflow_x_scroll()
                                            .track_scroll(&self.strips_scroll)
                                            // Room for the scrollbar under the strips' buttons.
                                            .pb(px(16.))
                                            .child(
                                                // As wide as the strips, not as the area: that
                                                // is what there is to scroll.
                                                div()
                                                    .flex_none()
                                                    .relative()
                                                    .child(
                                                        h_flex()
                                                            .items_start()
                                                            .children(strips)
                                                            .child(stream_mix),
                                                    )
                                                    .child(self.meters.clone()),
                                            ),
                                    )
                                    // Always shown while strips do not fit: nothing else says
                                    // that there are more to the right.
                                    .child(
                                        div().absolute().inset_0().child(
                                            Scrollbar::horizontal(&self.strips_scroll)
                                                .id("strips-scrollbar")
                                                .mode(ScrollbarMode::Always)
                                                .viewport_from_layout(),
                                        ),
                                    ),
                            )
                            .children(listening)
                            .when(self.show_hidden && !hidden.is_empty(), |this| {
                                this.child(hidden_list(
                                    &hidden,
                                    None,
                                    move |id, _, cx| {
                                        let result = unhide(id, cx);
                                        expanded.update(cx, |expanded, cx| {
                                            expanded.error = result.err();
                                            cx.notify();
                                        });
                                    },
                                    cx,
                                ))
                            })
                            .children(
                                self.error.clone().map(|error| {
                                    div().px(px(16.)).py(px(8.)).child(ErrorLine(error))
                                }),
                            ),
                    )
                    .children(detail),
            )
            .into_any_element()
    }
}
