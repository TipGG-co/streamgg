//! What the Studio's docks share: the dock frame, the inline rename field of
//! their rows, icon buttons and the key tests of their row shortcuts.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Context, ElementId, Entity, InteractiveElement, IntoElement,
    KeyDownEvent, Keystroke, ParentElement, SharedString, StatefulInteractiveElement as _, Styled,
    Subscription, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::{Icon, h_flex, v_flex};

use crate::components::ErrorLine;
use crate::theme::{CONTROL_HEIGHT, Palette};

/// A studio dock: a 44 px heading row with an action slot, the last error pinned under it, then a
/// scrolling body. The error stays out of the body, where it could scroll away.
pub fn dock(
    id: &'static str,
    title: SharedString,
    action: Option<AnyElement>,
    error: Option<SharedString>,
    body: impl IntoElement,
    cx: &App,
) -> impl IntoElement {
    let p = Palette::global(cx);
    v_flex()
        .debug_selector(move || id.into())
        // As tall as the docks' row, which the user sets (`layout::dock_height`).
        .h_full()
        .min_w_0()
        .flex_1()
        .overflow_hidden()
        .border_r_1()
        .border_color(p.border)
        .child(
            h_flex()
                .h(px(CONTROL_HEIGHT))
                .flex_none()
                .justify_between()
                .pl(px(16.))
                .pr(px(8.))
                .gap(px(8.))
                .child(
                    // A long scene name in the title is cut, never the action beside it.
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(p.text_2)
                        .child(title.to_uppercase()),
                )
                .children(action.map(|action| div().flex_none().child(action))),
        )
        .children(error.map(|error| {
            div()
                .flex_none()
                .px(px(16.))
                .pb(px(8.))
                .debug_selector(move || format!("{id}-error"))
                .child(ErrorLine(error))
        }))
        .child(
            div()
                .id(id)
                .min_h_0()
                .flex_1()
                .overflow_y_scroll()
                .child(body),
        )
}

/// A square icon-only button with its name as tooltip and accessible label.
pub fn icon_button(id: impl Into<ElementId>, icon: &'static str, label: SharedString) -> Button {
    Button::new(id)
        .ghost()
        .icon(Icon::empty().path(format!("icons/{icon}.svg")))
        .tooltip(label.clone())
        .accessibility_label(label)
        .w(px(CONTROL_HEIGHT))
        .h(px(CONTROL_HEIGHT))
}

/// True for Ctrl+`key` (Cmd on macOS) without other modifiers.
pub fn command(keystroke: &Keystroke, key: &str) -> bool {
    let m = &keystroke.modifiers;
    (m.control || m.platform) && !m.alt && !m.shift && keystroke.key == key
}

/// True for a key pressed with no modifier.
pub fn plain(keystroke: &Keystroke, key: &str) -> bool {
    let m = &keystroke.modifiers;
    !(m.control || m.platform || m.alt || m.shift) && keystroke.key == key
}

pub use crate::components::reorder_step;

/// A row's name field while renaming: Enter or leaving the field saves, Escape keeps the old name.
pub struct RenameField<K> {
    pub target: K,
    pub input: Entity<InputState>,
    old: String,
    _subscription: Subscription,
}

impl<K: Copy + 'static> RenameField<K> {
    /// Starts renaming `target` from `old`; `done(view, target, new name or None to keep)` runs
    /// once, when the field is left.
    pub fn new<V: 'static>(
        target: K,
        old: &str,
        window: &mut Window,
        cx: &mut Context<V>,
        done: fn(&mut V, K, Option<String>, &mut Window, &mut Context<V>),
    ) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).default_value(old.to_string()));
        let field = input.clone();
        window.defer(cx, move |window, cx| {
            field.update(cx, |input, cx| {
                input.focus(window, cx);
                input.select_all(window, cx);
            })
        });
        let previous = old.to_string();
        let subscription = cx.subscribe_in(
            &input,
            window,
            move |view, input, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    let next = input.read(cx).value().trim().to_string();
                    let save = (!next.is_empty() && next != previous).then_some(next);
                    done(view, target, save, window, cx);
                }
            },
        );
        Self {
            target,
            input,
            old: old.to_string(),
            _subscription: subscription,
        }
    }

    /// The field, with Escape leaving it unsaved through `cancel`.
    pub fn render<V: 'static>(
        &self,
        label: SharedString,
        cx: &mut Context<V>,
        cancel: fn(&mut V, K, &mut Window, &mut Context<V>),
    ) -> impl IntoElement + use<K, V> {
        let target = self.target;
        let _ = &self.old;
        div()
            .flex_1()
            .min_w_0()
            .debug_selector(|| "rename-field".into())
            .capture_key_down(cx.listener(move |view, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    cancel(view, target, window, cx);
                }
            }))
            .child(
                Input::new(&self.input)
                    .aria_label(label)
                    .min_h(px(CONTROL_HEIGHT)),
            )
    }
}

/// A row of a dock list: 44 px, its selected state drawn as the design asks. A row that tracks a
/// focus handle shows the 2px `accent` ring while the keyboard focuses it, drawn inside the row
/// because the dock's list clips what is outside.
pub fn row(id: impl Into<ElementId>, selected: bool, cx: &App) -> gpui::Stateful<gpui::Div> {
    let p = Palette::global(cx);
    let accent = p.accent;
    h_flex()
        .id(id)
        .relative()
        .h(px(CONTROL_HEIGHT))
        .flex_none()
        .when(selected, |this| this.bg(p.surface_raised))
        .focus_visible(move |style| style.border_2().border_color(accent))
}

#[cfg(test)]
mod tests {
    use gpui::{
        Context, InteractiveElement as _, IntoElement, ParentElement, Render, Styled,
        TestAppContext, Window, div, px,
    };
    use gpui_component::button::Button;
    use gpui_component::v_flex;

    use super::dock;

    struct Probe;

    impl Render for Probe {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let action = Button::new("probe-action")
                .debug_selector(|| "probe-action".into())
                .w(px(44.))
                .h(px(44.));
            let rows = (0..20).map(|i| div().h(px(44.)).child(format!("Row {i}")));
            div().w(px(300.)).h(px(400.)).flex().child(dock(
                "probe-dock",
                "Sources in MY_VERY_LONG_SCENE_NAME_FOR_THE_BIG_STREAM_TONIGHT".into(),
                Some(action.into_any_element()),
                Some("Could not move the source.".into()),
                v_flex().children(rows),
                cx,
            ))
        }
    }

    #[gpui::test]
    fn a_long_title_keeps_the_action_and_the_error_stays_in_sight(cx: &mut TestAppContext) {
        cx.update(crate::app::init);
        let (_, cx) = cx.add_window_view(|_, _| Probe);
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        let dock = cx.debug_bounds("probe-dock").expect("the dock");
        let action = cx.debug_bounds("probe-action").expect("the action");
        assert!(action.right() <= dock.right(), "{action:?} in {dock:?}");
        // The error sits above the scrolling rows, not after the twentieth one.
        let error = cx.debug_bounds("probe-dock-error").expect("the error");
        assert!(error.bottom() <= dock.bottom(), "{error:?} in {dock:?}");
    }
}
