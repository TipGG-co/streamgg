//! Keyboard access for cards and rows that are plain elements, not buttons.

use gpui::{
    App, BoxShadow, ElementId, Hsla, InteractiveElement, KeyDownEvent, StatefulInteractiveElement,
    Styled, Window, point, px,
};

/// Makes `element` a Tab stop with the accent ring (2px, drawn outside the box so nothing shifts)
/// while it has focus from the keyboard. `id` keys the focus handle, so it must be unique in the
/// window. The caller handles [`is_press`] in its own key listener.
pub fn keyboard_stop<E>(
    element: E,
    id: impl Into<ElementId>,
    accent: Hsla,
    window: &mut Window,
    cx: &mut App,
) -> E
where
    E: InteractiveElement + StatefulInteractiveElement + Styled,
{
    let focus = window
        .use_keyed_state(id, cx, |_, cx| cx.focus_handle().tab_stop(true))
        .read(cx)
        .clone();
    element.track_focus(&focus).focus_visible(move |style| {
        style.shadow(vec![BoxShadow {
            color: accent,
            offset: point(px(0.), px(0.)),
            blur_radius: px(0.),
            spread_radius: px(2.),
            inset: false,
        }])
    })
}

/// Enter or Space with no modifier: what presses a button.
pub fn is_press(event: &KeyDownEvent) -> bool {
    let keystroke = &event.keystroke;
    !keystroke.modifiers.modified() && matches!(keystroke.key.as_str(), "enter" | "space")
}
