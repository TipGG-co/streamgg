//! The YouTube broadcast of a stream (Go Live › YouTube broadcast). Before the stream starts StreamGG creates
//! a broadcast with the saved title, description, privacy and audience (or takes one scheduled on YouTube),
//! sets its thumbnail and binds it to the live stream the YouTube destination's key belongs to. While the
//! stream runs it reads the viewer count once a minute, and when the stream stops it ends the broadcast.
//!
//! Every call uses a token TipGG lends for the linked channel (ADR 0008); none is stored. An empty title
//! leaves the broadcast to YouTube, as before this module existed.
//!
//! The UI mirrors [`LiveBroadcast`] through `BroadcastChanged`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use streamgg_engine::{Change, ChangeSet, OutputState};
use tokio::sync::watch;

use super::youtube::{self, Broadcast};
use super::{Platform, PlatformStatus, Platforms, StreamSetup};
use crate::services::AppHandle;
use crate::services::db::Store;
use crate::services::settings::{StreamKey, StreamService};
use crate::services::tipgg_auth::{self, AccessError, Secret, TipggAuth};
use crate::services::tipgg_config;

/// 60 units an hour for each streamer, out of the 10,000 a day TipGG's app shares.
const VIEWERS_EVERY: Duration = Duration::from_secs(60);
/// YouTube's limit for a thumbnail outside the Movies category is far higher; a stream's thumbnail is a
/// small image, and the whole file is read into memory.
const THUMBNAIL_MAX_BYTES: u64 = 2 * 1024 * 1024;

/// Why a broadcast call did not work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum BroadcastFailure {
    /// Not signed in to TipGG, or YouTube is not linked there.
    NotLinked,
    /// YouTube refused TipGG's stored grant: link the channel again on TipGG.
    Relink,
    LiveStreamingNotEnabled,
    /// YouTube's quota or rate limit.
    Limited,
    /// YouTube refused the title, description or another value.
    Rejected,
    /// The thumbnail is not a JPEG or PNG of at most 2 MB, or could not be read.
    Thumbnail,
    /// TipGG or YouTube could not be reached, or answered something else.
    Failed,
}

/// Which broadcast the stream goes to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    /// A new broadcast from the saved settings, with this image as its thumbnail.
    New { thumbnail: Option<PathBuf> },
    /// A broadcast scheduled on YouTube, by its ID.
    Scheduled(String),
}

/// The broadcast of the running stream. `title` is untrusted text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveBroadcast {
    pub id: String,
    pub title: String,
    /// `None` until YouTube gives a count.
    pub viewers: Option<u32>,
    /// The broadcast was made but YouTube did not take its thumbnail.
    pub thumbnail_failed: bool,
    /// Its live chat, for sending and moderating.
    #[serde(skip)]
    pub(crate) chat: Option<String>,
}

/// Emitted when the stream's broadcast starts, ends or its viewer count changes.
#[derive(Debug, Clone)]
pub struct BroadcastChanged(pub Option<LiveBroadcast>);

impl gpui::EventEmitter<BroadcastChanged> for crate::services::ServiceEvents {}

/// Managed broadcast state.
pub struct Broadcasts {
    current: watch::Sender<Option<LiveBroadcast>>,
    /// Whether the stream output is doing anything (starting, live, reconnecting or stopping).
    running: watch::Sender<bool>,
}

impl Broadcasts {
    pub fn current(&self) -> Option<LiveBroadcast> {
        self.current.borrow().clone()
    }
}

/// Registers the state and starts the task that follows a broadcast while its stream runs. Call after
/// `platforms::start`.
pub fn start(app: &AppHandle) {
    app.manage(Broadcasts {
        current: watch::Sender::new(None),
        running: watch::Sender::new(false),
    });
    let app = app.clone();
    crate::services::handle::spawn(async move { follow(app).await });
}

/// Follows the stream output from the engine's changes.
pub fn engine_changed(set: &ChangeSet, cx: &mut gpui::App) {
    let Some(broadcasts) = AppHandle::try_global(cx).and_then(|app| app.try_state::<Broadcasts>())
    else {
        return;
    };
    for change in &set.changes {
        let stream = match change {
            Change::Outputs(outputs) => outputs.stream,
            Change::Snapshot(snapshot) => snapshot.outputs.stream,
            _ => continue,
        };
        let running = stream != OutputState::Idle;
        broadcasts
            .running
            .send_if_modified(|current| std::mem::replace(current, running) != running);
    }
}

fn set(app: &AppHandle, broadcast: Option<LiveBroadcast>) {
    let Some(broadcasts) = app.try_state::<Broadcasts>() else {
        return;
    };
    let changed = broadcasts.current.send_if_modified(|current| {
        let changed = *current != broadcast;
        current.clone_from(&broadcast);
        changed
    });
    if changed {
        // Views read the current broadcast when they open, so a lost event only delays the update.
        app.emit(BroadcastChanged(broadcast));
    }
}

/// The live stream a broadcast is bound to: YouTube is linked and ready, the stream's ID is known, and its
/// destination (the first YouTube one, which linking gives the stream's key) streams with that key. The vertical
/// canvas on a second key joins a broadcast in YouTube's Live Control Room, not here.
fn bound_stream(app: &AppHandle) -> Option<String> {
    let platforms = app.try_state::<Platforms>()?;
    let ready = matches!(
        platforms.status(Platform::Youtube),
        Some(PlatformStatus::Linked {
            stream: StreamSetup::Ready { .. },
            ..
        })
    );
    let sends_to_youtube = app
        .try_state::<Store>()?
        .destinations()
        .ok()?
        .iter()
        .find(|destination| destination.service == StreamService::Youtube)
        .is_some_and(|destination| {
            let outputs = destination.outputs();
            outputs.iter().any(|(_, key)| *key == Some(StreamKey::Main))
        });
    let stream = platforms.youtube_stream.lock().ok()?.clone();
    stream.filter(|_| ready && sends_to_youtube)
}

/// Whether going live makes or takes a YouTube broadcast first. Without one the stream starts as it always
/// did and YouTube decides what it belongs to.
pub fn managed(app: &AppHandle, choice: &Choice) -> bool {
    let Some(_stream) = bound_stream(app) else {
        return false;
    };
    match choice {
        Choice::Scheduled(_) => true,
        Choice::New { .. } => app
            .try_state::<Store>()
            .and_then(|store| store.settings().ok())
            .is_some_and(|settings| !settings.stream.youtube.title.trim().is_empty()),
    }
}

/// Whether Go Live can offer the broadcast's settings at all.
pub fn available(app: &AppHandle) -> bool {
    bound_stream(app).is_some()
}

/// Borrows a YouTube access token from TipGG.
async fn borrow(app: &AppHandle) -> Result<Secret, BroadcastFailure> {
    let auth = app
        .try_state::<TipggAuth>()
        .ok_or(BroadcastFailure::NotLinked)?;
    let device = tipgg_auth::device_token(app).map_err(|_| BroadcastFailure::NotLinked)?;
    let api = tipgg_config::api_url().ok_or(BroadcastFailure::Failed)?;
    tipgg_auth::platform_access_token(auth.http(), &api, &device, Platform::Youtube.tipgg_name())
        .await
        .map_err(|error| match error {
            AccessError::NotLinked => BroadcastFailure::NotLinked,
            AccessError::Relink => BroadcastFailure::Relink,
            AccessError::PlatformUnavailable | AccessError::Unreachable => BroadcastFailure::Failed,
            AccessError::Revoked => {
                tipgg_auth::revoked(app, &device);
                BroadcastFailure::NotLinked
            }
        })
}

/// The image's media type from its first bytes: YouTube takes JPEG and PNG.
fn image_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else {
        None
    }
}

/// Reads a thumbnail, refusing what YouTube would refuse, before anything is created there.
fn read_thumbnail(path: &Path) -> Result<(&'static str, Vec<u8>), BroadcastFailure> {
    let size = std::fs::metadata(path)
        .map_err(|_| BroadcastFailure::Thumbnail)?
        .len();
    if size > THUMBNAIL_MAX_BYTES {
        return Err(BroadcastFailure::Thumbnail);
    }
    let bytes = std::fs::read(path).map_err(|_| BroadcastFailure::Thumbnail)?;
    let mime = image_type(&bytes).ok_or(BroadcastFailure::Thumbnail)?;
    Ok((mime, bytes))
}

/// Makes (or takes) the broadcast and binds it to the YouTube destination's stream, so the video that
/// follows belongs to it. Call before the stream starts, and [`abandon`] if the stream then does not start.
/// Does nothing when the broadcast is not [`managed`].
pub async fn prepare(app: &AppHandle, choice: Choice) -> Result<(), BroadcastFailure> {
    if !managed(app, &choice) {
        return Ok(());
    }
    let stream = bound_stream(app).ok_or(BroadcastFailure::NotLinked)?;
    let thumbnail = match &choice {
        Choice::New {
            thumbnail: Some(path),
        } => {
            let path = path.clone();
            let read = crate::services::handle::spawn_blocking(move || read_thumbnail(&path));
            Some(read.await.map_err(|_| BroadcastFailure::Thumbnail)??)
        }
        _ => None,
    };
    let access = borrow(app).await?;
    let auth = app.state::<TipggAuth>();
    let http = auth.http();
    let broadcast = match choice {
        Choice::New { .. } => {
            let info = app
                .state::<Store>()
                .settings()
                .map_err(|_| BroadcastFailure::Failed)?
                .stream
                .youtube;
            let now = format!("{:.0}", jiff::Timestamp::now());
            youtube::create_broadcast(http, &access, &info, &now).await?
        }
        Choice::Scheduled(id) => youtube::upcoming(http, &access)
            .await?
            .into_iter()
            .find(|broadcast| broadcast.id == id)
            // Started or deleted on YouTube since the list was read.
            .ok_or(BroadcastFailure::Rejected)?,
    };
    // A thumbnail YouTube refuses (a channel that may not set custom ones, say) does not stop the stream.
    let thumbnail_failed = match thumbnail {
        Some((mime, image)) => {
            let set = youtube::set_thumbnail(http, &access, &broadcast.id, mime, image).await;
            if let Err(failure) = set {
                log::warn!("YouTube did not take the thumbnail: {failure:?}");
            }
            set.is_err()
        }
        None => false,
    };
    youtube::bind(http, &access, &broadcast.id, &stream).await?;
    let Broadcast {
        id, title, chat, ..
    } = broadcast;
    set(
        app,
        Some(LiveBroadcast {
            id,
            title,
            viewers: None,
            thumbnail_failed,
            chat,
        }),
    );
    Ok(())
}

/// The stream did not start after [`prepare`]: nothing follows the broadcast. It stays scheduled on
/// YouTube, where the next go-live can take it.
pub fn abandon(app: &AppHandle) {
    set(app, None);
}

/// One upcoming broadcast, for the picker. `title` is untrusted text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upcoming {
    pub id: String,
    pub title: String,
    /// RFC 3339, as YouTube sent it.
    pub scheduled: Option<String>,
}

/// The broadcasts scheduled on YouTube (1 unit).
pub async fn upcoming(app: &AppHandle) -> Result<Vec<Upcoming>, BroadcastFailure> {
    let access = borrow(app).await?;
    let auth = app.state::<TipggAuth>();
    let list = youtube::upcoming(auth.http(), &access).await?;
    Ok(list
        .into_iter()
        .map(|broadcast| Upcoming {
            id: broadcast.id,
            title: broadcast.title,
            scheduled: broadcast.scheduled,
        })
        .collect())
}

/// Waits for a broadcast, then for its stream; reads the viewers while the stream runs and ends the
/// broadcast when it stops.
async fn follow(app: AppHandle) {
    let broadcasts = app.state::<Broadcasts>();
    let mut current = broadcasts.current.subscribe();
    let mut running = broadcasts.running.subscribe();
    loop {
        if current.wait_for(Option::is_some).await.is_err() {
            return;
        }
        // The stream starts right after `prepare`; `abandon` clears the broadcast when it does not.
        tokio::select! {
            started = running.wait_for(|running| *running) => if started.is_err() { return },
            gone = current.wait_for(Option::is_none) => {
                if gone.is_err() { return }
                continue;
            }
        }
        let Some(id) = broadcasts.current().map(|broadcast| broadcast.id) else {
            continue;
        };
        let mut access: Option<Secret> = None;
        loop {
            tokio::select! {
                stopped = running.wait_for(|running| !*running) => {
                    if stopped.is_err() { return }
                    break;
                }
                () = tokio::time::sleep(VIEWERS_EVERY) => {}
            }
            let viewers = with_token(&app, &mut access, |http, access| {
                let id = id.clone();
                async move { youtube::viewers(&http, &access, &id).await }
            })
            .await;
            if let Ok(viewers) = viewers {
                let mut live = broadcasts.current();
                if let Some(broadcast) = live.as_mut().filter(|broadcast| broadcast.id == id) {
                    broadcast.viewers = viewers;
                    set(&app, live);
                }
            }
        }
        let ended = with_token(&app, &mut access, |http, access| {
            let id = id.clone();
            async move { youtube::end_broadcast(&http, &access, &id).await }
        })
        .await;
        if let Err(failure) = ended {
            // It still ends by itself shortly after the video stops (`enableAutoStop`).
            log::warn!("the YouTube broadcast was not ended from here: {failure:?}");
        }
        set(&app, None);
    }
}

/// Runs a call with the kept token, borrowing one first when there is none and once more when YouTube
/// refuses the kept one (lent tokens live about an hour).
async fn with_token<T, F>(
    app: &AppHandle,
    kept: &mut Option<Secret>,
    call: impl Fn(reqwest::Client, Secret) -> F,
) -> Result<T, BroadcastFailure>
where
    F: Future<Output = Result<T, BroadcastFailure>>,
{
    let http = app.state::<TipggAuth>().http().clone();
    for fresh in [false, true] {
        let access = match kept.take().filter(|_| !fresh) {
            Some(access) => access,
            None => borrow(app).await?,
        };
        match call(http.clone(), access.clone()).await {
            Err(BroadcastFailure::Relink) if !fresh => {}
            answer => {
                *kept = Some(access);
                return answer;
            }
        }
    }
    Err(BroadcastFailure::Relink)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thumbnail_must_be_a_small_jpeg_or_png() {
        assert_eq!(image_type(&[0xff, 0xd8, 0xff, 0xe0]), Some("image/jpeg"));
        assert_eq!(image_type(b"\x89PNG\r\n\x1a\nrest"), Some("image/png"));
        assert_eq!(image_type(b"GIF89a"), None);

        let dir = crate::components::testing::temp_dir("thumbnail");
        std::fs::create_dir_all(&dir).unwrap();
        let (png, gif, big) = (dir.join("a.png"), dir.join("a.gif"), dir.join("big.png"));
        std::fs::write(&png, b"\x89PNG\r\n\x1a\nrest").unwrap();
        std::fs::write(&gif, b"GIF89a").unwrap();
        let mut large = b"\x89PNG\r\n\x1a\n".to_vec();
        large.resize(THUMBNAIL_MAX_BYTES as usize + 1, 0);
        std::fs::write(&big, large).unwrap();
        assert_eq!(read_thumbnail(&png).unwrap().0, "image/png");
        assert_eq!(read_thumbnail(&gif), Err(BroadcastFailure::Thumbnail));
        assert_eq!(read_thumbnail(&big), Err(BroadcastFailure::Thumbnail));
        assert_eq!(
            read_thumbnail(&dir.join("missing.png")),
            Err(BroadcastFailure::Thumbnail)
        );
    }
}
