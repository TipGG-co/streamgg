//! Settings › TipGG & accounts: the account, what StreamGG may do with
//! it, the widgets it can see and the Live Chat relay. The tokens stay in Rust; this shows states
//! and sends sign-in, sign-out, connect and disconnect.

use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext, ClipboardItem, Context, Entity, InteractiveElement, IntoElement,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Window,
    div, px,
};
use gpui_component::button::ButtonVariants;
use gpui_component::{Disableable, Sizable, h_flex, v_flex};

use super::session::{Session, State};
use super::ui::{Confirm, alert, button, empty_state, error_state, error_text, loading, note};
use crate::components::tipgg::pairing_expiry;
use crate::i18n::{t, t_args};
use crate::services::error::ServiceError;
use crate::services::handle;
use crate::services::live_chat::{self, ReaderState, RelayState};
use crate::services::tipgg_api::{self, ApiError, StreamggWidget};
use crate::services::tipgg_auth::{self, SignInFailure};
use crate::services::tipgg_config;
use crate::services::tipgg_realtime::ConnectionState;
use crate::services::{AppHandle, platforms};
use crate::theme::Palette;

/// Widget kinds TipGG's API names, with the label key of each. Anything else is shown as the raw
/// text TipGG sent.
fn widget_label_key(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "tip_alert" => "tipAlert",
        "activity_feed" => "recentTips",
        "tip_goal" => "goal",
        "leaderboard" => "leaderboard",
        "mediashare" => "mediashare",
        "poll" => "poll",
        "marathon" => "marathon",
        "spin_wheel" => "spinWheel",
        "running_text" => "runningText",
        "live_chat" => "liveChat",
        "qr" => "qrCode",
        "soundboard" => "soundboard",
        _ => return None,
    })
}

/// The profile's widgets from TipGG's StreamGG route, never their tokens. Nothing from one
/// account stays for the next one that signs in.
pub enum Widgets {
    /// Not asked for: nobody is signed in.
    Idle,
    Loading,
    Ready(Vec<StreamggWidget>),
    /// No answer from TipGG: signed out, unreachable or refused before sending.
    Unreachable,
    /// A TipGG feature a paired app cannot use yet.
    FeatureUnavailable,
    /// TipGG answered with an error.
    Refused,
}

pub struct WidgetsModel {
    pub state: Widgets,
}

impl WidgetsModel {
    pub fn new() -> Self {
        Self {
            state: Widgets::Idle,
        }
    }

    /// Asks TipGG for the widgets.
    pub fn load(&mut self, cx: &mut Context<Self>) {
        let Some(app) = AppHandle::try_global(cx).cloned() else {
            self.state = Widgets::Unreachable;
            return;
        };
        self.state = Widgets::Loading;
        cx.notify();
        // Tests feed the answer with `set`: an answer from the services' runtime would wake gpui's
        // test scheduler from a thread it does not run.
        if cfg!(test) {
            return;
        }
        let listing = handle::spawn(async move { tipgg_api::list_widgets(&app).await });
        cx.spawn(async move |this, cx| {
            let result = listing.await;
            this.update(cx, |model, cx| {
                model.state = match result {
                    Ok(Ok(widgets)) => Widgets::Ready(widgets),
                    Ok(Err(ApiError::Api { .. })) => Widgets::Refused,
                    Ok(Err(ApiError::Unavailable(ServiceError::TipggFeatureUnavailable))) => {
                        Widgets::FeatureUnavailable
                    }
                    _ => Widgets::Unreachable,
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.state = Widgets::Idle;
        cx.notify();
    }

    pub fn live_chat_widget(&self) -> Option<&StreamggWidget> {
        match &self.state {
            Widgets::Ready(list) => list.iter().find(|widget| widget.kind == "live_chat"),
            _ => None,
        }
    }

    #[cfg(test)]
    pub fn set(&mut self, state: Widgets, cx: &mut Context<Self>) {
        self.state = state;
        cx.notify();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tone {
    Neutral,
    Warning,
    Connected,
}

fn relay_tone(state: RelayState) -> Tone {
    match state {
        RelayState::Online => Tone::Connected,
        RelayState::Offline | RelayState::Revoked | RelayState::Replaced => Tone::Warning,
        _ => Tone::Neutral,
    }
}

fn reader_tone(state: ReaderState) -> Tone {
    match state {
        ReaderState::Reading => Tone::Connected,
        ReaderState::NotLinked
        | ReaderState::Relink
        | ReaderState::Limited
        | ReaderState::Retrying
        | ReaderState::Failed => Tone::Warning,
        _ => Tone::Neutral,
    }
}

fn key_of<T: serde::Serialize>(value: &T) -> String {
    super::destination::key_of(value)
}

/// A state in words, never by colour alone.
fn badge(text: SharedString, tone: Tone, cx: &App) -> impl IntoElement {
    let p = Palette::global(cx);
    let color = match tone {
        Tone::Connected => p.accent,
        Tone::Warning => p.pending,
        Tone::Neutral => p.text_soft,
    };
    div()
        .px(px(8.))
        .py(px(4.))
        .border_1()
        .border_color(if tone == Tone::Connected {
            p.accent_border
        } else {
            p.border_strong
        })
        .text_size(px(12.))
        .text_color(color)
        .child(text)
}

pub struct ConnectTipgg {
    session: Entity<Session>,
    widgets: Entity<WidgetsModel>,
    confirming: bool,
    signing_in: bool,
    cancelling: bool,
    sign_in_error: Option<SharedString>,
    sign_out_error: Option<SharedString>,
    copied: bool,
    page_error: Option<SharedString>,
    busy: bool,
    chat_error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

impl ConnectTipgg {
    #[cfg(test)]
    pub fn widgets_model(&self) -> Entity<WidgetsModel> {
        self.widgets.clone()
    }

    pub fn new(session: Entity<Session>, cx: &mut Context<Self>) -> Self {
        let widgets = cx.new(|_| WidgetsModel::new());
        let mut this = Self {
            _subscriptions: vec![
                cx.observe(&session, |this, _, cx| {
                    this.follow_sign_in(cx);
                    cx.notify();
                }),
                cx.observe(&widgets, |_, _, cx| cx.notify()),
            ],
            session,
            widgets,
            confirming: false,
            signing_in: false,
            cancelling: false,
            sign_in_error: None,
            sign_out_error: None,
            copied: false,
            page_error: None,
            busy: false,
            chat_error: None,
        };
        this.follow_sign_in(cx);
        this
    }

    /// The widgets are asked for while signed in, and forgotten when not.
    fn follow_sign_in(&mut self, cx: &mut Context<Self>) {
        let signed_in = self.session.read(cx).signed_in();
        self.widgets
            .update(cx, |widgets, cx| match (signed_in, &widgets.state) {
                (true, Widgets::Idle) => widgets.load(cx),
                (false, state) if !matches!(state, Widgets::Idle) => widgets.clear(cx),
                _ => {}
            });
    }

    fn sign_in(&mut self, cx: &mut Context<Self>) {
        let Some(app) = AppHandle::try_global(cx).cloned() else {
            return;
        };
        self.signing_in = true;
        self.sign_in_error = None;
        cx.notify();
        let pairing = handle::spawn(async move { tipgg_auth::sign_in(&app).await });
        cx.spawn(async move |this, cx| {
            let result = pairing.await;
            this.update(cx, |this, cx| {
                this.signing_in = false;
                this.sign_in_error = match result {
                    Ok(Err(error)) => Some(match &error {
                        // The service's own message says why (not configured, browser would not open).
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
                    }),
                    _ => None,
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn cancel_sign_in(&mut self, cx: &mut Context<Self>) {
        if let Some(app) = AppHandle::try_global(cx) {
            self.cancelling = true;
            let _ = tipgg_auth::cancel_sign_in(app);
            self.cancelling = false;
        }
        cx.notify();
    }

    fn sign_out(&mut self, cx: &mut Context<Self>) {
        self.confirming = false;
        self.sign_out_error = None;
        let Some(app) = AppHandle::try_global(cx).cloned() else {
            return;
        };
        let leaving = handle::spawn(async move { tipgg_auth::sign_out(&app).await });
        cx.spawn(async move |this, cx| {
            let result = leaving.await;
            this.update(cx, |this, cx| {
                if let Ok(Err(error)) = result {
                    this.sign_out_error = Some(error_text(cx, &error));
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn copy_link(&mut self, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.copied = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(1600))
                .await;
            this.update(cx, |this, cx| {
                this.copied = false;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn open(&mut self, url: Option<url::Url>, cx: &mut Context<Self>) {
        self.page_error = None;
        match (url, AppHandle::try_global(cx)) {
            (Some(url), Some(app)) => app.open_url(url.as_str()),
            _ => {
                self.page_error = Some(error_text(
                    cx,
                    &ServiceError::tipgg("TipGG's web address is not set".into()),
                ));
            }
        }
        cx.notify();
    }

    /// Runs a Live Chat change and shows why it was refused.
    fn chat<T: Send + 'static>(
        &mut self,
        call: impl FnOnce(AppHandle) -> handle_future::Call<T> + 'static,
        cx: &mut Context<Self>,
    ) {
        let Some(app) = AppHandle::try_global(cx).cloned() else {
            return;
        };
        self.busy = true;
        self.chat_error = None;
        cx.notify();
        let running = call(app);
        cx.spawn(async move |this, cx| {
            let result = running.await;
            this.update(cx, |this, cx| {
                this.busy = false;
                if let Ok(Err(error)) = result {
                    this.chat_error = Some(error_text(cx, &error));
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn overlay(&self, this: &Entity<Self>, cx: &App) -> Option<AnyElement> {
        self.confirming.then(|| {
            let (yes, no) = (this.clone(), this.clone());
            Confirm::new(
                "disconnect-tipgg",
                t(cx, "tipgg.connect.account.confirmTitle"),
                t(cx, "tipgg.connect.account.confirmBody"),
                t(cx, "tipgg.connect.account.confirmAction"),
                t(cx, "settings.cancel"),
                move |_, cx| yes.update(cx, |this, cx| this.sign_out(cx)),
                move |_, cx| {
                    no.update(cx, |this, cx| {
                        this.confirming = false;
                        cx.notify();
                    })
                },
            )
            .destructive()
            .into_any_element()
        })
    }
}

/// The type a Live Chat call hands back.
mod handle_future {
    use crate::services::error::ServiceError;

    pub type Call<T> = tokio::task::JoinHandle<Result<T, ServiceError>>;
}

fn panel(cx: &App) -> gpui::Div {
    let p = Palette::global(cx);
    v_flex().border_1().border_color(p.border).bg(p.surface)
}

impl ConnectTipgg {
    fn account_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = *Palette::global(cx);
        let a = |cx: &App, key: &str| t(cx, &format!("tipgg.connect.account.{key}"));
        let this = cx.entity();
        let session = self.session.read(cx);
        let state = session.state();
        let account = session.account.clone();
        let online = session.connection == ConnectionState::Online && !session.offline();
        let connecting = session.connection == ConnectionState::Connecting;
        let body: AnyElement =
            match state {
                State::Loading => loading(a(cx, "connecting"), 1, cx).into_any_element(),
                State::SignedIn => {
                    let handle = account.as_ref().and_then(|account| account.handle.clone());
                    // Untrusted text: the first character only, as plain text.
                    let initial = handle
                        .as_deref()
                        .and_then(|text| text.chars().next())
                        .map_or("G".to_owned(), |first| first.to_uppercase().to_string());
                    let confirm = this.clone();
                    v_flex()
                        .gap(px(12.))
                        .child(
                            h_flex()
                                .flex_wrap()
                                .items_center()
                                .gap(px(12.))
                                .child(
                                    div()
                                        .size(px(48.))
                                        .flex_none()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .bg(p.accent)
                                        .text_color(p.on_accent)
                                        .text_size(px(18.))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .child(initial),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .text_size(px(16.))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .debug_selector(|| "tipgg-handle".into())
                                        .child(handle.unwrap_or_else(|| {
                                            a(cx, "signedInFallback").to_string()
                                        })),
                                )
                                .child(badge(
                                    if online {
                                        a(cx, "connected")
                                    } else if connecting && !session.offline() {
                                        a(cx, "connecting")
                                    } else {
                                        a(cx, "offline")
                                    },
                                    if online {
                                        Tone::Connected
                                    } else {
                                        Tone::Neutral
                                    },
                                    cx,
                                ))
                                .child(button("tipgg-sign-out", a(cx, "signOut"), move |_, cx| {
                                    confirm.update(cx, |this, cx| {
                                        this.confirming = true;
                                        cx.notify();
                                    })
                                })),
                        )
                        .child(note(a(cx, "signOutHelp"), cx))
                        .children(
                            self.sign_out_error
                                .clone()
                                .map(|message| alert(message, cx)),
                        )
                        .into_any_element()
                }
                State::SignedOut | State::Pairing => v_flex()
                    .gap(px(12.))
                    .child(div().text_color(p.text_2).child(a(cx, "signedOutBody")))
                    .child(self.sign_in_prompt(cx))
                    .into_any_element(),
            };
        panel(cx)
            .gap(px(12.))
            .p(px(16.))
            .child(body)
            .into_any_element()
    }

    /// Sign-in pairs this app with TipGG: the system browser opens TipGG's approval page and the
    /// code shows here.
    fn sign_in_prompt(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = *Palette::global(cx);
        let s = |cx: &App, key: &str| t(cx, &format!("tipgg.signIn.{key}"));
        let this = cx.entity();
        let account = self.session.read(cx).account.clone();
        if let Some(pairing) = account.as_ref().and_then(|account| account.pairing.clone()) {
            let cancel = this.clone();
            return v_flex()
                .gap(px(8.))
                .p(px(16.))
                .border_1()
                .border_color(p.border_strong)
                .bg(p.ground)
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(s(cx, "pairing.approve")),
                )
                .child(
                    div()
                        .text_size(px(32.))
                        .debug_selector(|| "pairing-code".into())
                        .child(pairing.user_code),
                )
                .child(note(s(cx, "pairing.waiting"), cx))
                .child(
                    div()
                        .text_size(px(13.))
                        .text_color(p.text_soft)
                        .child(format!(
                            "{} {}",
                            s(cx, "pairing.page"),
                            pairing.verification_url
                        )),
                )
                .children(pairing_expiry(&pairing.expires_at, cx).map(|text| note(text, cx)))
                .child(
                    div().child(
                        button(
                            "tipgg-cancel-sign-in",
                            s(cx, "pairing.cancel"),
                            move |_, cx| cancel.update(cx, |this, cx| this.cancel_sign_in(cx)),
                        )
                        .disabled(self.cancelling),
                    ),
                )
                .into_any_element();
        }
        let failure = account.as_ref().and_then(|account| account.sign_in_failure);
        let sign_in = this.clone();
        v_flex()
            .gap(px(8.))
            .items_start()
            .child(
                button(
                    "tipgg-sign-in",
                    if self.signing_in {
                        s(cx, "waiting")
                    } else if failure == Some(SignInFailure::Expired) {
                        s(cx, "tryAgain")
                    } else {
                        s(cx, "button")
                    },
                    move |_, cx| sign_in.update(cx, |this, cx| this.sign_in(cx)),
                )
                .primary()
                .disabled(self.signing_in),
            )
            .child(note(
                s(
                    cx,
                    if self.signing_in {
                        "waitingHelp"
                    } else {
                        "newAccount"
                    },
                ),
                cx,
            ))
            .children(self.sign_in_error.clone().map(|message| {
                v_flex()
                    .gap(px(4.))
                    .p(px(12.))
                    .border_1()
                    .border_color(p.pending)
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(p.pending)
                            .child(s(cx, "unavailable.title")),
                    )
                    .child(note(s(cx, "unavailable.body"), cx))
                    .child(note(message, cx))
            }))
            .children(
                failure
                    .filter(|_| self.sign_in_error.is_none())
                    .map(|failure| alert(s(cx, &format!("failure.{}", key_of(&failure))), cx)),
            )
            .into_any_element()
    }

    /// The tip page as TipGG gives it: its address with Copy link, and while it is not public
    /// yet, one line saying so and the way to publish it. Tips reach the streamer either way.
    fn tip_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = *Palette::global(cx);
        let c = |cx: &App, key: &str| t(cx, &format!("common.tipPage.{key}"));
        let this = cx.entity();
        let account = self.session.read(cx).account.clone();
        let url = account
            .as_ref()
            .and_then(|account| account.page_url.clone());
        let published = account
            .as_ref()
            .is_some_and(|account| account.page_published);
        let (copy, publish) = (this.clone(), this.clone());
        let copy_text = url.clone();
        panel(cx)
            .p(px(16.))
            .gap(px(12.))
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        v_flex()
                            .min_w(px(0.))
                            .child(note(c(cx, "label"), cx))
                            .child(
                                div()
                                    .debug_selector(|| "tip-page-address".into())
                                    .truncate()
                                    .child(
                                        url.clone()
                                            .unwrap_or_else(|| c(cx, "noAddress").to_string()),
                                    ),
                            ),
                    )
                    .child(
                        button(
                            "copy-tip-page",
                            c(cx, if self.copied { "copied" } else { "copy" }),
                            move |_, cx| {
                                if let Some(text) = copy_text.clone() {
                                    copy.update(cx, |this, cx| this.copy_link(text, cx));
                                }
                            },
                        )
                        .disabled(url.is_none()),
                    ),
            )
            .children((url.is_some() && !published).then(|| {
                h_flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x(px(16.))
                    .gap_y(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_size(px(13.))
                            .text_color(p.text_2)
                            .child(c(cx, "notPublic")),
                    )
                    .child(button(
                        "publish-tip-page",
                        c(cx, "publish"),
                        move |_, cx| {
                            publish.update(cx, |this, cx| {
                                this.open(tipgg_config::creator_page_url(), cx)
                            })
                        },
                    ))
            }))
            .children(self.page_error.clone().map(|message| alert(message, cx)))
            .into_any_element()
    }

    /// Signed in but the realtime connection is not up: say so, and say that streaming is fine.
    fn offline_notice(&self, cx: &App) -> Option<AnyElement> {
        let session = self.session.read(cx);
        if !session.signed_in()
            || (session.connection == ConnectionState::Online && !session.offline())
        {
            return None;
        }
        let p = Palette::global(cx);
        let offline = session.connection == ConnectionState::Offline || session.offline();
        Some(
            v_flex()
                .debug_selector(|| "tipgg-offline".into())
                .gap(px(4.))
                .px(px(12.))
                .py(px(8.))
                .border_1()
                .border_color(p.border_strong)
                .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(
                    if session.connection == ConnectionState::Connecting && !session.offline() {
                        t(cx, "tipgg.offline.connecting")
                    } else {
                        t(cx, "tipgg.offline.title")
                    },
                ))
                .children(offline.then(|| note(t(cx, "tipgg.offline.body"), cx)))
                .into_any_element(),
        )
    }

    fn capabilities(&self, cx: &App) -> AnyElement {
        let p = Palette::global(cx);
        let column =
            |group: &'static str, items: [&'static str; 3], border: bool| {
                let title = t(cx, &format!("tipgg.connect.{group}.title"));
                v_flex()
                    .flex_1()
                    .min_w(px(220.))
                    .p(px(16.))
                    .gap(px(12.))
                    .when(border, |this| this.border_l_1().border_color(p.border))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(title.to_uppercase()),
                    )
                    .children(items.into_iter().map(|item| {
                        h_flex()
                            .gap(px(12.))
                            .child(
                                crate::components::icon(
                                    if group == "can" { "check" } else { "close" },
                                    16.,
                                )
                                .mt(px(3.))
                                .text_color(if group == "can" { p.accent } else { p.text_2 }),
                            )
                            .child(div().child(t(cx, &format!("tipgg.connect.{group}.{item}"))))
                    }))
            };
        h_flex()
            .flex_wrap()
            .border_1()
            .border_color(p.border)
            .bg(p.surface)
            .child(column("can", ["widgets", "tips", "session"], false))
            .child(column("cant", ["payouts", "profile", "payments"], true))
            .into_any_element()
    }

    fn live_chat_panel(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = *Palette::global(cx);
        let l = |cx: &App, key: &str| t(cx, &format!("tipgg.connect.liveChat.{key}"));
        let this = cx.entity();
        let status = self.session.read(cx).live_chat.clone().unwrap_or_default();
        let connected = status.widget_id.is_some();
        let relay = status.relay;
        let needs_reconnect = matches!(relay, RelayState::Revoked | RelayState::Replaced);
        let needs_link = [status.youtube, status.twitch]
            .iter()
            .any(|reader| matches!(reader, ReaderState::NotLinked | ReaderState::Relink));
        let busy = self.busy;
        let widget = self
            .widgets
            .read(cx)
            .live_chat_widget()
            .map(|widget| widget.id.clone());

        let body: AnyElement = if connected {
            let rows = |label: SharedString, state: SharedString, tone: Tone| {
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(div().child(label))
                    .child(badge(state, tone, cx))
            };
            let (reconnect, link, disconnect) = (this.clone(), this.clone(), this.clone());
            let widget_id = status.widget_id.clone().unwrap_or_default();
            v_flex()
                .gap(px(12.))
                .child(
                    v_flex()
                        .gap(px(8.))
                        .child(rows(
                            l(cx, "relay"),
                            l(cx, &format!("relayState.{}", key_of(&relay))),
                            relay_tone(relay),
                        ))
                        .child(rows(
                            "YouTube".into(),
                            l(cx, &format!("readerState.{}", key_of(&status.youtube))),
                            reader_tone(status.youtube),
                        ))
                        .child(rows(
                            "Twitch".into(),
                            l(cx, &format!("readerState.{}", key_of(&status.twitch))),
                            reader_tone(status.twitch),
                        )),
                )
                .children(
                    needs_reconnect.then(|| note(l(cx, &format!("help.{}", key_of(&relay))), cx)),
                )
                .children(needs_link.then(|| note(l(cx, "help.link"), cx)))
                .child(
                    h_flex()
                        .flex_wrap()
                        .gap(px(12.))
                        .children(needs_reconnect.then(|| {
                            button("live-chat-reconnect", l(cx, "reconnect"), move |_, cx| {
                                let id = widget_id.clone();
                                reconnect.update(cx, |this, cx| {
                                    this.chat(
                                        move |app| {
                                            handle::spawn(async move {
                                                live_chat::connect(&app, id).await
                                            })
                                        },
                                        cx,
                                    )
                                })
                            })
                            .primary()
                            .disabled(busy)
                        }))
                        .children(needs_link.then(|| {
                            button(
                                "live-chat-integrations",
                                l(cx, "openIntegrations"),
                                move |_, cx| {
                                    link.update(cx, |this, cx| {
                                        this.chat(
                                            move |app| {
                                                handle::spawn(
                                                    async move { platforms::open_tipgg(&app) },
                                                )
                                            },
                                            cx,
                                        )
                                    })
                                },
                            )
                            .disabled(busy)
                        }))
                        .child(
                            button("live-chat-disconnect", l(cx, "disconnect"), move |_, cx| {
                                disconnect.update(cx, |this, cx| {
                                    this.chat(
                                        move |app| {
                                            handle::spawn(
                                                async move { live_chat::disconnect(&app) },
                                            )
                                        },
                                        cx,
                                    )
                                })
                            })
                            .disabled(busy),
                        ),
                )
                .into_any_element()
        } else {
            match &self.widgets.read(cx).state {
                Widgets::Idle | Widgets::Loading => {
                    loading(l(cx, "loading"), 1, cx).into_any_element()
                }
                Widgets::Unreachable => self.query_error(
                    l(cx, "errorTitle"),
                    l(cx, "errorBody"),
                    true,
                    "live-chat-retry",
                    cx,
                ),
                Widgets::FeatureUnavailable => self.feature_unavailable(cx),
                Widgets::Refused => self.query_error(
                    l(cx, "errorTitle"),
                    l(cx, "errorBody"),
                    false,
                    "live-chat-retry",
                    cx,
                ),
                Widgets::Ready(_) => match widget {
                    Some(id) => {
                        let connect = this.clone();
                        v_flex()
                            .gap(px(8.))
                            .items_start()
                            .child(
                                button("live-chat-connect", l(cx, "connect"), move |_, cx| {
                                    let id = id.clone();
                                    connect.update(cx, |this, cx| {
                                        this.chat(
                                            move |app| {
                                                handle::spawn(async move {
                                                    live_chat::connect(&app, id).await
                                                })
                                            },
                                            cx,
                                        )
                                    })
                                })
                                .primary()
                                .disabled(busy),
                            )
                            .child(note(l(cx, "connectHelp"), cx))
                            .into_any_element()
                    }
                    None => {
                        empty_state(l(cx, "emptyTitle"), l(cx, "emptyBody"), cx).into_any_element()
                    }
                },
            }
        };
        panel(cx)
            .gap(px(12.))
            .p(px(16.))
            .child(
                v_flex()
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(l(cx, "title").to_uppercase()),
                    )
                    .child(
                        div()
                            .mt(px(8.))
                            .max_w(px(520.))
                            .text_color(p.text_soft)
                            .child(l(cx, "body")),
                    ),
            )
            .child(body)
            .children(self.chat_error.clone().map(|message| alert(message, cx)))
            .into_any_element()
    }

    /// A failed TipGG query. Signed out or unreachable reads as "TipGG offline"; an answer that
    /// says no uses the screen's own wording. Retry asks again.
    fn query_error(
        &self,
        title: SharedString,
        body: SharedString,
        unavailable: bool,
        id: &'static str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let retry = self.widgets.clone();
        let (title, body) = if unavailable {
            (
                t(cx, "tipgg.offline.title"),
                t(cx, "tipgg.offline.unreachable"),
            )
        } else {
            (title, body)
        };
        v_flex()
            .gap(px(8.))
            .items_start()
            .child(error_state(title, body, cx))
            .child(
                button(id, t(cx, "tipgg.connect.widgets.retry"), move |_, cx| {
                    retry.update(cx, |widgets, cx| widgets.load(cx))
                })
                .small(),
            )
            .into_any_element()
    }

    /// The state for a TipGG feature a paired StreamGG cannot use yet. No retry: asking again
    /// gets the same answer.
    fn feature_unavailable(&self, cx: &App) -> AnyElement {
        let p = Palette::global(cx);
        v_flex()
            .gap(px(4.))
            .px(px(12.))
            .py(px(12.))
            .border_1()
            .border_color(p.border_strong)
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(t(cx, "tipgg.featureUnavailable.title")),
            )
            .child(note(t(cx, "tipgg.featureUnavailable.body"), cx))
            .into_any_element()
    }

    fn widgets_panel(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = *Palette::global(cx);
        let w = |cx: &App, key: &str| t(cx, &format!("tipgg.connect.widgets.{key}"));
        let studio = cx.entity();
        let body: AnyElement = match &self.widgets.read(cx).state {
            Widgets::Idle | Widgets::Loading => div()
                .p(px(16.))
                .child(loading(w(cx, "loading"), 1, cx))
                .into_any_element(),
            Widgets::Unreachable => div()
                .p(px(16.))
                .child(self.query_error(
                    w(cx, "errorTitle"),
                    w(cx, "errorBody"),
                    true,
                    "widgets-retry",
                    cx,
                ))
                .into_any_element(),
            Widgets::Refused => div()
                .p(px(16.))
                .child(self.query_error(
                    w(cx, "errorTitle"),
                    w(cx, "errorBody"),
                    false,
                    "widgets-retry",
                    cx,
                ))
                .into_any_element(),
            Widgets::FeatureUnavailable => div()
                .p(px(16.))
                .child(self.feature_unavailable(cx))
                .into_any_element(),
            Widgets::Ready(list) if list.is_empty() => div()
                .p(px(16.))
                .child(
                    v_flex()
                        .gap(px(8.))
                        .items_start()
                        .child(empty_state(w(cx, "emptyTitle"), w(cx, "emptyBody"), cx))
                        .child(
                            button("open-studio", w(cx, "openStudio"), move |_, cx| {
                                studio.update(cx, |this, cx| {
                                    this.open(tipgg_config::studio_url(), cx)
                                })
                            })
                            .small(),
                        ),
                )
                .into_any_element(),
            Widgets::Ready(list) => v_flex()
                .child(
                    h_flex()
                        .flex_wrap()
                        .gap_x(px(12.))
                        .px(px(16.))
                        .py(px(12.))
                        .children(list.iter().map(|widget| {
                            div()
                                .min_h(px(44.))
                                .min_w(px(190.))
                                .flex()
                                .items_center()
                                // A kind StreamGG does not know is TipGG's own identifier, shown as text.
                                .child(match widget_label_key(&widget.kind) {
                                    Some(key) => {
                                        t(cx, &format!("tipgg.connect.widgets.kinds.{key}"))
                                    }
                                    None => widget.kind.clone().into(),
                                })
                        })),
                )
                .child(
                    div()
                        .p(px(16.))
                        .border_t_1()
                        .border_color(p.border)
                        .child(note(w(cx, "addHint"), cx)),
                )
                .into_any_element(),
        };
        v_flex()
            .min_w(px(0.))
            .flex_basis(px(440.))
            .flex_grow_1()
            .flex_shrink_1()
            .border_1()
            .border_color(p.accent_border)
            .bg(p.surface)
            .child(
                div()
                    .p(px(16.))
                    .border_b_1()
                    .border_color(p.accent_border)
                    .bg(p.accent_tint)
                    .text_size(px(16.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(w(cx, "title")),
            )
            .child(body)
            .into_any_element()
    }
}

impl Render for ConnectTipgg {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let this = cx.entity();
        let signed_in = self.session.read(cx).state() == State::SignedIn;
        let c = |cx: &App, key: &str| t(cx, &format!("tipgg.connect.{key}"));
        let account = self.account_panel(cx);
        let tip_page = signed_in.then(|| self.tip_page(cx));
        let offline = signed_in.then(|| self.offline_notice(cx)).flatten();
        let capabilities = self.capabilities(cx);
        let live_chat = signed_in.then(|| self.live_chat_panel(cx));
        let widgets = signed_in.then(|| self.widgets_panel(cx));
        let overlay = self.overlay(&this, cx);
        div()
            .relative()
            .size_full()
            .child(
                div()
                    .id("settings-page")
                    .size_full()
                    .overflow_y_scroll()
                    .child(
                        h_flex()
                            .flex_wrap()
                            .items_start()
                            .content_start()
                            .gap(px(28.))
                            .px(px(32.))
                            .pt(px(32.))
                            .pb(px(40.))
                            .child(
                                v_flex()
                                    .min_w(px(0.))
                                    .flex_basis(px(480.))
                                    .flex_grow_1()
                                    .gap(px(20.))
                                    .child(
                                        v_flex()
                                            .child(
                                                div()
                                                    .text_size(px(12.))
                                                    .text_color(p.accent)
                                                    .child(c(cx, "eyebrow")),
                                            )
                                            .child(
                                                div()
                                                    .mt(px(12.))
                                                    .text_size(px(34.))
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .child(c(cx, "heading")),
                                            )
                                            .child(
                                                div()
                                                    .mt(px(12.))
                                                    .max_w(px(520.))
                                                    .text_size(px(15.))
                                                    .text_color(p.text_soft)
                                                    .child(c(cx, "body")),
                                            ),
                                    )
                                    .child(account)
                                    .children(tip_page)
                                    .children(offline)
                                    .child(capabilities)
                                    .children(live_chat),
                            )
                            .children(widgets),
                    ),
            )
            .children(overlay)
    }
}
