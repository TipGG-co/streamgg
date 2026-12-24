//! What a list row needs to be dragged to a new place: the box that follows the pointer and the
//! insertion line a row draws while a drag is over it. A drop on a row puts the dragged row at that
//! row's position (the final position the engine's move calls take), so the list changes only when
//! the engine's change set arrives.

use gpui::{
    Context, Hsla, IntoElement, Keystroke, ParentElement, Render, SharedString, StyleRefinement,
    Styled, Window, div, px,
};

use crate::theme::Palette;

/// What follows the pointer while a row is dragged: its name.
pub struct DragLabel(pub SharedString);

impl Render for DragLabel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::global(cx);
        div()
            .px(px(12.))
            .py(px(6.))
            .bg(p.surface_raised)
            .border_1()
            .border_color(p.accent)
            .child(self.0.clone())
    }
}

/// The style of row `at` while a row from position `from` is dragged over it: a line under it when
/// the dragged row comes from above (it lands after this row), above it otherwise.
pub fn drop_line(
    style: StyleRefinement,
    from: Option<usize>,
    at: usize,
    accent: Hsla,
) -> StyleRefinement {
    if from.is_some_and(|from| from < at) {
        style.border_b_1().border_color(accent)
    } else {
        style.border_t_1().border_color(accent)
    }
}

/// [`drop_line`] for a row of columns (the mixer's strips): a line right of column `at` when the
/// dragged one comes from its left, left of it otherwise.
pub fn drop_line_x(
    style: StyleRefinement,
    from: Option<usize>,
    at: usize,
    accent: Hsla,
) -> StyleRefinement {
    if from.is_some_and(|from| from < at) {
        style.border_r_2().border_color(accent)
    } else {
        style.border_l_2().border_color(accent)
    }
}

/// Alt+Up or Alt+Down, the reorder keys: -1 or +1.
pub fn reorder_step(keystroke: &Keystroke) -> Option<isize> {
    let m = &keystroke.modifiers;
    if !m.alt || m.control || m.platform || m.shift {
        return None;
    }
    match keystroke.key.as_str() {
        "up" => Some(-1),
        "down" => Some(1),
        _ => None,
    }
}
