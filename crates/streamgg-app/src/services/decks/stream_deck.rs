//! Stream Deck transport: a WebSocket server on 127.0.0.1 that the StreamGG plugin in the
//! Stream Deck app connects to (ADR 0007).
//!
//! Security rules from the ADR: loopback only, handshakes with an `Origin` header are refused
//! (browsers always send one), at most 8 connections, 4 KiB messages, a `hello` within 5 seconds,
//! and keys count only from a paired device that proved it holds its token. Tokens are never
//! logged.
//!
//! Protocol version 2: StreamGG speaks first with a `challenge` carrying a random nonce, and a
//! paired plugin answers in its `hello` with `proof`, HMAC-SHA256 of the nonce keyed with the
//! SHA-256 hex of its token, so a process squatting the port never learns the token. The token
//! crosses the socket once, in `paired`, to the one session the user paired. A session that is
//! not paired is closed after [`PAIRING_TIMEOUT`], so idle strangers cannot keep the slots.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::services::AppHandle;
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, broadcast};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::{StatusCode, header::ORIGIN};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use super::{DeckKind, DeckNotice, FoundDeck, TransportState, set_transport};
use crate::services::db::Store;

const ADDRESS: (&str, u16) = ("127.0.0.1", 47613);
const VERSION: u32 = 2;
const MAX_CONNECTIONS: usize = 8;
const MAX_MESSAGE: usize = 4 * 1024;
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// Long enough for the user to find the deck in StreamGG and pair it; the plugin reconnects after.
#[cfg(not(test))]
const PAIRING_TIMEOUT: Duration = Duration::from_secs(120);
#[cfg(test)]
const PAIRING_TIMEOUT: Duration = Duration::from_secs(1);

/// Numbers the sessions, so a pairing goes to the session the user approved. 0 is MIDI's.
static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);

/// What the plugin sends.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum Incoming {
    Hello(Hello),
    Key { key: u16, pressed: bool },
}

/// No `Debug`: it carries a proof of the pairing token.
#[derive(Deserialize)]
struct Hello {
    version: u32,
    device: String,
    name: String,
    model: String,
    columns: u8,
    rows: u8,
    /// HMAC-SHA256 of the challenge's nonce keyed with the SHA-256 hex of the token, if paired.
    proof: Option<String>,
}

/// A text frame from the plugin, or `None` when it is not a valid message of this version.
fn parse(text: &str) -> Option<Incoming> {
    if text.len() > MAX_MESSAGE {
        return None;
    }
    let message: Incoming = serde_json::from_str(text).ok()?;
    match &message {
        Incoming::Hello(hello) if hello.version != VERSION || hello.device.is_empty() => None,
        _ => Some(message),
    }
}

/// Refuses handshakes that carry an `Origin` header, so a web page cannot pose as a deck.
// The signature is tungstenite's `Callback`; its error type is not ours to shrink.
#[allow(clippy::result_large_err)]
fn refuse_origin(request: &Request, response: Response) -> Result<Response, ErrorResponse> {
    if request.headers().contains_key(ORIGIN) {
        let mut refused = ErrorResponse::new(None);
        *refused.status_mut() = StatusCode::FORBIDDEN;
        return Err(refused);
    }
    Ok(response)
}

/// Starts the transport in the background.
pub fn start(app: &AppHandle) {
    crate::services::handle::spawn(listen(app.clone()));
}

async fn listen(app: AppHandle) {
    let listener = match TcpListener::bind(ADDRESS).await {
        Ok(listener) => listener,
        Err(_) => return set_transport(&app, DeckKind::StreamDeck, TransportState::Unavailable),
    };
    set_transport(&app, DeckKind::StreamDeck, TransportState::Ready);
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            // Out of file descriptors and the like: do not spin.
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        // Over the limit the socket is dropped at once.
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            continue;
        };
        let app = app.clone();
        crate::services::handle::spawn(async move {
            serve(&app, stream).await;
            drop(slot);
        });
    }
}

/// Handshake, the challenge, and the first text frame, which must be a valid `hello`. Returns the
/// nonce the `hello`'s proof must answer.
async fn greet(stream: TcpStream) -> Option<(WebSocketStream<TcpStream>, Hello, String)> {
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE));
    let mut socket =
        tokio_tungstenite::accept_hdr_async_with_config(stream, refuse_origin, Some(config))
            .await
            .ok()?;
    let nonce = super::new_token().ok()?;
    let challenge = json!({ "type": "challenge", "version": VERSION, "nonce": nonce });
    socket.send(text(challenge)).await.ok()?;
    loop {
        match socket.next().await? {
            Ok(Message::Text(text)) => {
                return match parse(text.as_str()) {
                    Some(Incoming::Hello(hello)) => Some((socket, hello, nonce)),
                    _ => None,
                };
            }
            Ok(Message::Ping(_) | Message::Pong(_)) => {}
            _ => return None,
        }
    }
}

async fn serve(app: &AppHandle, stream: TcpStream) {
    // Subscribed before the hello is handled, so a pairing right after it is not missed.
    let mut notices = super::subscribe_notices(app);
    let mut lit = super::subscribe_lit(app);
    let Ok(Some((socket, hello, nonce))) = tokio::time::timeout(HELLO_TIMEOUT, greet(stream)).await
    else {
        return;
    };
    let session = NEXT_SESSION.fetch_add(1, Ordering::Relaxed);
    let (mut sink, mut frames) = socket.split();
    let kind = DeckKind::StreamDeck;
    let device = hello.device.clone();
    let deck_for = || app.state::<Store>().deck_for(kind, &device).ok().flatten();
    let found = FoundDeck {
        kind,
        device: hello.device,
        name: hello.name,
        model: hello.model,
        columns: hello.columns,
        rows: hello.rows,
        session,
    };

    // The paired deck id once this session proved it holds the token.
    let mut verified = None;
    match (deck_for(), hello.proof) {
        (Some(id), Some(proof)) if super::verify_proof(app, kind, &device, &nonce, &proof) => {
            verified = Some(id);
            super::set_connected(app, kind, &device, true);
        }
        // A paired device without its token is refused, not offered for pairing again.
        (Some(_), _) => {
            let _ = sink.send(text(json!({ "type": "rejected" }))).await;
            let _ = sink.close().await;
            return;
        }
        (None, proof) => {
            // A token from an earlier pairing that no longer exists.
            if proof.is_some() && sink.send(text(json!({ "type": "forget" }))).await.is_err() {
                return;
            }
            super::found(app, found.clone());
        }
    }

    let mut sent: Option<Vec<u16>> = None;
    lit.mark_changed();
    let pairing = tokio::time::sleep(PAIRING_TIMEOUT);
    tokio::pin!(pairing);
    loop {
        tokio::select! {
            // Not paired in time: the slot goes back, and the plugin reconnects to be offered again.
            () = &mut pairing, if verified.is_none() => break,
            frame = frames.next() => match frame {
                Some(Ok(Message::Text(frame))) => match parse(frame.as_str()) {
                    Some(Incoming::Key { key, pressed }) => {
                        // Keys from a device that is not paired and verified do nothing.
                        if verified.is_some() {
                            let (app, device) = (app.clone(), device.clone());
                            crate::services::handle::spawn_blocking(move || {
                                super::press(&app, kind, &device, key, pressed);
                            });
                        }
                    }
                    Some(Incoming::Hello(_)) => {}
                    None => break,
                },
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                _ => break,
            },
            notice = notices.recv() => match notice {
                Ok(DeckNotice::Paired { kind: DeckKind::StreamDeck, device: paired, session: approved, token: Some(token) })
                    if approved == session && paired == device && verified.is_none() =>
                {
                    if sink.send(text(json!({ "type": "paired", "token": token }))).await.is_err() {
                        break;
                    }
                    verified = deck_for();
                    sent = None;
                    lit.mark_changed();
                }
                Ok(DeckNotice::Removed { kind: DeckKind::StreamDeck, device: removed }) if removed == device => {
                    if sink.send(text(json!({ "type": "forget" }))).await.is_err() {
                        break;
                    }
                    if verified.take().is_some() {
                        super::found(app, found.clone());
                        pairing.as_mut().reset(tokio::time::Instant::now() + PAIRING_TIMEOUT);
                    }
                }
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            },
            changed = lit.changed() => {
                if changed.is_err() {
                    break;
                }
                let Some(id) = verified else { continue };
                let keys = lit.borrow_and_update().get(&id).cloned().unwrap_or_default();
                if sent.as_ref() != Some(&keys) {
                    if sink.send(text(json!({ "type": "lit", "keys": keys }))).await.is_err() {
                        break;
                    }
                    sent = Some(keys);
                }
            }
        }
    }

    let _ = sink.close().await;
    // Off the async thread: either may release push-to-talk, which waits for the engine.
    let app = app.clone();
    let _ = crate::services::handle::spawn_blocking(move || {
        if verified.is_some() {
            super::set_connected(&app, kind, &device, false);
        } else {
            super::lost(&app, kind, &device);
        }
    })
    .await;
}

fn text(value: serde_json::Value) -> Message {
    Message::text(value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELLO: &str = r#"{"type":"hello","version":2,"device":"ABC","name":"Desk","model":"Stream Deck MK.2","columns":5,"rows":3,"proof":null}"#;

    #[test]
    fn parses_a_good_hello_and_keys() {
        let Some(Incoming::Hello(hello)) = parse(HELLO) else {
            panic!("hello not parsed");
        };
        assert_eq!(
            (hello.device.as_str(), hello.columns, hello.rows),
            ("ABC", 5, 3)
        );
        assert!(hello.proof.is_none());
        let with_proof = HELLO.replace("null", r#""abc""#);
        assert!(matches!(
            parse(&with_proof),
            Some(Incoming::Hello(Hello { proof: Some(_), .. }))
        ));
        assert!(matches!(
            parse(r#"{"type":"key","key":7,"pressed":true}"#),
            Some(Incoming::Key {
                key: 7,
                pressed: true
            })
        ));
    }

    #[test]
    fn refuses_wrong_version_garbage_and_oversize() {
        // Version 1 sent the token itself.
        assert!(parse(&HELLO.replace(r#""version":2"#, r#""version":1"#)).is_none());
        assert!(parse(&HELLO.replace(r#""device":"ABC""#, r#""device":"""#)).is_none());
        assert!(parse("not json").is_none());
        assert!(parse(r#"{"type":"paired","token":"x"}"#).is_none());
        assert!(parse(r#"{"type":"key","key":-1,"pressed":true}"#).is_none());
        assert!(parse(r#"{"type":"hello","version":2}"#).is_none());
        let padded = HELLO.replace(
            r#""name":"Desk""#,
            &format!(r#""name":"{}""#, "x".repeat(MAX_MESSAGE)),
        );
        assert!(parse(&padded).is_none());
    }

    type Client = WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

    /// Connects, reads the challenge and says hello as `device`; returns the challenge's nonce.
    async fn hello(port: u16, device: &str, proof: impl Fn(&str) -> Option<String>) -> Client {
        let (mut client, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}"))
            .await
            .expect("connects");
        let challenge = next(&mut client).await.expect("a challenge");
        assert_eq!(challenge["type"], "challenge");
        let nonce = challenge["nonce"].as_str().expect("a nonce");
        assert_eq!(nonce.len(), 64);
        let hello = json!({
            "type": "hello", "version": VERSION, "device": device, "name": "Desk",
            "model": "Stream Deck MK.2", "columns": 5, "rows": 3, "proof": proof(nonce),
        });
        client.send(text(hello)).await.expect("sends");
        client
    }

    /// The next JSON message, or `None` when the session closed or stayed quiet for 3 seconds.
    async fn next(client: &mut Client) -> Option<serde_json::Value> {
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(3), client.next()).await;
            match frame.ok()?? {
                Ok(Message::Text(text)) => return serde_json::from_str(text.as_str()).ok(),
                Ok(Message::Ping(_) | Message::Pong(_)) => {}
                _ => return None,
            }
        }
    }

    fn found(app: &AppHandle) -> Vec<FoundDeck> {
        super::super::state(app).expect("state").found
    }

    async fn until(what: impl Fn() -> bool) {
        for _ in 0..200 {
            if what() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("it never happened");
    }

    #[gpui::test]
    fn pairs_one_session_proves_the_token_without_sending_it_and_closes_idle_strangers(
        cx: &mut gpui::TestAppContext,
    ) {
        let app = super::super::test_app(cx, "stream-deck-sessions");
        // The sessions run on the services' tokio runtime, not the test scheduler.
        cx.executor().allow_parking();
        let server = app.clone();
        crate::services::handle::block_on(async move {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let app = server.clone();
            crate::services::handle::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let app = app.clone();
                    crate::services::handle::spawn(async move { serve(&app, stream).await });
                }
            });

            // A stranger claims the device id first, then the plugin the user pairs.
            let mut stranger = hello(port, "SD-1", |_| None).await;
            until(|| found(&server).len() == 1).await;
            let first = found(&server)[0].session;
            let mut plugin = hello(port, "SD-1", |_| None).await;
            until(|| found(&server).first().is_some_and(|f| f.session != first)).await;
            super::super::add(&server, DeckKind::StreamDeck, "SD-1", "Main").expect("paired");

            let paired = next(&mut plugin)
                .await
                .expect("the paired session hears it");
            assert_eq!(paired["type"], "paired");
            let token = paired["token"].as_str().expect("a token").to_owned();
            // The stranger never sees the token, and is closed once its pairing time is up.
            let started = std::time::Instant::now();
            while let Some(message) = next(&mut stranger).await {
                assert_ne!(message["type"], "paired");
            }
            assert!(started.elapsed() < PAIRING_TIMEOUT * 3);

            // On reconnect the plugin proves the token for this nonce; it is verified and lit.
            let key = super::super::hash(&token);
            let proof = |nonce: &str| super::super::hmac_sha256(key.as_bytes(), nonce.as_bytes());
            let mut again = hello(port, "SD-1", |nonce| Some(proof(nonce))).await;
            assert_eq!(next(&mut again).await.expect("lit")["type"], "lit");

            // A proof for another nonce (a replay), or the bare token, is refused.
            let mut replay = hello(port, "SD-1", |_| Some(proof("an old nonce"))).await;
            assert_eq!(
                next(&mut replay).await.expect("refused")["type"],
                "rejected"
            );
            let mut bare = hello(port, "SD-1", |_| Some(token.clone())).await;
            assert_eq!(next(&mut bare).await.expect("refused")["type"], "rejected");

            // The verified session is not closed when the pairing time is up.
            tokio::time::sleep(PAIRING_TIMEOUT * 2).await;
            again
                .send(text(json!({ "type": "key", "key": 0, "pressed": false })))
                .await
                .expect("still open");
            assert!(
                tokio::time::timeout(Duration::from_millis(300), again.next())
                    .await
                    .is_err(),
                "nothing closes it"
            );
        });
        cx.run_until_parked();
    }

    #[test]
    fn refuses_handshakes_with_an_origin() {
        let request = |origin: Option<&str>| {
            let mut builder = Request::builder().uri("ws://127.0.0.1:47613/");
            if let Some(origin) = origin {
                builder = builder.header(ORIGIN, origin);
            }
            builder.body(()).expect("request")
        };
        assert!(refuse_origin(&request(None), Response::new(())).is_ok());
        for origin in ["null", "https://example.com"] {
            let refused = refuse_origin(&request(Some(origin)), Response::new(()))
                .expect_err("origin refused");
            assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        }
    }
}
