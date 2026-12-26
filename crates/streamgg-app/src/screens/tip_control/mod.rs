//! Tip control: the tips of this session and what to do with them.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyView, App, AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement,
    Render, StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};
use gpui_component::{h_flex, v_flex};

use crate::app::{Chrome, HeaderSlots};
use crate::components::format::{format_money, format_time, parse_rfc3339_millis};
use crate::components::screen_title;
use crate::components::states::{empty, loading};
use crate::components::tipgg::{
    SessionState, SignInPrompt, TipggSession, alert_button, alert_status, offline_notice,
};
use crate::i18n::{t, t_args};
use crate::services::tipgg_alerts::AlertAction;
use crate::services::tipgg_realtime::{ConnectionState, RECENT_TIPS, TipConfirmed};
use crate::theme::Palette;

/// The screen's pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Control,
}

impl Page {
    pub const ALL: [Self; 1] = [Self::Control];

    /// The route's path, for deep links and the app menu.
    pub fn path(self) -> &'static str {
        match self {
            Self::Control => "/tip-control",
        }
    }

    /// The app frame around the page.
    pub fn chrome(self) -> Chrome {
        match self {
            Self::Control => Chrome::Plain { back: false },
        }
    }
}

/// The currencies of `tips` with their total and count; the one with the most tips leads.
pub fn totals(tips: &[TipConfirmed]) -> Vec<(String, i64, u32)> {
    let mut sums: Vec<(String, i64, u32)> = Vec::new();
    for tip in tips {
        match sums
            .iter_mut()
            .find(|(currency, ..)| *currency == tip.amount.currency)
        {
            Some(sum) => {
                sum.1 += tip.amount.amount;
                sum.2 += 1;
            }
            None => sums.push((tip.amount.currency.clone(), tip.amount.amount, 1)),
        }
    }
    sums.sort_by_key(|sum| std::cmp::Reverse(sum.2));
    sums
}

/// Tip control: the confirmed tips StreamGG received this session, newest first, and the
/// controls that replay, skip and pause the alerts on every overlay. Supporter names and messages are untrusted text.
pub struct TipControlScreen {
    session: Entity<TipggSession>,
    prompt: Entity<SignInPrompt>,
    /// The newest tip when the screen opened: tips already here are not announced, only newer ones.
    opened_with: Option<String>,
    _subscription: Subscription,
}

/// The screen's view.
pub fn view(_header: &Entity<HeaderSlots>, _window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| {
        let session = TipggSession::global(cx);
        TipControlScreen {
            opened_with: session.read(cx).tips.first().map(|tip| tip.id.clone()),
            prompt: cx.new(|cx| {
                SignInPrompt::new(
                    t(cx, "tipControl.control.signedOutTitle"),
                    t(cx, "tipControl.control.signedOutBody"),
                    cx,
                )
            }),
            _subscription: cx.observe(&session, |_, _, cx| cx.notify()),
            session,
        }
    })
    .into()
}

impl TipControlScreen {
    fn tips(&self, p: Palette, cx: &mut Context<Self>) -> gpui::AnyElement {
        let session = self.session.read(cx);
        let online = session.connection == ConnectionState::Online;
        let tips = session.tips.clone();
        let newest = tips
            .first()
            .filter(|tip| Some(&tip.id) != self.opened_with.as_ref());
        let anonymous = t(cx, "tipControl.control.list.anonymous");
        let totals = totals(&tips);
        let announce = newest.map(|tip| {
            t_args(
                cx,
                "tipControl.control.list.announce",
                &[
                    (
                        "name",
                        &if tip.display_name.is_empty() {
                            anonymous.to_string()
                        } else {
                            tip.display_name.clone()
                        },
                    ),
                    (
                        "amount",
                        &format_money(tip.amount.amount, &tip.amount.currency),
                    ),
                ],
            )
        });
        let lead = totals.first().cloned();
        let totals_panel = v_flex()
            .id("tip-totals")
            .debug_selector(|| "tip-totals".into())
            .border_1()
            .border_color(p.accent_border)
            .bg(p.surface)
            .child(
                v_flex()
                    .gap(px(4.))
                    .p(px(16.))
                    .bg(p.accent_tint)
                    .child(div().text_size(px(12.)).child(format!(
                        "{} · TipGG",
                        t(cx, "tipControl.control.totals.title")
                    )))
                    .child(match &lead {
                        Some((currency, amount, count)) => v_flex()
                            .child(
                                div()
                                    .id("tip-lead")
                                    .debug_selector(|| "tip-lead".into())
                                    .text_size(px(28.))
                                    .child(format_money(*amount, currency)),
                            )
                            .child(div().text_color(p.text_2).child(format!(
                                "{currency} · {}",
                                t_args(cx, "tipControl.control.totals.count", &[("count", count)])
                            )))
                            .into_any_element(),
                        None => div()
                            .child(t(cx, "tipControl.control.totals.none"))
                            .into_any_element(),
                    })
                    .when(tips.len() >= RECENT_TIPS, |this| {
                        this.child(div().text_size(px(12.)).text_color(p.text_2).child(t_args(
                            cx,
                            "tipControl.control.totals.capped",
                            &[("max", &RECENT_TIPS)],
                        )))
                    }),
            )
            .children(totals.iter().skip(1).map(|(currency, amount, count)| {
                h_flex()
                    .justify_between()
                    .p(px(12.))
                    .border_t_1()
                    .border_color(p.border)
                    .child(format!(
                        "{currency} · {}",
                        t_args(cx, "tipControl.control.totals.count", &[("count", count)])
                    ))
                    .child(format_money(*amount, currency))
            }))
            .child(
                h_flex()
                    .p(px(12.))
                    .child(alert_button("pause", AlertAction::Pause, cx)),
            );
        let list = v_flex()
            .id("tip-list")
            .debug_selector(|| "tip-list".into())
            .flex_1()
            .border_1()
            .border_color(p.border)
            .bg(p.surface)
            .child(
                h_flex()
                    .justify_between()
                    .p(px(16.))
                    .border_b_1()
                    .border_color(p.border)
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(t(cx, "tipControl.control.list.title")),
                    )
                    .child(div().text_color(p.text_2).child(t_args(
                        cx,
                        "tipControl.control.totals.count",
                        &[("count", &tips.len())],
                    ))),
            )
            .child(if tips.is_empty() {
                empty(
                    cx,
                    t(cx, "tipControl.control.list.emptyTitle"),
                    t(
                        cx,
                        if online {
                            "tipControl.control.list.emptyOnline"
                        } else {
                            "tipControl.control.list.emptyOffline"
                        },
                    ),
                    None,
                )
                .into_any_element()
            } else {
                v_flex()
                    .children(tips.iter().enumerate().map(|(index, tip)| {
                        let time = parse_rfc3339_millis(&tip.occurred_at).map(format_time);
                        h_flex()
                            .id(("tip", index))
                            .debug_selector(move || format!("tip-{index}"))
                            .gap(px(12.))
                            .p(px(12.))
                            .border_b_1()
                            .border_color(p.border)
                            .child(
                                div()
                                    .w(px(24.))
                                    .text_color(p.text_2)
                                    .child((index + 1).to_string()),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    // Supporter text is untrusted: plain strings only.
                                    .child(
                                        div()
                                            .truncate()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .child(if tip.display_name.is_empty() {
                                                anonymous.to_string()
                                            } else {
                                                tip.display_name.clone()
                                            }),
                                    )
                                    .when(!tip.message.is_empty(), |this| {
                                        this.child(
                                            div()
                                                .line_clamp(2)
                                                .text_color(p.text_2)
                                                .child(tip.message.clone()),
                                        )
                                    }),
                            )
                            .child(
                                v_flex()
                                    .items_end()
                                    .child(format_money(tip.amount.amount, &tip.amount.currency))
                                    .children(time.map(|time| {
                                        div().text_size(px(12.)).text_color(p.text_2).child(time)
                                    })),
                            )
                    }))
                    .into_any_element()
            })
            .child(
                h_flex()
                    .gap(px(8.))
                    .p(px(12.))
                    .child(alert_button("replay", AlertAction::ReplayLast, cx))
                    .child(alert_button("skip", AlertAction::Skip, cx)),
            )
            .children(alert_status(cx).map(|status| div().px(px(12.)).pb(px(12.)).child(status)));
        let media = v_flex()
            .w(px(320.))
            .border_1()
            .border_color(p.border)
            .bg(p.surface)
            .child(
                div()
                    .p(px(16.))
                    .border_b_1()
                    .border_color(p.border)
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(t(cx, "tipControl.control.media.title")),
            )
            .child(h_flex().p(px(16.)).child(alert_button(
                "skip-video",
                AlertAction::SkipMedia,
                cx,
            )));
        v_flex()
            .gap(px(16.))
            .child(
                div()
                    .id("tip-announce")
                    .debug_selector(|| "tip-announce".into())
                    .text_size(px(12.))
                    .children(announce),
            )
            .child(totals_panel)
            .child(h_flex().gap(px(16.)).items_start().child(list).child(media))
            .into_any_element()
    }
}

impl Render for TipControlScreen {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let state = self.session.read(cx).state();
        let body = match state {
            SessionState::Loading => loading(cx, t(cx, "common.loading")).into_any_element(),
            SessionState::SignedIn => {
                let notice = offline_notice(self.session.read(cx), cx);
                v_flex()
                    .gap(px(16.))
                    .children(notice)
                    .child(self.tips(p, cx))
                    .into_any_element()
            }
            _ => self.prompt.clone().into_any_element(),
        };
        v_flex()
            .id("screen-tip_control")
            .debug_selector(|| "screen-tip_control".into())
            .size_full()
            .overflow_y_scroll()
            .p(px(24.))
            .gap(px(16.))
            .child(screen_title(t(cx, "tipControl.control.title")))
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Modifiers, TestAppContext, VisualTestContext};

    use super::{Page, totals};
    use crate::app::Route;
    use crate::components::testing::{start, window};
    use crate::components::tipgg::TipggSession;
    use crate::services::tipgg_auth::{AccountStatus, TipggAccount};
    use crate::services::tipgg_realtime::{ConnectionState, Money, TipConfirmed};

    fn tip(id: &str, name: &str, amount: i64, currency: &str) -> TipConfirmed {
        TipConfirmed {
            id: id.into(),
            occurred_at: "2026-12-11T10:05:00Z".into(),
            display_name: name.into(),
            amount: Money {
                amount,
                currency: currency.into(),
            },
            message: "<b>GG</b>".into(),
        }
    }

    fn account(status: AccountStatus) -> TipggAccount {
        TipggAccount {
            status,
            handle: Some("raka".into()),
            display_name: None,
            page_url: None,
            page_published: false,
            pairing: None,
            sign_in_failure: None,
            offline: false,
        }
    }

    fn sign_in(cx: &mut VisualTestContext, status: AccountStatus, connection: ConnectionState) {
        let session = cx.update(|_, cx| TipggSession::global(cx));
        session.update(cx, |session, cx| {
            session.account = Some(account(status));
            session.connection = connection;
            cx.notify();
        });
        cx.run_until_parked();
    }

    #[test]
    fn the_currency_with_the_most_tips_leads_the_totals() {
        let tips = [
            tip("1", "A", 100, "USD"),
            tip("2", "B", 50_000, "IDR"),
            tip("3", "C", 20_000, "IDR"),
        ];
        assert_eq!(
            totals(&tips),
            [("IDR".to_string(), 70_000, 2), ("USD".to_string(), 100, 1)]
        );
        assert!(totals(&[]).is_empty());
    }

    #[gpui::test]
    fn asks_to_sign_in_while_nobody_is(cx: &mut TestAppContext) {
        let dir = start(cx, "tips-signed-out");
        let (_shell, cx) = window(cx, Route::TipControl(Page::Control));
        assert!(
            cx.debug_bounds("signin-prompt").is_some(),
            "the sign-in prompt stands in for the tips"
        );
        assert!(cx.debug_bounds("tip-totals").is_none());
        assert!(cx.debug_bounds("tipgg-sign-in").is_some());
        sign_in(cx, AccountStatus::SignedOut, ConnectionState::SignedOut);
        assert!(cx.debug_bounds("signin-prompt").is_some());
        let back = cx.debug_bounds("back-to-studio").unwrap();
        cx.simulate_click(back.center(), Modifiers::none());
        assert_eq!(
            cx.read(|cx| crate::app::Router::global(cx).read(cx).main_route()),
            Route::HOME
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn lists_the_tips_newest_first_with_the_controls_and_announces_a_new_one(
        cx: &mut TestAppContext,
    ) {
        let dir = start(cx, "tips-list");
        let (_shell, cx) = window(cx, Route::TipControl(Page::Control));
        sign_in(cx, AccountStatus::SignedIn, ConnectionState::Online);
        assert!(cx.debug_bounds("tip-totals").is_some());
        assert!(cx.debug_bounds("empty-state").is_some(), "no tips yet");
        assert!(cx.debug_bounds("tip-lead").is_none());
        assert!(
            cx.debug_bounds("tipgg-offline").is_none(),
            "connected: nothing to apologise for"
        );
        assert!(
            cx.debug_bounds("pause").is_some()
                && cx.debug_bounds("replay").is_some()
                && cx.debug_bounds("skip-video").is_some()
        );

        let session = cx.update(|_, cx| TipggSession::global(cx));
        session.update(cx, |session, cx| {
            session.tips = vec![
                tip("2", "<img src=x>", 20_000, "IDR"),
                tip("1", "", 50_000, "IDR"),
            ];
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("tip-lead").is_some());
        assert!(cx.debug_bounds("tip-0").is_some() && cx.debug_bounds("tip-1").is_some());
        assert!(cx.debug_bounds("tip-announce").is_some());

        // The connection drops: streaming goes on, and the screen says so.
        sign_in(cx, AccountStatus::SignedIn, ConnectionState::Offline);
        assert!(cx.debug_bounds("tipgg-offline").is_some());
        let _ = std::fs::remove_dir_all(dir);
    }
    /// A click goes through the service (no TipGG account behind it here, so it fails), and the
    /// screen says so; a pause turns the button into "Resume alerts".
    #[gpui::test]
    fn an_alert_control_runs_and_the_screen_says_how_it_went(cx: &mut TestAppContext) {
        use crate::services::handle::{AppHandle, copies, settle};
        use crate::services::tipgg_alerts::{self, AlertFailure, TipggAlerts};

        // The action answers from the services' thread, which gpui's test scheduler refuses otherwise.
        cx.executor().allow_parking();
        let dir = start(cx, "tips-controls");
        let app = cx.read(|cx| AppHandle::global(cx).clone());
        app.manage(TipggAlerts::default());
        let (_shell, cx) = window(cx, Route::TipControl(Page::Control));
        sign_in(cx, AccountStatus::SignedIn, ConnectionState::Online);
        assert!(cx.debug_bounds("alert-failure").is_none());

        let baseline = copies(&app);
        let skip = cx.debug_bounds("skip").unwrap();
        cx.simulate_click(skip.center(), Modifiers::none());
        settle(&app, baseline);
        cx.run_until_parked();
        let session = cx.update(|_, cx| TipggSession::global(cx));
        let alerts = cx.read(|cx| session.read(cx).alerts);
        assert_eq!(alerts.failure, Some(AlertFailure::Other));
        assert!(!alerts.pending, "the buttons work again");
        assert!(cx.debug_bounds("alert-failure").is_some());

        tipgg_alerts::signed_out(&app);
        tipgg_alerts::relayed(&app, true);
        cx.run_until_parked();
        assert!(cx.debug_bounds("alert-failure").is_none());
        assert!(cx.debug_bounds("alerts-paused").is_some());
        let _ = std::fs::remove_dir_all(dir);
    }
}
