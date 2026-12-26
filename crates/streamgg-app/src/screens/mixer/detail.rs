//! The selected channel of the full mixer: rename, hide and remove (a global device), then monitoring, sync offset, balance,
//! mono, recording tracks and filters (volume and mute live on its strip).

use gpui::{
    AppContext as _, Context, Entity, Focusable as _, InteractiveElement as _, IntoElement,
    ParentElement, Render, SharedString, Styled, Subscription, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::slider::{Slider, SliderEvent, SliderState, SliderValue};
use gpui_component::switch::Switch;
use gpui_component::{h_flex, v_flex};
use streamgg_engine::{GlobalAudio, Monitoring, SYNC_OFFSET_MS, Source, SourceId};

use super::ui::{attempt, panel, segmented, source_kind_label};
use crate::components::ErrorLine;
use crate::components::confirm::{self, Confirm};
use crate::components::error_text::error_text;
use crate::i18n::{t, t_args};
use crate::services::settings;
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, Palette};

const MONITORING: [(&str, Monitoring); 3] = [
    ("off", Monitoring::Off),
    ("monitorOnly", Monitoring::MonitorOnly),
    ("monitorAndOutput", Monitoring::MonitorAndOutput),
];

/// A release this close to the centre (percent of the full range) lands exactly on it.
const BALANCE_SNAP: f32 = 4.;

/// How the balance reads next to the slider: "L 20 %", "R 20 %" or the centre.
fn balance_label(percent: f32, cx: &gpui::App) -> SharedString {
    let (key, amount) = balance_key(percent);
    t_args(cx, key, &[("percent", &amount)])
}

fn balance_key(percent: f32) -> (&'static str, i32) {
    let amount = percent.round() as i32;
    match amount {
        0 => ("mixer.expanded.detail.balanceCentre", 0),
        a if a < 0 => ("mixer.expanded.detail.balanceLeft", -a),
        a => ("mixer.expanded.detail.balanceRight", a),
    }
}

fn snap_balance(percent: f32) -> f32 {
    if percent.abs() <= BALANCE_SNAP {
        0.
    } else {
        percent
    }
}

pub struct Detail {
    source: SourceId,
    /// The name field while renaming.
    renaming: Option<Entity<InputState>>,
    /// Enter in the name field saves, like the Save button.
    _rename_enter: Option<Subscription>,
    sync: Entity<InputState>,
    balance: Entity<SliderState>,
    /// The engine balance (percent) the slider was last set from.
    balance_seen: f32,
    error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

fn source_of(id: SourceId, cx: &gpui::App) -> Option<Source> {
    let mirror = EngineState::global(cx).scenes.read(cx);
    mirror
        .sources
        .iter()
        .find(|source| source.id == id)
        .cloned()
}

impl Detail {
    pub fn new(source: SourceId, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let audio = source_of(source, cx)
            .and_then(|source| source.audio)
            .unwrap_or_default();
        let sync = cx
            .new(|cx| InputState::new(window, cx).default_value(audio.sync_offset_ms.to_string()));
        let balance = cx.new(|_| {
            SliderState::new()
                .min(-100.)
                .max(100.)
                .step(1.)
                .default_value((audio.balance * 100.).round() as f32)
        });
        let scenes = EngineState::global(cx).scenes.clone();
        let subscriptions = vec![
            cx.observe(&scenes, |_, _, cx| cx.notify()),
            cx.subscribe(&sync, |detail, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    let typed = input.read(cx).value().trim().to_string();
                    detail.set_sync_offset(typed.parse::<i32>().ok(), cx);
                }
            }),
            cx.subscribe_in(
                &balance,
                window,
                |detail, slider, event: &SliderEvent, window, cx| {
                    if let SliderEvent::Release(SliderValue::Single(percent)) = event {
                        let percent = snap_balance(*percent);
                        // Show the snap even when the engine value does not change.
                        detail.balance_seen = percent;
                        slider.update(cx, |slider, cx| slider.set_value(percent, window, cx));
                        let (source, balance) = (detail.source, f64::from(percent) / 100.);
                        detail.error =
                            attempt(cx, |engine| engine.set_balance(source, balance)).err();
                        cx.notify();
                    }
                },
            ),
        ];
        Self {
            source,
            renaming: None,
            _rename_enter: None,
            sync,
            balance_seen: (audio.balance * 100.).round() as f32,
            balance,
            error: None,
            _subscriptions: subscriptions,
        }
    }

    #[cfg(test)]
    pub(super) fn balance_for_test(&self) -> Entity<SliderState> {
        self.balance.clone()
    }

    #[cfg(test)]
    pub(super) fn sync_for_test(&self) -> Entity<InputState> {
        self.sync.clone()
    }

    fn set_sync_offset(&mut self, typed: Option<i32>, cx: &mut Context<Self>) {
        let current = source_of(self.source, cx)
            .and_then(|source| source.audio)
            .map(|audio| audio.sync_offset_ms);
        // Not a whole number, or no change: the field shows the stored value again.
        if let (Some(ms), Some(current)) = (typed, current)
            && ms != current
        {
            let (source, ms) = (
                self.source,
                ms.clamp(*SYNC_OFFSET_MS.start(), *SYNC_OFFSET_MS.end()),
            );
            self.error = attempt(cx, |engine| engine.set_sync_offset(source, ms)).err();
        }
        cx.notify();
    }

    /// A global device is in no scene, so this is where it can be removed.
    fn ask_remove(
        &mut self,
        slot: GlobalAudio,
        name: &SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let spec = Confirm {
            title: t_args(
                cx,
                "mixer.expanded.detail.confirmRemove.title",
                &[("name", name)],
            ),
            body: t(cx, "mixer.expanded.detail.confirmRemove.body"),
            confirm: t(cx, "mixer.expanded.detail.remove"),
            cancel: t(cx, "mixer.expanded.detail.renameCancel"),
            destructive: true,
        };
        let detail = cx.entity();
        confirm::open(window, cx, spec, move |_, cx| {
            let result = settings::remove_global_audio(slot, cx);
            detail.update(cx, |detail, cx| {
                detail.error = result.err().map(|error| error_text(cx, &error).into());
                cx.notify();
            });
        });
    }

    fn start_rename(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| InputState::new(window, cx).default_value(name.to_string()));
        let field = input.clone();
        window.defer(cx, move |window, cx| {
            field.update(cx, |input, cx| {
                input.focus(window, cx);
                input.select_all(window, cx);
            });
        });
        self._rename_enter = Some(cx.subscribe(&input, |detail, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. })
                && let Some(channel) = source_of(detail.source, cx)
            {
                detail.save_rename(&channel.name, cx);
            }
        }));
        self.renaming = Some(input);
        cx.notify();
    }

    fn save_rename(&mut self, name: &str, cx: &mut Context<Self>) {
        let Some(input) = self.renaming.take() else {
            return;
        };
        let next = input.read(cx).value().trim().to_string();
        if !next.is_empty() && next != name {
            let source = self.source;
            self.error = attempt(cx, |engine| engine.rename_source(source, &next)).err();
        }
        cx.notify();
    }
}

impl Render for Detail {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(channel) = source_of(self.source, cx) else {
            return div().into_any_element();
        };
        let audio = channel.audio.unwrap_or_default();
        let p = *Palette::global(cx);
        let id = channel.id;
        let name: SharedString = channel.name.clone().into();

        // Follow the engine while nobody is typing or dragging.
        let balance_now = match self.balance.read(cx).value() {
            SliderValue::Single(percent) => percent,
            _ => 0.,
        };
        let wanted = (audio.balance * 100.).round() as f32;
        if self.balance_seen != wanted {
            self.balance_seen = wanted;
            self.balance
                .update(cx, |slider, cx| slider.set_value(wanted, window, cx));
        }
        let text = audio.sync_offset_ms.to_string();
        if !self.sync.read(cx).focus_handle(cx).is_focused(window)
            && self.sync.read(cx).value() != text
        {
            self.sync
                .update(cx, |input, cx| input.set_value(text, window, cx));
        }

        let title = match self.renaming.clone() {
            Some(input) => {
                let (name_for_save, label) = (
                    channel.name.clone(),
                    t_args(cx, "mixer.expanded.detail.renameLabel", &[("name", &name)]),
                );
                h_flex()
                    .gap(px(8.))
                    .items_center()
                    .child(
                        div().w(px(200.)).child(
                            Input::new(&input)
                                .aria_label(label)
                                .min_h(px(CONTROL_HEIGHT)),
                        ),
                    )
                    .child(
                        Button::new("rename-save")
                            .label(t(cx, "mixer.expanded.detail.renameSave"))
                            .h(px(CONTROL_HEIGHT))
                            .debug_selector(|| "rename-save".into())
                            .on_click(cx.listener(move |detail, _, _, cx| {
                                detail.save_rename(&name_for_save, cx)
                            })),
                    )
                    .child(
                        Button::new("rename-cancel")
                            .label(t(cx, "mixer.expanded.detail.renameCancel"))
                            .h(px(CONTROL_HEIGHT))
                            .on_click(cx.listener(|detail, _, _, cx| {
                                detail.renaming = None;
                                cx.notify();
                            })),
                    )
                    .into_any_element()
            }
            // Names can come from imports or TipGG: text only.
            None => h_flex()
                .gap(px(8.))
                .min_w_0()
                .child(
                    div()
                        .debug_selector(|| "detail-name".into())
                        .text_size(px(14.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(name.clone()),
                )
                .children(
                    source_kind_label(cx, channel.kind)
                        .map(|kind| div().text_size(px(12.)).text_color(p.text_2).child(kind)),
                )
                .into_any_element(),
        };

        let filters = channel.filters.len();
        let filter_names = channel
            .filters
            .iter()
            .map(|filter| filter.name.as_str())
            .collect::<Vec<_>>()
            .join(" → ");
        let monitoring = MONITORING
            .iter()
            .find(|(_, mode)| *mode == audio.monitoring)
            .map_or("off", |(key, _)| *key);
        let choices: Vec<(&'static str, SharedString)> = MONITORING
            .iter()
            .map(|(key, _)| (*key, t(cx, &format!("mixer.expanded.monitoring.{key}"))))
            .collect();
        let detail = cx.entity();

        panel(cx)
            .id("mixer-detail")
            .debug_selector(|| "mixer-detail".into())
            .flex_none()
            .w(px(440.))
            .child(
                h_flex()
                    .flex_wrap()
                    .justify_between()
                    .gap(px(12.))
                    .p(px(16.))
                    .border_b_1()
                    .border_color(p.border)
                    .child(title)
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .child(
                                Button::new("rename")
                                    .label(t(cx, "mixer.expanded.detail.rename"))
                                    .h(px(CONTROL_HEIGHT))
                                    .debug_selector(|| "rename".into())
                                    .on_click(cx.listener({
                                        let name = channel.name.clone();
                                        move |detail, _, window, cx| {
                                            detail.start_rename(&name, window, cx)
                                        }
                                    })),
                            )
                            .child(
                                Button::new("hide")
                                    .label(t(cx, "mixer.expanded.detail.hide"))
                                    .h(px(CONTROL_HEIGHT))
                                    .debug_selector(|| "hide".into())
                                    .on_click(cx.listener(move |detail, _, _, cx| {
                                        detail.error = attempt(cx, |engine| {
                                            engine.set_channel_hidden(id, true)
                                        })
                                        .err();
                                        cx.notify();
                                    })),
                            )
                            .children(channel.global_audio.map(|slot| {
                                Button::new("remove")
                                    .label(t(cx, "mixer.expanded.detail.remove"))
                                    .h(px(CONTROL_HEIGHT))
                                    .debug_selector(|| "remove".into())
                                    .on_click(cx.listener(move |detail, _, window, cx| {
                                        detail.ask_remove(slot, &name, window, cx)
                                    }))
                            })),
                    ),
            )
            .child(
                v_flex()
                    .gap(px(20.))
                    .p(px(16.))
                    .child(
                        v_flex()
                            .gap(px(8.))
                            .child(field_label(t(cx, "mixer.expanded.monitoring.label")))
                            .child(segmented("monitoring", &choices, monitoring, {
                                let detail = detail.clone();
                                move |key, _, cx| {
                                    let mode = MONITORING
                                        .iter()
                                        .find(|(each, _)| *each == key)
                                        .map_or(Monitoring::Off, |(_, mode)| *mode);
                                    let result =
                                        attempt(cx, |engine| engine.set_monitoring(id, mode));
                                    detail.update(cx, |detail, cx| {
                                        detail.error = result.err();
                                        cx.notify();
                                    });
                                }
                            })),
                    )
                    .child(
                        v_flex()
                            .gap(px(8.))
                            .child(field_label(t(cx, "mixer.expanded.detail.syncOffset")))
                            .child(
                                div().w(px(160.)).child(
                                    Input::new(&self.sync)
                                        .aria_label(t(cx, "mixer.expanded.detail.syncOffset"))
                                        .min_h(px(CONTROL_HEIGHT)),
                                ),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.text_2)
                                    .child(t(cx, "mixer.expanded.detail.syncOffsetHint")),
                            ),
                    )
                    .child(
                        v_flex()
                            .gap(px(8.))
                            .child(field_label(t(cx, "mixer.expanded.detail.balance")))
                            .child(
                                Slider::new(&self.balance)
                                    .horizontal()
                                    .accessibility_label(t(cx, "mixer.expanded.detail.balance")),
                            )
                            // Under the track: its ends, and where it is now (a release near the
                            // centre snaps to it).
                            .child(
                                h_flex()
                                    .justify_between()
                                    .text_size(px(12.))
                                    .text_color(p.text_2)
                                    .child("L")
                                    .child(div().child(balance_label(balance_now, cx)))
                                    .child("R"),
                            ),
                    )
                    .child(
                        h_flex().child(
                            div().debug_selector(|| "mono".into()).child(
                                Switch::new("mono")
                                    .checked(audio.mono)
                                    .label(t(cx, "mixer.expanded.detail.mono"))
                                    .on_click(cx.listener(move |detail, mono: &bool, _, cx| {
                                        let mono = *mono;
                                        detail.error =
                                            attempt(cx, |engine| engine.set_mono(id, mono)).err();
                                        cx.notify();
                                    })),
                            ),
                        ),
                    )
                    .child(
                        v_flex()
                            .gap(px(8.))
                            .child(field_label(t(cx, "mixer.expanded.detail.tracks")))
                            .child(h_flex().flex_wrap().gap(px(12.)).children((0..6u8).map(
                                |bit| {
                                    div()
                                        .debug_selector(move || format!("track-{}", bit + 1))
                                        .child(
                                            Checkbox::new(gpui::ElementId::Name(
                                                format!("track-{}", bit + 1).into(),
                                            ))
                                            .checked(audio.tracks & (1 << bit) != 0)
                                            .label((bit + 1).to_string())
                                            .on_click(cx.listener(
                                                move |detail, _: &bool, _, cx| {
                                                    let tracks = audio.tracks ^ (1 << bit);
                                                    detail.error = attempt(cx, |engine| {
                                                        engine.set_audio_tracks(id, tracks)
                                                    })
                                                    .err();
                                                    cx.notify();
                                                },
                                            )),
                                        )
                                },
                            ))),
                    )
                    .child(
                        v_flex()
                            .gap(px(4.))
                            .child(field_label(t(cx, "mixer.expanded.detail.filters")))
                            // Filter names come from the engine or an import: text only.
                            .child(div().child(if filters == 0 {
                                t(cx, "mixer.expanded.noFilters")
                            } else {
                                filter_names.into()
                            }))
                            .child(
                                Button::new("detail-filters")
                                    .link()
                                    .label(t(cx, "mixer.expanded.detail.editFilters"))
                                    .debug_selector(|| "detail-filters".into())
                                    .on_click(move |_, _, cx| super::open_filters(id, cx)),
                            ),
                    ),
            )
            .children(
                self.error
                    .clone()
                    .map(|error| div().px(px(16.)).pb(px(12.)).child(ErrorLine(error))),
            )
            .into_any_element()
    }
}

fn field_label(text: impl Into<SharedString>) -> impl IntoElement {
    div()
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .child(text.into())
}

#[cfg(test)]
mod tests {
    use super::balance_key;

    #[test]
    fn the_balance_reads_as_a_side_and_a_percent_or_the_centre() {
        assert_eq!(balance_key(0.), ("mixer.expanded.detail.balanceCentre", 0));
        assert_eq!(balance_key(-20.), ("mixer.expanded.detail.balanceLeft", 20));
        assert_eq!(
            balance_key(34.4),
            ("mixer.expanded.detail.balanceRight", 34)
        );
    }
}
