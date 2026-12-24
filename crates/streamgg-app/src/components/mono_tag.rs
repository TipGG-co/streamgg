//! A small mono tag: `TipGG` on TipGG items, `PREVIEW` / `PROGRAM` on the selected scene,
//! `MUTED` on a muted channel.

use gpui::{
    App, Hsla, IntoElement, ParentElement, RenderOnce, SharedString, Styled, Window, div, px,
};

use crate::theme::MONO;

#[derive(IntoElement)]
pub struct MonoTag {
    text: SharedString,
    /// `None` inherits the text colour.
    color: Option<Hsla>,
}

impl MonoTag {
    pub fn new(text: impl Into<SharedString>, color: Option<Hsla>) -> Self {
        Self {
            text: text.into(),
            color,
        }
    }
}

impl RenderOnce for MonoTag {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let tag = div()
            .flex_none()
            .font_family(MONO)
            .text_size(px(12.))
            .child(self.text);
        match self.color {
            Some(color) => tag.text_color(color),
            None => tag,
        }
    }
}
