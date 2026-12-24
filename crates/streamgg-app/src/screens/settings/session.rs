//! What Settings shows of TipGG: the account, the connection, the platform accounts and the Live
//! Chat relay. Read once from the services' state, then
//! followed by their events; the services stay the source of truth.

use gpui::{Context, Subscription};

use crate::services::live_chat::{LiveChat, LiveChatChanged, LiveChatStatus};
use crate::services::platforms::{PlatformAccount, PlatformAccountsChanged, Platforms};
use crate::services::tipgg_auth::{AccountStatus, TipggAccount, TipggAccountChanged, TipggAuth};
use crate::services::tipgg_realtime::{ConnectionState, TipggConnectionChanged, TipggRealtime};
use crate::services::{AppHandle, ServiceEvents};

/// Where the TipGG sign-in stands, as screens need it. `Loading` is only the moment before the
/// first snapshot; when the account cannot be read at all it counts as signed out, so the screen
/// offers sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Loading,
    SignedOut,
    Pairing,
    SignedIn,
}

pub struct Session {
    /// `None` until the first snapshot.
    pub account: Option<TipggAccount>,
    pub connection: ConnectionState,
    /// `None` until the first snapshot.
    pub platforms: Option<Vec<PlatformAccount>>,
    pub live_chat: Option<LiveChatStatus>,
    /// Whether the services' state could not be read at all.
    unreadable: bool,
    _subscriptions: Vec<Subscription>,
}

impl Session {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let mut session = Self {
            account: None,
            connection: ConnectionState::Connecting,
            platforms: None,
            live_chat: None,
            unreadable: false,
            _subscriptions: Vec::new(),
        };
        let Some(app) = AppHandle::try_global(cx).cloned() else {
            session.unreadable = true;
            return session;
        };
        let events = app.events().clone();
        session._subscriptions = vec![
            cx.subscribe(
                &events,
                |this, _: gpui::Entity<ServiceEvents>, event: &TipggAccountChanged, cx| {
                    this.account = Some(event.0.clone());
                    cx.notify();
                },
            ),
            cx.subscribe(
                &events,
                |this, _: gpui::Entity<ServiceEvents>, event: &TipggConnectionChanged, cx| {
                    this.connection = event.0.state;
                    cx.notify();
                },
            ),
            cx.subscribe(
                &events,
                |this, _: gpui::Entity<ServiceEvents>, event: &PlatformAccountsChanged, cx| {
                    this.platforms = Some(event.0.clone());
                    cx.notify();
                },
            ),
            cx.subscribe(
                &events,
                |this, _: gpui::Entity<ServiceEvents>, event: &LiveChatChanged, cx| {
                    this.live_chat = Some(event.0.clone());
                    cx.notify();
                },
            ),
        ];
        // Subscribed first, read second: an event that arrives meanwhile is newer than the read.
        match app.try_state::<TipggAuth>() {
            Some(auth) => {
                session.account.get_or_insert_with(|| auth.account());
            }
            None => session.unreadable = true,
        }
        if let Some(realtime) = app.try_state::<TipggRealtime>() {
            session.connection = realtime.get().state;
        }
        if let Some(platforms) = app.try_state::<Platforms>() {
            session
                .platforms
                .get_or_insert_with(|| platforms.accounts());
        }
        if let Some(chat) = app.try_state::<LiveChat>() {
            session.live_chat.get_or_insert_with(|| chat.status());
        }
        session
    }

    pub fn state(&self) -> State {
        match &self.account {
            Some(account) => match account.status {
                AccountStatus::SignedOut => State::SignedOut,
                AccountStatus::Pairing => State::Pairing,
                AccountStatus::SignedIn => State::SignedIn,
            },
            None if self.unreadable => State::SignedOut,
            None => State::Loading,
        }
    }

    pub fn signed_in(&self) -> bool {
        self.state() == State::SignedIn
    }

    /// Signed in, but the realtime connection is not up or the last call did not get through.
    pub fn offline(&self) -> bool {
        self.account.as_ref().is_some_and(|account| account.offline)
    }

    /// The account changed from outside the services (a test).
    #[cfg(test)]
    pub fn set_account(&mut self, account: TipggAccount, cx: &mut Context<Self>) {
        self.account = Some(account);
        cx.notify();
    }
}
