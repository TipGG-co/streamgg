//! The 76px nav rail: icon over a 12px label; the current item on `surface-raised` with `text`,
//! the others `text-2`.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, InteractiveElement, IntoElement, ParentElement, RenderOnce, Styled, Window, div, px, svg,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::{Selectable, v_flex};

use super::{Route, navigate};
use crate::i18n::t;
use crate::screens::{clips, go_live, overlays, settings, tip_control};
use crate::theme::Palette;

struct Item {
    key: &'static str,
    icon: &'static str,
    to: Route,
    /// Whether the item is current at a route.
    current: fn(Route) -> bool,
}

const ITEMS: [Item; 6] = [
    Item {
        key: "studio",
        icon: "icons/monitor.svg",
        to: Route::HOME,
        current: |route| matches!(route, Route::Studio(_) | Route::Mixer(_) | Route::Scenes(_)),
    },
    Item {
        key: "overlays",
        icon: "icons/overlays.svg",
        to: Route::Overlays(overlays::Page::Library),
        current: |route| matches!(route, Route::Overlays(_)),
    },
    Item {
        key: "tips",
        icon: "icons/tip.svg",
        to: Route::TipControl(tip_control::Page::Control),
        current: |route| matches!(route, Route::TipControl(_)),
    },
    Item {
        key: "clips",
        icon: "icons/scissors.svg",
        to: Route::Clips(clips::Page::Library),
        current: |route| matches!(route, Route::Clips(_)),
    },
    Item {
        key: "recaps",
        icon: "icons/chart.svg",
        to: Route::GoLive(go_live::Page::Recap),
        current: |route| route == Route::GoLive(go_live::Page::Recap),
    },
    Item {
        key: "settings",
        icon: "icons/settings.svg",
        to: Route::Settings(settings::Page::General),
        current: |route| matches!(route, Route::Settings(_)),
    },
];

#[derive(IntoElement)]
pub struct NavRail {
    route: Route,
}

impl NavRail {
    pub fn new(route: Route) -> Self {
        Self { route }
    }
}

impl RenderOnce for NavRail {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let p = *Palette::global(cx);
        // macOS opens Settings from the app menu (Settings…, ⌘,); Windows has no app menu, so the
        // rail keeps it there.
        let items = ITEMS
            .iter()
            .filter(|item| !(cfg!(target_os = "macos") && item.key == "settings"));
        v_flex()
            .w(px(76.))
            .h_full()
            .flex_none()
            .border_r_1()
            .border_color(p.border)
            .children(items.map(|item| {
                let current = (item.current)(self.route);
                let color = if current { p.text } else { p.text_2 };
                let to = item.to;
                Button::new(item.key)
                    .ghost()
                    .selected(current)
                    .debug_selector(|| format!("nav-{}", item.key))
                    .w_full()
                    .h(px(64.))
                    .text_color(color)
                    .child(
                        v_flex()
                            .items_center()
                            .gap(px(4.))
                            .child(svg().path(item.icon).size(px(20.)).text_color(color))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .child(t(cx, &format!("common.nav.{}", item.key))),
                            ),
                    )
                    .when(current, |button| button.bg(p.surface_raised))
                    .on_click(move |_, _, cx| navigate(to, cx))
            }))
    }
}
