//! Stream recap (SGG-STUDIO-005). It shows only what the app knows: how long the
//! stream ran as this session saw it, and the tips TipGG confirmed in that time. Supporter names
//! and messages are untrusted text and are only ever put into elements as plain strings.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, Context, Entity, InteractiveElement, IntoElement, ParentElement, Render,
    SharedString, StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::{h_flex, v_flex};

use super::session::{Session, Span, is_running};
use crate::app::{Route, navigate};
use crate::components::format::{format_clock, format_money, parse_rfc3339_millis};
use crate::components::states::empty;
use crate::components::tipgg::TipggSession;
use crate::i18n::{t, t_args};
use crate::screens::{clips, go_live, studio};
use crate::services::tipgg_realtime::TipConfirmed;
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, Palette};

const BUCKET_MS: i64 = 10 * 60 * 1000;

/// What a stream earned, from the tips that arrived while it ran.
#[derive(Debug, PartialEq)]
pub struct Recap<'a> {
    /// The tips of the stream, in the order they were given.
    pub during: Vec<&'a TipConfirmed>,
    /// The currency with the most tips leads: its code, total and count.
    pub lead: Option<(String, i64, u32)>,
    /// The other currencies, by count.
    pub others: Vec<(String, i64)>,
    /// Lead-currency tips per ten minutes of the stream.
    pub buckets: Vec<i64>,
    /// The three best supporters in the lead currency.
    pub top: Vec<(String, i64)>,
}

/// Sorts `tips` into the recap of a stream that ran from `started` to `ended` (Unix milliseconds;
/// `None` is still running). A tip with a time that does not parse is not part of any stream.
pub fn compute(tips: &[TipConfirmed], started: i64, ended: Option<i64>) -> Recap<'_> {
    let at = |tip: &TipConfirmed| parse_rfc3339_millis(&tip.occurred_at);
    let during: Vec<&TipConfirmed> = tips
        .iter()
        .filter(|tip| {
            at(tip).is_some_and(|time| time >= started && time <= ended.unwrap_or(i64::MAX))
        })
        .collect();
    let mut totals: Vec<(String, i64, u32)> = Vec::new();
    for tip in &during {
        match totals
            .iter_mut()
            .find(|(currency, ..)| *currency == tip.amount.currency)
        {
            Some(sum) => {
                sum.1 += tip.amount.amount;
                sum.2 += 1;
            }
            None => totals.push((tip.amount.currency.clone(), tip.amount.amount, 1)),
        }
    }
    totals.sort_by_key(|total| std::cmp::Reverse(total.2));
    let lead = totals.first().cloned();
    let others = totals
        .iter()
        .skip(1)
        .map(|(c, a, _)| (c.clone(), *a))
        .collect();
    let span = (ended.unwrap_or(started) - started).max(1);
    let mut buckets = vec![0; ((span + BUCKET_MS - 1) / BUCKET_MS).max(1) as usize];
    let mut supporters: Vec<(String, i64)> = Vec::new();
    for tip in &during {
        if lead
            .as_ref()
            .is_none_or(|(currency, ..)| *currency != tip.amount.currency)
        {
            continue;
        }
        let index =
            (((at(tip).unwrap_or(started) - started) / BUCKET_MS) as usize).min(buckets.len() - 1);
        buckets[index] += tip.amount.amount;
        match supporters
            .iter_mut()
            .find(|(name, _)| *name == tip.display_name)
        {
            Some(sum) => sum.1 += tip.amount.amount,
            None => supporters.push((tip.display_name.clone(), tip.amount.amount)),
        }
    }
    supporters.sort_by_key(|supporter| std::cmp::Reverse(supporter.1));
    supporters.truncate(3);
    Recap {
        during,
        lead,
        others,
        buckets,
        top: supporters,
    }
}

pub struct RecapView {
    session: Entity<Session>,
    tips: Entity<TipggSession>,
    _subscriptions: Vec<Subscription>,
}

impl RecapView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let session = Session::global(cx);
        let tips = TipggSession::global(cx);
        let outputs = EngineState::global(cx).outputs.clone();
        Self {
            _subscriptions: vec![
                cx.observe(&session, |_, _, cx| cx.notify()),
                cx.observe(&tips, |_, _, cx| cx.notify()),
                cx.observe(&outputs, |_, _, cx| cx.notify()),
            ],
            session,
            tips,
        }
    }
}

fn panel(cx: &App, title: SharedString) -> gpui::Div {
    let p = Palette::global(cx);
    v_flex()
        .border_1()
        .border_color(p.border)
        .bg(p.surface)
        .child(
            div()
                .p(px(16.))
                .border_b_1()
                .border_color(p.border)
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child(title),
        )
}

fn link(id: &'static str, label: SharedString, to: Route, primary: bool) -> impl IntoElement {
    let button = Button::new(id).label(label).h(px(CONTROL_HEIGHT));
    let button = if primary { button.primary() } else { button };
    button
        .debug_selector(move || id.to_string())
        .on_click(move |_, _, cx| navigate(to, cx))
}

impl Render for RecapView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let running = is_running(EngineState::global(cx).outputs.read(cx).outputs.stream);
        let stream: Span = self.session.read(cx).stream;
        let (Some(started), false) = (stream.started_ms, running) else {
            let (title, body, label, id, to, primary) = if running {
                (
                    "goLive.recap.stillLiveTitle",
                    "goLive.recap.stillLiveBody",
                    "goLive.recap.openLive",
                    "open-live",
                    Route::Studio(studio::Page::Live),
                    false,
                )
            } else {
                (
                    "goLive.recap.noneTitle",
                    "goLive.recap.noneBody",
                    "goLive.recap.goLive",
                    "recap-go-live",
                    Route::GoLive(go_live::Page::Setup),
                    true,
                )
            };
            return div()
                .id("recap-empty")
                .debug_selector(|| "recap-empty".into())
                .p(px(24.))
                .child(empty(
                    cx,
                    t(cx, title),
                    t(cx, body),
                    Some(link(id, t(cx, label), to, primary).into_any_element()),
                ))
                .into_any_element();
        };
        let session = self.tips.read(cx);
        let recap = compute(&session.tips, started, stream.ended_ms);
        let duration = stream
            .elapsed(false)
            .map_or_else(|| "—".to_string(), format_clock);
        let money = |amount: i64, currency: &str| format_money(amount, currency);
        let peak = recap.buckets.iter().copied().max().unwrap_or(0);
        let chart: AnyElement = match &recap.lead {
            Some((currency, ..)) => v_flex()
                .gap(px(8.))
                .p(px(16.))
                .child(div().text_color(p.text_2).child(t_args(
                    cx,
                    "goLive.recap.perTenMinutes",
                    &[("currency", currency)],
                )))
                .child(
                    h_flex()
                        .id("recap-chart")
                        .debug_selector(|| "recap-chart".into())
                        .h(px(140.))
                        .items_end()
                        .gap(px(2.))
                        .children(recap.buckets.iter().map(|amount| {
                            let height = if peak > 0 {
                                (*amount as f32 / peak as f32 * 100.).max(1.)
                            } else {
                                1.
                            };
                            div().flex_1().h(gpui::relative(height / 100.)).bg(p.accent)
                        })),
                )
                .child(div().text_size(px(12.)).text_color(p.text_2).child(format!(
                    "0:00 · {duration} · {}",
                    t_args(
                        cx,
                        "goLive.recap.chartLabel",
                        &[("currency", currency), ("peak", &money(peak, currency))]
                    )
                )))
                .into_any_element(),
            None => div()
                .p(px(16.))
                .child(t(cx, "goLive.recap.noTips"))
                .into_any_element(),
        };
        let earned_on = {
            let mut rows = v_flex().gap(px(8.)).p(px(16.));
            if let Some((currency, amount, _)) = &recap.lead {
                rows = rows.child(
                    h_flex()
                        .justify_between()
                        .child(t(cx, "goLive.recap.grossTips"))
                        .child(money(*amount, currency)),
                );
            }
            if !recap.others.is_empty() {
                let also = recap
                    .others
                    .iter()
                    .map(|(c, a)| money(*a, c))
                    .collect::<Vec<_>>()
                    .join(" · ");
                rows = rows.child(
                    h_flex()
                        .justify_between()
                        .child(t(cx, "goLive.recap.alsoReceived"))
                        .child(also),
                );
            }
            rows
        };
        v_flex()
            .id("recap")
            .debug_selector(|| "recap".into())
            .size_full()
            .overflow_y_scroll()
            .mx_auto()
            .max_w(px(1180.))
            .p(px(24.))
            .gap(px(20.))
            .child(div().text_color(p.text_2).child(t_args(
                cx,
                "goLive.recap.ended",
                &[("duration", &duration)],
            )))
            .child(
                div()
                    .text_size(px(30.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(t(cx, "goLive.recap.headline")),
            )
            .child(
                h_flex()
                    .gap(px(20.))
                    .child(
                        v_flex()
                            .child(
                                div()
                                    .text_color(p.text_2)
                                    .child(t(cx, "goLive.recap.duration")),
                            )
                            .child(duration.clone()),
                    )
                    .child(
                        v_flex()
                            .child(
                                div()
                                    .text_color(p.text_2)
                                    .child(t(cx, "goLive.recap.tipsReceived")),
                            )
                            .child(
                                div()
                                    .id("recap-tip-count")
                                    .debug_selector(|| "recap-tip-count".into())
                                    .child(recap.during.len().to_string()),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .gap(px(20.))
                    .items_start()
                    .child(
                        panel(cx, t(cx, "goLive.recap.earned"))
                            .flex_1()
                            .child(chart),
                    )
                    .child(
                        panel(cx, t(cx, "goLive.recap.earnedOn"))
                            .flex_1()
                            .child(earned_on),
                    ),
            )
            .when_some(
                recap.lead.as_ref().filter(|_| !recap.top.is_empty()),
                |this, (currency, ..)| {
                    this.child(panel(cx, t(cx, "goLive.recap.topSupporters")).children(
                        recap.top.iter().enumerate().map(|(index, (name, amount))| {
                            // A supporter's name is untrusted text.
                            h_flex()
                                .justify_between()
                                .p(px(12.))
                                .child(format!("{}  {name}", index + 1))
                                .child(money(*amount, currency))
                        }),
                    ))
                },
            )
            .when(!recap.during.is_empty(), |this| {
                this.child(
                    panel(cx, t(cx, "goLive.recap.tips")).children(recap.during.iter().map(
                        |tip| {
                            v_flex()
                                .p(px(12.))
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .child(tip.display_name.clone())
                                        .child(money(tip.amount.amount, &tip.amount.currency)),
                                )
                                .when(!tip.message.is_empty(), |this| {
                                    this.child(
                                        div().text_color(p.text_2).child(tip.message.clone()),
                                    )
                                })
                        },
                    )),
                )
            })
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(p.text_2)
                    .child(t(cx, "goLive.recap.unavailable")),
            )
            .child(h_flex().child(link(
                "recap-clips",
                t(cx, "goLive.recap.clips"),
                Route::Clips(clips::Page::Library),
                false,
            )))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::tipgg_realtime::Money;

    fn tip(id: &str, at: &str, name: &str, amount: i64, currency: &str) -> TipConfirmed {
        TipConfirmed {
            id: id.into(),
            occurred_at: at.into(),
            display_name: name.into(),
            amount: Money {
                amount,
                currency: currency.into(),
            },
            message: "GG!".into(),
        }
    }

    #[test]
    fn counts_only_the_tips_of_the_stream_and_ranks_the_currencies() {
        let tips = [
            tip("1", "2026-12-11T10:05:00Z", "Raka", 50_000, "IDR"),
            tip("2", "2026-12-11T10:25:00Z", "Dinda", 20_000, "IDR"),
            tip("3", "2026-12-11T10:30:00Z", "Raka", 500, "USD"),
            tip("old", "2020-01-01T00:00:00Z", "Long ago", 9, "IDR"),
            tip("odd", "not a time", "Odd", 9, "IDR"),
        ];
        let started = parse_rfc3339_millis("2026-12-11T10:00:00Z").unwrap();
        let ended = parse_rfc3339_millis("2026-12-11T10:35:00Z").unwrap();
        let recap = compute(&tips, started, Some(ended));
        assert_eq!(recap.during.len(), 3);
        assert_eq!(recap.lead, Some(("IDR".into(), 70_000, 2)));
        assert_eq!(recap.others, [("USD".into(), 500)]);
        assert_eq!(recap.buckets, [50_000, 0, 20_000, 0]);
        assert_eq!(
            recap.top,
            [("Raka".into(), 50_000), ("Dinda".into(), 20_000)]
        );
        assert!(compute(&tips[3..], started, Some(ended)).lead.is_none());
    }
}
