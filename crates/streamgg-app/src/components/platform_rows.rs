//! The platform accounts as they come through TipGG, and the rows that show them
//! (setup wording): tag, name, where the platform stands with
//! TipGG, and the buttons that move it on. Platforms are linked on TipGG's integrations page, so
//! Connect and Disconnect open it and "Check again" reads the accounts again. Account names that
//! TipGG shows are untrusted text.

use gpui::{
    App, AppContext, Context, Entity, Global, InteractiveElement, IntoElement, ParentElement,
    Render, SharedString, Styled, Subscription, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::{Disableable as _, h_flex, v_flex};

use super::error_text::error_text;
use super::platform_mark::platform_mark;
use super::tipgg::run_async;
use crate::app::{Route, navigate};
use crate::i18n::{t, t_args};
use crate::screens::settings;
use crate::services::error::ServiceError;
use crate::services::handle::{AppHandle, ServiceEvents};
use crate::services::platforms::{
    self, Platform, PlatformAccount, PlatformAccountsChanged, PlatformFailure, PlatformStatus,
    Platforms, StreamSetup,
};
use crate::theme::{CONTROL_HEIGHT, Palette};

/// The accounts, once read; `None` until then.
pub struct PlatformsMirror {
    pub accounts: Option<Vec<PlatformAccount>>,
    _subscription: Option<Subscription>,
}

struct Shared(Entity<PlatformsMirror>);
impl Global for Shared {}

impl PlatformsMirror {
    pub fn global(cx: &mut App) -> Entity<Self> {
        if let Some(shared) = cx.try_global::<Shared>() {
            return shared.0.clone();
        }
        let mirror = cx.new(Self::new);
        cx.set_global(Shared(mirror.clone()));
        mirror
    }

    fn new(cx: &mut Context<Self>) -> Self {
        let app = AppHandle::try_global(cx).cloned();
        let accounts = app
            .as_ref()
            .and_then(|app| app.try_state::<Platforms>())
            .map(|state| state.accounts());
        let subscription = app.map(|app| {
            let events = app.events().clone();
            cx.subscribe(
                &events,
                |this, _: Entity<ServiceEvents>, event: &PlatformAccountsChanged, cx| {
                    this.accounts = Some(event.0.clone());
                    cx.notify();
                },
            )
        });
        Self {
            accounts,
            _subscription: subscription,
        }
    }

    /// How many platforms are linked and ready to go live on.
    pub fn connected(&self) -> usize {
        self.accounts.as_ref().map_or(0, |accounts| {
            accounts
                .iter()
                .filter(|account| matches!(account.status, PlatformStatus::Linked { .. }))
                .count()
        })
    }
}

fn key(platform: Platform) -> &'static str {
    match platform {
        Platform::Youtube => "youtube",
        Platform::Twitch => "twitch",
        Platform::Tiktok => "tiktok",
    }
}

fn tag(platform: Platform) -> &'static str {
    match platform {
        Platform::Youtube => "YT",
        Platform::Twitch => "TW",
        Platform::Tiktok => "TT",
    }
}

const ORDER: [Platform; 3] = [Platform::Youtube, Platform::Twitch, Platform::Tiktok];

pub struct PlatformRows {
    mirror: Entity<PlatformsMirror>,
    error: Option<SharedString>,
    checking: bool,
    _subscription: Subscription,
}

impl PlatformRows {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let mirror = PlatformsMirror::global(cx);
        Self {
            _subscription: cx.observe(&mirror, |_, _, cx| cx.notify()),
            mirror,
            error: None,
            checking: false,
        }
    }

    fn open_tipgg(&mut self, cx: &mut Context<Self>) {
        let Some(app) = AppHandle::try_global(cx).cloned() else {
            return;
        };
        self.error = platforms::open_tipgg(&app)
            .err()
            .map(|error| error_text(cx, &error).into());
        cx.notify();
    }

    fn check_again(&mut self, cx: &mut Context<Self>) {
        let Some(app) = AppHandle::try_global(cx).cloned() else {
            return;
        };
        self.checking = true;
        self.error = None;
        cx.notify();
        let answer = run_async(async move { platforms::refresh(&app).await });
        cx.spawn(async move |this, cx| {
            let result = answer
                .await
                .unwrap_or_else(|_| Err(ServiceError::internal("dropped".into())));
            this.update(cx, |this, cx| {
                this.checking = false;
                this.error = result.err().map(|error| error_text(cx, &error).into());
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn row(
        &self,
        account: &PlatformAccount,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let name = t(
            cx,
            &format!("common.platforms.names.{}", key(account.platform)),
        );
        let connect = |this: &Self, cx: &mut Context<Self>, primary: bool| {
            let _ = this;
            let button = Button::new("connect")
                .label(t_args(cx, "common.platforms.connectOn", &[("name", &name)]))
                .h(px(CONTROL_HEIGHT))
                .debug_selector(|| "connect".into())
                .on_click(cx.listener(|this, _, _, cx| this.open_tipgg(cx)));
            if primary {
                button.primary().into_any_element()
            } else {
                button.into_any_element()
            }
        };
        let check = |this: &Self, cx: &mut Context<Self>| {
            Button::new("check-again")
                .label(t(cx, "common.platforms.checkAgain"))
                .h(px(CONTROL_HEIGHT))
                .disabled(this.checking)
                .debug_selector(|| "check-again".into())
                .on_click(cx.listener(|this, _, _, cx| this.check_again(cx)))
                .into_any_element()
        };
        let mut tone = p.text_2;
        let mut note: SharedString = t(cx, "common.platforms.status.notLinked");
        let mut buttons: Vec<gpui::AnyElement> = vec![connect(self, cx, true), check(self, cx)];
        match &account.status {
            PlatformStatus::TipggSignedOut => {
                // First run signs in once, above the list.
                note = t(cx, "common.platforms.status.tipggSignedOut");
                buttons.clear();
            }
            PlatformStatus::Checking => {
                note = t(cx, "common.platforms.status.checking");
                buttons.clear();
            }
            PlatformStatus::NotInTipgg => {
                note = t_args(cx, "common.platforms.status.notInTipgg", &[("name", &name)]);
                buttons = vec![
                    Button::new("add-key")
                        .label(t(cx, "common.platforms.actions.addKey"))
                        .h(px(CONTROL_HEIGHT))
                        .on_click(|_, _, cx| navigate(Route::Settings(settings::Page::Stream), cx))
                        .into_any_element(),
                ];
            }
            PlatformStatus::NotConfigured => {
                note = t_args(
                    cx,
                    "common.platforms.status.notConfigured",
                    &[("name", &name)],
                );
                tone = p.pending;
                buttons = vec![
                    Button::new("connect")
                        .label(t_args(cx, "common.platforms.connectOn", &[("name", &name)]))
                        .disabled(true)
                        .h(px(CONTROL_HEIGHT))
                        .into_any_element(),
                ];
            }
            PlatformStatus::NotLinked => {}
            PlatformStatus::Linked {
                account_name,
                stream,
            } => {
                tone = p.accent;
                note = t_args(
                    cx,
                    "common.platforms.status.linked",
                    &[("account", account_name)],
                );
                buttons = vec![
                    Button::new("disconnect")
                        .label(t_args(
                            cx,
                            "common.platforms.disconnectOn",
                            &[("name", &name)],
                        ))
                        .h(px(CONTROL_HEIGHT))
                        .debug_selector(|| "disconnect".into())
                        .on_click(cx.listener(|this, _, _, cx| this.open_tipgg(cx)))
                        .into_any_element(),
                ];
                match stream {
                    StreamSetup::Preparing => {
                        note = t_args(
                            cx,
                            "common.platforms.status.preparing",
                            &[("account", account_name)],
                        );
                    }
                    StreamSetup::PasteKey => {
                        let key_page = account.platform.key_page();
                        note = t_args(
                            cx,
                            match key_page {
                                Some(_) => "common.platforms.status.pasteKeyGuide",
                                None => "common.platforms.status.pasteKey",
                            },
                            &[("account", account_name), ("name", &name)],
                        );
                        tone = p.pending;
                        if let Some(url) = key_page {
                            buttons.insert(
                                0,
                                Button::new("key-page")
                                    .label(t_args(
                                        cx,
                                        "common.platforms.actions.openKeyPage",
                                        &[("name", &name)],
                                    ))
                                    .primary()
                                    .h(px(CONTROL_HEIGHT))
                                    .debug_selector(|| "key-page".into())
                                    .on_click(move |_, _, cx| {
                                        crate::platform::browser::open(url, cx)
                                    })
                                    .into_any_element(),
                            );
                        }
                    }
                    StreamSetup::Failed { failure } => {
                        let failure_key = match failure {
                            PlatformFailure::Relink => "relink",
                            PlatformFailure::NoChannel => "noChannel",
                            PlatformFailure::LiveStreamingNotEnabled => "liveStreamingNotEnabled",
                            PlatformFailure::StreamingBlocked => "streamingBlocked",
                            PlatformFailure::PlatformUnavailable => "platformUnavailable",
                            PlatformFailure::Failed => "failed",
                        };
                        note = t_args(
                            cx,
                            &format!("common.platforms.failure.{failure_key}"),
                            &[("name", &name)],
                        );
                        tone = p.pending;
                        buttons = Vec::new();
                        if *failure == PlatformFailure::Relink {
                            buttons.push(connect(self, cx, true));
                        }
                        buttons.push(check(self, cx));
                    }
                    StreamSetup::Ready { audience, .. } => {
                        if let Some(count) = audience {
                            let audience_key = if account.platform == Platform::Youtube {
                                "youtube"
                            } else {
                                "twitch"
                            };
                            note = format!(
                                "{note} · {}",
                                t_args(
                                    cx,
                                    &format!("common.platforms.audience.{audience_key}"),
                                    &[("count", count)]
                                )
                            )
                            .into();
                        }
                    }
                }
            }
        }
        let platform = account.platform;
        h_flex()
            .id(("platform", platform as usize))
            .debug_selector(move || format!("platform-{}", key(platform)))
            .min_h(px(76.))
            .px(px(16.))
            .py(px(12.))
            .gap(px(16.))
            .items_center()
            .border_b_1()
            .border_color(p.border)
            .child(platform_mark(tag(platform), 44., cx))
            .child(
                // Shrinks so a long note wraps instead of pushing the buttons out of the row.
                v_flex()
                    .flex_1()
                    .min_w(px(0.))
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(name.clone()),
                    )
                    // The account name TipGG shows is untrusted: plain text.
                    .child(div().text_size(px(12.)).text_color(tone).child(note)),
            )
            .children(buttons)
            .into_any_element()
    }
}

impl Render for PlatformRows {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let accounts = self.mirror.read(cx).accounts.clone().unwrap_or_default();
        let mut ordered = accounts;
        ordered.sort_by_key(|account| {
            ORDER
                .iter()
                .position(|platform| *platform == account.platform)
        });
        v_flex()
            .id("platform-rows")
            .debug_selector(|| "platform-rows".into())
            .border_1()
            .border_color(p.border)
            .bg(p.surface)
            .children(ordered.iter().map(|account| self.row(account, p, cx)))
            .child(
                h_flex()
                    .min_h(px(76.))
                    .px(px(16.))
                    .py(px(12.))
                    .gap(px(16.))
                    .items_center()
                    .child(platform_mark("RTMP", 44., cx))
                    .child(
                        v_flex()
                            .flex_1()
                            .child(
                                div()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(t(cx, "common.platforms.custom.name")),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.text_2)
                                    .child(t(cx, "common.platforms.custom.note")),
                            ),
                    )
                    .child(
                        Button::new("custom-server")
                            .label(t(cx, "common.platforms.custom.action"))
                            .h(px(CONTROL_HEIGHT))
                            .on_click(|_, _, cx| {
                                navigate(Route::Settings(settings::Page::Stream), cx)
                            }),
                    ),
            )
            .children(self.error.clone().map(|message| {
                div()
                    .id("platform-error")
                    .debug_selector(|| "platform-error".into())
                    .p(px(12.))
                    .text_color(p.danger)
                    .child(message)
            }))
    }
}
