//! YouTube chat through the official `liveChatMessages.streamList` (docs read 2026-12-02:
//! developers.google.com/youtube/v3/live/docs/liveChatMessages/streamList and the "Streaming Live Chat" guide).
//!
//! 1. The chat: `liveBroadcasts.list?part=snippet&broadcastStatus=active&broadcastType=all` with the lent
//!    `youtube` token (1 quota unit) gives the live broadcast's `snippet.liveChatId`; with none live yet it is
//!    asked again at a growing interval up to two minutes.
//! 2. The stream: Google documents `streamList` as the gRPC server-streaming call
//!    `youtube.api.v3.V3DataLiveChatMessageService/StreamList` on `youtube.googleapis.com:443`, authorised by
//!    `authorization: Bearer <token>` (5 units per call, that is per connection opened). gRPC over HTTP/2 is
//!    framed by hand on reqwest (5-byte prefix, protobuf body) and the few fields used here are decoded
//!    directly with the field numbers of Google's published `stream_list.proto`, so there is no gRPC or
//!    protobuf dependency. The first answer of a new stream is recent history and is skipped; when YouTube
//!    ends a stream it is reopened with the last `nextPageToken`, at most once per [`MIN_OPEN_GAP`].
//!
//! Quota: a connection that stays open costs 5 units per opening, so a few units an hour; if YouTube ended
//! every stream at once, the gap caps it at 360 openings, 1,800 units an hour. Waiting for a broadcast costs at
//! most 30 units an hour. TipGG's 10,000 daily units are shared by every streamer.

use std::time::Duration;

use crate::services::AppHandle;
use reqwest::header::{CONTENT_TYPE, HeaderMap};
use serde_json::Value;
use tokio::time::Instant;
use url::Url;

use super::{Badge, ChatLine, Kind, LiveChat, Outbox, ReaderState, Stop, borrow, grow, set_reader};
use crate::services::platforms::{self, Platform};
use crate::services::tipgg_auth::{PlatformAccess, TipggAuth};
use crate::services::tipgg_realtime::{backoff, jitter};

const BROADCASTS: &str = "https://www.googleapis.com/youtube/v3/liveBroadcasts";
const MESSAGES: &str = "https://www.googleapis.com/youtube/v3/liveChat/messages";
const BANS: &str = "https://www.googleapis.com/youtube/v3/liveChat/bans";
/// YouTube states no limit for a chat message; its own chat box takes 200 characters.
pub const MAX_MESSAGE: usize = 200;
/// How long a timeout lasts (YouTube's default for a temporary ban).
const TIMEOUT_SECONDS: u32 = 300;
const STREAM_LIST: &str =
    "https://youtube.googleapis.com/youtube.api.v3.V3DataLiveChatMessageService/StreamList";
/// shortcut: a guess that bounds quota if YouTube ends streams quickly; tune it once a real stream's connection
/// lifetime is measured.
const MIN_OPEN_GAP: Duration = Duration::from_secs(10);
const MAX_GRPC_MESSAGE: usize = 4 * 1024 * 1024;
const MAX_CHAT_ID: usize = 256;

pub(super) async fn run(app: &AppHandle, out: Outbox) {
    set_reader(app, Platform::Youtube, ReaderState::Connecting);
    let Ok(grpc) = grpc_client() else {
        set_reader(app, Platform::Youtube, ReaderState::Failed);
        return;
    };
    let (mut attempt, mut waits) = (0u32, 0u32);
    loop {
        let wait = match session(app, &grpc, &out, &mut attempt).await {
            Outcome::NoBroadcast => {
                set_reader(app, Platform::Youtube, ReaderState::NoBroadcast);
                waits = waits.saturating_add(1);
                grow(Duration::from_secs(15), waits - 1, Duration::from_secs(120))
            }
            // The broadcast ended or its chat is gone; a new one may start under the same channel.
            Outcome::ChatEnded => {
                waits = 0;
                MIN_OPEN_GAP
            }
            Outcome::Stop(stop) => {
                set_reader(app, Platform::Youtube, stop.state());
                if stop.is_final() {
                    return;
                }
                attempt = attempt.saturating_add(1);
                match stop {
                    Stop::Limited => grow(
                        Duration::from_secs(60),
                        attempt - 1,
                        Duration::from_secs(600),
                    ),
                    _ => backoff(attempt - 1, jitter()),
                }
            }
        };
        tokio::time::sleep(wait).await;
    }
}

/// A client for the gRPC stream: HTTP/2 only (ALPN `h2`), no overall timeout because the answer streams for as
/// long as the broadcast runs, and HTTP/2 pings to notice a dead connection.
fn grpc_client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .http2_prior_knowledge()
        .connect_timeout(Duration::from_secs(15))
        .http2_keep_alive_interval(Duration::from_secs(30))
        .http2_keep_alive_timeout(Duration::from_secs(20))
        .http2_keep_alive_while_idle(true)
        .redirect(reqwest::redirect::Policy::none())
        .build()
}

enum Outcome {
    NoBroadcast,
    ChatEnded,
    Stop(Stop),
}

async fn session(
    app: &AppHandle,
    grpc: &reqwest::Client,
    out: &Outbox,
    attempt: &mut u32,
) -> Outcome {
    let http = app.state::<TipggAuth>().http().clone();
    let mut access = match borrow(app, Platform::Youtube).await {
        Ok(access) => access,
        Err(stop) => return Outcome::Stop(stop),
    };
    let chat = match live_chat_id(&http, &access).await {
        Ok(Some(chat)) => chat,
        Ok(None) => return Outcome::NoBroadcast,
        Err(stop) => return Outcome::Stop(stop),
    };
    // The Chat panel sends to and moderates this chat for as long as it is read.
    let _in_use = ChatInUse::new(app, &chat);
    let mut page: Option<String> = None;
    // Whether `access` was borrowed since the last stream opened: a second refusal then means relink.
    let mut fresh = true;
    let mut opened: Option<Instant> = None;
    loop {
        if let Some(at) = opened {
            tokio::time::sleep_until(at + MIN_OPEN_GAP).await;
        }
        opened = Some(Instant::now());
        match stream(app, grpc, &access, &chat, &mut page, out).await {
            Streamed::Ended { opened } => {
                if opened {
                    *attempt = 0;
                    fresh = false;
                }
            }
            // Lent tokens live about an hour; a stream that outlived one reopens with a new one.
            Streamed::Unauthenticated if !fresh => {
                access = match borrow(app, Platform::Youtube).await {
                    Ok(access) => access,
                    Err(stop) => return Outcome::Stop(stop),
                };
                fresh = true;
            }
            Streamed::Unauthenticated => return Outcome::Stop(Stop::Relink),
            Streamed::ChatGone => return Outcome::ChatEnded,
            Streamed::Exhausted => return Outcome::Stop(Stop::Limited),
            Streamed::Denied => return Outcome::Stop(Stop::Failed),
            Streamed::Dropped => return Outcome::Stop(Stop::Retry),
        }
    }
}

/// Publishes the chat being read and forgets it when the reader's session ends, however it ends.
struct ChatInUse(AppHandle);

impl ChatInUse {
    fn new(app: &AppHandle, chat: &str) -> Self {
        if let Some(state) = app.try_state::<LiveChat>() {
            state.youtube_chat.send_replace(Some(chat.to_owned()));
        }
        Self(app.clone())
    }
}

impl Drop for ChatInUse {
    fn drop(&mut self) {
        if let Some(state) = self.0.try_state::<LiveChat>() {
            state.youtube_chat.send_replace(None);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Sending and moderating (docs read 2026-12-15: liveChatMessages.insert and .delete, liveChatBans.insert).

/// Why a message was not sent or a moderation call did not work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatFailure {
    /// No YouTube chat is being read: not live, or the broadcast has no chat.
    NoChat,
    /// YouTube refused the lent token: link the channel again on TipGG.
    Relink,
    /// YouTube's quota or rate limit.
    Limited,
    /// YouTube refused: the chat is off or ended, the message is gone, or this account may not moderate
    /// that user.
    Refused,
    /// TipGG or YouTube could not be reached.
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ban {
    /// Five minutes.
    Timeout,
    Permanent,
}

fn failure(status: u16, body: &[u8]) -> Result<(), ChatFailure> {
    if (200..300).contains(&status) {
        return Ok(());
    }
    Err(match (status, reason(body).as_deref()) {
        (401, _) => ChatFailure::Relink,
        (429, _) | (_, Some("quotaExceeded" | "rateLimitExceeded" | "userRateLimitExceeded")) => {
            ChatFailure::Limited
        }
        (400 | 403 | 404, _) => ChatFailure::Refused,
        _ => ChatFailure::Failed,
    })
}

/// The chat being read and a token for it.
async fn chat_access(app: &AppHandle) -> Result<(String, PlatformAccess), ChatFailure> {
    let chat = app
        .try_state::<LiveChat>()
        .and_then(|state| state.youtube_chat.borrow().clone())
        .ok_or(ChatFailure::NoChat)?;
    let access = borrow(app, Platform::Youtube)
        .await
        .map_err(|stop| match stop {
            Stop::Relink | Stop::NotLinked | Stop::SignedOut => ChatFailure::Relink,
            Stop::Limited => ChatFailure::Limited,
            Stop::Retry | Stop::Failed => ChatFailure::Failed,
        })?;
    Ok((chat, access))
}

async fn act(request: reqwest::RequestBuilder) -> Result<(), ChatFailure> {
    let (status, body) = platforms::send(request)
        .await
        .map_err(|_| ChatFailure::Failed)?;
    let result = failure(status, &body);
    if result.is_err() {
        // YouTube's reason (`liveChatEnded`, `forbidden`...) is the only way to tell why a call was refused.
        log::warn!("YouTube chat call refused: {status} {:?}", reason(&body));
    }
    result
}

/// The body of `liveChatMessages.insert` for a text message.
fn message_body(chat: &str, text: &str) -> Value {
    serde_json::json!({
        "snippet": {
            "liveChatId": chat,
            "type": "textMessageEvent",
            "textMessageDetails": { "messageText": text },
        },
    })
}

/// The body of `liveChatBans.insert`.
fn ban_body(chat: &str, channel: &str, ban: Ban) -> Value {
    let mut snippet = serde_json::json!({
        "liveChatId": chat,
        "type": match ban {
            Ban::Timeout => "temporary",
            Ban::Permanent => "permanent",
        },
        "bannedUserDetails": { "channelId": channel },
    });
    if ban == Ban::Timeout {
        snippet["banDurationSeconds"] = TIMEOUT_SECONDS.into();
    }
    serde_json::json!({ "snippet": snippet })
}

/// Sends `text` to the chat as the linked channel (20 units). The line comes back through the reader.
pub async fn send_message(app: &AppHandle, text: String) -> Result<(), ChatFailure> {
    let text: String = text.trim().chars().take(MAX_MESSAGE).collect();
    if text.is_empty() {
        return Ok(());
    }
    let (chat, access) = chat_access(app).await?;
    let http = app.state::<TipggAuth>().http().clone();
    let request = http
        .post(format!("{MESSAGES}?part=snippet"))
        .bearer_auth(access.access_token.expose())
        .json(&message_body(&chat, &text));
    act(request).await
}

/// Deletes the message `id` from the chat (20 units).
pub async fn delete_message(app: &AppHandle, id: String) -> Result<(), ChatFailure> {
    let (_, access) = chat_access(app).await?;
    let http = app.state::<TipggAuth>().http().clone();
    let url =
        Url::parse_with_params(MESSAGES, [("id", id.as_str())]).map_err(|_| ChatFailure::Failed)?;
    act(http.delete(url).bearer_auth(access.access_token.expose())).await
}

/// Times out or bans the channel `author` in the chat (200 units).
pub async fn ban(app: &AppHandle, author: String, ban: Ban) -> Result<(), ChatFailure> {
    let (chat, access) = chat_access(app).await?;
    let http = app.state::<TipggAuth>().http().clone();
    let request = http
        .post(format!("{BANS}?part=snippet"))
        .bearer_auth(access.access_token.expose())
        .json(&ban_body(&chat, &author, ban));
    act(request).await
}

/// The live broadcast's chat ID, or `None` when nothing is live with a chat.
async fn live_chat_id(
    http: &reqwest::Client,
    access: &PlatformAccess,
) -> Result<Option<String>, Stop> {
    let url = Url::parse_with_params(
        BROADCASTS,
        [
            ("part", "snippet"),
            ("broadcastStatus", "active"),
            ("broadcastType", "all"),
        ],
    )
    .map_err(|_| Stop::Failed)?;
    let (status, body) = platforms::send(http.get(url).bearer_auth(access.access_token.expose()))
        .await
        .map_err(|_| Stop::Retry)?;
    broadcast_chat(status, &body)
}

fn broadcast_chat(status: u16, body: &[u8]) -> Result<Option<String>, Stop> {
    match status {
        200..=299 => {}
        // A token TipGG just lent was refused: the grant is gone.
        401 => return Err(Stop::Relink),
        403 | 429 => {
            return Err(match reason(body).as_deref() {
                Some("quotaExceeded" | "rateLimitExceeded" | "userRateLimitExceeded") => {
                    Stop::Limited
                }
                _ if status == 429 => Stop::Limited,
                Some("liveStreamingNotEnabled") => Stop::Failed,
                _ => Stop::Relink,
            });
        }
        _ => return Err(Stop::Retry),
    }
    let list: Value = serde_json::from_slice(body).map_err(|_| Stop::Retry)?;
    Ok(list["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["snippet"]["liveChatId"].as_str())
        .find(|id| {
            !id.is_empty() && id.len() <= MAX_CHAT_ID && id.bytes().all(|b| b.is_ascii_graphic())
        })
        .map(str::to_owned))
}

/// The first error reason of a Data API error answer.
fn reason(body: &[u8]) -> Option<String> {
    let error: Value = serde_json::from_slice(body).ok()?;
    Some(error["error"]["errors"][0]["reason"].as_str()?.to_owned())
}

#[derive(Debug, PartialEq, Eq)]
enum Streamed {
    /// YouTube ended the stream normally; reopen with the last page token. `opened` when it was accepted.
    Ended {
        opened: bool,
    },
    Unauthenticated,
    /// Offline, ended, disabled or not found: look the chat up again.
    ChatGone,
    /// Asked faster than YouTube refreshes, or out of quota.
    Exhausted,
    Denied,
    Dropped,
}

/// gRPC status codes (UNAUTHENTICATED 16, PERMISSION_DENIED 7, RESOURCE_EXHAUSTED 8, FAILED_PRECONDITION 9 for
/// a chat that ended or is disabled, NOT_FOUND 5, INVALID_ARGUMENT 3 for a stale page token).
fn status_outcome(code: u32) -> Streamed {
    match code {
        0 => Streamed::Ended { opened: false },
        16 => Streamed::Unauthenticated,
        7 => Streamed::Denied,
        8 => Streamed::Exhausted,
        3 | 5 | 9 => Streamed::ChatGone,
        _ => Streamed::Dropped,
    }
}

fn grpc_status(headers: &HeaderMap) -> Option<u32> {
    headers.get("grpc-status")?.to_str().ok()?.parse().ok()
}

/// One `StreamList` call, relaying its messages until YouTube ends it.
async fn stream(
    app: &AppHandle,
    grpc: &reqwest::Client,
    access: &PlatformAccess,
    chat: &str,
    page: &mut Option<String>,
    out: &Outbox,
) -> Streamed {
    let request = grpc
        .post(STREAM_LIST)
        .bearer_auth(access.access_token.expose())
        .header(CONTENT_TYPE, "application/grpc")
        .header("te", "trailers")
        .body(grpc_frame(&list_request(chat, page.as_deref())));
    let Ok(mut response) = request.send().await else {
        return Streamed::Dropped;
    };
    match response.status().as_u16() {
        200 => {}
        401 => return Streamed::Unauthenticated,
        403 => return Streamed::Denied,
        429 => return Streamed::Exhausted,
        _ => return Streamed::Dropped,
    }
    // A refusal arrives as a "trailers-only" answer: the status is in the headers and there is no body.
    if let Some(code) = grpc_status(response.headers())
        && code != 0
    {
        return status_outcome(code);
    }
    set_reader(app, Platform::Youtube, ReaderState::Reading);
    let mut frames = Frames::default();
    let mut history = page.is_none();
    loop {
        let chunk = match response.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => return Streamed::Ended { opened: true },
            Err(_) => return Streamed::Dropped,
        };
        frames.push(&chunk);
        loop {
            let message = match frames.next() {
                Ok(Some(message)) => message,
                Ok(None) => break,
                Err(()) => return Streamed::Dropped,
            };
            let Some(list) = decode_list(&message) else {
                return Streamed::Dropped;
            };
            if list.next_page_token.is_some() {
                *page = list.next_page_token;
            }
            if !history {
                for line in list.lines {
                    out.send(line);
                }
            }
            history = false;
            if list.offline {
                return Streamed::ChatGone;
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// gRPC framing and the protobuf fields of `stream_list.proto` used here.

/// An uncompressed gRPC message: flag 0, big-endian length, body.
fn grpc_frame(message: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(5 + message.len());
    frame.push(0);
    frame.extend_from_slice(
        &u32::try_from(message.len())
            .unwrap_or(u32::MAX)
            .to_be_bytes(),
    );
    frame.extend_from_slice(message);
    frame
}

/// Splits the response body into gRPC messages as chunks arrive.
#[derive(Default)]
struct Frames {
    buffer: Vec<u8>,
}

impl Frames {
    fn push(&mut self, chunk: &[u8]) {
        self.buffer.extend_from_slice(chunk);
    }

    /// The next whole message. An error for a compressed frame (none was asked for) or one over the size cap.
    fn next(&mut self) -> Result<Option<Vec<u8>>, ()> {
        let Some(header) = self.buffer.get(..5) else {
            return Ok(None);
        };
        if header[0] != 0 {
            return Err(());
        }
        let length = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
        if length > MAX_GRPC_MESSAGE {
            return Err(());
        }
        if self.buffer.len() < 5 + length {
            return Ok(None);
        }
        let message = self.buffer[5..5 + length].to_vec();
        self.buffer.drain(..5 + length);
        Ok(Some(message))
    }
}

/// `LiveChatMessageListRequest`: `live_chat_id = 1`, `page_token = 99`, `part = 100` (repeated).
fn list_request(chat: &str, page: Option<&str>) -> Vec<u8> {
    let mut message = Vec::new();
    put_bytes(&mut message, 1, chat.as_bytes());
    if let Some(page) = page {
        put_bytes(&mut message, 99, page.as_bytes());
    }
    for part in ["id", "snippet", "authorDetails"] {
        put_bytes(&mut message, 100, part.as_bytes());
    }
    message
}

fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn put_bytes(out: &mut Vec<u8>, field: u32, bytes: &[u8]) {
    put_varint(out, (u64::from(field) << 3) | 2);
    put_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

enum Field<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
}

fn varint(buffer: &mut &[u8]) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = buffer.split_first()?;
        *buffer = rest;
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(value);
        }
    }
    None
}

/// Calls `each` for every field of a protobuf message; `None` if it is malformed. Fixed-width fields are skipped.
fn fields<'a>(mut buffer: &'a [u8], mut each: impl FnMut(u32, Field<'a>)) -> Option<()> {
    while !buffer.is_empty() {
        let key = varint(&mut buffer)?;
        let field = u32::try_from(key >> 3).ok()?;
        match key & 7 {
            0 => each(field, Field::Varint(varint(&mut buffer)?)),
            2 => {
                let length = usize::try_from(varint(&mut buffer)?).ok()?;
                let bytes = buffer.get(..length)?;
                buffer = &buffer[length..];
                each(field, Field::Bytes(bytes));
            }
            1 => buffer = buffer.get(8..)?,
            5 => buffer = buffer.get(4..)?,
            _ => return None,
        }
    }
    Some(())
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The length-delimited field `wanted` (a string or a nested message), or empty.
fn bytes_in(message: &[u8], wanted: u32) -> &[u8] {
    let mut found: &[u8] = &[];
    let _ = fields(message, |field, value| {
        if let (true, Field::Bytes(bytes)) = (field == wanted, value) {
            found = bytes;
        }
    });
    found
}

fn string_in(message: &[u8], wanted: u32) -> String {
    text(bytes_in(message, wanted))
}

/// The `uint`/`int32` field `wanted` of a nested message, or 0.
fn number_in(message: &[u8], wanted: u32) -> u64 {
    let mut found = 0;
    let _ = fields(message, |field, value| {
        if let (true, Field::Varint(number)) = (field == wanted, value) {
            found = number;
        }
    });
    found
}

#[derive(Debug, Default, PartialEq, Eq)]
struct List {
    next_page_token: Option<String>,
    offline: bool,
    lines: Vec<ChatLine>,
}

/// `LiveChatMessageListResponse`: `offline_at = 2`, `next_page_token = 100602`, `items = 1007`.
fn decode_list(message: &[u8]) -> Option<List> {
    let mut list = List::default();
    fields(message, |field, value| match (field, value) {
        (2, Field::Bytes(bytes)) => list.offline = !bytes.is_empty(),
        (100_602, Field::Bytes(bytes)) => list.next_page_token = Some(text(bytes)),
        (1007, Field::Bytes(bytes)) => {
            if let Some(line) = chat_line(bytes) {
                list.lines.push(line);
            }
        }
        _ => {}
    })?;
    Some(list)
}

/// `LiveChatMessage` (`id = 101`, `snippet = 2`, `author_details = 3`) as a chat line, for the types an
/// overlay shows: text, Super Chat, Super Sticker, new and milestone members, membership gifts and gifts.
fn chat_line(message: &[u8]) -> Option<ChatLine> {
    let (mut id, mut snippet, mut author): (String, &[u8], &[u8]) = (String::new(), &[], &[]);
    fields(message, |field, value| match (field, value) {
        (101, Field::Bytes(bytes)) => id = text(bytes),
        (2, Field::Bytes(bytes)) => snippet = bytes,
        (3, Field::Bytes(bytes)) => author = bytes,
        _ => {}
    })?;

    // `LiveChatMessageSnippet`: `type = 1`, `display_message = 16`, and one details message per type.
    let mut kind_number = 0;
    let mut display = String::new();
    let mut details: Vec<(u32, &[u8])> = Vec::new();
    fields(snippet, |field, value| match (field, value) {
        (1, Field::Varint(number)) => kind_number = number,
        (16, Field::Bytes(bytes)) => display = text(bytes),
        (field, Field::Bytes(bytes)) if (19..=34).contains(&field) => details.push((field, bytes)),
        _ => {}
    })?;
    let detail = |wanted: u32| {
        details
            .iter()
            .find(|(field, _)| *field == wanted)
            .map_or(&[][..], |(_, bytes)| *bytes)
    };
    let or_display = |own: String| {
        if own.trim().is_empty() {
            display.clone()
        } else {
            own
        }
    };

    let (kind, line_text, line_detail) = match kind_number {
        // TEXT_MESSAGE_EVENT: text_message_details = 19 { message_text = 1 }
        1 => (
            Kind::Chat,
            or_display(string_in(detail(19), 1)),
            String::new(),
        ),
        // SUPER_CHAT_EVENT: super_chat_details = 27 { amount_display_string = 3, user_comment = 4 }
        15 => (
            Kind::SuperChat,
            string_in(detail(27), 4),
            string_in(detail(27), 3),
        ),
        // SUPER_STICKER_EVENT: super_sticker_details = 28 { amount_display_string = 3, metadata = 5 { alt_text = 2 } }
        16 => (
            Kind::SuperChat,
            string_in(bytes_in(detail(28), 5), 2),
            string_in(detail(28), 3),
        ),
        // NEW_SPONSOR_EVENT: YouTube's own words ("Welcome to …!").
        7 => (Kind::Chat, display.clone(), String::new()),
        // MEMBER_MILESTONE_CHAT_EVENT: member_milestone_chat_details = 30 { user_comment = 3 }
        17 => (
            Kind::Chat,
            or_display(string_in(detail(30), 3)),
            String::new(),
        ),
        // MEMBERSHIP_GIFTING_EVENT: membership_gifting_details = 31 { count = 1, level_name = 2 }
        18 => {
            let level = string_in(detail(31), 2);
            let level = if level.trim().is_empty() {
                "Membership".into()
            } else {
                level
            };
            let count = number_in(detail(31), 1).clamp(1, u64::from(u32::MAX));
            (Kind::Gift, String::new(), format!("{level} ×{count}"))
        }
        // GIFT_EVENT: gift_details = 34 { gift_name = 1, combo_count = 8 }
        21 => {
            let count = number_in(detail(34), 8).clamp(1, u64::from(u32::MAX));
            (
                Kind::Gift,
                String::new(),
                format!("{} ×{count}", string_in(detail(34), 1)),
            )
        }
        _ => return None,
    };

    // `LiveChatMessageAuthorDetails`: `channel_id = 10101`, `display_name = 103`, `is_verified = 4`,
    // `is_chat_owner = 5`, `is_chat_sponsor = 6`, `is_chat_moderator = 7`.
    let mut name = String::new();
    let mut channel = String::new();
    let mut flags = [false; 4];
    fields(author, |field, value| match (field, value) {
        (103, Field::Bytes(bytes)) => name = text(bytes),
        (10_101, Field::Bytes(bytes)) => channel = text(bytes),
        (4..=7, Field::Varint(set)) => flags[(field - 4) as usize] = set != 0,
        _ => {}
    })?;
    let [verified, owner, member, moderator] = flags;
    let badges = [
        (owner, Badge::Owner),
        (moderator, Badge::Moderator),
        (member, Badge::Member),
        (verified, Badge::Verified),
    ]
    .into_iter()
    .filter_map(|(set, badge)| set.then_some(badge))
    .collect();

    (!id.is_empty()).then_some(ChatLine {
        platform: Platform::Youtube,
        id,
        author: name,
        // It goes into a ban request: an ID that is not plain is dropped, not escaped.
        author_id: Some(channel)
            .filter(|id| {
                id.len() <= MAX_CHAT_ID
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
            })
            .unwrap_or_default(),
        text: line_text,
        kind,
        detail: line_detail,
        badges,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(field: u32, value: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        put_bytes(&mut out, field, value);
        out
    }

    fn number(field: u32, value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        put_varint(&mut out, u64::from(field) << 3);
        put_varint(&mut out, value);
        out
    }

    fn message(parts: &[Vec<u8>]) -> Vec<u8> {
        parts.concat()
    }

    fn author(name: &str, owner: bool, moderator: bool, member: bool) -> Vec<u8> {
        message(&[
            bytes(10_101, b"UC123"),
            bytes(103, name.as_bytes()),
            number(4, 0),
            number(5, u64::from(owner)),
            number(6, u64::from(member)),
            number(7, u64::from(moderator)),
        ])
    }

    fn item(id: &str, snippet: Vec<u8>, author: Vec<u8>) -> Vec<u8> {
        bytes(
            1007,
            &message(&[
                bytes(200, b"youtube#liveChatMessage"),
                bytes(101, id.as_bytes()),
                bytes(2, &snippet),
                bytes(3, &author),
            ]),
        )
    }

    fn snippet(kind: u64, display: &str, details: Vec<u8>) -> Vec<u8> {
        message(&[
            number(1, kind),
            bytes(201, b"chat-1"),
            bytes(4, b"2026-12-02T10:00:00Z"),
            number(17, 1),
            bytes(16, display.as_bytes()),
            details,
        ])
    }

    #[test]
    fn a_sent_message_a_timeout_and_a_ban_have_youtubes_shape() {
        let sent = message_body("chat-1", "gg");
        assert_eq!(sent["snippet"]["liveChatId"], "chat-1");
        assert_eq!(sent["snippet"]["type"], "textMessageEvent");
        assert_eq!(sent["snippet"]["textMessageDetails"]["messageText"], "gg");

        let timeout = ban_body("chat-1", "UC123", Ban::Timeout);
        assert_eq!(timeout["snippet"]["type"], "temporary");
        assert_eq!(timeout["snippet"]["banDurationSeconds"], 300);
        assert_eq!(
            timeout["snippet"]["bannedUserDetails"]["channelId"],
            "UC123"
        );
        let forever = ban_body("chat-1", "UC123", Ban::Permanent);
        assert_eq!(forever["snippet"]["type"], "permanent");
        assert!(forever["snippet"].get("banDurationSeconds").is_none());
    }

    #[test]
    fn a_refused_chat_call_says_what_the_streamer_can_do() {
        let error = |reason: &str| format!(r#"{{"error":{{"errors":[{{"reason":"{reason}"}}]}}}}"#);
        let failed = |status, reason: &str| failure(status, error(reason).as_bytes()).unwrap_err();
        assert_eq!(failure(204, b""), Ok(()));
        assert_eq!(failed(401, "authError"), ChatFailure::Relink);
        assert_eq!(failed(403, "rateLimitExceeded"), ChatFailure::Limited);
        assert_eq!(failed(403, "liveChatEnded"), ChatFailure::Refused);
        assert_eq!(failed(404, "liveChatMessageNotFound"), ChatFailure::Refused);
        assert_eq!(failed(500, "backendError"), ChatFailure::Failed);
    }

    #[test]
    fn the_request_carries_the_chat_page_and_parts() {
        let request = list_request("Cg0KC2xpdmU", Some("GKgB"));
        let mut seen = Vec::new();
        fields(&request, |field, value| {
            if let Field::Bytes(bytes) = value {
                seen.push((field, text(bytes)));
            }
        })
        .unwrap();
        assert_eq!(
            seen,
            vec![
                (1, "Cg0KC2xpdmU".into()),
                (99, "GKgB".into()),
                (100, "id".into()),
                (100, "snippet".into()),
                (100, "authorDetails".into()),
            ]
        );
        let frame = grpc_frame(&request);
        assert_eq!(frame[0], 0);
        assert_eq!(
            u32::from_be_bytes(frame[1..5].try_into().unwrap()) as usize,
            request.len()
        );
    }

    #[test]
    fn a_stream_answer_maps_every_shown_type() {
        let answer = message(&[
            bytes(200, b"youtube#liveChatMessageListResponse"),
            bytes(100_602, b"next-page"),
            item(
                "LCC.text",
                snippet(1, "gg", bytes(19, &bytes(1, b"gg wp"))),
                author("Kiko", false, true, true),
            ),
            item(
                "LCC.super",
                snippet(
                    15,
                    "Rp50.000 from Kiko",
                    bytes(
                        27,
                        &message(&[
                            number(1, 50_000_000_000),
                            bytes(2, b"IDR"),
                            bytes(3, b"Rp50.000"),
                            bytes(4, b"semangat"),
                            number(5, 3),
                        ]),
                    ),
                ),
                author("Kiko", false, false, false),
            ),
            item(
                "LCC.sticker",
                snippet(
                    16,
                    "",
                    bytes(
                        28,
                        &message(&[
                            bytes(3, b"$2.00"),
                            bytes(5, &message(&[bytes(1, b"st1"), bytes(2, b"A dancing cat")])),
                        ]),
                    ),
                ),
                author("Ana", false, false, false),
            ),
            item(
                "LCC.member",
                snippet(7, "Welcome to Gold!", bytes(29, &bytes(1, b"Gold"))),
                author("Budi", false, false, true),
            ),
            item(
                "LCC.gifting",
                snippet(
                    18,
                    "",
                    bytes(31, &message(&[number(1, 5), bytes(2, b"Gold")])),
                ),
                author("Owner", true, false, false),
            ),
            item(
                "LCC.gift",
                snippet(
                    21,
                    "",
                    bytes(34, &message(&[bytes(1, b"Rose"), number(8, 3)])),
                ),
                author("Dewi", false, false, false),
            ),
            // Not shown: a deleted message and the chat ending.
            item(
                "LCC.gone",
                snippet(2, "", Vec::new()),
                author("X", false, false, false),
            ),
            item(
                "LCC.end",
                snippet(4, "", Vec::new()),
                author("X", false, false, false),
            ),
        ]);
        let list = decode_list(&answer).unwrap();
        assert_eq!(list.next_page_token.as_deref(), Some("next-page"));
        assert!(!list.offline);
        let shown: Vec<_> = list
            .lines
            .iter()
            .map(|l| {
                (
                    l.id.as_str(),
                    l.kind,
                    l.author.as_str(),
                    l.text.as_str(),
                    l.detail.as_str(),
                )
            })
            .collect();
        assert_eq!(
            shown,
            vec![
                ("LCC.text", Kind::Chat, "Kiko", "gg wp", ""),
                ("LCC.super", Kind::SuperChat, "Kiko", "semangat", "Rp50.000"),
                (
                    "LCC.sticker",
                    Kind::SuperChat,
                    "Ana",
                    "A dancing cat",
                    "$2.00"
                ),
                ("LCC.member", Kind::Chat, "Budi", "Welcome to Gold!", ""),
                ("LCC.gifting", Kind::Gift, "Owner", "", "Gold ×5"),
                ("LCC.gift", Kind::Gift, "Dewi", "", "Rose ×3"),
            ]
        );
        assert_eq!(list.lines[0].badges, vec![Badge::Moderator, Badge::Member]);
        assert_eq!(list.lines[4].badges, vec![Badge::Owner]);
        assert!(list.lines.iter().all(|l| l.platform == Platform::Youtube));
    }

    #[test]
    fn an_offline_answer_ends_the_chat_and_junk_is_refused() {
        let offline = message(&[bytes(2, b"2026-12-02T11:00:00Z"), bytes(100_602, b"p")]);
        assert!(decode_list(&offline).unwrap().offline);
        assert!(
            decode_list(&[0x0a, 0x05, b'a']).is_none(),
            "a length past the end"
        );
        assert!(decode_list(&[0x0b]).is_none(), "a group wire type");
        assert!(
            decode_list(&[0x80; 11]).is_none(),
            "a varint that never ends"
        );
    }

    #[test]
    fn grpc_frames_are_split_across_chunks() {
        let (one, two) = (grpc_frame(b"first"), grpc_frame(b"second message"));
        let joined = [one, two].concat();
        let mut frames = Frames::default();
        frames.push(&joined[..3]);
        assert_eq!(frames.next(), Ok(None));
        frames.push(&joined[3..12]);
        assert_eq!(frames.next(), Ok(Some(b"first".to_vec())));
        assert_eq!(frames.next(), Ok(None));
        frames.push(&joined[12..]);
        assert_eq!(frames.next(), Ok(Some(b"second message".to_vec())));

        let mut compressed = Frames::default();
        compressed.push(&[1, 0, 0, 0, 1, 0]);
        assert_eq!(compressed.next(), Err(()));
        let mut huge = Frames::default();
        huge.push(&[0, 0xff, 0xff, 0xff, 0xff]);
        assert_eq!(huge.next(), Err(()));
    }

    #[test]
    fn grpc_statuses_say_what_to_do_next() {
        assert_eq!(status_outcome(16), Streamed::Unauthenticated);
        assert_eq!(status_outcome(8), Streamed::Exhausted);
        assert_eq!(status_outcome(9), Streamed::ChatGone);
        assert_eq!(status_outcome(5), Streamed::ChatGone);
        assert_eq!(status_outcome(7), Streamed::Denied);
        assert_eq!(status_outcome(14), Streamed::Dropped);
        let mut headers = HeaderMap::new();
        assert_eq!(grpc_status(&headers), None);
        headers.insert("grpc-status", "9".parse().unwrap());
        assert_eq!(grpc_status(&headers), Some(9));
    }

    #[test]
    fn the_live_broadcast_gives_the_chat_id() {
        let list = br#"{"kind":"youtube#liveBroadcastListResponse","items":[{"id":"b1","snippet":{"title":"t"}},{"id":"b2","snippet":{"liveChatId":"KicKGFVDMTIzNDU2Nzg5MDEyMzQ1Njc4OTA"}}]}"#;
        assert_eq!(
            broadcast_chat(200, list),
            Ok(Some("KicKGFVDMTIzNDU2Nzg5MDEyMzQ1Njc4OTA".into()))
        );
        assert_eq!(broadcast_chat(200, br#"{"items":[]}"#), Ok(None));
        let quota = br#"{"error":{"code":403,"errors":[{"reason":"quotaExceeded"}]}}"#;
        assert_eq!(broadcast_chat(403, quota), Err(Stop::Limited));
        let scope = br#"{"error":{"code":403,"errors":[{"reason":"insufficientPermissions"}]}}"#;
        assert_eq!(broadcast_chat(403, scope), Err(Stop::Relink));
        let disabled = br#"{"error":{"code":403,"errors":[{"reason":"liveStreamingNotEnabled"}]}}"#;
        assert_eq!(broadcast_chat(403, disabled), Err(Stop::Failed));
        assert_eq!(broadcast_chat(401, b""), Err(Stop::Relink));
        assert_eq!(broadcast_chat(500, b""), Err(Stop::Retry));
    }
}
