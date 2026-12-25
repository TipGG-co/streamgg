//! What the screens share about TipGG: the
//! account, the realtime connection and this session's tips as one entity, the sign-in control with
//! its pairing code, the sign-in prompt of a screen that needs an account, and the offline notice.
//!
//! Everything that came from TipGG (the handle, a supporter's name and message, the pairing
//! address) is untrusted text and is only ever put into elements as plain strings.

use std::future::Future;

use futures::channel::oneshot;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext, Context, Entity, Global, InteractiveElement, IntoElement, ParentElement,
    Render, SharedString, Styled, Subscription, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::{Disableable as _, h_flex, v_flex};

use super::error_text::error_text;
use super::states::loading;
use crate::app::{Route, navigate};
use crate::i18n::{t, t_args};
use crate::services::error::ServiceError;
use crate::services::handle::{AppHandle, ServiceEvents, spawn};
use crate::services::tipgg_alerts::{
    self, AlertAction, AlertControls, AlertControlsChanged, AlertFailure, TipggAlerts,
};
use crate::services::tipgg_auth::{
    AccountStatus, SignInFailure, TipggAccount, TipggAccountChanged, TipggAuth, cancel_sign_in,
    sign_in,
};
use crate::services::tipgg_realtime::{
    ConnectionState, RECENT_TIPS, TipConfirmed, TipggConnectionChanged, TipggRealtime,
    TipggTipConfirmed,
};
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, Palette};

/// Runs `future` on the services' runtime; the answer comes back through the receiver.
pub fn run_async<T: Send + 'static>(
    future: impl Future<Output = T> + Send + 'static,
) -> oneshot::Receiver<T> {
    let (answer, receiver) = oneshot::channel();
    spawn(async move {
        let _ = answer.send(future.await);
    });
    receiver
}

/// `Loading` is only the moment before the first account arrives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    Loading,
    SignedOut,
    Pairing,
    SignedIn,
}

/// Read-only mirror of the TipGG account, the connection and the tips received this session. The
/// services are the source of truth; nothing here holds a token.
pub struct TipggSession {
    /// `None` only before the session is built.
    pub account: Option<TipggAccount>,
    pub connection: ConnectionState,
    /// Newest first, at most [`RECENT_TIPS`].
    pub tips: Vec<TipConfirmed>,
    /// Tips confirmed while the stream ran, since it last started.
    pub live_tip_count: u32,
    /// Whether alerts are paused, and how the last tip-control action went.
    pub alerts: AlertControls,
    streaming: bool,
    _subscriptions: Vec<Subscription>,
}

struct Shared(Entity<TipggSession>);
impl Global for Shared {}

impl TipggSession {
    /// The one session; it starts mirroring when first asked for.
    pub fn global(cx: &mut App) -> Entity<Self> {
        if let Some(shared) = cx.try_global::<Shared>() {
            return shared.0.clone();
        }
        let session = cx.new(Self::new);
        cx.set_global(Shared(session.clone()));
        session
    }

    fn new(cx: &mut Context<Self>) -> Self {
        let mut subscriptions = Vec::new();
        let mut account = None;
        let mut connection = ConnectionState::Connecting;
        let mut tips = Vec::new();
        let mut alerts = AlertControls::default();
        if let Some(app) = AppHandle::try_global(cx).cloned() {
            account = app.try_state::<TipggAuth>().map(|auth| auth.account());
            if let Some(realtime) = app.try_state::<TipggRealtime>() {
                connection = realtime.get().state;
                tips = realtime.recent_tips();
            }
            if let Some(state) = app.try_state::<TipggAlerts>() {
                alerts = state.get();
            }
            let events = app.events().clone();
            subscriptions.push(cx.subscribe(&events, Self::account_changed));
            subscriptions.push(cx.subscribe(&events, Self::connection_changed));
            subscriptions.push(cx.subscribe(&events, Self::tip_confirmed));
            subscriptions.push(cx.subscribe(
                &events,
                |this, _, event: &AlertControlsChanged, cx| {
                    this.alerts = event.0;
                    cx.notify();
                },
            ));
        }
        let outputs = EngineState::global(cx).outputs.clone();
        let streaming = outputs.read(cx).outputs.stream != streamgg_engine::OutputState::Idle;
        subscriptions.push(cx.observe(&outputs, |this, outputs, cx| {
            let now = outputs.read(cx).outputs.stream != streamgg_engine::OutputState::Idle;
            if now && !this.streaming {
                this.live_tip_count = 0;
                cx.notify();
            }
            this.streaming = now;
        }));
        // If the account cannot be read at all, nobody is signed in: the screen offers sign-in.
        let account = account.or({
            Some(TipggAccount {
                status: AccountStatus::SignedOut,
                handle: None,
                display_name: None,
                page_url: None,
                page_published: false,
                pairing: None,
                sign_in_failure: None,
                offline: false,
            })
        });
        Self {
            account,
            connection,
            tips,
            live_tip_count: 0,
            alerts,
            streaming,
            _subscriptions: subscriptions,
        }
    }

    fn account_changed(
        &mut self,
        _: Entity<ServiceEvents>,
        event: &TipggAccountChanged,
        cx: &mut Context<Self>,
    ) {
        // Tips belong to the account that received them.
        if event.0.status != AccountStatus::SignedIn {
            self.tips.clear();
            self.live_tip_count = 0;
        }
        self.account = Some(event.0.clone());
        cx.notify();
    }

    fn connection_changed(
        &mut self,
        _: Entity<ServiceEvents>,
        event: &TipggConnectionChanged,
        cx: &mut Context<Self>,
    ) {
        self.connection = event.0.state;
        cx.notify();
    }

    fn tip_confirmed(
        &mut self,
        _: Entity<ServiceEvents>,
        event: &TipggTipConfirmed,
        cx: &mut Context<Self>,
    ) {
        self.tips.insert(0, event.0.clone());
        self.tips.truncate(RECENT_TIPS);
        self.live_tip_count += u32::from(self.streaming);
        cx.notify();
    }

    pub fn state(&self) -> SessionState {
        match self.account.as_ref().map(|account| account.status) {
            None => SessionState::Loading,
            Some(AccountStatus::SignedOut) => SessionState::SignedOut,
            Some(AccountStatus::Pairing) => SessionState::Pairing,
            Some(AccountStatus::SignedIn) => SessionState::SignedIn,
        }
    }

    pub fn handle(&self) -> Option<&str> {
        self.account.as_ref()?.handle.as_deref()
    }

    /// Signed in, but the last call to TipGG did not get through.
    pub fn offline(&self) -> bool {
        self.account.as_ref().is_some_and(|account| account.offline)
    }
}

/// Signed in but the realtime connection is not up: say so, and say that streaming is fine. Nothing when all is well.
pub fn offline_notice(session: &TipggSession, cx: &App) -> Option<gpui::AnyElement> {
    let p = Palette::global(cx);
    let offline = session.connection == ConnectionState::Offline || session.offline();
    if session.state() != SessionState::SignedIn
        || (session.connection == ConnectionState::Online && !offline)
    {
        return None;
    }
    let title = if session.connection == ConnectionState::Connecting && !offline {
        t(cx, "tipgg.offline.connecting")
    } else {
        t(cx, "tipgg.offline.title")
    };
    Some(
        v_flex()
            .id("tipgg-offline")
            .debug_selector(|| "tipgg-offline".into())
            .gap(px(4.))
            .p(px(12.))
            .border_1()
            .border_color(p.border_strong)
            .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(title))
            .when(offline, |this| {
                this.child(
                    div()
                        .text_size(px(12.))
                        .text_color(p.text_2)
                        .child(t(cx, "tipgg.offline.body")),
                )
            })
            .into_any_element(),
    )
}

/// A tip-control button. `Pause` becomes "Resume alerts" while they are paused.
pub fn alert_button(id: &'static str, action: AlertAction, cx: &mut App) -> Button {
    let session = TipggSession::global(cx).read(cx);
    let action = if action == AlertAction::Pause && session.alerts.paused {
        AlertAction::Resume
    } else {
        action
    };
    let key = match action {
        AlertAction::ReplayLast => "replay",
        AlertAction::Skip => "skip",
        AlertAction::Pause => "pause",
        AlertAction::Resume => "resume",
        AlertAction::SkipMedia => "skipVideo",
    };
    Button::new(id)
        .label(t(cx, &format!("tipControl.control.controls.{key}")))
        .disabled(session.state() != SessionState::SignedIn || session.alerts.pending)
        .h(px(CONTROL_HEIGHT))
        .debug_selector(move || id.to_string())
        .on_click(move |_, _, cx| {
            if let Some(app) = AppHandle::try_global(cx) {
                tipgg_alerts::run(app, action);
            }
        })
}

/// Under the tip-control buttons: why the last action did nothing, else that alerts are paused.
pub fn alert_status(cx: &mut App) -> Option<gpui::AnyElement> {
    let p = *Palette::global(cx);
    let alerts = TipggSession::global(cx).read(cx).alerts;
    let line = |id: &'static str, color, text| {
        div()
            .id(id)
            .debug_selector(move || id.to_string())
            .text_size(px(12.))
            .text_color(color)
            .child(text)
            .into_any_element()
    };
    if let Some(failure) = alerts.failure {
        let key = match failure {
            AlertFailure::NothingToDo => "nothingToDo",
            AlertFailure::Unsupported => "unsupported",
            AlertFailure::TooFast => "tooFast",
            AlertFailure::Other => "other",
        };
        let text = t(cx, &format!("tipControl.control.controls.failure.{key}"));
        return Some(line("alert-failure", p.danger, text));
    }
    alerts.paused.then(|| {
        let text = t(cx, "tipControl.control.controls.paused");
        line("alerts-paused", p.pending, text)
    })
}

/// "The code expires at 14:03." in the computer's time zone; nothing when TipGG's time is unreadable.
pub fn pairing_expiry(expires_at: &str, cx: &App) -> Option<SharedString> {
    let time = crate::components::format::parse_rfc3339_millis(expires_at)
        .map(crate::components::format::format_time)?;
    Some(t_args(
        cx,
        "tipgg.signIn.pairing.expires",
        &[("time", &time)],
    ))
}

/// The sign-in control: a button that starts the pairing, then the code the streamer approves on
/// TipGG's page, with Cancel (CLAUDE.md, Hard rules: never an embedded sign-in page).
pub struct SignIn {
    session: Entity<TipggSession>,
    pending: bool,
    error: Option<SharedString>,
    wide: bool,
    _observe: Subscription,
}

impl SignIn {
    pub fn new(wide: bool, cx: &mut Context<Self>) -> Self {
        let session = TipggSession::global(cx);
        Self {
            _observe: cx.observe(&session, |_, _, cx| cx.notify()),
            session,
            pending: false,
            error: None,
            wide,
        }
    }

    /// Starts the pairing: the system browser opens TipGG's approval page.
    pub fn start(&mut self, cx: &mut Context<Self>) {
        let Some(app) = AppHandle::try_global(cx).cloned() else {
            return;
        };
        self.pending = true;
        self.error = None;
        cx.notify();
        let answer = run_async(async move { sign_in(&app).await });
        cx.spawn(async move |this, cx| {
            let result = answer
                .await
                .unwrap_or_else(|_| Err(ServiceError::internal("sign-in was dropped".into())));
            this.update(cx, |this, cx| {
                this.pending = false;
                this.error = result.err().map(|error| match &error {
                    // The service's own message says why (not configured, the browser would not open).
                    ServiceError::Tipgg { message } => t_args(
                        cx,
                        "tipgg.signIn.unavailable.detail",
                        &[("message", message)],
                    ),
                    other => t_args(
                        cx,
                        "tipgg.signIn.error",
                        &[("message", &error_text(cx, other))],
                    ),
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if let Some(app) = AppHandle::try_global(cx).cloned() {
            let _ = cancel_sign_in(&app);
        }
    }
}

impl Render for SignIn {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let session = self.session.read(cx);
        let failure = session
            .account
            .as_ref()
            .and_then(|account| account.sign_in_failure);
        let pairing = session
            .account
            .as_ref()
            .and_then(|account| account.pairing.clone());
        if let (SessionState::Pairing, Some(code)) = (session.state(), pairing) {
            // The code and the address come from TipGG: plain text.
            return v_flex()
                .id("pairing")
                .debug_selector(|| "pairing".into())
                .gap(px(8.))
                .p(px(16.))
                .border_1()
                .border_color(p.border_strong)
                .child(div().child(t(cx, "tipgg.signIn.pairing.approve")))
                .child(
                    div()
                        .text_size(px(28.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(
                            code.user_code
                                .chars()
                                .map(String::from)
                                .collect::<Vec<_>>()
                                .join(" "),
                        ),
                )
                .child(loading(cx, t(cx, "tipgg.signIn.pairing.waiting")))
                .child(div().text_size(px(12.)).text_color(p.text_2).child(format!(
                    "{} {}",
                    t(cx, "tipgg.signIn.pairing.page"),
                    code.verification_url
                )))
                .children(
                    pairing_expiry(&code.expires_at, cx)
                        .map(|text| div().text_size(px(12.)).text_color(p.text_2).child(text)),
                )
                .child(
                    Button::new("pairing-cancel")
                        .label(t(cx, "tipgg.signIn.pairing.cancel"))
                        .h(px(CONTROL_HEIGHT))
                        .debug_selector(|| "pairing-cancel".into())
                        .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
                )
                .into_any_element();
        }
        let label = if self.pending {
            t(cx, "tipgg.signIn.waiting")
        } else if failure == Some(SignInFailure::Expired) {
            t(cx, "tipgg.signIn.tryAgain")
        } else {
            t(cx, "tipgg.signIn.button")
        };
        let help = if self.pending {
            t(cx, "tipgg.signIn.waitingHelp")
        } else {
            t(cx, "tipgg.signIn.newAccount")
        };
        let failure_text = failure.map(|failure| {
            let key = match failure {
                SignInFailure::Expired => "expired",
                SignInFailure::Failed => "failed",
                SignInFailure::Revoked => "revoked",
            };
            t(cx, &format!("tipgg.signIn.failure.{key}"))
        });
        v_flex()
            .gap(px(8.))
            .child(
                Button::new("tipgg-sign-in")
                    .primary()
                    .label(label)
                    .h(px(if self.wide { 52. } else { CONTROL_HEIGHT }))
                    .when(self.wide, |button| button.w_full())
                    .disabled(self.pending)
                    .debug_selector(|| "tipgg-sign-in".into())
                    .on_click(cx.listener(|this, _, _, cx| this.start(cx))),
            )
            .child(div().text_size(px(12.)).text_color(p.text_2).child(help))
            .children(self.error.clone().map(|error| {
                div()
                    .id("tipgg-sign-in-error")
                    .text_color(p.danger)
                    .child(error)
            }))
            .children(failure_text.map(|text| div().text_color(p.danger).child(text)))
            .into_any_element()
    }
}

/// A screen that is only the TipGG sign-in prompt while nobody is signed in (Overlays, Tips):
/// heading, sentence, the sign-in control and the way back to the Studio.
pub struct SignInPrompt {
    heading: SharedString,
    body: SharedString,
    sign_in: Entity<SignIn>,
}

impl SignInPrompt {
    pub fn new(heading: SharedString, body: SharedString, cx: &mut Context<Self>) -> Self {
        Self {
            heading,
            body,
            sign_in: cx.new(|cx| SignIn::new(true, cx)),
        }
    }
}

impl Render for SignInPrompt {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        v_flex()
            .id("signin-prompt")
            .debug_selector(|| "signin-prompt".into())
            .mx_auto()
            .w_full()
            .max_w(px(520.))
            .gap(px(16.))
            .py(px(48.))
            .px(px(24.))
            .child(
                div()
                    .text_size(px(26.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(self.heading.clone()),
            )
            .child(div().text_color(p.text_2).child(self.body.clone()))
            .child(self.sign_in.clone())
            .child(
                h_flex().child(
                    Button::new("back-to-studio")
                        .label(t(cx, "common.backToStudio"))
                        .h(px(CONTROL_HEIGHT))
                        .debug_selector(|| "back-to-studio".into())
                        .on_click(|_, _, cx| navigate(Route::HOME, cx)),
                ),
            )
    }
}
