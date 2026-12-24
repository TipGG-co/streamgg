//! The frame of a page that is not a settings section (Control decks): a title, an intro, the
//! last failure, the body and the confirmations over it.

use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};

use super::ui::{alert, heading};
use crate::theme::Palette;

pub struct Frame {
    title: SharedString,
    intro: Option<SharedString>,
    failure: Option<SharedString>,
}

impl Frame {
    pub fn new(title: impl Into<SharedString>) -> Self {
        Self {
            title: title.into(),
            intro: None,
            failure: None,
        }
    }

    pub fn intro(mut self, intro: impl Into<SharedString>) -> Self {
        self.intro = Some(intro.into());
        self
    }

    pub fn failure(mut self, failure: Option<SharedString>) -> Self {
        self.failure = failure;
        self
    }

    pub fn render(self, body: AnyElement, overlays: Vec<AnyElement>, cx: &App) -> AnyElement {
        let p = *Palette::global(cx);
        div()
            .relative()
            .size_full()
            .child(
                div()
                    .id("settings-page")
                    .size_full()
                    .overflow_y_scroll()
                    .px(px(32.))
                    .pt(px(28.))
                    .pb(px(40.))
                    .child(heading(self.title))
                    .children(self.intro.map(|text| {
                        div()
                            .mt(px(4.))
                            .max_w(px(560.))
                            .text_color(p.text_soft)
                            .child(text)
                    }))
                    .children(
                        self.failure
                            .map(|text| div().mt(px(12.)).child(alert(text, cx))),
                    )
                    .child(div().mt(px(20.)).max_w(px(1120.)).child(body)),
            )
            .children(overlays)
            .into_any_element()
    }
}
