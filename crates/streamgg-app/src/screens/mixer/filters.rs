//! Audio filters of the channel picked in the mixer: its input level, its chain and the filters to
//! add; close returns to the mixer.

use gpui::{
    AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, ParentElement, Render,
    StatefulInteractiveElement as _, Styled, Subscription, Window, div, px,
};
use gpui_component::{h_flex, v_flex};
use streamgg_engine::SourceId;

use super::filter_chain::{AddFilterPanel, FilterAdded, FilterChain};
use super::meters::{Meters, ReadoutsChanged, Shape};
use super::ui::{icon_button, panel, source_kind_label};
use crate::app::{Route, navigate};
use crate::components::MonoTag;
use crate::i18n::t;
use crate::state::EngineState;
use crate::theme::Palette;

pub struct Filters {
    source: SourceId,
    meters: Entity<Meters>,
    chain: Entity<FilterChain>,
    add: Entity<AddFilterPanel>,
    _subscriptions: Vec<Subscription>,
}

impl Filters {
    pub fn new(source: SourceId, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let meters = cx.new(Meters::new);
        let chain = cx.new(|cx| FilterChain::new(source, true, true, window, cx));
        let add = cx.new(|cx| AddFilterPanel::new(source, window, cx));
        let scenes = EngineState::global(cx).scenes.clone();
        let subscriptions = vec![
            cx.observe(&scenes, |_, _, cx| cx.notify()),
            cx.subscribe(&meters, |_, _, _: &ReadoutsChanged, cx| cx.notify()),
            cx.subscribe(&add, |filters, _, FilterAdded(id): &FilterAdded, cx| {
                filters
                    .chain
                    .update(cx, |chain, cx| chain.mark_added(*id, cx));
            }),
        ];
        Self {
            source,
            meters,
            chain,
            add,
            _subscriptions: subscriptions,
        }
    }

    #[cfg(test)]
    pub fn plugins_for_test(&self, cx: &gpui::App) -> Entity<super::plugins::PluginList> {
        self.add.read(cx).plugins.clone()
    }

    pub fn source(&self) -> SourceId {
        self.source
    }
}

impl Render for Filters {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let Some(current) = EngineState::global(cx)
            .scenes
            .read(cx)
            .sources
            .iter()
            .find(|source| source.id == self.source)
            .cloned()
        else {
            return div().into_any_element();
        };
        let readout = self.meters.read(cx).readout(current.id);
        let clipped = self.meters.read(cx).clipped(current.id);
        let slot = self.meters.read(cx).slot(current.id, Shape::Row);

        div()
            .id("mixer-filters")
            .debug_selector(|| "screen-mixer-filters".into())
            .size_full()
            .overflow_y_scroll()
            .px(px(32.))
            .pt(px(24.))
            .pb(px(36.))
            .child(
                h_flex()
                    .items_start()
                    .justify_between()
                    .gap(px(16.))
                    .child(
                        v_flex()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(p.text_2)
                                    .child(t(cx, "mixer.filters.title").to_uppercase()),
                            )
                            // Names can come from imports or TipGG: text only.
                            .child(
                                h_flex()
                                    .mt(px(4.))
                                    .gap(px(8.))
                                    .items_baseline()
                                    .child(
                                        div()
                                            .text_size(px(18.))
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .child(current.name.clone()),
                                    )
                                    .children(source_kind_label(cx, current.kind).map(|kind| {
                                        div().text_size(px(12.)).text_color(p.text_2).child(kind)
                                    }))
                                    .children(
                                        current.tipgg_widget.map(|_| MonoTag::new("TipGG", None)),
                                    ),
                            ),
                    )
                    .child(
                        icon_button("filters-close", "close", t(cx, "mixer.filters.close"))
                            .debug_selector(|| "filters-close".into())
                            .on_click(|_, _, cx| navigate(Route::Mixer(super::Page::Expanded), cx)),
                    ),
            )
            .child(
                h_flex()
                    .mt(px(20.))
                    .flex_wrap()
                    .items_start()
                    .gap(px(20.))
                    .child(
                        panel(cx)
                            .flex_1()
                            .min_w(px(480.))
                            // The input row: label, the meter, its readout. The meters paint over it.
                            .child(
                                div()
                                    .relative()
                                    .child(
                                        h_flex()
                                            .h(px(52.))
                                            .px(px(16.))
                                            .gap(px(16.))
                                            .items_center()
                                            .child(
                                                div()
                                                    .w(px(72.))
                                                    .text_size(px(12.))
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .text_color(p.text_2)
                                                    .child(
                                                        t(cx, "mixer.filters.input").to_uppercase(),
                                                    ),
                                            )
                                            .child(slot.flex_1().h(px(52.)))
                                            .child(
                                                div()
                                                    .w(px(64.))
                                                    .text_size(px(12.))
                                                    .text_right()
                                                    .text_color(if clipped {
                                                        p.danger
                                                    } else {
                                                        p.text_2
                                                    })
                                                    .child(readout.unwrap_or_else(|| {
                                                        t(cx, "mixer.meter.idle")
                                                    })),
                                            ),
                                    )
                                    .child(self.meters.clone()),
                            )
                            .child(
                                div()
                                    .border_t_1()
                                    .border_color(p.border)
                                    .px(px(16.))
                                    .child(self.chain.clone()),
                            ),
                    )
                    .child(div().w(px(320.)).flex_none().child(self.add.clone())),
            )
            .into_any_element()
    }
}
