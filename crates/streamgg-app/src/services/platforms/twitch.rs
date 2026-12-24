//! Twitch Helix calls made with an access token TipGG lends for the linked channel: the channel's stream key,
//! which becomes the Twitch stream destination's key (docs read 2026-12-20:
//! dev.twitch.tv/docs/api/reference/#get-stream-key; it needs `channel:read:stream_key`, which TipGG asks
//! for when the streamer links Twitch).

use serde::Deserialize;

use super::{PlatformFailure, send};
use crate::services::tipgg_auth::{PlatformAccess, Secret};

const STREAM_KEY: &str = "https://api.twitch.tv/helix/streams/key";

/// Twitch's own ingest, which sends the stream to the nearest server.
pub(super) const INGEST: &str = "rtmps://live.twitch.tv:443/app";

/// Twitch keys are about 50 characters; anything far longer or not plain is not a key.
const MAX_KEY: usize = 256;

/// `GET /helix/streams/key` for the linked channel.
pub(super) async fn stream_key(
    http: &reqwest::Client,
    access: &PlatformAccess,
) -> Result<Secret, PlatformFailure> {
    // TipGG's answer lacks the IDs Twitch needs: retrying cannot help, and a relink would not either.
    if access.account_id.is_empty() || access.client_id.is_empty() {
        return Err(PlatformFailure::Failed);
    }
    // TipGG's IDs are plain (`tipgg_auth::platform_access` drops any other), so they go in the URL as is.
    let request = http
        .get(format!("{STREAM_KEY}?broadcaster_id={}", access.account_id))
        .bearer_auth(access.access_token.expose())
        .header("Client-Id", &access.client_id);
    let (status, body) = send(request).await?;
    match status {
        200..300 => parse_key(&body).ok_or(PlatformFailure::Failed),
        // The lent token was refused or lacks the scope (a link made before TipGG asked for it).
        401 => Err(PlatformFailure::Relink),
        // Twitch wants more from the account before it may stream (for example two-factor authentication).
        403 => Err(PlatformFailure::StreamingBlocked),
        _ => Err(PlatformFailure::PlatformUnavailable),
    }
}

fn parse_key(body: &[u8]) -> Option<Secret> {
    #[derive(Deserialize)]
    struct Body {
        data: Vec<Item>,
    }
    #[derive(Deserialize)]
    struct Item {
        stream_key: String,
    }
    let key = serde_json::from_slice::<Body>(body)
        .ok()?
        .data
        .into_iter()
        .next()?
        .stream_key;
    let plain =
        !key.is_empty() && key.len() <= MAX_KEY && key.bytes().all(|b| b.is_ascii_graphic());
    plain.then_some(Secret(key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_is_read_from_helix_and_anything_odd_is_refused() {
        let key = parse_key(br#"{"data":[{"stream_key":"live_44322889_a34ub37c8ajv98a0"}]}"#);
        assert_eq!(key.unwrap().expose(), "live_44322889_a34ub37c8ajv98a0");
        assert!(parse_key(br#"{"data":[]}"#).is_none());
        assert!(parse_key(br#"{"data":[{"stream_key":""}]}"#).is_none());
        assert!(parse_key(br#"{"data":[{"stream_key":"live 1\n"}]}"#).is_none());
        assert!(parse_key(b"not json").is_none());
    }
}
