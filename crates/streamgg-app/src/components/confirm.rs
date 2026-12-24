//! The confirmation dialog: a title, a sentence and two
//! buttons, Escape cancels. It opens in the window's gpui-component `Root` layer.

use std::rc::Rc;

use gpui::{App, InteractiveElement, ParentElement, SharedString, Styled, Window, px};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::{WindowExt, h_flex};

use crate::theme::CONTROL_HEIGHT;

pub struct Confirm {
    pub title: SharedString,
    /// Plain text; names and paths in it come from disk or from TipGG.
    pub body: SharedString,
    pub confirm: SharedString,
    pub cancel: SharedString,
    pub destructive: bool,
}

/// Asks first; `on_confirm` runs after the dialog closes.
pub fn open(
    window: &mut Window,
    cx: &mut App,
    spec: Confirm,
    on_confirm: impl Fn(&mut Window, &mut App) + 'static,
) {
    let on_confirm = Rc::new(on_confirm);
    let spec = Rc::new(spec);
    window.open_dialog(cx, move |dialog, _, cx| {
        let confirm = on_confirm.clone();
        let (ok, no) = (spec.confirm.clone(), spec.cancel.clone());
        let destructive = spec.destructive;
        let body = spec.body.clone();
        crate::i18n::script_fonts(dialog, cx)
            .title(spec.title.clone())
            .content(move |content, _, _| content.text_size(px(14.)).child(body.clone()))
            .footer(
                h_flex()
                    .gap(px(8.))
                    .justify_end()
                    .child(
                        Button::new("confirm-cancel")
                            .label(no)
                            .h(px(CONTROL_HEIGHT))
                            .debug_selector(|| "confirm-cancel".into())
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child({
                        let button = Button::new("confirm-ok").label(ok).h(px(CONTROL_HEIGHT));
                        let button = if destructive {
                            button.danger()
                        } else {
                            button.primary()
                        };
                        button.debug_selector(|| "confirm-ok".into()).on_click(
                            move |_, window, cx| {
                                window.close_dialog(cx);
                                confirm(window, cx);
                            },
                        )
                    }),
            )
    });
}
