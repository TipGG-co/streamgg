//! The title of a screen: Unbounded 600 at 26px.

use gpui::{Div, ParentElement, SharedString, Styled, div, px};

use crate::theme::DISPLAY;

pub fn screen_title(text: impl Into<SharedString>) -> Div {
    div()
        .font_family(DISPLAY)
        .text_size(px(26.))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .child(text.into())
}
