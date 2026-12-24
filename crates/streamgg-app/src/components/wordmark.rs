//! The boxed "GG" lockup followed by "StreamGG".

use gpui::{App, IntoElement, ParentElement, RenderOnce, Styled, Window, div, px};
use gpui_component::h_flex;

use crate::i18n::t;
use crate::theme::Palette;

#[derive(IntoElement)]
pub struct Wordmark;

impl RenderOnce for Wordmark {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let p = Palette::global(cx);
        h_flex()
            .gap(px(8.))
            .text_size(px(16.))
            .child(
                div()
                    .px(px(4.))
                    .bg(p.accent)
                    .text_color(p.on_accent)
                    .font_family(crate::theme::DISPLAY)
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    // The brand's letters, not UI copy.
                    .child("GG"),
            )
            .child(t(cx, "common.nav.label"))
    }
}
