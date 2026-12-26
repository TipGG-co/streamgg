//! The one WebSocket to TipGG realtime. It runs only while signed in, resumes from the last event ID after a
//! reconnect, drops events it has already delivered, and reconnects with capped exponential backoff and jitter.
//! StreamGG only receives confirmed events here; it never sends one.
//!
//! Wire protocol: TipGG's `api/schemas/widget.yaml` (client messages `ping` and `resume`, the versioned event
//! envelope, close codes). The app authenticates with its device token in `X-StreamGG-Token` on TipGG's `GET /studio`
//! (`tipgg_config::realtime_url`).

use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use crate::services::AppHandle;
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{self, Message};

use crate::services::tipgg_auth::{self, AccountStatus, TipggAccount, TipggAuth};
use crate::services::{tipgg_alerts, tipgg_config, tipgg_widgets};

/// TipGG's overlay client pings at this rate; the gateway also sends WebSocket pings.
const PING_EVERY: Duration = Duration::from_secs(25);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// The gateway's replay overlaps a little, so this many delivered IDs are remembered (as TipGG's overlay does).
const MAX_SEEN: usize = 1000;
const MAX_MESSAGE: usize = 64 * 1024;
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// The gateway closes with this when the credential is invalid or revoked.
const CLOSE_UNAUTHORIZED: u16 = 4401;
/// JavaScript's safe integer range, the bound TipGG's `Money` schema sets.
const MAX_SAFE_AMOUNT: i64 = 9_007_199_254_740_991;
/// Tips kept for a window that opens later (the Tips window, a reloaded page): the UI's `RECENT_TIPS`.
pub const RECENT_TIPS: usize = 100;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ConnectionState {
    #[default]
    SignedOut,
    Connecting,
    Online,
    /// Signed in but not connected; streaming carries on and the UI shows "TipGG offline".
    Offline,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TipggConnection {
    pub state: ConnectionState,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct TipggConnectionChanged(pub TipggConnection);

impl gpui::EventEmitter<TipggConnectionChanged> for crate::services::ServiceEvents {}

/// TipGG's `Money`: integer minor units and an ISO 4217 code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Money {
    // Bounded to the safe integer range on receipt, so `number` is exact in TypeScript.
    pub amount: i64,
    /// Kept as text so a currency TipGG adds later still arrives.
    pub currency: String,
}

/// A `tip.confirmed` (version 1) event. `display_name` and `message` are untrusted supporter text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TipConfirmed {
    pub id: String,
    pub occurred_at: String,
    pub display_name: String,
    pub amount: Money,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TipggTipConfirmed(pub TipConfirmed);

impl gpui::EventEmitter<TipggTipConfirmed> for crate::services::ServiceEvents {}

/// Managed holder of the connection state and the tips confirmed this session, newest first.
pub struct TipggRealtime(
    watch::Sender<TipggConnection>,
    Mutex<VecDeque<TipConfirmed>>,
);

impl TipggRealtime {
    pub fn get(&self) -> TipggConnection {
        *self.0.borrow()
    }

    /// The tips confirmed since sign-in, newest first, at most [`RECENT_TIPS`].
    pub fn recent_tips(&self) -> Vec<TipConfirmed> {
        self.recent().iter().cloned().collect()
    }

    fn recent(&self) -> std::sync::MutexGuard<'_, VecDeque<TipConfirmed>> {
        // A list of plain values cannot be left half-written, so a poisoned lock is still usable.
        self.1
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn keep(&self, tip: TipConfirmed) {
        let mut recent = self.recent();
        recent.push_front(tip);
        recent.truncate(RECENT_TIPS);
    }
}

fn publish(app: &AppHandle, state: ConnectionState) {
    let connection = TipggConnection { state };
    if app.state::<TipggRealtime>().0.send_if_modified(|current| {
        let changed = *current != connection;
        *current = connection;
        changed
    }) {
        app.emit(TipggConnectionChanged(connection));
    }
}

/// Registers the connection state and starts the connection loop, which idles until sign-in.
pub fn start(app: &AppHandle) {
    app.manage(TipggRealtime(
        watch::Sender::new(TipggConnection::default()),
        Mutex::default(),
    ));
    let app = app.clone();
    crate::services::handle::spawn(async move { run(app).await });
}

async fn run(app: AppHandle) {
    let mut account = app.state::<TipggAuth>().subscribe();
    let mut inbox = Inbox::default();
    let mut attempt = 0u32;
    loop {
        while account.borrow_and_update().status != AccountStatus::SignedIn {
            // A new session starts from live events, never from another account's cursor.
            inbox = Inbox::default();
            attempt = 0;
            // Tips belong to the account that received them.
            app.state::<TipggRealtime>().recent().clear();
            tipgg_alerts::signed_out(&app);
            publish(&app, ConnectionState::SignedOut);
            if account.changed().await.is_err() {
                return;
            }
        }

        publish(&app, ConnectionState::Connecting);
        let outcome = tokio::select! {
            outcome = connect(&app, &mut inbox, &mut attempt) => outcome,
            () = signed_out(&mut account) => continue,
        };
        publish(&app, ConnectionState::Offline);
        match outcome {
            Ended::NotConfigured => {
                signed_out(&mut account).await;
                continue;
            }
            // TipGG re-checks the token itself: a 401 from `/me` signs out, anything else keeps trying.
            Ended::Unauthorized => {
                let _ = tipgg_auth::refresh(&app).await;
            }
            Ended::Dropped => {}
        }
        let delay = backoff(attempt, jitter());
        attempt = attempt.saturating_add(1);
        tokio::select! {
            () = tokio::time::sleep(delay) => {}
            () = signed_out(&mut account) => {}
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

enum Ended {
    /// This build has no realtime URL.
    NotConfigured,
    /// The gateway refused the device token.
    Unauthorized,
    Dropped,
}

async fn connect(app: &AppHandle, inbox: &mut Inbox, attempt: &mut u32) -> Ended {
    let Some(url) = tipgg_config::realtime_url() else {
        return Ended::NotConfigured;
    };
    let Ok(token) = tipgg_auth::device_token(app) else {
        return Ended::Dropped;
    };
    let Ok(mut request) = url.as_str().into_client_request() else {
        return Ended::NotConfigured;
    };
    // A header, not the query string: proxies log URLs.
    let Ok(mut header) = HeaderValue::from_str(token.expose()) else {
        return Ended::Dropped;
    };
    header.set_sensitive(true);
    request.headers_mut().insert("X-StreamGG-Token", header);

    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE));
    let connecting = tokio_tungstenite::connect_async_with_config(request, Some(config), false);
    let socket = match tokio::time::timeout(CONNECT_TIMEOUT, connecting).await {
        Ok(Ok((socket, _))) => socket,
        Ok(Err(tungstenite::Error::Http(response))) if response.status() == 401 => {
            return Ended::Unauthorized;
        }
        _ => return Ended::Dropped,
    };

    *attempt = 0;
    publish(app, ConnectionState::Online);
    let (mut sink, mut stream) = socket.split();
    if let Some(resume) = inbox.resume_message()
        && sink.send(Message::text(resume)).await.is_err()
    {
        return Ended::Dropped;
    }

    let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + PING_EVERY, PING_EVERY);
    loop {
        tokio::select! {
            _ = ping.tick() => {
                if sink.send(Message::text(r#"{"type":"ping"}"#)).await.is_err() {
                    return Ended::Dropped;
                }
            }
            frame = stream.next() => match frame {
                Some(Ok(Message::Text(text))) => {
                    if let Some(tip) = inbox.accept(text.as_str()) {
                        app.state::<TipggRealtime>().keep(tip.clone());
                        app.emit(TipggTipConfirmed(tip));
                    }
                    if std::mem::take(&mut inbox.widgets_changed) {
                        tipgg_widgets::refresh(app);
                    }
                    if let Some(paused) = inbox.alerts_paused.take() {
                        tipgg_alerts::relayed(app, paused);
                    }
                }
                Some(Ok(Message::Close(frame))) => {
                    let code = frame.map(|frame| u16::from(frame.code));
                    return if code == Some(CLOSE_UNAUTHORIZED) { Ended::Unauthorized } else { Ended::Dropped };
                }
                // Binary frames are not part of the protocol; WebSocket pings are answered by tungstenite.
                Some(Ok(_)) => {}
                Some(Err(_)) | None => return Ended::Dropped,
            }
        }
    }
}

/// `min(30 s, 1 s × 2^attempt)` scaled by 50–100 % so many clients do not reconnect in step.
pub(crate) fn backoff(attempt: u32, jitter: f64) -> Duration {
    let base = Duration::from_secs(1)
        .saturating_mul(1u32 << attempt.min(5))
        .min(MAX_BACKOFF);
    base.mul_f64(0.5 + jitter.clamp(0.0, 1.0) / 2.0)
}

pub(crate) fn jitter() -> f64 {
    let mut bytes = [0u8; 4];
    // Without OS randomness the delay is just not spread out.
    if getrandom::fill(&mut bytes).is_err() {
        return 1.0;
    }
    f64::from(u32::from_le_bytes(bytes)) / f64::from(u32::MAX)
}

/// Parses gateway frames, dedupes by event ID and keeps the resume cursor. Free of I/O so it can be tested.
#[derive(Default)]
struct Inbox {
    seen: HashSet<String>,
    order: VecDeque<String>,
    last_event_id: Option<String>,
    /// Set by a `widget.config_published` or `token.revoked` event: the widgets' overlay pages may have changed.
    widgets_changed: bool,
    /// Set by a `widget.command` event: the streamer paused or resumed the alerts, here or in the web studio.
    // shortcut: one flag for all widgets, so the web studio resuming only one of them reads as resumed; keep it per widget if that confuses
    alerts_paused: Option<bool>,
}

impl Inbox {
    /// The tip in `frame`, if it is a new `tip.confirmed` version 1. Every other frame is ignored without error:
    /// `pong`, malformed JSON, duplicates, and event types or versions this build does not know.
    fn accept(&mut self, frame: &str) -> Option<TipConfirmed> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Envelope {
            id: Option<String>,
            #[serde(rename = "type")]
            kind: String,
            version: Option<u32>,
            occurred_at: Option<String>,
            data: Option<serde_json::Value>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct TipData {
            display_name: String,
            amount: Money,
            message: String,
        }

        let envelope: Envelope = serde_json::from_str(frame).ok()?;
        let id = envelope.id.filter(|id| is_event_id(id))?;
        if !self.remember(&id) {
            return None;
        }
        // Any event of this streamer is a valid cursor, including types this build ignores.
        self.last_event_id = Some(id.clone());

        if matches!(
            envelope.kind.as_str(),
            "widget.config_published" | "token.revoked"
        ) {
            self.widgets_changed = true;
        }
        if envelope.kind == "widget.command" && envelope.version == Some(1) {
            match envelope
                .data
                .as_ref()
                .and_then(|data| data["command"].as_str())
            {
                Some("pause") => self.alerts_paused = Some(true),
                Some("resume") => self.alerts_paused = Some(false),
                _ => {}
            }
        }
        if envelope.kind != "tip.confirmed" || envelope.version != Some(1) {
            return None;
        }
        let data: TipData = serde_json::from_value(envelope.data?).ok()?;
        if data.amount.amount.abs() > MAX_SAFE_AMOUNT {
            return None;
        }
        Some(TipConfirmed {
            id,
            occurred_at: envelope.occurred_at?,
            display_name: data.display_name,
            amount: data.amount,
            message: data.message,
        })
    }

    /// False if `id` was already delivered.
    fn remember(&mut self, id: &str) -> bool {
        if !self.seen.insert(id.to_owned()) {
            return false;
        }
        self.order.push_back(id.to_owned());
        if self.order.len() > MAX_SEEN
            && let Some(oldest) = self.order.pop_front()
        {
            self.seen.remove(&oldest);
        }
        true
    }

    fn resume_message(&self) -> Option<String> {
        let id = self.last_event_id.as_ref()?;
        Some(serde_json::json!({ "type": "resume", "lastEventId": id }).to_string())
    }
}

/// `^evt_[0-9A-HJKMNP-TV-Z]{26}$`, the gateway's event ID pattern (a ULID in Crockford base32).
fn is_event_id(id: &str) -> bool {
    id.strip_prefix("evt_").is_some_and(|ulid| {
        ulid.len() == 26
            && ulid
                .bytes()
                .all(|b| b.is_ascii_digit() || (b.is_ascii_uppercase() && !b"ILOU".contains(&b)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_newest_tips_first_up_to_the_cap() {
        let realtime = TipggRealtime(
            watch::Sender::new(TipggConnection::default()),
            Mutex::default(),
        );
        for n in 0..RECENT_TIPS + 5 {
            realtime.keep(TipConfirmed {
                id: n.to_string(),
                occurred_at: String::new(),
                display_name: String::new(),
                amount: Money {
                    amount: 1,
                    currency: "IDR".into(),
                },
                message: String::new(),
            });
        }
        let recent = realtime.recent_tips();
        assert_eq!(recent.len(), RECENT_TIPS);
        assert_eq!(recent[0].id, (RECENT_TIPS + 4).to_string());
    }

    const ID_A: &str = "evt_01JD7Z5Q8K0000000000000000";
    const ID_B: &str = "evt_01JD7Z5Q8K0000000000000001";

    fn tip(id: &str) -> String {
        serde_json::json!({
            "id": id, "type": "tip.confirmed", "version": 1, "occurredAt": "2026-11-29T10:00:00Z",
            "data": { "displayName": "<b>Budi</b>", "amount": { "amount": 50000, "currency": "IDR" },
                      "message": "<script>alert(1)</script>", "media": { "provider": "youtube", "videoId": "dQw4w9WgXcQ" } },
            "extra": "ignored"
        })
        .to_string()
    }

    #[test]
    fn accepts_a_tip_and_ignores_unknown_fields() {
        let mut inbox = Inbox::default();
        let tip = inbox.accept(&tip(ID_A)).expect("tip");
        assert_eq!(tip.id, ID_A);
        assert_eq!(tip.display_name, "<b>Budi</b>");
        assert_eq!(
            tip.amount,
            Money {
                amount: 50000,
                currency: "IDR".into()
            }
        );
    }

    #[test]
    fn duplicates_are_dropped() {
        let mut inbox = Inbox::default();
        assert!(inbox.accept(&tip(ID_A)).is_some());
        assert!(inbox.accept(&tip(ID_A)).is_none());
        assert!(inbox.accept(&tip(ID_B)).is_some());
    }

    #[test]
    fn resume_uses_the_last_event_id_of_any_type() {
        let mut inbox = Inbox::default();
        assert_eq!(inbox.resume_message(), None);
        inbox.accept(&tip(ID_A));
        let other = format!(
            r#"{{"id":"{ID_B}","type":"widget.config_published","version":1,"occurredAt":"x","data":{{}}}}"#
        );
        assert!(inbox.accept(&other).is_none());
        // It tells the shell to read the widgets' overlay pages again.
        assert!(std::mem::take(&mut inbox.widgets_changed));
        let resume: serde_json::Value =
            serde_json::from_str(&inbox.resume_message().unwrap()).unwrap();
        assert_eq!(
            resume,
            serde_json::json!({ "type": "resume", "lastEventId": ID_B })
        );
    }

    #[test]
    fn a_pause_or_resume_command_is_noted_and_other_commands_are_not() {
        let mut inbox = Inbox::default();
        let mut after = |n: u8, command: &str| {
            let frame = format!(
                r#"{{"id":"evt_01JD7Z5Q8K000000000000010{n}","type":"widget.command","version":1,"occurredAt":"x","data":{{"widgetId":"w","command":"{command}"}}}}"#
            );
            assert!(inbox.accept(&frame).is_none());
            inbox.alerts_paused.take()
        };
        assert_eq!(after(1, "pause"), Some(true));
        assert_eq!(after(2, "skip"), None);
        assert_eq!(after(3, "resume"), Some(false));
        assert_eq!(after(3, "pause"), None, "a repeated event");
    }

    #[test]
    fn unknown_types_versions_and_junk_are_ignored_without_failing() {
        let mut inbox = Inbox::default();
        for frame in [
            r#"{"type":"pong"}"#.to_owned(),
            "not json".to_owned(),
            "[]".to_owned(),
            tip(ID_A).replace(r#""version":1"#, r#""version":2"#),
            tip(ID_B).replace("tip.confirmed", "tip.future"),
            tip("evt_bad"),
            tip("evt_01JD7Z5Q8K000000000000000I"),
            r#"{"id":"evt_01JD7Z5Q8K0000000000000002","type":"tip.confirmed","version":1,"occurredAt":"x","data":{"displayName":1}}"#.to_owned(),
        ] {
            assert!(inbox.accept(&frame).is_none(), "{frame}");
        }
    }

    #[test]
    fn amounts_outside_the_safe_range_are_dropped() {
        let mut inbox = Inbox::default();
        let huge = tip(ID_A).replace("50000", "9007199254740992");
        assert!(inbox.accept(&huge).is_none());
    }

    #[test]
    fn seen_ids_are_bounded() {
        let mut inbox = Inbox::default();
        for n in 0..=MAX_SEEN {
            assert!(inbox.remember(&n.to_string()));
        }
        assert_eq!(inbox.seen.len(), MAX_SEEN);
        // The oldest was forgotten, the newest is still known.
        assert!(inbox.remember("0"));
        assert!(!inbox.remember(&MAX_SEEN.to_string()));
    }

    #[test]
    fn backoff_grows_and_stays_within_bounds() {
        assert_eq!(backoff(0, 0.0), Duration::from_millis(500));
        assert_eq!(backoff(0, 1.0), Duration::from_secs(1));
        assert_eq!(backoff(3, 1.0), Duration::from_secs(8));
        for attempt in [5, 6, 31, 32, u32::MAX] {
            assert_eq!(backoff(attempt, 1.0), MAX_BACKOFF);
            assert_eq!(backoff(attempt, 0.0), MAX_BACKOFF / 2);
        }
        for _ in 0..100 {
            let delay = backoff(10, jitter());
            assert!(delay >= MAX_BACKOFF / 2 && delay <= MAX_BACKOFF);
        }
    }

    #[test]
    fn event_id_pattern_matches_the_gateway() {
        assert!(is_event_id(ID_A));
        assert!(!is_event_id("evt_01jd7z5q8k0000000000000000"));
        assert!(!is_event_id("evt_01JD7Z5Q8K000000000000000"));
        assert!(!is_event_id("otk_01JD7Z5Q8K0000000000000000"));
    }
}
