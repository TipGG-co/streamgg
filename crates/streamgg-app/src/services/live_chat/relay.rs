//! The relay: one WebSocket to TipGG realtime's `GET /connector?token=cct_…`, which accepts only `ping` and
//! `chat` from a connector (TipGG's `ConnectorClientMessage`), at most one connection per token, 20 chat lines
//! a second and 2048 bytes a message. It reconnects with capped backoff and jitter and drops the lines read
//! while it is offline. Close code 4401 (token revoked) and 4429 (another connection took over the token) end
//! it: reconnecting would fail, or would kick the other client, so the streamer decides.

use std::future::Future;
use std::time::Duration;

use crate::services::AppHandle;
use futures::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{self, Message};

use super::{ChatLine, Limiter, RelayState, now_ms, set_relay};
use crate::services::tipgg_auth::Secret;
use crate::services::tipgg_config;
use crate::services::tipgg_realtime::{backoff, jitter};

const PING: &str = r#"{"type":"ping"}"#;
/// TipGG's overlay client pings at this rate; the gateway also sends WebSocket pings.
const PING_EVERY: Duration = Duration::from_secs(25);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// The gateway only sends `pong` and close frames to a connector.
const MAX_MESSAGE: usize = 64 * 1024;
const CLOSE_REVOKED: u16 = 4401;
const CLOSE_REPLACED: u16 = 4429;

/// Why the relay stopped for good.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum End {
    Revoked,
    Replaced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Closed {
    End(End),
    Dropped,
}

fn closed_by(code: Option<u16>) -> Closed {
    match code {
        Some(CLOSE_REVOKED) => Closed::End(End::Revoked),
        Some(CLOSE_REPLACED) => Closed::End(End::Replaced),
        _ => Closed::Dropped,
    }
}

/// Relays `lines` until the token stops working.
pub(super) async fn run(
    app: &AppHandle,
    token: &Secret,
    lines: &mut mpsc::Receiver<ChatLine>,
) -> End {
    let mut open = true;
    let mut attempt = 0u32;
    loop {
        set_relay(app, RelayState::Connecting);
        let closed = match dropping(connect(token), lines, &mut open).await {
            Ok(socket) => {
                attempt = 0;
                set_relay(app, RelayState::Online);
                pump(socket, lines, &mut open).await
            }
            Err(closed) => closed,
        };
        if let Closed::End(end) = closed {
            return end;
        }
        set_relay(app, RelayState::Offline);
        let delay = backoff(attempt, jitter());
        attempt = attempt.saturating_add(1);
        dropping(tokio::time::sleep(delay), lines, &mut open).await;
    }
}

/// Runs `work` while throwing away the lines that arrive meanwhile: nothing is queued for later.
async fn dropping<T>(
    work: impl Future<Output = T>,
    lines: &mut mpsc::Receiver<ChatLine>,
    open: &mut bool,
) -> T {
    tokio::pin!(work);
    loop {
        tokio::select! {
            out = &mut work => return out,
            line = lines.recv(), if *open => if line.is_none() { *open = false },
        }
    }
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(token: &Secret) -> Result<Socket, Closed> {
    let Some(mut url) = tipgg_config::connector_url() else {
        return Err(Closed::Dropped);
    };
    // The gateway takes the connector token in the query string only; this URL is never logged or shown.
    url.query_pairs_mut().append_pair("token", token.expose());
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE));
    let connecting =
        tokio_tungstenite::connect_async_with_config(url.as_str(), Some(config), false);
    match tokio::time::timeout(CONNECT_TIMEOUT, connecting).await {
        Ok(Ok((socket, _))) => Ok(socket),
        Ok(Err(tungstenite::Error::Http(response))) if response.status() == 401 => {
            Err(Closed::End(End::Revoked))
        }
        _ => Err(Closed::Dropped),
    }
}

async fn pump(socket: Socket, lines: &mut mpsc::Receiver<ChatLine>, open: &mut bool) -> Closed {
    let (mut sink, mut stream) = socket.split();
    let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + PING_EVERY, PING_EVERY);
    let mut limiter = Limiter::default();
    loop {
        tokio::select! {
            _ = ping.tick() => {
                if sink.send(Message::text(PING)).await.is_err() {
                    return Closed::Dropped;
                }
            }
            line = lines.recv(), if *open => match line {
                Some(line) => {
                    if limiter.allow(std::time::Instant::now())
                        && let Some(message) = line.to_message(now_ms())
                        && sink.send(Message::text(message)).await.is_err()
                    {
                        return Closed::Dropped;
                    }
                }
                None => *open = false,
            },
            frame = stream.next() => match frame {
                Some(Ok(Message::Close(frame))) => {
                    return closed_by(frame.map(|frame| u16::from(frame.code)));
                }
                // `pong`; WebSocket pings are answered by tungstenite.
                Some(Ok(_)) => {}
                Some(Err(_)) | None => return Closed::Dropped,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::Kind;
    use super::super::tests::line;
    use super::*;

    #[test]
    fn only_a_revoked_or_taken_token_stops_the_relay() {
        assert_eq!(closed_by(Some(4401)), Closed::End(End::Revoked));
        assert_eq!(closed_by(Some(4429)), Closed::End(End::Replaced));
        // Too many messages, a restart, an internal error, or no code: reconnect with backoff.
        for code in [Some(1008), Some(1001), Some(1011), Some(1013), None] {
            assert_eq!(closed_by(code), Closed::Dropped, "{code:?}");
        }
    }

    #[test]
    fn lines_read_while_offline_are_dropped_not_queued() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (sender, mut lines) = mpsc::channel(4);
            let mut open = true;
            // Five times the buffer arrives during the wait; it ends only once the buffer is empty again.
            let feeding = async {
                for _ in 0..20 {
                    let _ = sender.send(line(Kind::Chat, "hi", "")).await;
                }
                while sender.capacity() < 4 {
                    tokio::task::yield_now().await;
                }
                "slept"
            };
            let out = tokio::time::timeout(
                Duration::from_secs(5),
                dropping(feeding, &mut lines, &mut open),
            )
            .await
            .expect("lines are drained while the relay waits");
            assert_eq!(out, "slept");
            assert!(
                lines.try_recv().is_err(),
                "nothing waits for the next connection"
            );

            // Once every reader is gone the channel closes and the relay stops polling it.
            drop(sender);
            dropping(
                tokio::time::sleep(Duration::from_millis(1)),
                &mut lines,
                &mut open,
            )
            .await;
            assert!(!open);
        });
    }
}
