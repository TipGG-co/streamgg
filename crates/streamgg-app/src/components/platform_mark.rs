//! The square text mark of a platform ("YT", "TW", "RTMP"): centred mono text in a bordered box.
//! Text only, no brand artwork.

use gpui::{App, FontWeight, IntoElement, ParentElement, Styled, div, px};

use crate::theme::{MONO, Palette};

/// A `size` px square holding `text` centred; longer marks get a smaller size so "RTMP" fits.
pub fn platform_mark(text: &'static str, size: f32, cx: &App) -> impl IntoElement {
    let p = Palette::global(cx);
    div()
        .size(px(size))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .border_1()
        .border_color(p.border_strong)
        .bg(p.ground)
        .text_color(p.text_soft)
        .font_family(MONO)
        .font_weight(FontWeight::MEDIUM)
        .text_size(px(if text.len() > 2 { 10. } else { 12. }))
        .child(text)
}
