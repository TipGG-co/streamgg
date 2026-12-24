//! Channels hidden from the mixer: the line that says how many, a toggle that lists them, and an
//! unhide button per channel. Hidden channels have no meter:
//! they are plain rows.

use gpui::{
    Context, Entity, InteractiveElement as _, IntoElement, ParentElement, Render, SharedString,
    Styled, Subscription, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{h_flex, v_flex};
use streamgg_engine::{Source, SourceId};

use super::ui::{attempt, icon_button};
use crate::components::ErrorLine;
use crate::i18n::{t, t_args};
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, Palette};

/// The sources with an audio channel that the mixer hides.
pub fn hidden_channels(cx: &gpui::App) -> Vec<Source> {
    EngineState::global(cx)
        .scenes
        .read(cx)
        .sources
        .iter()
        .filter(|source| source.audio.is_some_and(|audio| audio.hidden_in_mixer))
        .cloned()
        .collect()
}

/// Puts one channel back in the mixer.
pub fn unhide(source: SourceId, cx: &gpui::App) -> Result<(), SharedString> {
    attempt(cx, |engine| engine.set_channel_hidden(source, false))
}

/// One row per hidden channel with a button that puts it back in the mixer (`HiddenList`).
pub fn hidden_list(
    hidden: &[Source],
    error: Option<SharedString>,
    on_unhide: impl Fn(SourceId, &mut Window, &mut gpui::App) + Clone + 'static,
    cx: &gpui::App,
) -> impl IntoElement {
    let p = Palette::global(cx);
    v_flex()
        .debug_selector(|| "hidden-list".into())
        .children(hidden.iter().map(|channel| {
            let id = channel.id;
            let on_unhide = on_unhide.clone();
            h_flex()
                .h(px(CONTROL_HEIGHT))
                .gap(px(8.))
                .pl(px(12.))
                .pr(px(4.))
                .justify_between()
                .child(
                    // Names can come from imports or TipGG: text only.
                    div()
                        .truncate()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(p.text)
                        .child(channel.name.clone()),
                )
                .child(
                    icon_button(
                        gpui::ElementId::Name(format!("unhide-{}", id.0).into()),
                        "eye",
                        t_args(cx, "mixer.hidden.unhide", &[("name", &channel.name)]),
                    )
                    .debug_selector(move || format!("unhide-{}", id.0))
                    .on_click(move |_, window, cx| on_unhide(id, window, cx)),
                )
        }))
        .children(error.map(ErrorLine))
}

/// The line under a mixer that says how many channels are hidden from it, with a toggle for the
/// list. Renders nothing when no channel is hidden.
pub struct HiddenChannels {
    open: bool,
    error: Option<SharedString>,
    _mirror: Subscription,
}

impl HiddenChannels {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let scenes = EngineState::global(cx).scenes.clone();
        Self {
            open: false,
            error: None,
            _mirror: cx.observe(&scenes, |_, _, cx| cx.notify()),
        }
    }
}

impl Render for HiddenChannels {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let hidden = hidden_channels(cx);
        if hidden.is_empty() {
            return div().into_any_element();
        }
        let p = *Palette::global(cx);
        let this: Entity<Self> = cx.entity();
        let list = self.open.then(|| {
            hidden_list(
                &hidden,
                self.error.clone(),
                move |id, _, cx| {
                    let result = unhide(id, cx);
                    this.update(cx, |channels, cx| {
                        channels.error = result.err();
                        cx.notify();
                    });
                },
                cx,
            )
        });
        v_flex()
            .text_size(px(13.))
            .text_color(p.text_2)
            .child(
                h_flex()
                    .justify_between()
                    .pl(px(12.))
                    .pr(px(8.))
                    .child(t_args(
                        cx,
                        "mixer.hidden.count",
                        &[("count", &hidden.len())],
                    ))
                    .child(
                        Button::new("hidden-toggle")
                            .ghost()
                            .label(t(
                                cx,
                                if self.open {
                                    "mixer.hidden.hide"
                                } else {
                                    "mixer.hidden.show"
                                },
                            ))
                            .h(px(CONTROL_HEIGHT))
                            .debug_selector(|| "hidden-toggle".into())
                            .on_click(cx.listener(|channels, _, _, cx| {
                                channels.open = !channels.open;
                                cx.notify();
                            })),
                    ),
            )
            .children(list)
            .into_any_element()
    }
}
