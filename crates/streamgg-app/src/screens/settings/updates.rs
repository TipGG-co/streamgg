//! "Updates" in Settings › General: version, check, status and install. Never installs while
//! live. The updater is `services::updater`.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, Context, Entity, InteractiveElement, IntoElement, ParentElement, Render,
    SharedString, StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};
use gpui_component::button::ButtonVariants;
use gpui_component::{Disableable, h_flex, v_flex};
use serde_json::{Value, json};

use super::form::Form;
use super::rows::{help, plain, select_row};
use super::store::is_live;
use super::ui::{Confirm, Row, button, error_text};
use crate::i18n::{t, t_args};
use crate::services::error::ServiceError;
use crate::services::updater::{self, Channel, UpdateError, UpdateStatus, Updater};
use crate::theme::Palette;

pub struct UpdatesRows {
    form: Entity<Form>,
    updates: Entity<Updater>,
    confirming: bool,
    error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

impl UpdatesRows {
    pub fn new(form: &Entity<Form>, cx: &mut Context<Self>) -> Self {
        let updates = Updater::global(cx);
        Self {
            form: form.clone(),
            confirming: false,
            error: None,
            _subscriptions: vec![
                cx.observe(&updates, |_, _, cx| cx.notify()),
                cx.observe(form, |_, _, cx| cx.notify()),
            ],
            updates,
        }
    }

    fn status(&self, cx: &App) -> UpdateStatus {
        self.updates.read(cx).status().clone()
    }

    fn check(&mut self, cx: &mut Context<Self>) {
        let channel = match self.form.read(cx).get("updateChannel", cx) {
            Some(Value::String(channel)) if channel == "beta" => Channel::Beta,
            _ => Channel::Stable,
        };
        self.answer(updater::check(channel, cx), cx);
    }

    fn install(&mut self, cx: &mut Context<Self>) {
        self.confirming = false;
        self.answer(updater::install(cx), cx);
    }

    fn answer(&mut self, result: Result<(), UpdateError>, cx: &mut Context<Self>) {
        self.error = result.err().map(|refused| {
            let error = match refused {
                UpdateError::BlockedWhileLive => ServiceError::UpdateBlockedWhileLive,
                other => ServiceError::internal(other.to_string()),
            };
            error_text(cx, &error)
        });
        cx.notify();
    }

    /// The install confirmation, drawn over the whole section.
    pub fn overlay(this: &Entity<Self>, cx: &App) -> Option<AnyElement> {
        let rows = this.read(cx);
        let version = match rows.status(cx) {
            UpdateStatus::Available { version, .. } | UpdateStatus::ReadyToRestart { version } => {
                version
            }
            _ => return None,
        };
        rows.confirming.then(|| {
            let (yes, no) = (this.clone(), this.clone());
            Confirm::new(
                "update",
                t(cx, "settings.general.updates.confirm.title"),
                t_args(
                    cx,
                    "settings.general.updates.confirm.body",
                    &[("version", &version)],
                ),
                t(cx, "settings.general.updates.install"),
                t(cx, "settings.cancel"),
                move |_, cx| yes.update(cx, |rows, cx| rows.install(cx)),
                move |_, cx| {
                    no.update(cx, |rows, cx| {
                        rows.confirming = false;
                        cx.notify();
                    })
                },
            )
            .into_any_element()
        })
    }
}

fn status_text(status: &UpdateStatus, cx: &App) -> Option<SharedString> {
    let general = |key: &str| t(cx, &format!("settings.general.updates.{key}"));
    match status {
        UpdateStatus::NotConfigured | UpdateStatus::Idle => None,
        UpdateStatus::Checking => Some(general("checking")),
        UpdateStatus::UpToDate => Some(general("upToDate")),
        UpdateStatus::Available { version, .. } => Some(t_args(
            cx,
            "settings.general.updates.available",
            &[("version", version)],
        )),
        UpdateStatus::Downloading { version, .. } => Some(t_args(
            cx,
            "settings.general.updates.downloading",
            &[("version", version)],
        )),
        UpdateStatus::ReadyToRestart { version } => Some(t_args(
            cx,
            "settings.general.updates.ready",
            &[("version", version)],
        )),
        UpdateStatus::Installing { version } => Some(t_args(
            cx,
            "settings.general.updates.installing",
            &[("version", version)],
        )),
        UpdateStatus::Failed { reason } => Some(general(&format!("failed.{}", reason.key()))),
    }
}

impl Render for UpdatesRows {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let status = self.status(cx);
        let live = is_live(cx);
        let not_configured = status == UpdateStatus::NotConfigured;
        let installable = matches!(
            status,
            UpdateStatus::Available { .. } | UpdateStatus::ReadyToRestart { .. }
        );
        let can_check = matches!(
            status,
            UpdateStatus::Idle
                | UpdateStatus::UpToDate
                | UpdateStatus::Available { .. }
                | UpdateStatus::Failed { .. }
        );

        let mut lines = v_flex().child(div().text_color(p.text_2).child(t_args(
            cx,
            "settings.general.updates.version",
            &[("version", &updater::VERSION)],
        )));
        let mut text = status_text(&status, cx).map(|text| text.to_string());
        if installable && live {
            let blocked = t(cx, "settings.general.updates.blockedWhileLive");
            text = Some(format!("{} {blocked}", text.unwrap_or_default()));
        }
        lines = lines
            .children(text.map(|text| div().debug_selector(|| "update-status".into()).child(text)));
        if let UpdateStatus::Downloading {
            percent: Some(percent),
            ..
        } = &status
        {
            let fill = f32::from(*percent).clamp(0., 100.) / 100.;
            lines = lines.child(
                div()
                    .h(px(6.))
                    .w_full()
                    .bg(p.surface_raised)
                    .child(div().h_full().w(gpui::relative(fill)).bg(p.accent)),
            );
        }
        if let UpdateStatus::Available {
            notes: Some(notes), ..
        } = &status
        {
            // Remote text from the update manifest: shown as text, never as markup.
            lines = lines.child(
                div()
                    .id("update-notes")
                    .debug_selector(|| "update-notes".into())
                    .mt(px(4.))
                    .max_h(px(128.))
                    .overflow_y_scroll()
                    .child(notes.clone()),
            );
        }

        let this = cx.entity();
        let (check, install) = (this.clone(), this.clone());
        let buttons = h_flex()
            .flex_wrap()
            .justify_end()
            .gap(px(8.))
            .when(installable, |row| {
                row.child(
                    button(
                        "update-install",
                        t(cx, "settings.general.updates.install"),
                        move |_, cx| {
                            install.update(cx, |rows, cx| {
                                rows.confirming = true;
                                cx.notify();
                            })
                        },
                    )
                    .primary()
                    .disabled(live),
                )
            })
            .child(
                button(
                    "update-check",
                    t(cx, "settings.general.updates.check"),
                    move |_, cx| check.update(cx, |rows, cx| rows.check(cx)),
                )
                .disabled(!can_check),
            );

        let channel = select_row(
            &self.form,
            "updateChannel",
            t(cx, "settings.general.updates.channel.label"),
            help(t(cx, "settings.general.updates.channel.help")),
            vec![
                (
                    json!("stable"),
                    t(cx, "settings.general.updates.channel.stable"),
                ),
                (
                    json!("beta"),
                    t(cx, "settings.general.updates.channel.beta"),
                ),
            ],
            &plain,
            false,
            not_configured,
            cx,
        );
        v_flex()
            .child(
                Row::new("updates", t(cx, "settings.general.updates.label"))
                    .help(Some(lines))
                    .unavailable(not_configured)
                    .error(self.error.clone())
                    .fit()
                    .control(buttons),
            )
            .child(channel)
    }
}
