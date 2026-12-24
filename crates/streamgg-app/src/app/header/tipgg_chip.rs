//! Header slot: the TipGG connection chip. Signed out it starts
//! sign-in: the browser opens TipGG's approval page and a popover under the chip shows the code,
//! the waiting state, Cancel and Try again. The popover closes on success, Escape or Cancel. Signed
//! in the chip shows the account handle (the tip count while the stream runs), or "TipGG offline"
//! while the realtime connection is down. The handle is untrusted text.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Anchor, AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement, Render,
    SharedString, Styled, Subscription, Window, div, px,
};
use gpui_component::button::Button;
use gpui_component::popover::Popover;

use crate::app::{Route, navigate};
use crate::components::tipgg::{SessionState, SignIn, TipggSession};
use crate::i18n::{t, t_args};
use crate::screens::go_live::is_running;
use crate::screens::settings;
use crate::services::tipgg_realtime::ConnectionState;
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, Palette};

pub struct TipGGChip {
    session: Entity<TipggSession>,
    sign_in: Entity<SignIn>,
    open: bool,
    was: SessionState,
    _subscriptions: Vec<Subscription>,
}

impl TipGGChip {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let session = TipggSession::global(cx);
        let outputs = EngineState::global(cx).outputs.clone();
        let was = session.read(cx).state();
        Self {
            sign_in: cx.new(|cx| SignIn::new(false, cx)),
            _subscriptions: vec![
                cx.observe(&session, |this, session, cx| {
                    let (now, failure) = {
                        let session = session.read(cx);
                        (
                            session.state(),
                            session
                                .account
                                .as_ref()
                                .and_then(|account| account.sign_in_failure),
                        )
                    };
                    // Signed in, or Cancel (pairing ended with no failure to show). An expired
                    // code stays open on Try again.
                    if now == SessionState::SignedIn
                        || (this.was == SessionState::Pairing
                            && now == SessionState::SignedOut
                            && failure.is_none())
                    {
                        this.open = false;
                    }
                    this.was = now;
                    cx.notify();
                }),
                cx.observe(&outputs, |_, _, cx| cx.notify()),
            ],
            session,
            open: false,
            was,
        }
    }

    /// Signed out: starts the pairing and opens the popover. A sign-in that cannot start says why
    /// in Settings › TipGG.
    fn press(&mut self, cx: &mut Context<Self>) {
        if self.session.read(cx).state() == SessionState::SignedOut {
            self.sign_in.update(cx, |sign_in, cx| sign_in.start(cx));
        }
        self.open = true;
        cx.notify();
    }

    /// The chip's words.
    pub fn label(&self, cx: &gpui::App) -> SharedString {
        let session = self.session.read(cx);
        let live = is_running(EngineState::global(cx).outputs.read(cx).outputs.stream);
        let offline = session.state() == SessionState::SignedIn
            && (session.connection == ConnectionState::Offline || session.offline());
        match session.state() {
            SessionState::Pairing => t(cx, "common.header.tipggSigningIn"),
            SessionState::SignedIn if offline => t(cx, "common.header.tipggOffline"),
            SessionState::SignedIn if live => t_args(
                cx,
                "common.header.tipggLiveTips",
                &[("count", &session.live_tip_count)],
            ),
            SessionState::SignedIn => match session.handle() {
                Some(handle) => t_args(cx, "common.header.tipggHandle", &[("handle", &handle)]),
                None => t(cx, "common.header.tipggSignedIn"),
            },
            _ => t(cx, "common.header.tipggSignIn"),
        }
    }
}

impl Render for TipGGChip {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let state = self.session.read(cx).state();
        let label = self.label(cx);
        let offline = state == SessionState::SignedIn
            && (self.session.read(cx).connection == ConnectionState::Offline
                || self.session.read(cx).offline());
        let chip = |id: &'static str| {
            Button::new(id)
                .h(px(CONTROL_HEIGHT))
                .border_1()
                .border_color(p.accent_border)
                .bg(p.accent_tint)
                .text_color(p.accent)
                .debug_selector(move || id.to_string())
        };
        if matches!(state, SessionState::SignedOut | SessionState::Pairing) {
            return Popover::new("tipgg-chip-popover")
                .anchor(Anchor::TopRight)
                .open(self.open)
                .on_open_change(cx.listener(|this, open: &bool, _, cx| {
                    this.open = *open;
                    cx.notify();
                }))
                .trigger(
                    chip("tipgg-chip")
                        .label(label)
                        .on_click(cx.listener(|this, _, _, cx| this.press(cx))),
                )
                .child(div().w(px(344.)).child(self.sign_in.clone()))
                .into_any_element();
        }
        chip("tipgg-chip")
            .label(label)
            .when(state == SessionState::SignedIn, |button| {
                button.text_color(if offline { p.text_soft } else { p.accent })
            })
            .on_click(|_, _, cx| navigate(Route::Settings(settings::Page::Tipgg), cx))
            .into_any_element()
    }
}
