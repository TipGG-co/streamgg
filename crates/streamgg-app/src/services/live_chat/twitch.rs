//! Twitch chat through EventSub over WebSocket, Twitch's documented way to read chat (docs read 2026-12-02:
//! dev.twitch.tv/docs/eventsub/handling-websocket-events, /docs/eventsub/reference/chat, and
//! /docs/api/reference/eventsub "Create EventSub Subscription").
//!
//! Connect to `wss://eventsub.wss.twitch.tv/ws`; the welcome message carries the session ID, and within 10 seconds
//! `POST /helix/eventsub/subscriptions` (user token as `Bearer`, TipGG's app as `Client-Id`) subscribes
//! `channel.chat.message` and `channel.chat.notification`, version 1, with `broadcaster_user_id` and `user_id`
//! both the streamer (scope `user:read:chat`). No message or keepalive within the keepalive window means the
//! connection is gone: reconnect and subscribe again (Twitch replays nothing). `session_reconnect` hands over
//! to a new URL that keeps the subscriptions; the old socket is read until the new one says welcome. A
//! revocation (the token's grant was withdrawn or expired) borrows a fresh token and subscribes again.

use std::time::Duration;

use crate::services::AppHandle;
use futures::StreamExt;
use serde_json::{Value, json};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use url::Url;

use super::{Badge, ChatLine, Kind, Outbox, ReaderState, Stop, borrow, set_reader};
use crate::services::platforms::{self, Platform};
use crate::services::tipgg_auth::{PlatformAccess, TipggAuth};
use crate::services::tipgg_realtime::{backoff, jitter};

const EVENTSUB: &str = "wss://eventsub.wss.twitch.tv/ws?keepalive_timeout_seconds=30";
const SUBSCRIPTIONS: &str = "https://api.twitch.tv/helix/eventsub/subscriptions";
const CHAT_TYPES: [&str; 2] = ["channel.chat.message", "channel.chat.notification"];
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Twitch closes a session that has not subscribed this long after the welcome; the welcome comes first.
const WELCOME_WAIT: Duration = Duration::from_secs(10);
/// Network latency on top of Twitch's keepalive window before the session counts as lost.
const KEEPALIVE_SLACK: Duration = Duration::from_secs(5);
/// Twitch closes the old socket 30 seconds after `session_reconnect`.
const HANDOVER_WAIT: Duration = Duration::from_secs(25);
const MAX_MESSAGE: usize = 256 * 1024;
/// Twitch's 429 means its per-user limits; waiting a minute is enough for them to recover.
const LIMITED_WAIT: Duration = Duration::from_secs(60);

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub(super) async fn run(app: &AppHandle, out: Outbox) {
    let mut attempt = 0u32;
    set_reader(app, Platform::Twitch, ReaderState::Connecting);
    loop {
        let stop = session(app, &out, &mut attempt).await;
        set_reader(app, Platform::Twitch, stop.state());
        if stop.is_final() {
            return;
        }
        let wait = match stop {
            Stop::Limited => LIMITED_WAIT,
            _ => backoff(attempt, jitter()),
        };
        attempt = attempt.saturating_add(1);
        tokio::time::sleep(wait).await;
    }
}

async fn session(app: &AppHandle, out: &Outbox, attempt: &mut u32) -> Stop {
    let http = app.state::<TipggAuth>().http().clone();
    // Borrowed before connecting, so the 10-second subscribe window is not spent waiting for TipGG.
    let access = match borrow(app, Platform::Twitch).await {
        Ok(access) => access,
        Err(stop) => return stop,
    };
    let Some(mut socket) = open(EVENTSUB).await else {
        return Stop::Retry;
    };
    let Some((mut session_id, mut keepalive)) = welcome(&mut socket).await else {
        return Stop::Retry;
    };
    if let Err(stop) = subscribe(&http, &access, &session_id).await {
        return stop;
    }
    drop(access);
    set_reader(app, Platform::Twitch, ReaderState::Reading);
    *attempt = 0;
    let mut alive = Instant::now();
    loop {
        let next = tokio::time::timeout_at(alive + keepalive + KEEPALIVE_SLACK, socket.next());
        let text = match next.await {
            Err(_) => return Stop::Retry,
            Ok(Some(Ok(Message::Text(text)))) => text,
            Ok(Some(Ok(Message::Close(_)) | Err(_)) | None) => return Stop::Retry,
            // WebSocket pings are answered by tungstenite and do not count as keepalives.
            Ok(Some(Ok(_))) => continue,
        };
        let Some(frame) = parse(text.as_str()) else {
            continue;
        };
        alive = Instant::now();
        match frame {
            Frame::Line(line) => out.send(line),
            Frame::Reconnect(url) => match handover(&url, &mut socket, out).await {
                Some((fresh, id, window)) => {
                    (socket, session_id, keepalive) = (fresh, id, window);
                    alive = Instant::now();
                }
                None => return Stop::Retry,
            },
            Frame::Revoked(status) => {
                if status == "version_removed" {
                    return Stop::Failed;
                }
                let access = match borrow(app, Platform::Twitch).await {
                    Ok(access) => access,
                    Err(stop) => return stop,
                };
                if let Err(stop) = subscribe(&http, &access, &session_id).await {
                    return stop;
                }
            }
            Frame::Welcome { .. } | Frame::Keepalive | Frame::Ignored => {}
        }
    }
}

async fn open(url: &str) -> Option<Socket> {
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE));
    let connecting = tokio_tungstenite::connect_async_with_config(url, Some(config), false);
    match tokio::time::timeout(CONNECT_TIMEOUT, connecting).await {
        Ok(Ok((socket, _))) => Some(socket),
        _ => None,
    }
}

/// The session ID and keepalive window from the first welcome.
async fn welcome(socket: &mut Socket) -> Option<(String, Duration)> {
    let waiting = async {
        while let Some(Ok(message)) = socket.next().await {
            if let Message::Text(text) = message
                && let Some(Frame::Welcome { session, keepalive }) = parse(text.as_str())
            {
                return Some((session, keepalive));
            }
        }
        None
    };
    tokio::time::timeout(WELCOME_WAIT, waiting)
        .await
        .ok()
        .flatten()
}

/// Follows `session_reconnect`: the new socket keeps the subscriptions, and the old one is read until the new
/// one says welcome so no line falls in between.
async fn handover(url: &str, old: &mut Socket, out: &Outbox) -> Option<(Socket, String, Duration)> {
    if !is_twitch_socket(url) {
        return None;
    }
    let fresh = async {
        let mut socket = open(url).await?;
        let (session, keepalive) = welcome(&mut socket).await?;
        Some((socket, session, keepalive))
    };
    tokio::pin!(fresh);
    let deadline = tokio::time::sleep(HANDOVER_WAIT);
    tokio::pin!(deadline);
    let mut old_open = true;
    loop {
        tokio::select! {
            done = &mut fresh => return done,
            () = &mut deadline => return None,
            frame = old.next(), if old_open => match frame {
                Some(Ok(Message::Text(text))) => {
                    if let Some(Frame::Line(line)) = parse(text.as_str()) {
                        out.send(line);
                    }
                }
                Some(Ok(_)) => {}
                Some(Err(_)) | None => old_open = false,
            },
        }
    }
}

/// Twitch says to use the reconnect URL as is; it must still be Twitch's own `wss` host.
fn is_twitch_socket(url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| {
        url.scheme() == "wss"
            && url
                .host_str()
                .is_some_and(|host| host == "twitch.tv" || host.ends_with(".twitch.tv"))
    })
}

async fn subscribe(
    http: &reqwest::Client,
    access: &PlatformAccess,
    session_id: &str,
) -> Result<(), Stop> {
    if access.account_id.is_empty() || access.client_id.is_empty() {
        // TipGG's answer lacks the IDs Twitch needs: retrying cannot help, and a relink would not either.
        return Err(Stop::Failed);
    }
    for kind in CHAT_TYPES {
        let (status, _) = platforms::send(
            http.post(SUBSCRIPTIONS)
                .bearer_auth(access.access_token.expose())
                .header("Client-Id", &access.client_id)
                .json(&subscription(kind, &access.account_id, session_id)),
        )
        .await
        .map_err(|_| Stop::Retry)?;
        subscribed(status)?;
    }
    Ok(())
}

fn subscription(kind: &str, account_id: &str, session_id: &str) -> Value {
    json!({
        "type": kind,
        "version": "1",
        "condition": { "broadcaster_user_id": account_id, "user_id": account_id },
        "transport": { "method": "websocket", "session_id": session_id },
    })
}

/// `Create EventSub Subscription`'s answers. 409 means it already exists (a resubscribe after one revocation).
fn subscribed(status: u16) -> Result<(), Stop> {
    match status {
        200..=299 | 409 => Ok(()),
        // A token TipGG just lent was refused (401), or lacks `user:read:chat` (403): link Twitch again on TipGG.
        401 | 403 => Err(Stop::Relink),
        429 => Err(Stop::Limited),
        400 => Err(Stop::Failed),
        _ => Err(Stop::Retry),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Frame {
    Welcome {
        session: String,
        keepalive: Duration,
    },
    Keepalive,
    Line(ChatLine),
    Reconnect(String),
    /// A subscription was revoked, with Twitch's reason.
    Revoked(String),
    /// A message that keeps the session alive but shows nothing.
    Ignored,
}

/// One EventSub WebSocket message. `None` for anything that is not JSON with a message type.
fn parse(text: &str) -> Option<Frame> {
    let message: Value = serde_json::from_str(text).ok()?;
    let metadata = &message["metadata"];
    let payload = &message["payload"];
    Some(match metadata["message_type"].as_str()? {
        "session_welcome" => Frame::Welcome {
            session: payload["session"]["id"].as_str()?.to_owned(),
            keepalive: Duration::from_secs(
                payload["session"]["keepalive_timeout_seconds"]
                    .as_u64()
                    .unwrap_or(10)
                    .clamp(10, 600),
            ),
        },
        "session_keepalive" => Frame::Keepalive,
        "session_reconnect" => {
            Frame::Reconnect(payload["session"]["reconnect_url"].as_str()?.to_owned())
        }
        "revocation" => Frame::Revoked(
            payload["subscription"]["status"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        ),
        "notification" => {
            let event = &payload["event"];
            let line = match metadata["subscription_type"].as_str() {
                Some("channel.chat.message") => chat_message(event),
                Some("channel.chat.notification") => chat_notice(event),
                _ => None,
            };
            line.map_or(Frame::Ignored, Frame::Line)
        }
        _ => Frame::Ignored,
    })
}

/// `channel.chat.message`: a viewer's message. A `/me` message arrives wrapped in `\u{1}ACTION … \u{1}`.
fn chat_message(event: &Value) -> Option<ChatLine> {
    let text = event["message"]["text"].as_str()?;
    let text = text
        .strip_prefix("\u{1}ACTION ")
        .map_or(text, |action| action.trim_end_matches('\u{1}'));
    Some(ChatLine {
        platform: Platform::Twitch,
        id: event["message_id"].as_str()?.to_owned(),
        author: chatter(event),
        author_id: String::new(),
        text: text.to_owned(),
        kind: Kind::Chat,
        detail: String::new(),
        badges: badges(&event["badges"]),
    })
}

/// `channel.chat.notification`: subs, resubs, gift subs, raids, announcements and the like, as Twitch's own
/// `system_message` followed by the viewer's message. Gift subs are gifts. Each gift of a community gift also
/// arrives as its own `sub_gift`; only the community line is kept, so a gift of 50 is one line.
fn chat_notice(event: &Value) -> Option<ChatLine> {
    let id = event["message_id"].as_str()?.to_owned();
    let gift = |detail: String| ChatLine {
        platform: Platform::Twitch,
        id: id.clone(),
        author: chatter(event),
        author_id: String::new(),
        text: String::new(),
        kind: Kind::Gift,
        detail,
        badges: badges(&event["badges"]),
    };
    match event["notice_type"].as_str()? {
        "sub_gift" => {
            let details = &event["sub_gift"];
            if !details["community_gift_id"].is_null() {
                return None;
            }
            Some(gift(subs(&details["sub_tier"], 1)))
        }
        "community_sub_gift" => {
            let details = &event["community_sub_gift"];
            Some(gift(subs(
                &details["sub_tier"],
                details["total"].as_u64().unwrap_or(1),
            )))
        }
        _ => {
            let system = event["system_message"].as_str().unwrap_or_default().trim();
            let said = event["message"]["text"].as_str().unwrap_or_default().trim();
            let text = [system, said]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            (!text.is_empty()).then(|| ChatLine {
                text,
                kind: Kind::Chat,
                detail: String::new(),
                ..gift(String::new())
            })
        }
    }
}

/// "Tier 1 sub ×5": what a gift line shows, from Twitch's `sub_tier` (`1000`, `2000`, `3000`).
fn subs(tier: &Value, count: u64) -> String {
    let tier = match tier.as_str() {
        Some("1000") => "Tier 1 ",
        Some("2000") => "Tier 2 ",
        Some("3000") => "Tier 3 ",
        _ => "",
    };
    format!("{tier}sub ×{}", count.max(1))
}

/// The chatter's display name; Twitch leaves it null for an anonymous gifter.
fn chatter(event: &Value) -> String {
    let anonymous = event["chatter_is_anonymous"].as_bool() == Some(true);
    [&event["chatter_user_name"], &event["chatter_user_login"]]
        .into_iter()
        .filter_map(Value::as_str)
        .find(|name| !anonymous && !name.is_empty())
        .unwrap_or("Anonymous")
        .to_owned()
}

fn badges(list: &Value) -> Vec<Badge> {
    let mut out = Vec::new();
    for set in list
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|badge| badge["set_id"].as_str())
    {
        let badge = match set {
            "broadcaster" => Badge::Owner,
            "moderator" => Badge::Moderator,
            "vip" => Badge::Vip,
            "subscriber" | "founder" => Badge::Subscriber,
            "partner" => Badge::Verified,
            _ => continue,
        };
        if !out.contains(&badge) {
            out.push(badge);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // Shapes from Twitch's docs (welcome, keepalive, reconnect and revocation from "Handling WebSocket events";
    // the notifications from the chat event reference), trimmed to the fields read here.
    const WELCOME: &str = r#"{"metadata":{"message_id":"96a3f3b5-5dec-4eed-908e-e11ee657416c","message_type":"session_welcome","message_timestamp":"2023-07-19T14:56:51.634234626Z"},"payload":{"session":{"id":"AQoQILE98gtqShGmLD7AM6yJThAB","status":"connected","connected_at":"2023-07-19T14:56:51.616329898Z","keepalive_timeout_seconds":30,"reconnect_url":null}}}"#;
    const KEEPALIVE: &str = r#"{"metadata":{"message_id":"84c1e79a-2a4b-4c13-ba0b-4312293e9308","message_type":"session_keepalive","message_timestamp":"2023-07-19T10:11:12.634234626Z"},"payload":{}}"#;
    const RECONNECT: &str = r#"{"metadata":{"message_id":"84c1e79a-2a4b-4c13-ba0b-4312293e9308","message_type":"session_reconnect","message_timestamp":"2022-11-18T09:10:11.634234626Z"},"payload":{"session":{"id":"AQoQexAWVYKSTIu4ec_2VAxyuhAB","status":"reconnecting","keepalive_timeout_seconds":null,"reconnect_url":"wss://eventsub.wss.twitch.tv?reconnect=abc","connected_at":"2022-11-16T10:11:12.634234626Z"}}}"#;
    const REVOCATION: &str = r#"{"metadata":{"message_id":"84c1e79a-2a4b-4c13-ba0b-4312293e9308","message_type":"revocation","message_timestamp":"2022-11-16T10:11:12.464757833Z","subscription_type":"channel.chat.message","subscription_version":"1"},"payload":{"subscription":{"id":"f1c2a387-161a-49f9-a165-0f21d7a4e1c4","status":"authorization_revoked","type":"channel.chat.message","version":"1","cost":0,"condition":{"broadcaster_user_id":"1971641","user_id":"1971641"},"transport":{"method":"websocket","session_id":"AQoQexAWVYKSTIu4ec_2VAxyuhAB"},"created_at":"2022-11-16T10:11:12.464757833Z"}}}"#;
    const MESSAGE: &str = r##"{"metadata":{"message_id":"befa7b53-d79d-478f-86b9-120f112b044e","message_type":"notification","message_timestamp":"2023-11-16T10:11:12.464757833Z","subscription_type":"channel.chat.message","subscription_version":"1"},"payload":{"subscription":{"id":"0b7f3361-672b-4d39-b307-dd5b576c9b27","status":"enabled","type":"channel.chat.message","version":"1","condition":{"broadcaster_user_id":"1971641","user_id":"2914196"},"transport":{"method":"websocket","session_id":"AQoQexAWVYKSTIu4ec_2VAxyuhAB"},"created_at":"2023-11-06T18:11:47.492253549Z","cost":0},"event":{"broadcaster_user_id":"1971641","broadcaster_user_login":"streamer","broadcaster_user_name":"streamer","chatter_user_id":"4145994","chatter_user_login":"viewer32","chatter_user_name":"viewer32","message_id":"cc106a89-1814-919d-454c-f4f2f970aae7","message":{"text":"Hi chat","fragments":[{"type":"text","text":"Hi chat","cheermote":null,"emote":null,"mention":null}]},"color":"#00FF7F","badges":[{"set_id":"moderator","id":"1","info":""},{"set_id":"subscriber","id":"12","info":"16"},{"set_id":"sub-gifter","id":"1","info":""}],"message_type":"text","cheer":null,"reply":null,"channel_points_custom_reward_id":null}}}"##;

    fn notification(event: &str) -> String {
        format!(
            r#"{{"metadata":{{"message_id":"m","message_type":"notification","subscription_type":"channel.chat.notification","subscription_version":"1"}},"payload":{{"subscription":{{}},"event":{event}}}}}"#
        )
    }

    #[test]
    fn welcome_keepalive_reconnect_and_revocation_are_read() {
        assert_eq!(
            parse(WELCOME),
            Some(Frame::Welcome {
                session: "AQoQILE98gtqShGmLD7AM6yJThAB".into(),
                keepalive: Duration::from_secs(30)
            })
        );
        assert_eq!(parse(KEEPALIVE), Some(Frame::Keepalive));
        assert_eq!(
            parse(RECONNECT),
            Some(Frame::Reconnect(
                "wss://eventsub.wss.twitch.tv?reconnect=abc".into()
            ))
        );
        assert_eq!(
            parse(REVOCATION),
            Some(Frame::Revoked("authorization_revoked".into()))
        );
        assert_eq!(parse("not json"), None);
        assert_eq!(parse(r#"{"metadata":{}}"#), None);
        assert_eq!(
            parse(r#"{"metadata":{"message_type":"something_new"}}"#),
            Some(Frame::Ignored)
        );
    }

    #[test]
    fn a_chat_message_becomes_a_line() {
        let Some(Frame::Line(line)) = parse(MESSAGE) else {
            panic!("a line")
        };
        assert_eq!(line.id, "cc106a89-1814-919d-454c-f4f2f970aae7");
        assert_eq!(
            (line.author.as_str(), line.text.as_str()),
            ("viewer32", "Hi chat")
        );
        assert_eq!(line.kind, Kind::Chat);
        assert_eq!(line.badges, vec![Badge::Moderator, Badge::Subscriber]);

        let me = MESSAGE.replace(
            r#""text":"Hi chat","fragments""#,
            r#""text":"\u0001ACTION waves\u0001","fragments""#,
        );
        let Some(Frame::Line(line)) = parse(&me) else {
            panic!("a line")
        };
        assert_eq!(line.text, "waves");
    }

    #[test]
    fn notices_become_lines_and_community_gifts_count_once() {
        let resub = notification(
            r#"{"chatter_user_name":"Kiko","chatter_is_anonymous":false,"message_id":"n1","notice_type":"resub","system_message":"Kiko subscribed at Tier 1. They've subscribed for 10 months!","message":{"text":"still here"},"badges":[{"set_id":"broadcaster","id":"1","info":""}]}"#,
        );
        let Some(Frame::Line(line)) = parse(&resub) else {
            panic!("a line")
        };
        assert_eq!(line.kind, Kind::Chat);
        assert_eq!(
            line.text,
            "Kiko subscribed at Tier 1. They've subscribed for 10 months! still here"
        );
        assert_eq!(line.badges, vec![Badge::Owner]);

        let community = notification(
            r#"{"chatter_user_name":null,"chatter_is_anonymous":true,"message_id":"n2","notice_type":"community_sub_gift","system_message":"An anonymous user is gifting 5 Tier 1 Subs!","community_sub_gift":{"id":"g1","total":5,"sub_tier":"1000"},"badges":[]}"#,
        );
        let Some(Frame::Line(line)) = parse(&community) else {
            panic!("a line")
        };
        assert_eq!(
            (line.kind, line.author.as_str(), line.detail.as_str()),
            (Kind::Gift, "Anonymous", "Tier 1 sub ×5")
        );

        let part_of_it = notification(
            r#"{"chatter_user_name":"Kiko","message_id":"n3","notice_type":"sub_gift","sub_gift":{"recipient_user_name":"A","sub_tier":"2000","community_gift_id":"g1"}}"#,
        );
        assert_eq!(parse(&part_of_it), Some(Frame::Ignored));
        let single = part_of_it.replace(r#","community_gift_id":"g1""#, "");
        let Some(Frame::Line(line)) = parse(&single) else {
            panic!("a line")
        };
        assert_eq!(line.detail, "Tier 2 sub ×1");

        let empty = notification(
            r#"{"chatter_user_name":"Kiko","message_id":"n4","notice_type":"unknown","system_message":""}"#,
        );
        assert_eq!(parse(&empty), Some(Frame::Ignored));
    }

    #[test]
    fn subscriptions_read_the_streamers_chat_as_the_streamer() {
        assert_eq!(
            subscription("channel.chat.message", "1971641", "AQoQ"),
            json!({
                "type": "channel.chat.message", "version": "1",
                "condition": {"broadcaster_user_id": "1971641", "user_id": "1971641"},
                "transport": {"method": "websocket", "session_id": "AQoQ"},
            })
        );
        assert_eq!(subscribed(202), Ok(()));
        assert_eq!(subscribed(409), Ok(()));
        assert_eq!(subscribed(403), Err(Stop::Relink));
        assert_eq!(subscribed(401), Err(Stop::Relink));
        assert_eq!(subscribed(429), Err(Stop::Limited));
        assert_eq!(subscribed(400), Err(Stop::Failed));
        assert_eq!(subscribed(503), Err(Stop::Retry));
    }

    #[test]
    fn reconnect_urls_stay_on_twitch() {
        assert!(is_twitch_socket(
            "wss://eventsub.wss.twitch.tv?reconnect=abc"
        ));
        assert!(!is_twitch_socket("ws://eventsub.wss.twitch.tv"));
        assert!(!is_twitch_socket("wss://twitch.tv.evil.example/ws"));
        assert!(!is_twitch_socket("wss://eviltwitch.tv/ws"));
    }
}
