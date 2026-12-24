//! A section's frame (`SettingsPage`): its title and note, "Reset to defaults", the loading and
//! error states while the settings are not there, and the reset and live confirmations.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, Entity, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use gpui_component::{Disableable, h_flex};

use super::form::Form;
use super::ui::{Confirm, alert, button, error_state, heading, loading, note};
use crate::i18n::{t, t_args};

pub struct Page {
    pub title: SharedString,
    pub note: Option<SharedString>,
    /// Shows "Reset to defaults" (with a confirmation) in the header.
    pub can_reset: bool,
    /// Controls beside the title, before "Reset to defaults" (a search field).
    pub toolbar: Option<AnyElement>,
}

impl Page {
    pub fn new(title: impl Into<SharedString>) -> Self {
        Self {
            title: title.into(),
            note: None,
            can_reset: false,
            toolbar: None,
        }
    }

    pub fn note(mut self, note: impl Into<SharedString>) -> Self {
        self.note = Some(note.into());
        self
    }

    pub fn can_reset(mut self) -> Self {
        self.can_reset = true;
        self
    }

    pub fn toolbar(mut self, toolbar: impl IntoElement) -> Self {
        self.toolbar = Some(toolbar.into_any_element());
        self
    }

    /// The section: `body` runs only once the settings are there.
    pub fn render(
        self,
        form: &Entity<Form>,
        window: &mut Window,
        cx: &mut App,
        extra: Vec<AnyElement>,
        body: impl FnOnce(&mut Window, &mut App) -> AnyElement,
    ) -> AnyElement {
        let loaded = form.read(cx).value(cx).is_some();
        let load_failed = form.read(cx).load_failed(cx);
        let body = if loaded {
            body(window, cx)
        } else if load_failed {
            div()
                .debug_selector(|| "settings-load-error".into())
                .child(error_state(
                    t(cx, "settings.loadError.title"),
                    t(cx, "settings.loadError.body"),
                    cx,
                ))
                .into_any_element()
        } else {
            div()
                .debug_selector(|| "settings-loading".into())
                .child(loading(t(cx, "settings.loading"), 6, cx))
                .into_any_element()
        };

        let reset_error = form.read(cx).reset_error.clone();
        let target = form.clone();
        let header = h_flex()
            .max_w(px(1120.))
            .flex_wrap()
            .items_center()
            .gap_x(px(16.))
            .gap_y(px(8.))
            .child(heading(self.title.clone()))
            .children(self.note.map(|text| note(text, cx)))
            .children(form.read(cx).saved.then(|| {
                div()
                    .id("saved-mark")
                    .debug_selector(|| "saved-mark".into())
                    .child(note(t(cx, "settings.saved"), cx))
            }))
            .child(
                h_flex()
                    .ml_auto()
                    .flex_wrap()
                    .justify_end()
                    .items_end()
                    .gap(px(12.))
                    .children(self.toolbar)
                    .when_some(self.can_reset.then_some(()), |this, _| {
                        this.child(
                            button("reset", t(cx, "settings.reset.button"), move |_, cx| {
                                target.update(cx, |form, cx| {
                                    form.confirm_reset = true;
                                    cx.notify();
                                });
                            })
                            .disabled(!loaded),
                        )
                    }),
            );

        // Confirmations of the section's own rows come first, then this frame's.
        let mut overlays: Vec<AnyElement> = extra;
        if form.read(cx).confirm_reset {
            let (yes, no) = (form.clone(), form.clone());
            overlays.push(
                Confirm::new(
                    "reset",
                    t_args(cx, "settings.reset.title", &[("section", &self.title)]),
                    super::store::reset_body(t(cx, "settings.reset.body"), cx),
                    t(cx, "settings.reset.confirm"),
                    t(cx, "settings.cancel"),
                    move |_, cx| {
                        yes.update(cx, |form, cx| {
                            form.reset(cx);
                        });
                    },
                    move |_, cx| {
                        no.update(cx, |form, cx| {
                            form.confirm_reset = false;
                            cx.notify();
                        });
                    },
                )
                .destructive()
                .into_any_element(),
            );
        }
        if form.read(cx).pending.is_some() {
            let (yes, no) = (form.clone(), form.clone());
            overlays.push(
                Confirm::new(
                    "live",
                    t(cx, "settings.live.title"),
                    t(cx, "settings.live.body"),
                    t(cx, "settings.live.confirm"),
                    t(cx, "settings.cancel"),
                    move |_, cx| yes.update(cx, |form, cx| form.confirm_pending(cx)),
                    move |_, cx| no.update(cx, |form, cx| form.cancel_pending(cx)),
                )
                .into_any_element(),
            );
        }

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
                    .child(header)
                    .children(reset_error.map(|message| {
                        div().mt(px(8.)).child(alert(
                            t_args(cx, "settings.reset.failed", &[("message", &message)]),
                            cx,
                        ))
                    }))
                    .child(div().mt(px(20.)).max_w(px(1120.)).child(body)),
            )
            .children(overlays)
            .into_any_element()
    }
}
