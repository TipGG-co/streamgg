//! YouTube Data API calls made with an access token TipGG lends for the linked channel: the channel's title
//! and subscriber count, and a reusable RTMP stream (found or created) whose ingest address and key become the
//! YouTube stream destination. The same token creates, binds and ends the broadcast of a stream, sets its
//! thumbnail and reads its viewer count (Go Live › YouTube broadcast, docs read 2026-12-15:
//! developers.google.com/youtube/v3/live/docs/liveBroadcasts and /docs/thumbnails/set).

use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use super::broadcast::BroadcastFailure;
use super::{Channel, Ingest, MAX_NAME, PlatformFailure, send};
use crate::services::settings::{BroadcastPrivacy, IngestServers, YoutubeBroadcast};
use crate::services::tipgg_auth::Secret;

const API: &str = "https://www.googleapis.com/youtube/v3";
const THUMBNAIL: &str = "https://www.googleapis.com/upload/youtube/v3/thumbnails/set";
/// YouTube's IDs (broadcast, stream, chat) are short and plain; anything else is not used in a call.
const MAX_ID: usize = 256;

/// `channels.list?mine=true`: title and subscriber count.
pub(super) async fn channel(
    http: &reqwest::Client,
    access: &Secret,
) -> Result<Channel, PlatformFailure> {
    let url = format!("{API}/channels?part=snippet,statistics&mine=true");
    let (status, body) = send(http.get(url).bearer_auth(access.expose())).await?;
    if !(200..300).contains(&status) {
        return Err(PlatformFailure::Failed);
    }
    parse_channel(&body)
}

/// A reusable RTMP stream of the channel other than the one with the key `taken`, or a new one when there is none.
pub(super) async fn ingest(
    http: &reqwest::Client,
    access: &Secret,
    taken: Option<&str>,
) -> Result<Ingest, PlatformFailure> {
    let url = format!("{API}/liveStreams?part=id,cdn,contentDetails&mine=true&maxResults=50");
    let (status, body) = send(http.get(url).bearer_auth(access.expose())).await?;
    check(status, &body)?;
    if let Some(ingest) = pick_stream(&body, taken) {
        return Ok(ingest);
    }
    let url = format!("{API}/liveStreams?part=id,snippet,cdn,contentDetails");
    let stream = serde_json::json!({
        "snippet": { "title": "StreamGG" },
        "cdn": { "ingestionType": "rtmp", "resolution": "variable", "frameRate": "variable" },
        "contentDetails": { "isReusable": true },
    });
    let (status, body) = send(http.post(url).bearer_auth(access.expose()).json(&stream)).await?;
    check(status, &body)?;
    serde_json::from_slice::<StreamItem>(&body)
        .ok()
        .and_then(StreamItem::ingest)
        .ok_or(PlatformFailure::Failed)
}

fn check(status: u16, body: &[u8]) -> Result<(), PlatformFailure> {
    match status {
        200..300 => Ok(()),
        403 if live_streaming_not_enabled(body) => Err(PlatformFailure::LiveStreamingNotEnabled),
        _ => Err(PlatformFailure::Failed),
    }
}

pub(super) fn parse_channel(body: &[u8]) -> Result<Channel, PlatformFailure> {
    #[derive(Deserialize)]
    struct Channels {
        #[serde(default)]
        items: Vec<Item>,
    }
    #[derive(Deserialize)]
    struct Item {
        snippet: Snippet,
        statistics: Option<Statistics>,
    }
    #[derive(Deserialize)]
    struct Snippet {
        title: String,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Statistics {
        // The API sends counts as strings.
        subscriber_count: Option<String>,
        #[serde(default)]
        hidden_subscriber_count: bool,
    }
    let channels: Channels = serde_json::from_slice(body).map_err(|_| PlatformFailure::Failed)?;
    let item = channels
        .items
        .into_iter()
        .next()
        .ok_or(PlatformFailure::NoChannel)?;
    let audience = item
        .statistics
        .filter(|s| !s.hidden_subscriber_count)
        .and_then(|s| s.subscriber_count?.parse::<u64>().ok())
        .map(|count| u32::try_from(count).unwrap_or(u32::MAX));
    Ok(Channel::new(&item.snippet.title, audience))
}

// No `Debug`: `stream_name` is the stream key.
#[derive(Deserialize)]
pub(super) struct StreamItem {
    id: Option<String>,
    cdn: Option<Cdn>,
    #[serde(rename = "contentDetails")]
    content_details: Option<ContentDetails>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Cdn {
    ingestion_type: Option<String>,
    ingestion_info: Option<IngestionInfo>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IngestionInfo {
    stream_name: Option<String>,
    ingestion_address: Option<String>,
    backup_ingestion_address: Option<String>,
    rtmps_ingestion_address: Option<String>,
    rtmps_backup_ingestion_address: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ContentDetails {
    #[serde(default)]
    is_reusable: bool,
}

impl StreamItem {
    /// The ingest settings of an RTMP stream: its four addresses, each kept only with the right scheme, and
    /// its key. A stream without a primary address is not usable.
    fn ingest(self) -> Option<Ingest> {
        let cdn = self.cdn?;
        if cdn.ingestion_type.as_deref() != Some("rtmp") {
            return None;
        }
        let info = cdn.ingestion_info?;
        let key = info.stream_name.filter(|k| !k.is_empty())?;
        let tls = |a: Option<String>| a.filter(|a| a.starts_with("rtmps://"));
        let plain = |a: Option<String>| a.filter(|a| a.starts_with("rtmp://"));
        let servers = IngestServers {
            primary: tls(info.rtmps_ingestion_address),
            backup: tls(info.rtmps_backup_ingestion_address),
            primary_rtmp: plain(info.ingestion_address),
            backup_rtmp: plain(info.backup_ingestion_address),
        };
        if servers.primary.is_none() && servers.primary_rtmp.is_none() {
            return None;
        }
        Some(Ingest {
            servers,
            key: Secret(key),
            stream: self.id.filter(|id| is_id(id)),
        })
    }
}

/// `liveStreams.list`: the first reusable RTMP stream. A non-reusable stream belongs to one broadcast and
/// stops working after it, and `taken` is the key the streamer gave the vertical canvas.
pub(super) fn pick_stream(body: &[u8], taken: Option<&str>) -> Option<Ingest> {
    #[derive(Deserialize)]
    struct Streams {
        #[serde(default)]
        items: Vec<StreamItem>,
    }
    serde_json::from_slice::<Streams>(body)
        .ok()?
        .items
        .into_iter()
        .filter(|item| item.content_details.as_ref().is_some_and(|c| c.is_reusable))
        .filter_map(StreamItem::ingest)
        .find(|ingest| Some(ingest.key.expose()) != taken)
}

/// YouTube's 403 reason when the channel has not been enabled for live streaming.
pub(super) fn live_streaming_not_enabled(body: &[u8]) -> bool {
    #[derive(Deserialize)]
    struct Body {
        error: Error,
    }
    #[derive(Deserialize)]
    struct Error {
        #[serde(default)]
        errors: Vec<Reason>,
    }
    #[derive(Deserialize)]
    struct Reason {
        reason: Option<String>,
    }
    serde_json::from_slice::<Body>(body).is_ok_and(|body| {
        body.error
            .errors
            .iter()
            .any(|e| e.reason.as_deref() == Some("liveStreamingNotEnabled"))
    })
}

// ---------------------------------------------------------------------------------------------
// Broadcasts.

fn is_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_ID && id.bytes().all(|b| b.is_ascii_graphic())
}

/// A broadcast of the channel. `title` is untrusted text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Broadcast {
    pub id: String,
    pub title: String,
    /// Its live chat, when YouTube made one.
    pub chat: Option<String>,
    /// When it is scheduled to start (RFC 3339), as YouTube sent it.
    pub scheduled: Option<String>,
}

fn broadcast(item: &Value) -> Option<Broadcast> {
    let id = item["id"].as_str().filter(|id| is_id(id))?;
    let snippet = &item["snippet"];
    let text = |value: &Value| value.as_str().map(str::to_owned);
    Some(Broadcast {
        id: id.to_owned(),
        title: snippet["title"]
            .as_str()
            .unwrap_or_default()
            .chars()
            .take(MAX_NAME)
            .collect(),
        chat: text(&snippet["liveChatId"]).filter(|chat| is_id(chat)),
        scheduled: text(&snippet["scheduledStartTime"]),
    })
}

/// The first error reason of a Data API error answer.
fn reason(body: &[u8]) -> Option<String> {
    let error: Value = serde_json::from_slice(body).ok()?;
    Some(error["error"]["errors"][0]["reason"].as_str()?.to_owned())
}

fn outcome(status: u16, body: &[u8]) -> Result<(), BroadcastFailure> {
    if (200..300).contains(&status) {
        return Ok(());
    }
    Err(match (status, reason(body).as_deref()) {
        // A token TipGG just lent was refused: the grant is gone.
        (401, _) => BroadcastFailure::Relink,
        (_, Some("liveStreamingNotEnabled")) => BroadcastFailure::LiveStreamingNotEnabled,
        (429, _)
        | (
            _,
            Some(
                "quotaExceeded"
                | "rateLimitExceeded"
                | "userRateLimitExceeded"
                | "userRequestsExceedRateLimit",
            ),
        ) => BroadcastFailure::Limited,
        (400, _) => BroadcastFailure::Rejected,
        _ => BroadcastFailure::Failed,
    })
}

async fn call(request: reqwest::RequestBuilder) -> Result<(u16, Vec<u8>), BroadcastFailure> {
    send(request).await.map_err(|_| BroadcastFailure::Failed)
}

fn url(base: &str, params: &[(&str, &str)]) -> Result<Url, BroadcastFailure> {
    Url::parse_with_params(base, params).map_err(|_| BroadcastFailure::Failed)
}

/// The body of `liveBroadcasts.insert`. The broadcast starts when video reaches the bound stream and ends
/// when it stops, so a crash of this app does not leave it live; there is no monitor stage.
pub(super) fn new_broadcast(info: &YoutubeBroadcast, start: &str) -> Value {
    json!({
        "snippet": {
            "title": info.title.trim(),
            "description": info.description,
            "scheduledStartTime": start,
        },
        "status": {
            "privacyStatus": match info.privacy {
                BroadcastPrivacy::Public => "public",
                BroadcastPrivacy::Unlisted => "unlisted",
                BroadcastPrivacy::Private => "private",
            },
            "selfDeclaredMadeForKids": info.made_for_kids,
        },
        "contentDetails": {
            "enableAutoStart": true,
            "enableAutoStop": true,
            "monitorStream": { "enableMonitorStream": false },
        },
    })
}

/// `liveBroadcasts.insert` (1 unit).
pub(super) async fn create_broadcast(
    http: &reqwest::Client,
    access: &Secret,
    info: &YoutubeBroadcast,
    start: &str,
) -> Result<Broadcast, BroadcastFailure> {
    let url = format!("{API}/liveBroadcasts?part=snippet,status,contentDetails");
    let request = http
        .post(url)
        .bearer_auth(access.expose())
        .json(&new_broadcast(info, start));
    let (status, body) = call(request).await?;
    outcome(status, &body)?;
    serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|item| broadcast(&item))
        .ok_or(BroadcastFailure::Failed)
}

/// `liveBroadcasts.bind` (1 unit): video sent to `stream` belongs to `broadcast` from now on.
pub(super) async fn bind(
    http: &reqwest::Client,
    access: &Secret,
    broadcast: &str,
    stream: &str,
) -> Result<(), BroadcastFailure> {
    let url = url(
        &format!("{API}/liveBroadcasts/bind"),
        &[("id", broadcast), ("streamId", stream), ("part", "id")],
    )?;
    // The body must be empty, and Google wants its length stated.
    let (status, body) = call(http.post(url).bearer_auth(access.expose()).body("")).await?;
    outcome(status, &body)
}

/// `liveBroadcasts.transition` to `complete` (1 unit). A broadcast that never went live or has already
/// ended is what was wanted.
pub(super) async fn end_broadcast(
    http: &reqwest::Client,
    access: &Secret,
    broadcast: &str,
) -> Result<(), BroadcastFailure> {
    let url = url(
        &format!("{API}/liveBroadcasts/transition"),
        &[
            ("id", broadcast),
            ("broadcastStatus", "complete"),
            ("part", "id"),
        ],
    )?;
    let (status, body) = call(http.post(url).bearer_auth(access.expose()).body("")).await?;
    if matches!(
        reason(&body).as_deref(),
        Some("redundantTransition" | "invalidTransition" | "liveBroadcastNotFound")
    ) {
        return Ok(());
    }
    outcome(status, &body)
}

/// `liveBroadcasts.list?broadcastStatus=upcoming` (1 unit): the broadcasts scheduled on YouTube.
pub(super) async fn upcoming(
    http: &reqwest::Client,
    access: &Secret,
) -> Result<Vec<Broadcast>, BroadcastFailure> {
    let url = format!(
        "{API}/liveBroadcasts?part=snippet&broadcastStatus=upcoming&broadcastType=all&maxResults=25"
    );
    let (status, body) = call(http.get(url).bearer_auth(access.expose())).await?;
    outcome(status, &body)?;
    Ok(parse_broadcasts(&body))
}

pub(super) fn parse_broadcasts(body: &[u8]) -> Vec<Broadcast> {
    let list: Value = serde_json::from_slice(body).unwrap_or_default();
    list["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(broadcast)
        .collect()
}

/// `thumbnails.set` (50 units): the image's bytes are the request body.
pub(super) async fn set_thumbnail(
    http: &reqwest::Client,
    access: &Secret,
    broadcast: &str,
    mime: &'static str,
    image: Vec<u8>,
) -> Result<(), BroadcastFailure> {
    let url = url(
        THUMBNAIL,
        &[("videoId", broadcast), ("uploadType", "media")],
    )?;
    let request = http
        .post(url)
        .bearer_auth(access.expose())
        .header(reqwest::header::CONTENT_TYPE, mime)
        .body(image);
    let (status, body) = call(request).await?;
    outcome(status, &body)
}

/// `videos.list?part=liveStreamingDetails` (1 unit): who is watching now. `None` when YouTube gives no
/// count (not live yet, or the count is hidden).
pub(super) async fn viewers(
    http: &reqwest::Client,
    access: &Secret,
    broadcast: &str,
) -> Result<Option<u32>, BroadcastFailure> {
    let url = url(
        &format!("{API}/videos"),
        &[("part", "liveStreamingDetails"), ("id", broadcast)],
    )?;
    let (status, body) = call(http.get(url).bearer_auth(access.expose())).await?;
    outcome(status, &body)?;
    Ok(parse_viewers(&body))
}

pub(super) fn parse_viewers(body: &[u8]) -> Option<u32> {
    let list: Value = serde_json::from_slice(body).ok()?;
    // The API sends counts as strings.
    let count = list["items"][0]["liveStreamingDetails"]["concurrentViewers"]
        .as_str()?
        .parse::<u64>()
        .ok()?;
    Some(u32::try_from(count).unwrap_or(u32::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::settings::YoutubeIngest;

    #[test]
    fn a_new_broadcast_carries_the_saved_title_privacy_and_audience() {
        let info = YoutubeBroadcast {
            title: "  Ranked climb  ".into(),
            description: "Day 3".into(),
            privacy: BroadcastPrivacy::Unlisted,
            made_for_kids: false,
        };
        let body = new_broadcast(&info, "2026-12-15T10:00:00Z");
        assert_eq!(body["snippet"]["title"], "Ranked climb");
        assert_eq!(body["snippet"]["description"], "Day 3");
        assert_eq!(
            body["snippet"]["scheduledStartTime"],
            "2026-12-15T10:00:00Z"
        );
        assert_eq!(body["status"]["privacyStatus"], "unlisted");
        assert_eq!(body["status"]["selfDeclaredMadeForKids"], false);
        // It follows the stream: live when video arrives, over when it stops.
        assert_eq!(body["contentDetails"]["enableAutoStart"], true);
        assert_eq!(body["contentDetails"]["enableAutoStop"], true);
    }

    #[test]
    fn broadcasts_are_read_with_their_chat_and_odd_ids_are_left_out() {
        let body = br#"{"items":[
            {"id":"abc-123","snippet":{"title":"Friday stream","liveChatId":"chat_1","scheduledStartTime":"2026-12-18T12:00:00Z"}},
            {"id":"has space","snippet":{"title":"bad id"}},
            {"id":"no-chat","snippet":{"title":"x"}}
        ]}"#;
        let list = parse_broadcasts(body);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, "abc-123");
        assert_eq!(list[0].title, "Friday stream");
        assert_eq!(list[0].chat.as_deref(), Some("chat_1"));
        assert_eq!(list[0].scheduled.as_deref(), Some("2026-12-18T12:00:00Z"));
        assert_eq!(list[1].chat, None);
        assert!(parse_broadcasts(b"not json").is_empty());
    }

    #[test]
    fn api_errors_say_what_the_streamer_can_do() {
        let error = |reason: &str| format!(r#"{{"error":{{"errors":[{{"reason":"{reason}"}}]}}}}"#);
        let failure = |status, reason: &str| outcome(status, error(reason).as_bytes()).unwrap_err();
        assert_eq!(outcome(204, b""), Ok(()));
        assert_eq!(failure(401, "authError"), BroadcastFailure::Relink);
        assert_eq!(
            failure(403, "liveStreamingNotEnabled"),
            BroadcastFailure::LiveStreamingNotEnabled
        );
        assert_eq!(failure(403, "quotaExceeded"), BroadcastFailure::Limited);
        assert_eq!(failure(400, "invalidTitle"), BroadcastFailure::Rejected);
        assert_eq!(failure(500, "backendError"), BroadcastFailure::Failed);
    }

    #[test]
    fn the_viewer_count_is_a_string_and_may_be_missing() {
        let live = br#"{"items":[{"liveStreamingDetails":{"concurrentViewers":"128"}}]}"#;
        assert_eq!(parse_viewers(live), Some(128));
        assert_eq!(
            parse_viewers(br#"{"items":[{"liveStreamingDetails":{}}]}"#),
            None
        );
        assert_eq!(parse_viewers(br#"{"items":[]}"#), None);
    }

    #[test]
    fn channel_title_and_subscribers_are_parsed() {
        let body = br#"{"items":[{"snippet":{"title":"Raka Plays"},"statistics":{"subscriberCount":"12400","hiddenSubscriberCount":false}}]}"#;
        assert_eq!(
            parse_channel(body).unwrap(),
            Channel::new("Raka Plays", Some(12400))
        );
        let hidden = br#"{"items":[{"snippet":{"title":"X"},"statistics":{"subscriberCount":"5","hiddenSubscriberCount":true}}]}"#;
        assert_eq!(parse_channel(hidden).unwrap().audience, None);
        assert_eq!(
            parse_channel(br#"{"items":[]}"#),
            Err(PlatformFailure::NoChannel)
        );
        assert_eq!(
            parse_channel(br#"{"kind":"youtube#channelListResponse"}"#),
            Err(PlatformFailure::NoChannel)
        );
        let long = format!(
            r#"{{"items":[{{"snippet":{{"title":"{}"}}}}]}}"#,
            "x".repeat(500)
        );
        assert_eq!(parse_channel(long.as_bytes()).unwrap().name.len(), 100);
    }

    #[test]
    fn a_reusable_rtmp_stream_is_picked_with_its_tls_address() {
        let body = br#"{"items":[
            {"cdn":{"ingestionType":"rtmp","ingestionInfo":{"streamName":"once","ingestionAddress":"rtmp://a.rtmp.youtube.com/live2"}},"contentDetails":{"isReusable":false}},
            {"cdn":{"ingestionType":"hls","ingestionInfo":{"streamName":"hls"}},"contentDetails":{"isReusable":true}},
            {"cdn":{"ingestionType":"rtmp","ingestionInfo":{"streamName":"abcd-efgh","ingestionAddress":"rtmp://a.rtmp.youtube.com/live2","rtmpsIngestionAddress":"rtmps://a.rtmps.youtube.com/live2"}},"contentDetails":{"isReusable":true}}
        ]}"#;
        let ingest = pick_stream(body, Some("another-key")).unwrap();
        assert_eq!(
            ingest.servers.get(YoutubeIngest::Primary),
            Some("rtmps://a.rtmps.youtube.com/live2")
        );
        assert_eq!(ingest.key.expose(), "abcd-efgh");
        assert_eq!(
            ingest.stream, None,
            "a stream without an ID still gives its key"
        );
        assert!(pick_stream(br#"{"items":[]}"#, None).is_none());
        assert!(
            pick_stream(body, Some("abcd-efgh")).is_none(),
            "the vertical canvas streams with it"
        );

        let inserted = br#"{"cdn":{"ingestionType":"rtmp","ingestionInfo":{"streamName":"new-key","ingestionAddress":"rtmp://a.rtmp.youtube.com/live2"}},"contentDetails":{"isReusable":true}}"#;
        let ingest = serde_json::from_slice::<StreamItem>(inserted)
            .ok()
            .and_then(StreamItem::ingest)
            .unwrap();
        assert_eq!(ingest.servers.primary, None);
        assert_eq!(
            ingest.servers.pick(YoutubeIngest::Primary),
            Some((
                YoutubeIngest::PrimaryRtmp,
                "rtmp://a.rtmp.youtube.com/live2"
            ))
        );
    }

    fn parse_servers(json: &str) -> Option<IngestServers> {
        serde_json::from_str::<StreamItem>(json)
            .ok()
            .and_then(StreamItem::ingest)
            .map(|ingest| ingest.servers)
    }

    #[test]
    fn all_four_ingest_addresses_are_parsed() {
        let servers = parse_servers(
            r#"{"cdn":{"ingestionType":"rtmp","ingestionInfo":{"streamName":"k",
            "ingestionAddress":"rtmp://a.rtmp.youtube.com/live2",
            "backupIngestionAddress":"rtmp://b.rtmp.youtube.com/live2?backup=1",
            "rtmpsIngestionAddress":"rtmps://a.rtmps.youtube.com/live2",
            "rtmpsBackupIngestionAddress":"rtmps://b.rtmps.youtube.com/live2?backup=1"}}}"#,
        )
        .unwrap();
        assert_eq!(
            servers,
            IngestServers {
                primary: Some("rtmps://a.rtmps.youtube.com/live2".into()),
                backup: Some("rtmps://b.rtmps.youtube.com/live2?backup=1".into()),
                primary_rtmp: Some("rtmp://a.rtmp.youtube.com/live2".into()),
                backup_rtmp: Some("rtmp://b.rtmp.youtube.com/live2?backup=1".into()),
            }
        );
        assert_eq!(servers.available(), YoutubeIngest::ALL.to_vec());
        assert_eq!(
            servers.pick(YoutubeIngest::BackupRtmp),
            Some((
                YoutubeIngest::BackupRtmp,
                "rtmp://b.rtmp.youtube.com/live2?backup=1"
            ))
        );
    }

    #[test]
    fn missing_backups_are_not_offered_and_a_missing_choice_falls_back_to_primary() {
        let servers = parse_servers(
            r#"{"cdn":{"ingestionType":"rtmp","ingestionInfo":{"streamName":"k",
            "ingestionAddress":"rtmp://a.rtmp.youtube.com/live2",
            "rtmpsIngestionAddress":"rtmps://a.rtmps.youtube.com/live2",
            "rtmpsBackupIngestionAddress":"rtmp://wrong-scheme.example/live2"}}}"#,
        )
        .unwrap();
        assert_eq!(
            servers.available(),
            [YoutubeIngest::Primary, YoutubeIngest::PrimaryRtmp]
        );
        assert_eq!(servers.get(YoutubeIngest::Backup), None);
        assert_eq!(
            servers.pick(YoutubeIngest::Backup),
            Some((YoutubeIngest::Primary, "rtmps://a.rtmps.youtube.com/live2"))
        );
        // Backups alone are not a usable stream.
        assert!(
            parse_servers(
                r#"{"cdn":{"ingestionType":"rtmp","ingestionInfo":{"streamName":"k",
                "backupIngestionAddress":"rtmp://b.rtmp.youtube.com/live2"}}}"#
            )
            .is_none()
        );
    }

    #[test]
    fn live_streaming_not_enabled_is_recognised() {
        let body = br#"{"error":{"code":403,"errors":[{"reason":"liveStreamingNotEnabled","domain":"youtube.liveBroadcast"}]}}"#;
        assert!(live_streaming_not_enabled(body));
        assert_eq!(
            check(403, body),
            Err(PlatformFailure::LiveStreamingNotEnabled)
        );
        assert_eq!(
            check(403, br#"{"error":{"errors":[{"reason":"forbidden"}]}}"#),
            Err(PlatformFailure::Failed)
        );
        assert_eq!(check(200, b""), Ok(()));
    }
}
