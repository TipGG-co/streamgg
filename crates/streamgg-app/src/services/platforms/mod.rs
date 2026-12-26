//! Platform accounts through TipGG (ADR 0008). The streamer links YouTube and TikTok on TipGG's web dashboard;
//! the paired app reads them from `/api/streamgg/me` and never holds a platform refresh token.
//!
//! YouTube: TipGG lends a short-lived access token, used once to read the channel and find or create a
//! reusable live stream; its ingest address and key become the YouTube stream destination, the key stored in
//! the keychain exactly like a pasted one. Twitch: the same, with the channel's stream key from Helix and
//! Twitch's own ingest unless the destination already names a server. TikTok has no stream-key API, so a
//! linked TikTok still needs a pasted key.
//!
//! The UI mirrors [`PlatformAccount`] (never a token or key) through `PlatformAccountsChanged`.

pub mod broadcast;
mod twitch;
mod youtube;

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::services::AppHandle;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::services::db::Store;
use crate::services::error::ServiceError;
use crate::services::settings::{
    DestinationInput, IngestServers, StreamDestinationsChanged, StreamKey, StreamService,
};
use crate::services::tipgg_auth::{
    self, AccessError, AccountStatus, Connection, PlatformAccess, Secret, TipggAuth,
};
use crate::services::tipgg_config;

/// Channel and account names are untrusted text; anything longer is cut.
const MAX_NAME: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Platform {
    Youtube,
    Twitch,
    Tiktok,
}

impl Platform {
    const ALL: [Self; 3] = [Self::Youtube, Self::Twitch, Self::Tiktok];

    /// The platform's own page that shows the stream key to paste, for a platform that gives apps
    /// none ([`StreamSetup::PasteKey`]). TikTok's LIVE Producer shows it to accounts TikTok lets
    /// stream from other software.
    pub fn key_page(self) -> Option<&'static str> {
        match self {
            Self::Tiktok => Some("https://livecenter.tiktok.com/producer"),
            Self::Youtube | Self::Twitch => None,
        }
    }

    /// The name in TipGG's `ConnectionPlatform`.
    pub(crate) fn tipgg_name(self) -> &'static str {
        match self {
            Self::Youtube => "youtube",
            Self::Twitch => "twitch",
            Self::Tiktok => "tiktok",
        }
    }
}

/// Why a linked platform's stream destination could not be prepared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PlatformFailure {
    /// The platform refused TipGG's stored grant: link the account again on TipGG.
    Relink,
    /// The linked Google account has no YouTube channel.
    NoChannel,
    /// The YouTube channel cannot stream yet (YouTube enables live streaming per channel, the first time
    /// after up to 24 hours).
    LiveStreamingNotEnabled,
    /// Twitch refuses this account a stream key until it finishes steps Twitch asks for.
    StreamingBlocked,
    /// The platform did not answer TipGG, or TipGG has no app for it right now.
    PlatformUnavailable,
    /// TipGG or the platform refused or could not be reached.
    Failed,
}

/// How far a linked account's stream destination is.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum StreamSetup {
    /// Reading the channel and its live stream.
    Preparing,
    /// The stream destination exists with its key. `channel` is untrusted text.
    Ready {
        channel: String,
        /// Subscribers; `None` when hidden.
        audience: Option<u32>,
    },
    /// The platform gives third-party apps no stream key (TikTok): paste one from the platform's own tools
    /// into the platform's destination.
    PasteKey,
    Failed {
        failure: PlatformFailure,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum PlatformStatus {
    /// Accounts come from TipGG: sign in to TipGG first.
    TipggSignedOut,
    /// Signed in to TipGG and waiting for its answer (just started, or TipGG is unreachable).
    Checking,
    /// TipGG does not link this platform (Twitch): add a destination with a pasted stream key.
    NotInTipgg,
    /// TipGG has no app configured for this platform right now.
    NotConfigured,
    /// Not linked: Connect opens TipGG's integrations page.
    NotLinked,
    Linked {
        /// The account name TipGG shows. Untrusted text.
        #[serde(rename = "accountName")]
        account_name: String,
        stream: StreamSetup,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlatformAccount {
    pub platform: Platform,
    pub status: PlatformStatus,
}

/// Emitted with every platform whenever one changes.
#[derive(Debug, Clone, Serialize)]
pub struct PlatformAccountsChanged(pub Vec<PlatformAccount>);

impl gpui::EventEmitter<PlatformAccountsChanged> for crate::services::ServiceEvents {}

/// Managed platform state.
pub struct Platforms {
    accounts: watch::Sender<Vec<PlatformAccount>>,
    /// The YouTube channel whose destination is ready, so a refresh does not ask YouTube again.
    youtube_ready: Mutex<Option<String>>,
    /// The same for Twitch.
    twitch_ready: Mutex<Option<String>>,
    /// The ID of the live stream the YouTube destination's key belongs to: a broadcast is bound to it.
    youtube_stream: Mutex<Option<String>>,
    /// Serialises refreshes, so two answers from TipGG never prepare YouTube at the same time.
    applying: tokio::sync::Mutex<()>,
    /// Set when the browser was sent to TipGG; the next focus of the window re-reads the accounts.
    awaiting_return: AtomicBool,
}

impl Platforms {
    pub fn accounts(&self) -> Vec<PlatformAccount> {
        self.accounts.borrow().clone()
    }

    fn status(&self, platform: Platform) -> Option<PlatformStatus> {
        self.accounts
            .borrow()
            .iter()
            .find(|account| account.platform == platform)
            .map(|account| account.status.clone())
    }

    /// Sets one platform's status and tells the UI, unless nothing changed.
    fn set(&self, app: &AppHandle, platform: Platform, status: PlatformStatus) {
        let changed = self.accounts.send_if_modified(|accounts| {
            let Some(account) = accounts.iter_mut().find(|a| a.platform == platform) else {
                return false;
            };
            let changed = account.status != status;
            account.status = status;
            changed
        });
        if changed {
            // The UI re-reads the snapshot on start, so a lost event only delays the update.
            app.emit(PlatformAccountsChanged(self.accounts()));
        }
    }

    /// The account whose destination is ready, for a platform this module prepares.
    fn ready(&self, platform: Platform) -> Option<&Mutex<Option<String>>> {
        match platform {
            Platform::Youtube => Some(&self.youtube_ready),
            Platform::Twitch => Some(&self.twitch_ready),
            Platform::Tiktok => None,
        }
    }

    fn set_ready(&self, platform: Platform, account: Option<String>) {
        if platform == Platform::Youtube
            && account.is_none()
            && let Ok(mut stream) = self.youtube_stream.lock()
        {
            *stream = None;
        }
        if let Some(Ok(mut ready)) = self.ready(platform).map(Mutex::lock) {
            *ready = account;
        }
    }
}

/// Registers the state. Call after `tipgg_auth::start`, whose first refresh fills it in.
pub fn start(app: &AppHandle) {
    let signed_in = app.state::<TipggAuth>().account().status == AccountStatus::SignedIn;
    let accounts = Platform::ALL
        .into_iter()
        .map(|platform| PlatformAccount {
            platform,
            status: if signed_in {
                PlatformStatus::Checking
            } else {
                PlatformStatus::TipggSignedOut
            },
        })
        .collect();
    app.manage(Platforms {
        accounts: watch::Sender::new(accounts),
        youtube_ready: Mutex::new(None),
        twitch_ready: Mutex::new(None),
        youtube_stream: Mutex::new(None),
        applying: tokio::sync::Mutex::new(()),
        awaiting_return: AtomicBool::new(false),
    });
}

/// Tests: a linked YouTube channel whose destination is ready, with the ID of its live stream.
#[cfg(test)]
pub(crate) fn link_youtube_for_tests(app: &AppHandle) {
    app.manage(Platforms {
        accounts: watch::Sender::new(vec![PlatformAccount {
            platform: Platform::Youtube,
            status: PlatformStatus::Linked {
                account_name: "Channel".into(),
                stream: StreamSetup::Ready {
                    channel: "Channel".into(),
                    audience: None,
                },
            },
        }]),
        youtube_ready: Mutex::new(Some("UC_1".into())),
        twitch_ready: Mutex::new(None),
        youtube_stream: Mutex::new(Some("stream_1".into())),
        applying: tokio::sync::Mutex::new(()),
        awaiting_return: AtomicBool::new(false),
    });
}

/// The status a platform has from TipGG's connection, before any platform call.
fn status_for(platform: Platform, connection: Option<&Connection>) -> PlatformStatus {
    let Some(connection) = connection else {
        // TipGG lists every platform it supports.
        return match platform {
            Platform::Twitch => PlatformStatus::NotInTipgg,
            _ => PlatformStatus::NotConfigured,
        };
    };
    if !connection.available {
        return PlatformStatus::NotConfigured;
    }
    match &connection.account {
        None => PlatformStatus::NotLinked,
        Some(account) => PlatformStatus::Linked {
            account_name: account.account_name.chars().take(MAX_NAME).collect(),
            stream: match platform {
                Platform::Youtube | Platform::Twitch => StreamSetup::Preparing,
                Platform::Tiktok => StreamSetup::PasteKey,
            },
        },
    }
}

/// Applies TipGG's connections and prepares the YouTube and Twitch destinations when the account changed or
/// failed.
pub async fn apply(app: &AppHandle, connections: Option<&[Connection]>) {
    let Some(connections) = connections else {
        return signed_out(app);
    };
    let platforms = app.state::<Platforms>();
    let _applying = platforms.applying.lock().await;
    for platform in Platform::ALL {
        let connection = connections
            .iter()
            .find(|c| c.platform == platform.tipgg_name());
        let status = status_for(platform, connection);
        let linked_account = connection
            .and_then(|c| c.account.as_ref())
            .map(|a| a.account_id.clone());
        let Some(ready) = platforms.ready(platform) else {
            platforms.set(app, platform, status);
            continue;
        };
        let PlatformStatus::Linked { account_name, .. } = status else {
            platforms.set_ready(platform, None);
            platforms.set(app, platform, status);
            continue;
        };
        let already_ready = ready
            .lock()
            .is_ok_and(|ready| ready.is_some() && *ready == linked_account);
        let current = platforms.status(platform);
        if already_ready && let Some(PlatformStatus::Linked { stream, .. }) = current {
            // Same channel and destination; only the name TipGG shows may have changed.
            platforms.set(
                app,
                platform,
                PlatformStatus::Linked {
                    account_name,
                    stream,
                },
            );
            continue;
        }
        platforms.set(
            app,
            platform,
            PlatformStatus::Linked {
                account_name: account_name.clone(),
                stream: StreamSetup::Preparing,
            },
        );
        let prepared = match platform {
            Platform::Twitch => prepare_twitch(app, &account_name).await,
            _ => prepare_youtube(app).await,
        };
        let status = match prepared {
            Prepared::Stream(stream) => {
                if matches!(stream, StreamSetup::Ready { .. }) {
                    platforms.set_ready(platform, linked_account);
                }
                PlatformStatus::Linked {
                    account_name,
                    stream,
                }
            }
            Prepared::NotLinked => PlatformStatus::NotLinked,
            // `revoked` already moved every platform to signed out.
            Prepared::SignedOut => return,
        };
        platforms.set(app, platform, status);
    }
}

/// Every platform back to "sign in to TipGG first". Stream destinations and their keys stay.
pub fn signed_out(app: &AppHandle) {
    let Some(platforms) = app.try_state::<Platforms>() else {
        return;
    };
    for platform in Platform::ALL {
        platforms.set_ready(platform, None);
        platforms.set(app, platform, PlatformStatus::TipggSignedOut);
    }
}

enum Prepared {
    Stream(StreamSetup),
    NotLinked,
    SignedOut,
}

/// Borrows a YouTube access token from TipGG, reads the channel, and creates or updates the YouTube
/// destination with a reusable stream's ingest address and key. The access token is dropped at the end.
async fn prepare_youtube(app: &AppHandle) -> Prepared {
    let failed = |failure| Prepared::Stream(StreamSetup::Failed { failure });
    let access = match lend(app, Platform::Youtube).await {
        Ok(access) => access.access_token,
        Err(prepared) => return prepared,
    };
    let auth = app.state::<TipggAuth>();
    let http = auth.http();
    let store = app.state::<Store>();
    let Ok(vertical_key) = vertical_key(&store, StreamService::Youtube) else {
        return failed(PlatformFailure::Failed);
    };
    let linked = async {
        let channel = youtube::channel(http, &access).await?;
        let ingest = youtube::ingest(http, &access, vertical_key.as_deref()).await?;
        Ok::<_, PlatformFailure>((channel, ingest))
    }
    .await;
    let (channel, ingest) = match linked {
        Ok(linked) => linked,
        Err(failure) => return failed(failure),
    };
    let saved = link_destination(&store, StreamService::Youtube, &ingest);
    // Announced even after a failure, which may have saved the destination without its key.
    if let Ok(destinations) = store.destinations() {
        app.emit(StreamDestinationsChanged(destinations));
    }
    if saved.is_err() {
        return failed(PlatformFailure::Failed);
    }
    if let Ok(mut stream) = app.state::<Platforms>().youtube_stream.lock() {
        *stream = ingest.stream;
    }
    Prepared::Stream(StreamSetup::Ready {
        channel: channel.name,
        audience: channel.audience,
    })
}

/// Borrows the linked account's access token from TipGG; the error is what the platform's setup comes to.
async fn lend(app: &AppHandle, platform: Platform) -> Result<PlatformAccess, Prepared> {
    let failed = |failure| Prepared::Stream(StreamSetup::Failed { failure });
    let Ok(token) = tipgg_auth::device_token(app) else {
        return Err(Prepared::SignedOut);
    };
    let Some(api) = tipgg_config::api_url() else {
        return Err(failed(PlatformFailure::Failed));
    };
    let auth = app.state::<TipggAuth>();
    match tipgg_auth::platform_access(auth.http(), &api, &token, platform.tipgg_name()).await {
        Ok(access) => Ok(access),
        Err(AccessError::NotLinked) => Err(Prepared::NotLinked),
        Err(AccessError::Relink) => Err(failed(PlatformFailure::Relink)),
        Err(AccessError::PlatformUnavailable) => Err(failed(PlatformFailure::PlatformUnavailable)),
        Err(AccessError::Revoked) => {
            tipgg_auth::revoked(app, &token);
            Err(Prepared::SignedOut)
        }
        Err(AccessError::Unreachable) => Err(failed(PlatformFailure::Failed)),
    }
}

/// Borrows a Twitch access token from TipGG, reads the channel's stream key, and creates or updates the
/// Twitch destination with it. `account_name` is the channel name TipGG shows. The token is dropped at the end.
async fn prepare_twitch(app: &AppHandle, account_name: &str) -> Prepared {
    let failed = |failure| Prepared::Stream(StreamSetup::Failed { failure });
    let access = match lend(app, Platform::Twitch).await {
        Ok(access) => access,
        Err(prepared) => return prepared,
    };
    let auth = app.state::<TipggAuth>();
    let key = match twitch::stream_key(auth.http(), &access).await {
        Ok(key) => key,
        Err(failure) => return failed(failure),
    };
    let store = app.state::<Store>();
    let saved = link_twitch_destination(&store, &key);
    if let Ok(destinations) = store.destinations() {
        app.emit(StreamDestinationsChanged(destinations));
    }
    if saved.is_err() {
        return failed(PlatformFailure::Failed);
    }
    Prepared::Stream(StreamSetup::Ready {
        channel: account_name.to_owned(),
        audience: None,
    })
}

/// The first Twitch destination gets the key; it keeps the server the streamer chose, else Twitch's ingest.
fn link_twitch_destination(store: &Store, key: &Secret) -> Result<u32, ServiceError> {
    let existing = store
        .destinations()?
        .into_iter()
        .find(|destination| destination.service == StreamService::Twitch);
    let server_url = existing
        .as_ref()
        .map(|destination| destination.server_url.clone())
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| twitch::INGEST.into());
    let saved = store.save_destination(DestinationInput {
        id: existing.map(|destination| destination.id),
        service: StreamService::Twitch,
        server_url,
    })?;
    store.set_stream_key(saved.id, key.expose())?;
    Ok(saved.id)
}

/// Opens TipGG's integrations page, where the streamer links, relinks or unlinks YouTube and TikTok. The
/// accounts are re-read the next time the window gets focus.
pub fn open_tipgg(app: &AppHandle) -> Result<(), ServiceError> {
    let url = tipgg_config::integrations_url()
        .ok_or_else(|| ServiceError::internal("TipGG web URL is invalid".into()))?;
    app.open_url(url.as_str());
    app.state::<Platforms>()
        .awaiting_return
        .store(true, Ordering::Relaxed);
    Ok(())
}

/// Re-reads the accounts from TipGG now.
pub async fn refresh(app: &AppHandle) -> Result<(), ServiceError> {
    tipgg_auth::refresh(app).await.map_err(Into::into)
}

/// The window got focus: if the browser was sent to TipGG, the streamer may have linked something there.
pub fn on_focus(app: &AppHandle) {
    let Some(platforms) = app.try_state::<Platforms>() else {
        return;
    };
    if platforms.awaiting_return.swap(false, Ordering::Relaxed) {
        let app = app.clone();
        crate::services::handle::spawn(async move {
            let _ = tipgg_auth::refresh(&app).await;
        });
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Channel {
    name: String,
    audience: Option<u32>,
}

impl Channel {
    fn new(name: &str, audience: Option<u32>) -> Self {
        Self {
            name: name.chars().take(MAX_NAME).collect(),
            audience,
        }
    }
}

#[derive(Debug)]
pub(crate) struct Ingest {
    servers: IngestServers,
    key: Secret,
    /// The live stream's ID on the platform, which a broadcast is bound to.
    stream: Option<String>,
}

/// The key the streamer gave the vertical canvas of the destination this module manages for `service`: linking must not
/// give the horizontal canvas the same one.
fn vertical_key(store: &Store, service: StreamService) -> Result<Option<String>, ServiceError> {
    let managed = store
        .destinations()?
        .into_iter()
        .find(|destination| destination.service == service);
    match managed.filter(|destination| destination.has_vertical_key) {
        Some(destination) => Ok(crate::services::keychain::get_secret(
            &store.output_key_name(destination.id, StreamKey::Vertical),
        )?),
        None => Ok(None),
    }
}

/// The first destination for `service` is the one this module manages; it is created when there is none.
fn link_destination(
    store: &Store,
    service: StreamService,
    ingest: &Ingest,
) -> Result<u32, ServiceError> {
    let existing = store
        .destinations()?
        .into_iter()
        .find(|destination| destination.service == service)
        .map(|destination| destination.id);
    let saved = store.save_destination(DestinationInput {
        id: existing,
        service,
        server_url: String::new(),
    })?;
    // Points the destination at the streamer's chosen server, primary RTMPS by default.
    store.set_ingest_servers(saved.id, &ingest.servers)?;
    store.set_stream_key(saved.id, ingest.key.expose())?;
    Ok(saved.id)
}

/// Sends an API call and reads the status and body. Errors never carry the URL or the token.
pub(crate) async fn send(
    request: reqwest::RequestBuilder,
) -> Result<(u16, Vec<u8>), PlatformFailure> {
    let response = request.send().await.map_err(|_| PlatformFailure::Failed)?;
    let status = response.status().as_u16();
    let body = response
        .bytes()
        .await
        .map_err(|_| PlatformFailure::Failed)?;
    Ok((status, body.to_vec()))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::services::tipgg_auth::LinkedAccount;

    fn connection(platform: &str, available: bool, account: Option<&str>) -> Connection {
        Connection {
            platform: platform.into(),
            available,
            account: account.map(|name| LinkedAccount {
                account_id: format!("id-{name}"),
                account_name: name.into(),
            }),
        }
    }

    #[test]
    fn connections_map_to_platform_statuses() {
        let linked = |name: &str, stream| PlatformStatus::Linked {
            account_name: name.into(),
            stream,
        };
        assert_eq!(
            status_for(
                Platform::Youtube,
                Some(&connection("youtube", true, Some("Raka")))
            ),
            linked("Raka", StreamSetup::Preparing)
        );
        assert_eq!(
            status_for(
                Platform::Tiktok,
                Some(&connection("tiktok", true, Some("raka.tt")))
            ),
            linked("raka.tt", StreamSetup::PasteKey)
        );
        assert_eq!(
            status_for(Platform::Youtube, Some(&connection("youtube", true, None))),
            PlatformStatus::NotLinked
        );
        // No app on TipGG's side wins over a stored account: TipGG could not lend a token.
        assert_eq!(
            status_for(
                Platform::Tiktok,
                Some(&connection("tiktok", false, Some("x")))
            ),
            PlatformStatus::NotConfigured
        );
        assert_eq!(
            status_for(Platform::Twitch, None),
            PlatformStatus::NotInTipgg
        );
        assert_eq!(
            status_for(Platform::Youtube, None),
            PlatformStatus::NotConfigured
        );
        // A linked Twitch gets its key from Twitch, like YouTube.
        assert_eq!(
            status_for(
                Platform::Twitch,
                Some(&connection("twitch", true, Some("raka")))
            ),
            linked("raka", StreamSetup::Preparing)
        );
        let long = "x".repeat(500);
        let PlatformStatus::Linked { account_name, .. } = status_for(
            Platform::Youtube,
            Some(&connection("youtube", true, Some(&long))),
        ) else {
            panic!("linked")
        };
        assert_eq!(account_name.len(), MAX_NAME);
    }

    #[test]
    fn status_serializes_as_nested_tagged_unions() {
        let account = PlatformAccount {
            platform: Platform::Youtube,
            status: PlatformStatus::Linked {
                account_name: "Raka".into(),
                stream: StreamSetup::Failed {
                    failure: PlatformFailure::Relink,
                },
            },
        };
        let json = serde_json::to_value(&account).unwrap();
        assert_eq!(json["platform"], "youtube");
        assert_eq!(json["status"]["kind"], "linked");
        assert_eq!(json["status"]["accountName"], "Raka");
        assert_eq!(json["status"]["stream"]["kind"], "failed");
        assert_eq!(json["status"]["stream"]["failure"], "relink");
        assert_eq!(
            serde_json::to_value(PlatformStatus::NotInTipgg).unwrap()["kind"],
            "notInTipgg"
        );
    }

    fn store() -> Store {
        Store::open_in_memory(PathBuf::from("/videos/StreamGG"))
    }

    #[test]
    fn preparing_creates_one_destination_then_updates_it() {
        let store = store();
        let ingest = |server: &str, key: &str| Ingest {
            servers: IngestServers {
                primary: server.starts_with("rtmps://").then(|| server.into()),
                primary_rtmp: server.starts_with("rtmp://").then(|| server.into()),
                ..Default::default()
            },
            key: Secret(key.into()),
            stream: None,
        };
        let id = link_destination(
            &store,
            StreamService::Youtube,
            &ingest("rtmp://a.rtmp.youtube.com/live2", "key_1"),
        )
        .unwrap();
        let again = link_destination(
            &store,
            StreamService::Youtube,
            &ingest("rtmps://a.rtmps.youtube.com/live2", "key_2"),
        )
        .unwrap();
        assert_eq!(id, again);
        let destinations = store.destinations().unwrap();
        assert_eq!(destinations.len(), 1);
        assert!(destinations[0].has_key);
        assert_eq!(
            destinations[0].server_url,
            "rtmps://a.rtmps.youtube.com/live2"
        );
        assert_eq!(
            crate::services::keychain::get_secret(&store.stream_key_name(id))
                .unwrap()
                .as_deref(),
            Some("key_2")
        );
    }

    #[test]
    fn a_twitch_key_goes_to_one_destination_that_keeps_the_chosen_server() {
        let store = store();
        let id = link_twitch_destination(&store, &Secret("live_1".into())).unwrap();
        assert_eq!(store.destinations().unwrap()[0].server_url, twitch::INGEST);

        // The streamer picks a nearby server; the next refresh keeps it and only updates the key.
        store
            .save_destination(DestinationInput {
                id: Some(id),
                service: StreamService::Twitch,
                server_url: "rtmp://sin01.contribute.live-video.net/app".into(),
            })
            .unwrap();
        assert_eq!(
            link_twitch_destination(&store, &Secret("live_2".into())).unwrap(),
            id
        );
        let destinations = store.destinations().unwrap();
        assert_eq!(destinations.len(), 1);
        assert_eq!(
            destinations[0].server_url,
            "rtmp://sin01.contribute.live-video.net/app"
        );
        assert_eq!(
            crate::services::keychain::get_secret(&store.stream_key_name(id))
                .unwrap()
                .as_deref(),
            Some("live_2")
        );
    }

    #[test]
    fn the_chosen_ingest_server_survives_a_refresh_and_falls_back_when_gone() {
        use crate::services::settings::YoutubeIngest;
        let store = store();
        let all = IngestServers {
            primary: Some("rtmps://a.rtmps.youtube.com/live2".into()),
            backup: Some("rtmps://b.rtmps.youtube.com/live2?backup=1".into()),
            primary_rtmp: Some("rtmp://a.rtmp.youtube.com/live2".into()),
            backup_rtmp: Some("rtmp://b.rtmp.youtube.com/live2?backup=1".into()),
        };
        let link = |servers: &IngestServers| {
            let ingest = Ingest {
                servers: servers.clone(),
                key: Secret("key".into()),
                stream: None,
            };
            link_destination(&store, StreamService::Youtube, &ingest).unwrap()
        };
        let id = link(&all);
        let first = &store.destinations().unwrap()[0];
        assert_eq!(first.server_url, "rtmps://a.rtmps.youtube.com/live2");
        assert_eq!(
            first.ingest.as_ref().unwrap().choice,
            Some(YoutubeIngest::Primary)
        );
        assert_eq!(
            first.ingest.as_ref().unwrap().available,
            YoutubeIngest::ALL.to_vec()
        );

        let chosen = store
            .set_destination_ingest(id, YoutubeIngest::BackupRtmp)
            .unwrap();
        assert_eq!(
            chosen.server_url,
            "rtmp://b.rtmp.youtube.com/live2?backup=1"
        );
        link(&all);
        assert_eq!(
            store.destinations().unwrap()[0].server_url,
            "rtmp://b.rtmp.youtube.com/live2?backup=1"
        );

        let no_backups = IngestServers {
            backup: None,
            backup_rtmp: None,
            ..all
        };
        link(&no_backups);
        let after = &store.destinations().unwrap()[0];
        assert_eq!(after.server_url, "rtmps://a.rtmps.youtube.com/live2");
        assert_eq!(
            after.ingest.as_ref().unwrap().available,
            [YoutubeIngest::Primary, YoutubeIngest::PrimaryRtmp]
        );
        assert!(
            store
                .set_destination_ingest(id, YoutubeIngest::Backup)
                .is_err()
        );
    }

    #[test]
    fn stream_keys_stay_out_of_debug() {
        let ingest = Ingest {
            servers: IngestServers::default(),
            key: Secret("live_secret".into()),
            stream: None,
        };
        assert!(!format!("{ingest:?}").contains("live_secret"));
    }
}
