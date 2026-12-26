//! Settings › Advanced.

use gpui::{
    Context, Entity, IntoElement, ParentElement, Render, SharedString, Subscription, Window,
};
use gpui_component::Disableable;
use gpui_component::button::ButtonVariants;
use serde_json::json;

use super::form::Form;
use super::page::Page;
use super::rows::{help, plain, select_row, toggle_row};
use super::session::Session;
use super::ui::{Confirm, Row, button, column, columns, error_text, group};
use crate::i18n::{t, t_args};
use crate::services::settings::{self, SettingsSection};
use crate::services::{AppHandle, handle, tipgg_auth};

const SECTIONS: [SettingsSection; 7] = [
    SettingsSection::General,
    SettingsSection::Stream,
    SettingsSection::Output,
    SettingsSection::Audio,
    SettingsSection::Video,
    SettingsSection::Hotkeys,
    SettingsSection::Advanced,
];

pub struct Advanced {
    form: Entity<Form>,
    session: Entity<Session>,
    confirm_reset: bool,
    reset_error: Option<SharedString>,
    confirm_sign_out: bool,
    sign_out_error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

impl Advanced {
    pub fn new(form: Entity<Form>, session: Entity<Session>, cx: &mut Context<Self>) -> Self {
        Self {
            _subscriptions: vec![
                cx.observe(&form, |_, _, cx| cx.notify()),
                cx.observe(&session, |_, _, cx| cx.notify()),
            ],
            form,
            session,
            confirm_reset: false,
            reset_error: None,
            confirm_sign_out: false,
            sign_out_error: None,
        }
    }

    /// The destinations with a saved stream key, one account each; TipGG counts as one when signed in.
    fn accounts(&self, cx: &gpui::App) -> (Vec<u32>, bool) {
        let keyed = self
            .form
            .read(cx)
            .store()
            .read(cx)
            .destinations
            .iter()
            .flatten()
            .filter(|destination| destination.has_key || destination.has_vertical_key)
            .map(|destination| destination.id)
            .collect();
        (keyed, self.session.read(cx).signed_in())
    }

    /// Resets every section; the first failure stops there and is shown.
    fn reset_all(&mut self, cx: &mut Context<Self>) {
        self.confirm_reset = false;
        self.reset_error = None;
        let Some(app) = AppHandle::try_global(cx).cloned() else {
            return;
        };
        let store = self.form.read(cx).store().clone();
        for section in SECTIONS {
            match settings::reset(&app, section) {
                Ok(saved) => store.update(cx, |store, cx| store.apply(saved, cx)),
                Err(error) => {
                    self.reset_error = Some(error_text(cx, &error));
                    break;
                }
            }
        }
        cx.notify();
    }

    /// Every account is attempted even after one fails, so a stuck entry never leaves the others
    /// signed in; the first failure is shown.
    fn sign_out_all(&mut self, cx: &mut Context<Self>) {
        self.confirm_sign_out = false;
        self.sign_out_error = None;
        let Some(app) = AppHandle::try_global(cx).cloned() else {
            return;
        };
        let (keyed, tipgg) = self.accounts(cx);
        let mut failure = None;
        for id in keyed {
            for cleared in [
                settings::clear_stream_key(&app, id),
                settings::clear_vertical_key(&app, id),
            ] {
                if let Err(error) = cleared {
                    failure.get_or_insert(error);
                }
            }
        }
        self.sign_out_error = failure.map(|error| error_text(cx, &error));
        if tipgg {
            let signing_out = handle::spawn({
                let app = app.clone();
                async move { tipgg_auth::sign_out(&app).await }
            });
            cx.spawn(async move |this, cx| {
                let result = signing_out.await;
                this.update(cx, |this, cx| {
                    if let Ok(Err(error)) = result
                        && this.sign_out_error.is_none()
                    {
                        this.sign_out_error = Some(error_text(cx, &error));
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }
        cx.notify();
    }
}

impl Render for Advanced {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let form = self.form.clone();
        let (keyed, tipgg) = self.accounts(cx);
        let accounts = keyed.len() + usize::from(tipgg);
        let this = cx.entity();
        let mut overlays = Vec::new();
        if self.confirm_reset {
            let (yes, no) = (this.clone(), this.clone());
            overlays.push(
                Confirm::new(
                    "reset-all",
                    t(cx, "settings.advanced.reset.all.confirmTitle"),
                    super::store::reset_body(t(cx, "settings.advanced.reset.all.confirmBody"), cx),
                    t(cx, "settings.advanced.reset.all.action"),
                    t(cx, "settings.cancel"),
                    move |_, cx| yes.update(cx, |this, cx| this.reset_all(cx)),
                    move |_, cx| {
                        no.update(cx, |this, cx| {
                            this.confirm_reset = false;
                            cx.notify();
                        })
                    },
                )
                .destructive()
                .into_any_element(),
            );
        }
        if self.confirm_sign_out {
            let (yes, no) = (this.clone(), this.clone());
            overlays.push(
                Confirm::new(
                    "sign-out",
                    t_args(
                        cx,
                        "settings.advanced.reset.signOut.confirmTitle",
                        &[("count", &accounts)],
                    ),
                    t(cx, "settings.advanced.reset.signOut.confirmBody"),
                    t(cx, "settings.advanced.reset.signOut.action"),
                    t(cx, "settings.cancel"),
                    move |_, cx| yes.update(cx, |this, cx| this.sign_out_all(cx)),
                    move |_, cx| {
                        no.update(cx, |this, cx| {
                            this.confirm_sign_out = false;
                            cx.notify();
                        })
                    },
                )
                .destructive()
                .into_any_element(),
            );
        }
        let (reset_error, sign_out_error) = (self.reset_error.clone(), self.sign_out_error.clone());
        Page::new(t(cx, "settings.advanced.title"))
            .note(t(cx, "settings.advanced.note"))
            .render(&self.form, window, cx, overlays, move |_, cx| {
                let a = |cx: &gpui::App, key: &str| t(cx, &format!("settings.advanced.{key}"));
                let priority = vec![
                    (
                        json!("aboveNormal"),
                        a(cx, "performance.priority.aboveNormal"),
                    ),
                    (json!("normal"), a(cx, "performance.priority.normal")),
                    (json!("high"), a(cx, "performance.priority.high")),
                ];
                let formats = vec![
                    (json!("nv12"), "NV12 · 8-bit".into()),
                    (json!("p010"), "P010 · 10-bit".into()),
                    (json!("i444"), "I444".into()),
                ];
                let spaces = vec![
                    (json!("rec709"), "Rec. 709".into()),
                    (json!("srgb"), "sRGB".into()),
                    (json!("rec2100"), "Rec. 2100 (HDR)".into()),
                ];
                let ranges = vec![
                    (json!("limited"), a(cx, "color.range.limited")),
                    (json!("full"), a(cx, "color.range.full")),
                ];
                let network = vec![
                    (json!("default"), a(cx, "network.default")),
                    (json!("ethernet"), a(cx, "network.ethernet")),
                    (json!("wifi"), a(cx, "network.wifi")),
                ];
                let (reset, sign_out) = (this.clone(), this.clone());
                columns()
                    .child(
                        column()
                            .child(
                                group(a(cx, "performance.title"), false, cx)
                                    .child(select_row(
                                        &form,
                                        "processPriority",
                                        a(cx, "performance.priority.label"),
                                        help(a(cx, "performance.priority.help")),
                                        priority,
                                        &plain,
                                        false,
                                        true,
                                        cx,
                                    ))
                                    .child(toggle_row(
                                        &form,
                                        "widgetHardwareAcceleration",
                                        a(cx, "performance.widgetAcceleration.label"),
                                        help(a(cx, "performance.widgetAcceleration.help")),
                                        false,
                                        cx,
                                    ))
                                    .child(toggle_row(
                                        &form,
                                        "pauseOffAirWidgets",
                                        a(cx, "performance.pauseWidgets"),
                                        None,
                                        false,
                                        cx,
                                    )),
                            )
                            .child(
                                group(a(cx, "color.title"), false, cx)
                                    .child(select_row(
                                        &form,
                                        "colorFormat",
                                        a(cx, "color.format"),
                                        None,
                                        formats,
                                        &plain,
                                        false,
                                        false,
                                        cx,
                                    ))
                                    .child(select_row(
                                        &form,
                                        "colorSpace",
                                        a(cx, "color.space"),
                                        None,
                                        spaces,
                                        &plain,
                                        false,
                                        false,
                                        cx,
                                    ))
                                    .child(select_row(
                                        &form,
                                        "colorRange",
                                        a(cx, "color.range.label"),
                                        None,
                                        ranges,
                                        &plain,
                                        false,
                                        false,
                                        cx,
                                    )),
                            )
                            .child(group(a(cx, "network.title"), false, cx).child(select_row(
                                &form,
                                "network",
                                a(cx, "network.label"),
                                None,
                                network,
                                &plain,
                                false,
                                true,
                                cx,
                            ))),
                    )
                    .child(
                        column()
                            .child(
                                group(a(cx, "diagnostics.title"), false, cx).child(toggle_row(
                                    &form,
                                    "showStats",
                                    a(cx, "diagnostics.stats.label"),
                                    help(a(cx, "diagnostics.stats.help")),
                                    false,
                                    cx,
                                )),
                            )
                            .child(
                                group(a(cx, "reset.title"), false, cx)
                                    .child(
                                        Row::new("reset-all", a(cx, "reset.all.label"))
                                            .help(help(a(cx, "reset.all.help")))
                                            .error(reset_error)
                                            .fit()
                                            .control(
                                                button(
                                                    "reset-all-action",
                                                    a(cx, "reset.all.action"),
                                                    move |_, cx| {
                                                        reset.update(cx, |this, cx| {
                                                            this.confirm_reset = true;
                                                            cx.notify();
                                                        })
                                                    },
                                                )
                                                .danger(),
                                            ),
                                    )
                                    .child(
                                        Row::new("sign-out-all", a(cx, "reset.signOut.label"))
                                            .help(help(if accounts == 0 {
                                                a(cx, "reset.signOut.none")
                                            } else {
                                                a(cx, "reset.signOut.help")
                                            }))
                                            .error(sign_out_error)
                                            .fit()
                                            .control(
                                                button(
                                                    "sign-out-action",
                                                    a(cx, "reset.signOut.action"),
                                                    move |_, cx| {
                                                        sign_out.update(cx, |this, cx| {
                                                            this.confirm_sign_out = true;
                                                            cx.notify();
                                                        })
                                                    },
                                                )
                                                .danger()
                                                .disabled(accounts == 0),
                                            ),
                                    ),
                            ),
                    )
                    .into_any_element()
            })
    }
}
