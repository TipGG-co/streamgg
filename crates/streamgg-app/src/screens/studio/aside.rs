//! The Studio's side panel: "Get ready", "Tips" and "Chat", and on air "Tips" and
//! "Chat". Every check reads real state;
//! what StreamGG has no source for yet says so instead of showing sample data. Tips and Chat can be
//! detached into windows of their own (ADR 0013), and their tabs are left out meanwhile. Supporter
//! names, messages and account names are untrusted text: plain strings only.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, Context, FocusHandle, InteractiveElement, IntoElement, KeyDownEvent, ParentElement,
    Render, SharedString, StatefulInteractiveElement as _, Styled, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{h_flex, v_flex};
use streamgg_engine::TipggWidget;

use super::dock::icon_button;
use super::{Page, layout};
use crate::app::{ChildWindow, Route, Router, navigate};
use crate::components::format::{format_money, parse_rfc3339_millis};
use crate::components::icon;
use crate::components::platform_rows::PlatformsMirror;
use crate::components::settings_mirror::SettingsMirror;
use crate::components::tipgg::{SessionState, TipggSession, alert_button, alert_status};
use crate::i18n::{t, t_args};
use crate::screens::go_live::{Problem, Session, problem};
use crate::screens::{scenes, settings, tip_control};
use crate::services::platforms::{Platform, PlatformStatus, StreamSetup};
use crate::services::tipgg_alerts::AlertAction;
use crate::services::tipgg_realtime::{ConnectionState, TipConfirmed};
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, Palette};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Ready,
    Tips,
    Chat,
}

impl Tab {
    fn key(self, live: bool) -> &'static str {
        match (self, live) {
            (Self::Ready, _) => "studio.aside.tab.ready",
            (Self::Tips, false) => "studio.aside.tab.tips",
            (Self::Chat, false) => "studio.aside.tab.chat",
            (Self::Tips, true) => "studio.live.aside.tabs.tips",
            (Self::Chat, true) => "studio.live.aside.tabs.chat",
        }
    }

    fn window(self) -> Option<ChildWindow> {
        match self {
            Self::Tips => Some(ChildWindow::Tips),
            Self::Chat => Some(ChildWindow::Chat),
            Self::Ready => None,
        }
    }
}

/// One pre-flight row: whether it passes (`None`: information, never a warning) and the way to fix it.
struct Check {
    ok: Option<bool>,
    text: SharedString,
    fix: Option<(SharedString, Route)>,
}

fn platform_name(platform: Platform, cx: &App) -> SharedString {
    let key = match platform {
        Platform::Youtube => "youtube",
        Platform::Twitch => "twitch",
        Platform::Tiktok => "tiktok",
    };
    t(cx, &format!("common.platforms.names.{key}"))
}

/// The pre-flight checks whose state is known; the rest are left out rather than guessed. The
/// second value: whether the destinations are known, so "can go live" may be said.
fn checks(cx: &mut App) -> (Vec<Check>, Option<Option<Problem>>) {
    let session = TipggSession::global(cx);
    let signed_in = session.read(cx).state() == SessionState::SignedIn;
    let destinations = SettingsMirror::global(cx).read(cx).destinations.clone();
    let accounts = PlatformsMirror::global(cx).read(cx).accounts.clone();
    let mirror = EngineState::global(cx).scenes.read(cx);
    let alert = mirror
        .sources
        .iter()
        .find(|source| source.tipgg_widget == Some(TipggWidget::TipAlert));
    let in_scenes = alert.is_some_and(|alert| {
        mirror
            .scenes
            .iter()
            .any(|scene| scene.items.iter().any(|item| item.source == alert.id))
    });
    let fix = |cx: &App, route| Some((t(cx, "studio.aside.fix"), route));
    let mut rows = vec![Check {
        // Tip alerts come from TipGG, which is optional: signed out, this is information.
        ok: signed_in.then_some(in_scenes),
        text: t(
            cx,
            if in_scenes {
                "studio.aside.alertInScenes"
            } else {
                "studio.aside.alertMissing"
            },
        ),
        fix: fix(cx, Route::Scenes(scenes::Page::AddSource)),
    }];
    let destinations = destinations.map(|destinations| problem(&destinations));
    if let Some(problem) = destinations {
        rows.push(Check {
            ok: Some(problem.is_none()),
            text: t(
                cx,
                match problem {
                    Some(Problem::NoDestination) => "studio.aside.noDestination",
                    Some(Problem::NoKey) => "studio.aside.noKey",
                    None => "studio.aside.destinationsReady",
                },
            ),
            fix: fix(cx, Route::Settings(settings::Page::Stream)),
        });
    }
    let accounts = accounts.unwrap_or_default();
    let linked: Vec<_> = accounts
        .iter()
        .filter(|account| matches!(account.status, PlatformStatus::Linked { .. }))
        .collect();
    if !linked.is_empty() {
        let names: Vec<SharedString> = linked
            .iter()
            .map(|account| platform_name(account.platform, cx))
            .collect();
        rows.push(Check {
            ok: Some(true),
            text: t_args(
                cx,
                "studio.aside.platformsSignedIn",
                &[("names", &names.join(", ")), ("count", &linked.len())],
            ),
            fix: None,
        });
    }
    for account in &linked {
        if let PlatformStatus::Linked {
            stream: StreamSetup::Failed { .. },
            ..
        } = account.status
        {
            let name = platform_name(account.platform, cx);
            rows.push(Check {
                ok: Some(false),
                text: t_args(cx, "studio.aside.platformSignInFailed", &[("name", &name)]),
                fix: fix(cx, Route::Settings(settings::Page::Stream)),
            });
        }
    }
    // The account is optional, so signed out is information; offline while signed in needs attention.
    let session = session.read(cx);
    let offline =
        signed_in && (session.connection == ConnectionState::Offline || session.offline());
    rows.push(Check {
        ok: signed_in.then_some(!offline),
        text: t(
            cx,
            if !signed_in {
                "studio.aside.tipggSignedOut"
            } else if offline {
                "studio.aside.tipggOffline"
            } else {
                "studio.aside.tipggConnected"
            },
        ),
        fix: Some((
            t(
                cx,
                if signed_in {
                    "studio.aside.fix"
                } else {
                    "studio.aside.signIn"
                },
            ),
            Route::Settings(settings::Page::Tipgg),
        )),
    });
    (rows, destinations)
}

/// Every known check passes and the destinations are known: "Get ready" is then left out.
fn ready(cx: &mut App) -> bool {
    let (rows, destinations) = checks(cx);
    destinations.is_some() && rows.iter().all(|row| row.ok != Some(false))
}

pub struct Aside {
    picked: Tab,
    tabs_focus: FocusHandle,
}

impl Aside {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let scenes = EngineState::global(cx).scenes.clone();
        cx.observe(&scenes, |_, _, cx| cx.notify()).detach();
        cx.observe(&Router::global(cx), |_, _, cx| cx.notify())
            .detach();
        let session = TipggSession::global(cx);
        cx.observe(&session, |_, _, cx| cx.notify()).detach();
        let settings = SettingsMirror::global(cx);
        cx.observe(&settings, |_, _, cx| cx.notify()).detach();
        let platforms = PlatformsMirror::global(cx);
        cx.observe(&platforms, |_, _, cx| cx.notify()).detach();
        let stream = Session::global(cx);
        cx.observe(&stream, |_, _, cx| cx.notify()).detach();
        Self {
            picked: Tab::Ready,
            tabs_focus: cx.focus_handle().tab_stop(true),
        }
    }

    fn tabs(live: bool, cx: &mut App) -> Vec<Tab> {
        let done = !live && ready(cx);
        let router = Router::global(cx);
        let router = router.read(cx);
        let all: &[Tab] = if live {
            &[Tab::Tips, Tab::Chat]
        } else {
            &[Tab::Ready, Tab::Tips, Tab::Chat]
        };
        all.iter()
            .copied()
            .filter(|tab| *tab != Tab::Ready || !done)
            .filter(|tab| tab.window().is_none_or(|window| !router.is_open(window)))
            .collect()
    }

    /// Arrow keys move between tabs and select them (WAI-ARIA tabs, automatic activation).
    fn key(&mut self, tabs: &[Tab], event: &KeyDownEvent, cx: &mut Context<Self>) {
        let Some(at) = tabs.iter().position(|tab| *tab == self.picked) else {
            return;
        };
        let next = match event.keystroke.key.as_str() {
            "right" => tabs[(at + 1) % tabs.len()],
            "left" => tabs[(at + tabs.len() - 1) % tabs.len()],
            "home" => tabs[0],
            "end" => tabs[tabs.len() - 1],
            _ => return,
        };
        cx.stop_propagation();
        self.picked = next;
        cx.notify();
    }

    fn panel(tab: Tab, live: bool, window: &mut Window, cx: &mut App) -> gpui::AnyElement {
        match (tab, live) {
            (Tab::Ready, _) => get_ready(cx).into_any_element(),
            (Tab::Tips, false) => tips(cx).into_any_element(),
            // The same panel off air, on air and in its own window: it follows the stream itself.
            (Tab::Chat, _) => super::chat::panel(window, cx).into_any_element(),
            (Tab::Tips, true) => live_tips(cx).into_any_element(),
        }
    }

    /// The panel `page` shows in a window of its own (ADR 0013), with the button that puts it back.
    pub fn detached(page: Page, window: &mut Window, cx: &mut App) -> impl IntoElement + use<> {
        let p = *Palette::global(cx);
        let tab = if page == Page::Chat {
            Tab::Chat
        } else {
            Tab::Tips
        };
        let title = t(cx, tab.key(false));
        let live = EngineState::global(cx).outputs.read(cx).outputs.stream
            != streamgg_engine::OutputState::Idle;
        let focus = window
            .use_keyed_state("detached-focus", cx, |_, cx| cx.focus_handle())
            .read(cx)
            .clone();
        // Escape closes the window from the start, before anything in it was clicked.
        if window.focused(cx).is_none() {
            window.focus(&focus, cx);
        }
        v_flex()
            .debug_selector(|| "detached".into())
            .track_focus(&focus)
            .on_key_down(|event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    window.remove_window();
                }
            })
            .size_full()
            .bg(p.surface)
            .child(
                div()
                    .id("detached-panel")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(Self::panel(tab, live, window, cx)),
            )
            .child(
                h_flex()
                    .flex_none()
                    .justify_end()
                    .border_t_1()
                    .border_color(p.border)
                    .child(
                        icon_button(
                            "dock-panel",
                            "collapse",
                            crate::i18n::t_args(cx, "studio.aside.dock", &[("panel", &title)]),
                        )
                        .debug_selector(|| "dock-panel".into())
                        .on_click(|_, window, _| window.remove_window()),
                    ),
            )
    }
}

impl Render for Aside {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let live = matches!(Router::route_in(window, cx), Route::Studio(Page::Live));
        let tabs = Self::tabs(live, cx);
        if !tabs.contains(&self.picked) {
            self.picked = tabs.first().copied().unwrap_or(Tab::Ready);
        }
        let tip_count = TipggSession::global(cx).read(cx).tips.len();
        if layout::aside_folded(window, cx) {
            return folded(tabs.contains(&Tab::Tips).then_some(tip_count), cx).into_any_element();
        }
        let picked = self.picked;
        let detach = picked.window().map(|_| {
            let page = if picked == Tab::Chat {
                Page::Chat
            } else {
                Page::Tips
            };
            let name = t(cx, picked.key(false));
            icon_button(
                "detach-panel",
                "expand",
                crate::i18n::t_args(cx, "studio.aside.detach", &[("panel", &name)]),
            )
            .debug_selector(|| "detach-panel".into())
            .on_click(move |_, _, cx| navigate(Route::Studio(page), cx))
        });
        let key_tabs = tabs.clone();
        v_flex()
            .debug_selector(|| "aside".into())
            .w(px(360.))
            .flex_none()
            .h_full()
            .border_l_1()
            .border_color(p.border)
            .bg(p.surface)
            .child(
                h_flex()
                    .border_b_1()
                    .border_color(p.border)
                    .child(
                        h_flex()
                            .id("aside-tabs")
                            .flex_1()
                            .track_focus(&self.tabs_focus)
                            // Inside the row, where the panel's edge cannot clip it.
                            .focus_visible(move |style| {
                                style.shadow(vec![gpui::BoxShadow {
                                    color: p.accent,
                                    offset: gpui::point(px(0.), px(0.)),
                                    blur_radius: px(0.),
                                    spread_radius: px(2.),
                                    inset: true,
                                }])
                            })
                            .on_key_down(cx.listener(move |aside, event, _, cx| {
                                aside.key(&key_tabs, event, cx)
                            }))
                            .children(tabs.iter().map(|tab| {
                                let tab = *tab;
                                let selected = tab == picked;
                                div()
                                    .id(tab.key(live))
                                    .debug_selector(move || format!("tab-{tab:?}"))
                                    .flex_1()
                                    .h(px(CONTROL_HEIGHT))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .border_b_3()
                                    .border_color(if selected {
                                        p.accent
                                    } else {
                                        gpui::transparent_black()
                                    })
                                    .text_color(if selected { p.text } else { p.text_2 })
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |aside, _, window, cx| {
                                        aside.picked = tab;
                                        window.focus(&aside.tabs_focus, cx);
                                        cx.notify();
                                    }))
                                    .child(t(cx, tab.key(live)))
                                    .when(tab == Tab::Tips && !live && tip_count > 0, |this| {
                                        this.child(
                                            div()
                                                .ml(px(8.))
                                                .px(px(8.))
                                                .bg(p.accent)
                                                .text_size(px(12.))
                                                .text_color(p.on_accent)
                                                .child(tip_count.to_string()),
                                        )
                                    })
                            })),
                    )
                    // An empty slot where there is no detach button, so the tabs never shift.
                    .child(match detach {
                        Some(detach) => detach.into_any_element(),
                        None => div()
                            .debug_selector(|| "detach-slot".into())
                            .size(px(CONTROL_HEIGHT))
                            .flex_none()
                            .into_any_element(),
                    })
                    .child(
                        icon_button("aside-fold", "panel", t(cx, "studio.aside.fold"))
                            .debug_selector(|| "aside-fold".into())
                            .on_click(|_, _, cx| {
                                layout::set_aside_folded(true, cx);
                                cx.refresh_windows();
                            }),
                    ),
            )
            .child(
                div()
                    .id("aside-panel")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(Self::panel(picked, live, window, cx)),
            )
            .into_any_element()
    }
}

/// The folded side panel: a strip with the button that opens it again and, while it has a Tips
/// tab, the count of tips so far, so a new tip is not missed while the panel is shut.
fn folded(tips: Option<usize>, cx: &mut App) -> impl IntoElement + use<> {
    let p = *Palette::global(cx);
    v_flex()
        .debug_selector(|| "aside-folded".into())
        .w(px(CONTROL_HEIGHT))
        .flex_none()
        .h_full()
        .items_center()
        .gap(px(8.))
        .border_l_1()
        .border_color(p.border)
        .bg(p.surface)
        .child(
            icon_button("aside-unfold", "panel", t(cx, "studio.aside.unfold"))
                .debug_selector(|| "aside-unfold".into())
                .on_click(|_, _, cx| {
                    layout::set_aside_folded(false, cx);
                    cx.refresh_windows();
                }),
        )
        .children(tips.filter(|count| *count > 0).map(|count| {
            div()
                .debug_selector(|| "aside-folded-tips".into())
                .px(px(6.))
                .bg(p.accent)
                .text_size(px(12.))
                .text_color(p.on_accent)
                .child(count.to_string())
        }))
}

/// "Get ready": the pre-flight checks.
fn get_ready(cx: &mut App) -> impl IntoElement + use<> {
    let p = *Palette::global(cx);
    let (rows, destinations) = checks(cx);
    // Signed out of TipGG is not a failed check: streaming works without it.
    let counted: Vec<_> = rows.iter().filter_map(|row| row.ok).collect();
    let passed = counted.iter().filter(|ok| **ok).count();
    let all = passed == counted.len();
    v_flex()
        .child(
            v_flex()
                .px(px(16.))
                .pt(px(16.))
                .pb(px(8.))
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(18.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(t(
                            cx,
                            if all {
                                "studio.aside.ready"
                            } else {
                                "studio.aside.almostReady"
                            },
                        )),
                )
                .child(div().text_color(p.text_soft).child(format!(
                    "{} {}",
                    t_args(
                        cx,
                        "studio.aside.summary",
                        &[("passed", &passed), ("total", &counted.len())],
                    ),
                    match destinations {
                        Some(None) => t(cx, "studio.aside.canGoLive"),
                        Some(Some(_)) => t(cx, "studio.aside.cannotGoLive"),
                        None => SharedString::default(),
                    }
                ))),
        )
        .child(
            v_flex()
                .px(px(16.))
                .pb(px(16.))
                .children(rows.into_iter().enumerate().map(|(index, row)| {
                    let warn = row.ok == Some(false);
                    let (name, color) = match row.ok {
                        Some(true) => ("check", p.accent),
                        Some(false) => ("warning", p.pending),
                        None => ("tip", p.text_2),
                    };
                    h_flex()
                        .min_h(px(CONTROL_HEIGHT))
                        .gap(px(12.))
                        .child(icon(name, 16.).text_color(color))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .when(warn, |this| {
                                    this.child(
                                        div()
                                            .text_color(p.pending)
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .child(t(cx, "studio.aside.needsAttention")),
                                    )
                                })
                                .child(row.text),
                        )
                        .children(
                            row.fix
                                .filter(|_| row.ok != Some(true))
                                .map(|(label, route)| {
                                    Button::new(("fix", index))
                                        .label(label)
                                        .h(px(36.))
                                        .on_click(move |_, _, cx| navigate(route, cx))
                                }),
                        )
                })),
        )
}

fn tip_row(tip: &TipConfirmed, amount_color: gpui::Hsla, p: &Palette) -> impl IntoElement + use<> {
    v_flex()
        .px(px(16.))
        .py(px(12.))
        .border_b_1()
        .border_color(p.border)
        .child(
            h_flex()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(tip.display_name.clone()),
                )
                .child(
                    div()
                        .flex_none()
                        .text_color(amount_color)
                        .child(format_money(tip.amount.amount, &tip.amount.currency)),
                ),
        )
        .when(!tip.message.is_empty(), |this| {
            this.child(div().text_color(p.text_soft).child(tip.message.clone()))
        })
}

/// Signed out of TipGG: a 44px "Sign in with TipGG" that opens Settings › TipGG. Offline while
/// signed in: a `pending` line saying tips wait for the connection.
fn account_state(cx: &mut App) -> Option<gpui::AnyElement> {
    let p = *Palette::global(cx);
    let session = TipggSession::global(cx).read(cx);
    if session.state() != SessionState::SignedIn {
        return Some(
            Button::new("tips-sign-in")
                .primary()
                .label(t(cx, "studio.aside.signInTipgg"))
                .debug_selector(|| "tips-sign-in".into())
                .h(px(CONTROL_HEIGHT))
                .on_click(|_, _, cx| navigate(Route::Settings(settings::Page::Tipgg), cx))
                .into_any_element(),
        );
    }
    let offline = session.connection == ConnectionState::Offline || session.offline();
    offline.then(|| {
        div()
            .debug_selector(|| "tips-offline".into())
            .text_color(p.pending)
            .child(t(cx, "studio.aside.tipggOffline"))
            .into_any_element()
    })
}

/// "Tips": what TipGG has confirmed this session, with the test-alert hint and Tip control.
fn tips(cx: &mut App) -> impl IntoElement + use<> {
    let p = *Palette::global(cx);
    let session = TipggSession::global(cx).read(cx);
    let signed_in = session.state() == SessionState::SignedIn;
    let recent: Vec<TipConfirmed> = session.tips.iter().take(20).cloned().collect();
    let list = if recent.is_empty() {
        v_flex()
            .flex_1()
            .items_center()
            .justify_center()
            .gap(px(12.))
            .px(px(32.))
            .py(px(24.))
            .child(
                div()
                    .text_size(px(16.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(t(cx, "studio.aside.noTipsTitle")),
            )
            .child(div().text_color(p.text_2).child(t(
                cx,
                if signed_in {
                    "studio.aside.noTipsBody"
                } else {
                    "studio.aside.noTipsSignedOut"
                },
            )))
            .children(account_state(cx))
    } else {
        v_flex()
            .flex_1()
            .debug_selector(|| "aside-tips".into())
            .children(recent.iter().map(|tip| tip_row(tip, p.accent, &p)))
            .child(
                div().p(px(16.)).child(
                    Button::new("aside-open-tip-control")
                        .ghost()
                        .h(px(CONTROL_HEIGHT))
                        .label(t(cx, "studio.aside.openTipControl"))
                        .on_click(|_, _, cx| {
                            navigate(Route::TipControl(tip_control::Page::Control), cx)
                        }),
                ),
            )
    };
    v_flex().size_full().child(list).child(
        v_flex()
            .p(px(16.))
            .gap(px(4.))
            .border_t_1()
            .border_color(p.border)
            .child(
                div()
                    .text_size(px(15.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(t(cx, "studio.aside.testTitle")),
            )
            .child(div().text_size(px(13.)).text_color(p.text_2).child(t(
                cx,
                if signed_in {
                    "studio.aside.testHint"
                } else {
                    "studio.aside.testSignedOut"
                },
            )))
            .when(signed_in, |this| {
                // TipGG sends test alerts from its web studio, which needs a TipGG web session.
                this.child(
                    Button::new("open-tipgg-studio")
                        .label(t(cx, "studio.aside.testOpen"))
                        .h(px(CONTROL_HEIGHT))
                        .mt(px(8.))
                        .on_click(|_, _, cx| {
                            if let (Some(url), Some(app)) = (
                                crate::services::tipgg_config::studio_url(),
                                crate::services::AppHandle::try_global(cx),
                            ) {
                                app.open_url(url.as_str());
                            }
                        }),
                )
            }),
    )
}

/// On air: the tips of this stream and the alert queue.
fn live_tips(cx: &mut App) -> impl IntoElement + use<> {
    let p = *Palette::global(cx);
    let started = Session::global(cx).read(cx).stream.started_ms;
    let session = TipggSession::global(cx).read(cx);
    let signed_in = session.state() == SessionState::SignedIn;
    let during: Vec<TipConfirmed> = session
        .tips
        .iter()
        .filter(|tip| {
            started.is_some_and(|started| {
                parse_rfc3339_millis(&tip.occurred_at).is_some_and(|at| at >= started)
            })
        })
        .cloned()
        .collect();
    let totals = tip_control::totals(&during);
    let summary = match totals.split_first() {
        Some(((currency, amount, _), others)) => v_flex()
            .child(
                div()
                    .mt(px(8.))
                    .text_size(px(26.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .debug_selector(|| "live-tips-total".into())
                    .child(format_money(*amount, currency)),
            )
            .child(
                div().text_size(px(12.)).text_color(p.text_2).child(
                    others
                        .iter()
                        .map(|(currency, amount, _)| format_money(*amount, currency))
                        .chain([t_args(
                            cx,
                            "studio.live.aside.tipCount",
                            &[("count", &during.len())],
                        )
                        .to_string()])
                        .collect::<Vec<_>>()
                        .join(" · "),
                ),
            ),
        None => v_flex()
            .gap(px(8.))
            .items_start()
            .child(div().text_color(p.text_2).child(t(
                cx,
                if signed_in {
                    "studio.live.aside.noTips"
                } else {
                    "studio.live.aside.signedOut"
                },
            )))
            .children(account_state(cx)),
    };
    v_flex()
        .debug_selector(|| "live-tips".into())
        .child(
            v_flex()
                .p(px(16.))
                .gap(px(8.))
                .border_b_1()
                .border_color(p.border)
                .child(
                    h_flex()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(p.text_2)
                                .child(t(cx, "studio.live.aside.tipsThisStream").to_uppercase()),
                        )
                        .child(
                            Button::new("open-tip-control")
                                .ghost()
                                .h(px(CONTROL_HEIGHT))
                                .label(t(cx, "studio.live.aside.openTipControl"))
                                .on_click(|_, _, cx| {
                                    navigate(Route::TipControl(tip_control::Page::Control), cx)
                                }),
                        ),
                )
                .child(summary),
        )
        .child(
            v_flex()
                .p(px(16.))
                .gap(px(8.))
                .border_b_1()
                .border_color(p.border)
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(p.text_2)
                        .child(t(cx, "studio.live.aside.alertQueue").to_uppercase()),
                )
                .child(alert_button("replay-alert", AlertAction::ReplayLast, cx).w_full())
                .child(alert_button("skip-alert", AlertAction::Skip, cx).w_full())
                .child(alert_button("pause-alerts", AlertAction::Pause, cx).w_full())
                .child(alert_button("skip-media", AlertAction::SkipMedia, cx).w_full())
                .children(alert_status(cx)),
        )
        .children(during.iter().map(|tip| tip_row(tip, p.text, &p)))
}

#[cfg(test)]
mod tests {
    use gpui::{Context, IntoElement, Render, TestAppContext, Window, px};

    use super::{Aside, checks};
    use crate::components::testing::start;

    struct Detached;

    impl Render for Detached {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            Aside::detached(super::Page::Tips, window, cx)
        }
    }

    /// The Tips window offers the sign-in while signed out, shows this stream's tips while on
    /// air, and Escape closes it.
    #[gpui::test]
    fn the_tips_window_follows_the_stream_offers_sign_in_and_closes_on_escape(
        cx: &mut TestAppContext,
    ) {
        let dir = start(cx, "aside-detached");
        let (_, cx) = cx.add_window_view(|_, _| Detached);
        cx.run_until_parked();
        let sign_in = cx.debug_bounds("tips-sign-in").expect("the sign-in");
        assert_eq!(sign_in.size.height, px(44.));
        assert!(cx.debug_bounds("live-tips").is_none(), "off air");

        cx.update(|_, cx| {
            let outputs = crate::state::EngineState::global(cx).outputs.clone();
            outputs.update(cx, |mirror, cx| {
                mirror.outputs.stream = streamgg_engine::OutputState::Active;
                cx.notify();
            });
        });
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("live-tips").is_some(),
            "on air, this stream's tips"
        );
        for control in ["replay-alert", "skip-alert", "pause-alerts", "skip-media"] {
            let bounds = cx.debug_bounds(control).expect(control);
            assert_eq!(bounds.size.height, px(44.));
        }

        let windows = cx.windows().len();
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(cx.windows().len(), windows - 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn a_missing_tip_alert_is_no_failure_while_signed_out_of_tipgg(cx: &mut TestAppContext) {
        let dir = start(cx, "aside-alert-signed-out");
        let alert = cx.update(|cx| checks(cx).0.remove(0).ok);
        assert_eq!(alert, None, "information, not a failing check");
        let _ = std::fs::remove_dir_all(dir);
    }
}
