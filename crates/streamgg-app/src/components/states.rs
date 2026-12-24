//! The states every screen shows the same way: what is
//! loading, what is empty and what failed with what to do about it.

use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Animation, AnimationExt as _, AnyElement, App, InteractiveElement, IntoElement, ParentElement,
    RenderOnce, SharedString, Styled, Window, div, px,
};
use gpui_component::v_flex;

use crate::theme::Palette;

/// The broadcast beacon: an accent dot with two signal rings pulsing out, 600ms,
/// staggered, over the label. Gpui's animations stand still under reduced motion (`platform::motion`).
pub fn loading(cx: &App, label: impl Into<SharedString>) -> impl IntoElement {
    const BOX: f32 = 40.;
    let p = *Palette::global(cx);
    let ring = |id: &'static str, offset: f32| {
        div()
            .absolute()
            .rounded_full()
            .border_2()
            .border_color(p.accent)
            .with_animation(
                id,
                Animation::new(Duration::from_millis(600)).repeat(),
                move |ring, delta| {
                    let t = (delta + offset) % 1.;
                    let size = 8. + (BOX - 8.) * t;
                    ring.size(px(size))
                        .left(px((BOX - size) / 2.))
                        .top(px((BOX - size) / 2.))
                        .opacity(1. - t)
                },
            )
    };
    v_flex()
        .id("loading")
        .debug_selector(|| "loading".into())
        .items_center()
        .justify_center()
        .gap(px(8.))
        .p(px(16.))
        .text_color(p.text_2)
        .child(
            div()
                .relative()
                .size(px(BOX))
                .child(ring("beacon-ring-1", 0.))
                .child(ring("beacon-ring-2", 0.5))
                .child(
                    div()
                        .absolute()
                        .left(px(BOX / 2. - 4.))
                        .top(px(BOX / 2. - 4.))
                        .size(px(8.))
                        .rounded_full()
                        .bg(p.accent),
                ),
        )
        .child(label.into())
}

fn card(
    cx: &App,
    id: &'static str,
    title: SharedString,
    body: SharedString,
    action: Option<AnyElement>,
    border: gpui::Hsla,
    background: gpui::Hsla,
) -> impl IntoElement {
    let p = Palette::global(cx);
    v_flex()
        .id(id)
        .debug_selector(move || id.to_string())
        .gap(px(8.))
        .p(px(16.))
        .border_1()
        .border_color(border)
        .bg(background)
        .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(title))
        .child(div().text_size(px(12.)).text_color(p.text_2).child(body))
        .children(action)
}

/// Nothing to show yet, and what to do next.
pub fn empty(
    cx: &App,
    title: impl Into<SharedString>,
    body: impl Into<SharedString>,
    action: Option<AnyElement>,
) -> impl IntoElement {
    let p = *Palette::global(cx);
    card(
        cx,
        "empty-state",
        title.into(),
        body.into(),
        action,
        p.border,
        p.surface,
    )
}

/// What failed and what to do, as an alert.
pub fn error_state(
    cx: &App,
    title: impl Into<SharedString>,
    body: impl Into<SharedString>,
    action: Option<AnyElement>,
) -> impl IntoElement {
    let p = *Palette::global(cx);
    card(
        cx,
        "error-state",
        title.into(),
        body.into(),
        action,
        p.danger_border,
        p.danger_tint,
    )
}

/// Empty: a short title, one sentence, and the clear next step as `action`.
#[derive(IntoElement)]
pub struct EmptyState {
    title: SharedString,
    body: SharedString,
    action: Option<AnyElement>,
}

impl EmptyState {
    pub fn new(title: impl Into<SharedString>, body: impl Into<SharedString>) -> Self {
        Self {
            title: title.into(),
            body: body.into(),
            action: None,
        }
    }

    pub fn action(mut self, action: impl IntoElement) -> Self {
        self.action = Some(action.into_any_element());
        self
    }
}

impl RenderOnce for EmptyState {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let p = Palette::global(cx);
        v_flex()
            .items_center()
            .justify_center()
            .gap(px(4.))
            .px(px(32.))
            .py(px(16.))
            .text_center()
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(self.title),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(p.text_2)
                    .child(self.body),
            )
            .when_some(self.action, |this, action| {
                this.child(div().mt(px(12.)).child(action))
            })
    }
}
