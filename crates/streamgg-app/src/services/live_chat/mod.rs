//! Live Chat (TipGG owner decision 2026-12-02). While the stream is live, StreamGG reads the streamer's YouTube and
//! Twitch chat with each platform's official API ([`youtube`], [`twitch`]) and relays every line to TipGG
//! realtime's `GET /connector` ([`relay`]), which shows it on the overlays of the profile's Live Chat widget. Kick
//! chat reaches TipGG through Kick's webhooks and TikTok has none, so neither is read here.
//!
//! A chat line is display text: it is never logged, stored or turned into a tip, and a Super Chat amount is only
//! words. Lines live in memory between a reader and the relay and are dropped, not queued, while the relay is
//! offline. The connector token sits in the OS keychain ([`tipgg_auth::CHAT_CONNECTOR`]) and is issued only when
//! the streamer connects a widget.
//!
//! The Studio's Chat panel shows the same lines ([`ChatReceived`]) once it has been opened ([`show_in_app`]):
//! the readers then run while live even without a widget. From the panel the streamer sends a message to the
//! YouTube chat, deletes one, or times out or bans its author ([`youtube::send_message`] and the calls beside it).
//!
//! The UI mirrors [`LiveChatStatus`] (never a token) through `LiveChatChanged`.

mod relay;
mod twitch;
mod youtube;

pub use youtube::{Ban, ChatFailure, ban, delete_message, send_message};

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::services::AppHandle;
use serde::{Deserialize, Serialize};
use serde_json::json;
use streamgg_engine::{Change, ChangeSet, OutputState};
use tokio::sync::{mpsc, watch};

use crate::services::db::Store;
use crate::services::error::ServiceError;
use crate::services::keychain;
use crate::services::platforms::Platform;
use crate::services::settings::StreamService;
use crate::services::tipgg_api;
use crate::services::tipgg_auth::{
    self, AccessError, AccountStatus, CHAT_CONNECTOR, PlatformAccess, Secret, TipggAccount,
    TipggAuth,
};
use crate::services::tipgg_config;

/// Lines waiting for the relay; past this a reader drops new ones (about three seconds at the gateway's cap).
const LINE_BUFFER: usize = 64;
/// TipGG's gateway relays at most this many chat lines per second and drops the rest.
const LINES_PER_SECOND: u32 = 20;
/// The gateway's limits for a connector chat message (`ConnectorChatMessage`, `ChatMaxBytes`).
const MAX_AUTHOR: usize = 40;
const MAX_TEXT: usize = 300;
const MAX_DETAIL: usize = 40;
const MAX_FRAME: usize = 2048;
const MAX_ID: usize = 128;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RelayState {
    /// No TipGG Live Chat widget is connected.
    #[default]
    Off,
    /// A widget is connected; the relay starts when the stream goes live.
    Waiting,
    Connecting,
    Online,
    /// The gateway dropped; retrying with backoff. Chat read meanwhile is dropped.
    Offline,
    /// TipGG revoked the chat token (a newer one was issued, or the owner revoked it): connect again.
    Revoked,
    /// Another app connected with this chat token and replaced this one: connect again to take it back.
    Replaced,
    /// This build has no TipGG realtime URL.
    NotConfigured,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReaderState {
    /// Not live, no stream destination for this platform, or nothing shows the chat (no Live Chat widget is
    /// connected and the Chat panel was never opened).
    #[default]
    Off,
    Connecting,
    Reading,
    /// YouTube: the linked channel has no live broadcast with a chat yet; checked again shortly.
    NoBroadcast,
    /// The platform is not linked on TipGG.
    NotLinked,
    /// The platform refused the lent token or it lacks the chat scope: link it again on TipGG.
    Relink,
    /// The platform's quota or rate limit; retrying later.
    Limited,
    /// A network or platform error; retrying with backoff.
    Retrying,
    /// Stopped on something retrying cannot fix (the platform removed the API version, say).
    Failed,
}

/// What the UI shows in Settings › TipGG & accounts › Live Chat.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveChatStatus {
    /// The connected Live Chat widget.
    pub widget_id: Option<String>,
    pub relay: RelayState,
    pub youtube: ReaderState,
    pub twitch: ReaderState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveChatChanged(pub LiveChatStatus);

impl gpui::EventEmitter<LiveChatChanged> for crate::services::ServiceEvents {}

/// The connected widget. `token` is `None` after TipGG revoked or replaced it, until the streamer connects again.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Setup {
    widget_id: String,
    token: Option<Secret>,
}

/// Managed Live Chat state.
pub struct LiveChat {
    status: watch::Sender<LiveChatStatus>,
    streaming: watch::Sender<bool>,
    setup: watch::Sender<Option<Setup>>,
    /// The Studio's Chat panel was opened: chat is read for it from now on.
    panel: watch::Sender<bool>,
    /// The chat of the YouTube broadcast being read, for sending and moderating.
    youtube_chat: watch::Sender<Option<String>>,
}

impl LiveChat {
    pub fn status(&self) -> LiveChatStatus {
        self.status.borrow().clone()
    }
}

// ---------------------------------------------------------------------------------------------
// Chat lines.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Chat,
    SuperChat,
    Gift,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Badge {
    Owner,
    Moderator,
    Member,
    Subscriber,
    Verified,
    Vip,
}

/// One line read from a platform's chat. Every field is untrusted platform text; empty means absent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatLine {
    pub platform: Platform,
    pub id: String,
    pub author: String,
    /// The author's ID on the platform (a YouTube channel ID), for moderation; empty when unknown.
    pub author_id: String,
    pub text: String,
    pub kind: Kind,
    /// The Super Chat amount or the gift and count, as the platform words it.
    pub detail: String,
    pub badges: Vec<Badge>,
}

/// A line for the Studio's Chat panel, cleaned and cut as the relay's are. Never logged or stored.
#[derive(Debug, Clone)]
pub struct ChatReceived(pub ChatLine);

impl gpui::EventEmitter<ChatReceived> for crate::services::ServiceEvents {}

impl ChatLine {
    /// The line as the Chat panel shows it: cleaned and cut like the relay's, `None` when nothing is left.
    fn for_panel(&self) -> Option<Self> {
        let line = Self {
            author: clean(&self.author, MAX_AUTHOR),
            text: clean(&self.text, MAX_TEXT),
            detail: clean(&self.detail, MAX_DETAIL),
            ..self.clone()
        };
        let empty = line.author.is_empty() || (line.text.is_empty() && line.detail.is_empty());
        (!empty).then_some(line)
    }

    /// The `chat` message TipGG's `/connector` takes (`ConnectorChatMessage`), checked as the gateway checks it so
    /// a line it would drop does not use up the rate cap. `None` when it would be dropped.
    fn to_message(&self, at_ms: u64) -> Option<String> {
        let author = clean(&self.author, MAX_AUTHOR);
        let text = clean(&self.text, MAX_TEXT);
        let detail = clean(&self.detail, MAX_DETAIL);
        let complete = match self.kind {
            Kind::Chat => !text.is_empty(),
            Kind::SuperChat | Kind::Gift => !detail.is_empty(),
        };
        if author.is_empty() || !complete {
            return None;
        }
        let kind = match self.kind {
            Kind::Chat => "chat",
            Kind::SuperChat => "super_chat",
            Kind::Gift => "gift",
        };
        let badges: Vec<&str> = self
            .badges
            .iter()
            .map(|badge| match badge {
                Badge::Owner => "owner",
                Badge::Moderator => "moderator",
                Badge::Member => "member",
                Badge::Subscriber => "subscriber",
                Badge::Verified => "verified",
                Badge::Vip => "vip",
            })
            .take(5)
            .collect();
        let mut message = json!({
            "type": "chat",
            "platform": self.platform.tipgg_name(),
            "id": message_id(&self.id),
            "author": author,
            "kind": kind,
            "at": at_ms,
            "badges": badges,
        });
        if !text.is_empty() && self.kind != Kind::Gift {
            message["text"] = text.into();
        }
        if !detail.is_empty() && self.kind != Kind::Chat {
            message["detail"] = detail.into();
        }
        let message = message.to_string();
        (message.len() <= MAX_FRAME).then_some(message)
    }
}

/// As TipGG's gateway cleans chat: control characters (line breaks included) and the bidirectional formatting
/// characters that could reorder text on stream are removed, then the text is cut to `max` characters.
fn clean(raw: &str, max: usize) -> String {
    let kept: String = raw
        .chars()
        .filter(|&c| {
            !(c.is_control()
                || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}')
                || ('\u{202a}'..='\u{202e}').contains(&c)
                || ('\u{2066}'..='\u{2069}').contains(&c))
        })
        .collect();
    let cut: String = kept.trim().chars().take(max).collect();
    cut.trim().to_owned()
}

/// The platform's message ID when it fits the gateway's pattern (`^[A-Za-z0-9._:-]{1,128}$`), otherwise a stable
/// hash of it, so the overlay still shows each line once.
fn message_id(raw: &str) -> String {
    let fits = !raw.is_empty()
        && raw.len() <= MAX_ID
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b));
    if fits {
        return raw.to_owned();
    }
    // FNV-1a: no dependency, and stable across runs.
    let hash = raw.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, b| {
        (hash ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("h:{hash:016x}")
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Keeps the relay under the gateway's chat cap; the rest is dropped here instead of there.
#[derive(Default)]
pub(crate) struct Limiter {
    window: Option<Instant>,
    sent: u32,
}

impl Limiter {
    pub(crate) fn allow(&mut self, now: Instant) -> bool {
        if self
            .window
            .is_none_or(|start| now.duration_since(start) >= Duration::from_secs(1))
        {
            self.window = Some(now);
            self.sent = 0;
        }
        self.sent += 1;
        self.sent <= LINES_PER_SECOND
    }
}

/// A reader's way to the relay and to the Chat panel. A full buffer drops the line: chat is live, a late line
/// is worth nothing.
pub(crate) struct Outbox {
    relay: mpsc::Sender<ChatLine>,
    /// Where the panel's lines go, kept under the relay's rate so a busy chat cannot flood the UI thread.
    panel: Option<(AppHandle, std::sync::Mutex<Limiter>)>,
}

impl Outbox {
    fn new(relay: mpsc::Sender<ChatLine>, app: &AppHandle) -> Self {
        Self {
            relay,
            panel: Some((app.clone(), std::sync::Mutex::default())),
        }
    }

    pub(crate) fn send(&self, line: ChatLine) {
        if let Some((app, limiter)) = &self.panel
            && app
                .try_state::<LiveChat>()
                .is_some_and(|chat| *chat.panel.borrow())
            && limiter
                .lock()
                .is_ok_and(|mut limiter| limiter.allow(Instant::now()))
            && let Some(shown) = line.for_panel()
        {
            app.emit(ChatReceived(shown));
        }
        let _ = self.relay.try_send(line);
    }
}

// ---------------------------------------------------------------------------------------------
// Readers' shared parts.

/// Why a reader session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stop {
    NotLinked,
    Relink,
    Limited,
    Retry,
    Failed,
    SignedOut,
}

impl Stop {
    /// Whether the reader gives up until the stream restarts.
    fn is_final(self) -> bool {
        matches!(
            self,
            Self::NotLinked | Self::Relink | Self::Failed | Self::SignedOut
        )
    }

    fn state(self) -> ReaderState {
        match self {
            Self::NotLinked => ReaderState::NotLinked,
            Self::Relink => ReaderState::Relink,
            Self::Limited => ReaderState::Limited,
            Self::Retry => ReaderState::Retrying,
            Self::Failed => ReaderState::Failed,
            Self::SignedOut => ReaderState::Off,
        }
    }
}

/// Borrows a fresh access token for the linked `platform` account from TipGG. Callers borrow again rather than
/// keep one: it is short-lived.
async fn borrow(app: &AppHandle, platform: Platform) -> Result<PlatformAccess, Stop> {
    let device = tipgg_auth::device_token(app).map_err(|_| Stop::SignedOut)?;
    let api = tipgg_config::api_url().ok_or(Stop::Failed)?;
    let auth = app.state::<TipggAuth>();
    tipgg_auth::platform_access(auth.http(), &api, &device, platform.tipgg_name())
        .await
        .map_err(|error| match error {
            AccessError::NotLinked => Stop::NotLinked,
            AccessError::Relink => Stop::Relink,
            AccessError::PlatformUnavailable | AccessError::Unreachable => Stop::Retry,
            AccessError::Revoked => {
                tipgg_auth::revoked(app, &device);
                Stop::SignedOut
            }
        })
}

/// `base × 2^step`, capped: how long to wait while the cause is on the platform's side.
fn grow(base: Duration, step: u32, cap: Duration) -> Duration {
    base.saturating_mul(1u32 << step.min(10)).min(cap)
}

fn update(app: &AppHandle, change: impl FnOnce(&mut LiveChatStatus)) {
    let Some(chat) = app.try_state::<LiveChat>() else {
        return;
    };
    let changed = chat.status.send_if_modified(|status| {
        let before = status.clone();
        change(status);
        *status != before
    });
    if changed {
        // The UI reads the snapshot when it mounts, so a lost event only delays the update.
        app.emit(LiveChatChanged(chat.status()));
    }
}

fn set_reader(app: &AppHandle, platform: Platform, state: ReaderState) {
    update(app, |status| match platform {
        Platform::Youtube => status.youtube = state,
        Platform::Twitch => status.twitch = state,
        Platform::Tiktok => {}
    });
}

fn set_relay(app: &AppHandle, state: RelayState) {
    update(app, |status| status.relay = state);
}

// ---------------------------------------------------------------------------------------------
// Lifecycle.

/// Registers the Live Chat state with the saved widget connection and starts the supervisor, which idles until
/// the stream goes live. Call after `tipgg_auth::start`.
pub fn start(app: &AppHandle) {
    let signed_in = tipgg_auth::device_token(app).is_ok();
    let saved = keychain::get_secret(CHAT_CONNECTOR).ok().flatten();
    let setup = match saved.as_deref().and_then(|saved| saved.split_once(' ')) {
        Some((widget_id, token)) if signed_in && is_widget_id(widget_id) => Some(Setup {
            widget_id: widget_id.to_owned(),
            token: Some(Secret(token.to_owned())),
        }),
        _ => {
            if saved.is_some() {
                // A token from a profile this app is no longer signed in to.
                let _ = keychain::delete_secret(CHAT_CONNECTOR);
            }
            None
        }
    };
    app.manage(LiveChat {
        status: watch::Sender::new(LiveChatStatus::default()),
        streaming: watch::Sender::new(false),
        setup: watch::Sender::new(setup),
        panel: watch::Sender::new(false),
        youtube_chat: watch::Sender::new(None),
    });
    let app = app.clone();
    crate::services::handle::spawn(async move { run(app).await });
}

/// Follows the stream output from the engine's changes: Live Chat reads while it is on air (also while it
/// reconnects) and stops when it stops.
pub fn engine_changed(set: &ChangeSet, cx: &mut gpui::App) {
    let Some(chat) = AppHandle::try_global(cx).and_then(|app| app.try_state::<LiveChat>()) else {
        return;
    };
    for change in &set.changes {
        let stream = match change {
            Change::Outputs(outputs) => outputs.stream,
            Change::Snapshot(snapshot) => snapshot.outputs.stream,
            _ => continue,
        };
        let live = matches!(stream, OutputState::Active | OutputState::Reconnecting);
        chat.streaming
            .send_if_modified(|current| std::mem::replace(current, live) != live);
    }
}

/// The Studio's Chat panel is on screen: chat is read for it while live, from now until the app closes.
/// Nothing is read for a panel nobody opened.
pub fn show_in_app(app: &AppHandle) {
    if let Some(chat) = app.try_state::<LiveChat>() {
        chat.panel
            .send_if_modified(|shown| !std::mem::replace(shown, true));
    }
}

/// Connects the profile's Live Chat widget right after this computer signs in, since signing in is the streamer
/// asking. Only then: on a restart, a token revoked on TipGG or taken by another computer stays off.
pub async fn connect_after_sign_in(app: &AppHandle) {
    if app.try_state::<LiveChat>().is_none() {
        return;
    }
    let Ok(widgets) = tipgg_api::list_widgets(app).await else {
        return;
    };
    if let Some(widget) = widgets
        .into_iter()
        .find(|widget| widget.kind == "live_chat")
    {
        // Not fatal: Settings › TipGG still offers Connect Live Chat.
        let _ = connect(app, widget.id).await;
    }
}

/// Connects the profile's Live Chat widget. A working token for that widget is kept; otherwise TipGG issues a
/// new one, which revokes the widget's previous token, so this runs only on sign-in or when the streamer asks.
pub async fn connect(app: &AppHandle, widget_id: String) -> Result<(), ServiceError> {
    if !is_widget_id(&widget_id) {
        return Err(ServiceError::invalid("not a TipGG widget ID".into()));
    }
    let chat = app.state::<LiveChat>();
    let current = chat.setup.borrow().clone();
    if current.is_some_and(|setup| setup.widget_id == widget_id && setup.token.is_some()) {
        return Ok(());
    }
    let token = tipgg_auth::chat_connector_token(app, &widget_id).await?;
    keychain::set_secret(CHAT_CONNECTOR, &format!("{widget_id} {}", token.expose()))?;
    chat.setup.send_replace(Some(Setup {
        widget_id,
        token: Some(token),
    }));
    Ok(())
}

/// Stops Live Chat and forgets the chat token on this computer. The owner revokes it on TipGG if wanted.
pub fn disconnect(app: &AppHandle) -> Result<(), ServiceError> {
    keychain::delete_secret(CHAT_CONNECTOR)?;
    app.state::<LiveChat>().setup.send_replace(None);
    Ok(())
}

/// `^wgt_[0-9A-HJKMNP-TV-Z]{26}$`, TipGG's widget ID (a ULID in Crockford base32).
fn is_widget_id(id: &str) -> bool {
    id.strip_prefix("wgt_").is_some_and(|ulid| {
        ulid.len() == 26
            && ulid
                .bytes()
                .all(|b| b.is_ascii_digit() || (b.is_ascii_uppercase() && !b"ILOU".contains(&b)))
    })
}

/// The platforms the stream goes to: the readers only read chat where the stream goes.
fn platforms_to_read(app: &AppHandle) -> Vec<Platform> {
    let services: Vec<StreamService> = app
        .state::<Store>()
        .destinations()
        .map(|list| {
            let on = list.into_iter().filter(|d| d.enabled);
            on.map(|d| d.service).collect()
        })
        .unwrap_or_default();
    [
        (StreamService::Youtube, Platform::Youtube),
        (StreamService::Twitch, Platform::Twitch),
    ]
    .into_iter()
    .filter(|(service, _)| services.contains(service))
    .map(|(_, platform)| platform)
    .collect()
}

async fn run(app: AppHandle) {
    let chat = app.state::<LiveChat>();
    let mut account = app.state::<TipggAuth>().subscribe();
    let mut streaming = chat.streaming.subscribe();
    let mut setup = chat.setup.subscribe();
    let mut panel = chat.panel.subscribe();
    loop {
        let signed_in = account.borrow_and_update().status == AccountStatus::SignedIn;
        let live = *streaming.borrow_and_update();
        let current = setup.borrow_and_update().clone();
        let shown = *panel.borrow_and_update();
        if !signed_in && current.is_some() {
            // tipgg_auth already removed the keychain entry when the account signed out.
            chat.setup.send_replace(None);
            continue;
        }
        let widget_id = current.as_ref().map(|setup| setup.widget_id.clone());
        update(&app, |status| {
            status.widget_id = widget_id;
            status.youtube = ReaderState::Off;
            status.twitch = ReaderState::Off;
        });
        let mut token = current.and_then(|setup| setup.token);
        match &token {
            Some(_) if tipgg_config::connector_url().is_none() => {
                set_relay(&app, RelayState::NotConfigured);
                token = None;
            }
            Some(_) if live => {}
            Some(_) => set_relay(&app, RelayState::Waiting),
            // `Revoked` and `Replaced` stay until the streamer connects again or disconnects.
            None if chat.setup.borrow().is_some() => {}
            None => set_relay(&app, RelayState::Off),
        }
        // Chat is read for the relay, for the Chat panel, or for both.
        if live && signed_in && (token.is_some() || shown) {
            let platforms = platforms_to_read(&app);
            tokio::select! {
                end = session(&app, token.as_ref(), &platforms) => ended(&app, end),
                () = signed_out(&mut account) => {}
                changed = streaming.changed() => if changed.is_err() { return },
                changed = setup.changed() => if changed.is_err() { return },
            }
            continue;
        }
        tokio::select! {
            changed = account.changed() => if changed.is_err() { return },
            changed = streaming.changed() => if changed.is_err() { return },
            changed = setup.changed() => if changed.is_err() { return },
            changed = panel.changed() => if changed.is_err() { return },
        }
    }
}

async fn signed_out(account: &mut watch::Receiver<TipggAccount>) {
    if account
        .wait_for(|account| account.status != AccountStatus::SignedIn)
        .await
        .is_err()
    {
        std::future::pending::<()>().await;
    }
}

/// One live session: a reader per platform and, with a widget's `token`, the relay, until that token stops
/// working. Without one the lines go to the Chat panel only and the session lasts as long as the stream.
async fn session(app: &AppHandle, token: Option<&Secret>, platforms: &[Platform]) -> relay::End {
    let (sender, mut lines) = mpsc::channel(LINE_BUFFER);
    let (youtube_out, twitch_out) = (Outbox::new(sender.clone(), app), Outbox::new(sender, app));
    let read_youtube = platforms.contains(&Platform::Youtube);
    let read_twitch = platforms.contains(&Platform::Twitch);
    let readers = async move {
        // Each reader drops its outbox when it gives up, so the relay sees the channel close once both have.
        let youtube = async move {
            if read_youtube {
                youtube::run(app, youtube_out).await;
            }
        };
        let twitch = async move {
            if read_twitch {
                twitch::run(app, twitch_out).await;
            }
        };
        tokio::join!(youtube, twitch);
        std::future::pending::<()>().await;
    };
    let relay = async {
        match token {
            Some(token) => relay::run(app, token, &mut lines).await,
            None => {
                // Nothing relays: the lines already went to the panel.
                while lines.recv().await.is_some() {}
                std::future::pending().await
            }
        }
    };
    tokio::select! {
        end = relay => end,
        () = readers => unreachable!("the readers never finish on their own"),
    }
}

/// The relay's token stopped working: forget it and say why, until the streamer connects again.
fn ended(app: &AppHandle, end: relay::End) {
    let _ = keychain::delete_secret(CHAT_CONNECTOR);
    set_relay(
        app,
        match end {
            relay::End::Revoked => RelayState::Revoked,
            relay::End::Replaced => RelayState::Replaced,
        },
    );
    app.state::<LiveChat>().setup.send_modify(|setup| {
        if let Some(setup) = setup {
            setup.token = None;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn line(kind: Kind, text: &str, detail: &str) -> ChatLine {
        ChatLine {
            platform: Platform::Twitch,
            id: "c7e4b6a0-0000-4000-8000-000000000001".into(),
            author: "Kiko".into(),
            author_id: String::new(),
            text: text.into(),
            kind,
            detail: detail.into(),
            badges: vec![Badge::Moderator, Badge::Subscriber],
        }
    }

    fn message(line: &ChatLine) -> serde_json::Value {
        serde_json::from_str(&line.to_message(1_764_633_600_000).unwrap()).unwrap()
    }

    #[test]
    fn a_chat_line_becomes_the_connector_schema() {
        let json = message(&line(Kind::Chat, "gg wp", ""));
        assert_eq!(
            json,
            json!({
                "type": "chat", "platform": "twitch", "id": "c7e4b6a0-0000-4000-8000-000000000001",
                "author": "Kiko", "kind": "chat", "at": 1_764_633_600_000_u64, "text": "gg wp",
                "badges": ["moderator", "subscriber"],
            })
        );
    }

    #[test]
    fn kinds_carry_only_the_fields_the_gateway_keeps() {
        let super_chat = message(&line(Kind::SuperChat, "", "Rp50.000"));
        assert_eq!(
            (super_chat["kind"].as_str(), super_chat["detail"].as_str()),
            (Some("super_chat"), Some("Rp50.000"))
        );
        assert!(super_chat.get("text").is_none());
        let gift = message(&line(Kind::Gift, "ignored", "Tier 1 sub ×5"));
        assert!(gift.get("text").is_none());
        assert_eq!(gift["detail"], "Tier 1 sub ×5");
        let chat = message(&line(Kind::Chat, "hi", "ignored"));
        assert!(chat.get("detail").is_none());

        // What the gateway would drop is not sent at all.
        assert!(line(Kind::Chat, "  \n ", "").to_message(0).is_none());
        assert!(line(Kind::SuperChat, "thanks", "").to_message(0).is_none());
        assert!(line(Kind::Gift, "", "").to_message(0).is_none());
        let nameless = ChatLine {
            author: "\u{202e}".into(),
            ..line(Kind::Chat, "hi", "")
        };
        assert!(nameless.to_message(0).is_none());
    }

    #[test]
    fn text_is_cleaned_and_cut_like_the_gateway_does() {
        let long = "a".repeat(500);
        let json = message(&ChatLine {
            author: format!("\u{202e}{}", "n".repeat(60)),
            ..line(Kind::Chat, &format!("x\ny\u{2066}{long}"), "")
        });
        assert_eq!(json["author"].as_str().unwrap().chars().count(), MAX_AUTHOR);
        let text = json["text"].as_str().unwrap();
        assert!(text.starts_with("xya") && text.chars().count() == MAX_TEXT);
        // Even the longest multibyte line fits the gateway's 2048-byte frame.
        let wide = line(Kind::SuperChat, &"😀".repeat(400), &"😀".repeat(100));
        assert!(wide.to_message(0).unwrap().len() <= MAX_FRAME);
    }

    #[test]
    fn ids_outside_the_gateway_pattern_are_hashed_stably() {
        assert_eq!(message_id("LCC.abc-1:2"), "LCC.abc-1:2");
        let hashed = message_id("LCC.Cg8KDQoLaWQ_with/slash=");
        assert!(hashed.starts_with("h:") && hashed.len() == 18);
        assert_eq!(hashed, message_id("LCC.Cg8KDQoLaWQ_with/slash="));
        assert_ne!(hashed, message_id("LCC.other"));
        assert!(message_id(&"a".repeat(200)).starts_with("h:"));
    }

    #[test]
    fn the_limiter_keeps_to_twenty_lines_a_second() {
        let mut limiter = Limiter::default();
        let start = Instant::now();
        let sent = (0..30).filter(|_| limiter.allow(start)).count();
        assert_eq!(sent, 20);
        assert!(!limiter.allow(start + Duration::from_millis(999)));
        assert!(limiter.allow(start + Duration::from_secs(1)));
    }

    #[test]
    fn a_full_outbox_drops_lines_instead_of_waiting() {
        let (sender, mut lines) = mpsc::channel(2);
        let outbox = Outbox {
            relay: sender,
            panel: None,
        };
        for _ in 0..5 {
            outbox.send(line(Kind::Chat, "hi", ""));
        }
        assert!(lines.try_recv().is_ok() && lines.try_recv().is_ok());
        assert!(lines.try_recv().is_err());
    }

    #[test]
    fn the_panel_gets_a_line_cleaned_like_the_relays_and_none_that_is_empty() {
        let shown = ChatLine {
            author: " Kiko\u{202e} ".into(),
            text: "gg\nwp".into(),
            ..line(Kind::Chat, "", "")
        }
        .for_panel()
        .unwrap();
        assert_eq!(
            (shown.author.as_str(), shown.text.as_str()),
            ("Kiko", "ggwp")
        );
        assert!(line(Kind::Chat, "", "").for_panel().is_none());
        assert!(line(Kind::Gift, "", "Tier 1 sub ×5").for_panel().is_some());
    }

    #[test]
    fn readers_stop_on_what_retrying_cannot_fix() {
        for stop in [Stop::NotLinked, Stop::Relink, Stop::Failed, Stop::SignedOut] {
            assert!(stop.is_final(), "{stop:?}");
        }
        assert!(!Stop::Retry.is_final() && !Stop::Limited.is_final());
        assert_eq!(Stop::Relink.state(), ReaderState::Relink);
        assert_eq!(
            grow(Duration::from_secs(15), 0, Duration::from_secs(120)),
            Duration::from_secs(15)
        );
        assert_eq!(
            grow(Duration::from_secs(15), 9, Duration::from_secs(120)),
            Duration::from_secs(120)
        );
    }

    #[test]
    fn widget_ids_follow_tipggs_pattern() {
        assert!(is_widget_id("wgt_01JD7Z5Q8K0000000000000000"));
        for bad in [
            "wgt_01JD7Z5Q8K000000000000000",
            "wgt_01JD7Z5Q8K000000000000000I",
            "wgt_01jd7z5q8k0000000000000000",
            "wgt_01JD7Z5Q8K0000000000000000/x",
            "tok_01JD7Z5Q8K0000000000000000",
        ] {
            assert!(!is_widget_id(bad), "{bad}");
        }
    }

    #[test]
    fn the_ui_status_never_carries_a_token() {
        let status = LiveChatStatus {
            widget_id: Some("wgt_01JD7Z5Q8K0000000000000000".into()),
            relay: RelayState::Online,
            youtube: ReaderState::NoBroadcast,
            twitch: ReaderState::Relink,
        };
        assert_eq!(
            serde_json::to_value(&status).unwrap(),
            json!({"widgetId": "wgt_01JD7Z5Q8K0000000000000000", "relay": "online", "youtube": "noBroadcast", "twitch": "relink"})
        );
        let setup = Setup {
            widget_id: "wgt_x".into(),
            token: Some(Secret("cct_hunter2".into())),
        };
        assert!(!format!("{setup:?}").contains("hunter2"));
    }
}
