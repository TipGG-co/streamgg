//! A decorative stroke icon from `assets/icons` in the current text colour. Give the control
//! around it the accessible name.

use gpui::{App, Hsla, IntoElement, RenderOnce, StyleRefinement, Styled, Svg, Window, px, svg};

/// `name` is the file in `assets/icons` without `.svg` (listed in `assets.rs`).
pub fn icon(name: &'static str, size: f32) -> Icon {
    Icon(
        svg()
            .path(format!("icons/{name}.svg"))
            .size(px(size))
            .flex_none(),
    )
}

/// An `svg()` paints only with a text colour of its own and does not inherit one, so an icon
/// with no `.text_color(..)` would take its room and draw nothing. This takes the colour of the
/// text around it unless the caller set one.
#[derive(IntoElement)]
pub struct Icon(Svg);

impl Styled for Icon {
    fn style(&mut self) -> &mut StyleRefinement {
        self.0.style()
    }
}

impl RenderOnce for Icon {
    fn render(self, window: &mut Window, _: &mut App) -> impl IntoElement {
        with_colour(self.0, window.text_style().color)
    }
}

/// `inherited` unless the caller gave the icon a colour.
fn with_colour(mut svg: Svg, inherited: Hsla) -> Svg {
    if svg.style().text.color.is_none() {
        svg = svg.text_color(inherited);
    }
    svg
}

#[cfg(test)]
mod tests {
    use gpui::{Styled, hsla, red, svg};

    use super::with_colour;

    #[test]
    fn an_icon_without_a_colour_takes_the_text_colour_around_it_and_keeps_its_own() {
        let around = hsla(0.3, 0.5, 0.5, 1.);
        let mut plain = with_colour(svg(), around);
        assert_eq!(plain.style().text.color, Some(around), "it would not paint");
        let mut own = with_colour(svg().text_color(red()), around);
        assert_eq!(own.style().text.color, Some(red()));
    }
}
