//! Self-update from signed packages on a stable and a beta channel (SGG-UPD-001).
//!
//! Inert unless the build sets an endpoint for each channel and the public key (see
//! `packaging/README.md`). Then it contacts only those endpoints, and only when the user asks.
//! Every package is verified against the build's key, with the version it was signed for bound into
//! the signature (`requireSignedVersion`); there is no way around it. Manifests, signatures and
//! packages are the ones earlier releases read, so they update to this one.
//!
//! Going live and updating: a download does not start while a stream or recording is on air. One
//! that already runs when the user goes live is left to finish (it is small next to a stream and
//! stopping it would only waste what arrived), but it is never installed then: the verified
//! package is kept as `ReadyToRestart`. On Windows the installer is started under the engine lock,
//! so no output can start between the last on-air check and the installer ending the app. On macOS
//! the new bundle is unpacked and moved into place off the UI thread and without the lock (perhaps
//! behind the administrator's password prompt); that does not touch the running app. Only the
//! restart ends it, so the on-air check runs before and again after, and an output that started in
//! between keeps the package for later and nothing restarts.

use std::str::FromStr as _;

use base64::Engine as _;
use futures::StreamExt as _;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use gpui::{App, AppContext as _, AsyncApp, Entity, Global};
use semver::Version;
use streamgg_engine::OutputState;
use url::Url;

use crate::services::engine::EngineService;
#[cfg(not(target_os = "macos"))]
use crate::services::session;

/// More than any StreamGG package; a download that grows past it is stopped before the signature
/// is checked, so a misbehaving server cannot fill the memory.
const MAX_PACKAGE: u64 = 512 << 20;

const STABLE_URL: Option<&str> = option_env!("STREAMGG_UPDATER_STABLE_URL");
const BETA_URL: Option<&str> = option_env!("STREAMGG_UPDATER_BETA_URL");
const PUBKEY: Option<&str> = option_env!("STREAMGG_UPDATER_PUBKEY");

/// The version this build runs, shown beside "Check for updates".
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

struct Config {
    stable: Url,
    beta: Url,
    pubkey: &'static str,
}

/// The build's update configuration, or `None` unless every value is set and the endpoints are HTTPS.
fn config(
    stable: Option<&str>,
    beta: Option<&str>,
    pubkey: Option<&'static str>,
) -> Option<Config> {
    let https = |raw: &str| Url::parse(raw).ok().filter(|url| url.scheme() == "https");
    Some(Config {
        stable: https(stable?)?,
        beta: https(beta?)?,
        pubkey: pubkey.map(str::trim).filter(|key| !key.is_empty())?,
    })
}

fn build_config() -> Option<Config> {
    config(STABLE_URL, BETA_URL, PUBKEY)
}

/// The update channel of Settings › General (`general.updateChannel`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    Stable,
    Beta,
}

/// Where the updater is. Release notes are remote text: render them as text, never as markup.
#[derive(Debug, Clone, PartialEq)]
pub enum UpdateStatus {
    /// This build has no update endpoint or key, so it never checks.
    NotConfigured,
    /// Not checked since StreamGG started.
    Idle,
    Checking,
    UpToDate,
    Available {
        version: String,
        notes: Option<String>,
    },
    /// `percent` is `None` while the server has not said how large the package is.
    Downloading {
        version: String,
        percent: Option<u8>,
    },
    /// Downloaded and verified. Installing restarts StreamGG, so it waits until nothing is live.
    ReadyToRestart {
        version: String,
    },
    /// The new version is being put in place; StreamGG restarts when it is.
    Installing {
        version: String,
    },
    Failed {
        reason: UpdateFailure,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateFailure {
    /// The endpoint could not be reached or did not serve a usable manifest.
    Check,
    Download,
    /// The package is not signed with this build's key, or not for the version announced. Nothing was installed.
    Signature,
    Install,
}

impl UpdateFailure {
    /// The key under `settings.general.updates.failed`.
    pub fn key(self) -> &'static str {
        match self {
            Self::Check => "check",
            Self::Download => "download",
            Self::Signature => "signature",
            Self::Install => "install",
        }
    }
}

/// Why a request to the updater was refused. Its outcome otherwise shows in [`UpdateStatus`].
#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    #[error("updates are not set up in this build")]
    NotConfigured,
    #[error("the updater is busy")]
    Busy,
    #[error("no update to install")]
    NothingToInstall,
    #[error("the update is already installing")]
    AlreadyInstalling,
    /// A stream or recording is on air (`updateBlockedWhileLive`).
    #[error("an update cannot be installed while a stream or recording is on air")]
    BlockedWhileLive,
    #[error(transparent)]
    Engine(#[from] streamgg_engine::Error),
}

/// What `install` does next.
#[derive(Debug, PartialEq)]
enum Step {
    Download,
    Install,
}

impl UpdateStatus {
    fn can_check(&self) -> bool {
        matches!(
            self,
            Self::Idle | Self::UpToDate | Self::Available { .. } | Self::Failed { .. }
        )
    }

    /// Downloading uses the uplink and installing restarts the app, so neither starts while live.
    /// For the install this is the early answer; [`install_now`] checks again when it installs.
    fn install_step(&self, live: bool) -> Result<Step, UpdateError> {
        let step = match self {
            Self::Available { .. } => Step::Download,
            Self::ReadyToRestart { .. } => Step::Install,
            _ => return Err(UpdateError::NothingToInstall),
        };
        if live {
            return Err(UpdateError::BlockedWhileLive);
        }
        Ok(step)
    }
}

/// A newer release the manifest announced for this system.
#[derive(Debug, Clone, PartialEq)]
struct Release {
    version: Version,
    notes: Option<String>,
    url: Url,
    signature: String,
}

/// The updater's state, a gpui entity the Settings screen observes.
pub struct Updater {
    status: UpdateStatus,
    release: Option<Release>,
    /// The verified package, kept while a live output delays the install.
    package: Option<Vec<u8>>,
}

struct GlobalUpdater(Entity<Updater>);

impl Global for GlobalUpdater {}

impl Updater {
    pub fn global(cx: &App) -> Entity<Self> {
        cx.global::<GlobalUpdater>().0.clone()
    }

    pub fn status(&self) -> &UpdateStatus {
        &self.status
    }

    /// Sets the status as the updater would, for the screen's tests.
    #[cfg(test)]
    pub fn set(&mut self, status: UpdateStatus, cx: &mut gpui::Context<Self>) {
        self.status = status;
        cx.notify();
    }

    fn new() -> Self {
        let status = match build_config() {
            Some(_) => UpdateStatus::Idle,
            None => UpdateStatus::NotConfigured,
        };
        Self {
            status,
            release: None,
            package: None,
        }
    }
}

/// Installs the updater. It does nothing until the user asks.
pub fn init(cx: &mut App) {
    let updater = cx.new(|_| Updater::new());
    cx.set_global(GlobalUpdater(updater));
}

fn set(status: UpdateStatus, cx: &mut App) {
    Updater::global(cx).update(cx, |updater, cx| {
        updater.status = status;
        cx.notify();
    });
}

/// Asks the endpoint of `channel` whether a newer signed release exists.
pub fn check(channel: Channel, cx: &mut App) -> Result<(), UpdateError> {
    let config = build_config().ok_or(UpdateError::NotConfigured)?;
    let updater = Updater::global(cx);
    if !updater.read(cx).status.can_check() {
        return Err(UpdateError::Busy);
    }
    set(UpdateStatus::Checking, cx);
    let endpoint = match channel {
        Channel::Stable => config.stable,
        Channel::Beta => config.beta,
    };
    let fetched = off_thread(move || fetch_release(&endpoint));
    cx.spawn(async move |cx| {
        let checked = fetched.await.unwrap_or(Err(UpdateFailure::Check));
        cx.update(|cx| {
            let (status, release) = match checked {
                Ok(Some(release)) => (
                    UpdateStatus::Available {
                        version: release.version.to_string(),
                        notes: release.notes.clone(),
                    },
                    Some(release),
                ),
                Ok(None) => (UpdateStatus::UpToDate, None),
                Err(reason) => (UpdateStatus::Failed { reason }, None),
            };
            updater.update(cx, |updater, cx| {
                updater.status = status;
                updater.release = release;
                updater.package = None;
                cx.notify();
            });
        });
    })
    .detach();
    Ok(())
}

/// Downloads the available update, then installs it and restarts, unless an output went live meanwhile.
pub fn install(cx: &mut App) -> Result<(), UpdateError> {
    let live = EngineService::global(cx).with(|engine| Ok(is_live(&engine.snapshot().outputs)))?;
    let updater = Updater::global(cx);
    let (step, release) = {
        let state = updater.read(cx);
        let step = state.status.install_step(live)?;
        (
            step,
            state.release.clone().ok_or(UpdateError::NothingToInstall)?,
        )
    };
    match step {
        Step::Download => {
            // Set before anything else runs on this thread, so a second click finds the download running.
            set(
                UpdateStatus::Downloading {
                    version: release.version.to_string(),
                    percent: None,
                },
                cx,
            );
            download(release, cx);
        }
        Step::Install => {
            let package = updater
                .update(cx, |updater, _| updater.package.take())
                .ok_or(UpdateError::AlreadyInstalling)?;
            if !install_now(release, package, cx) {
                // An output started after the check above. The package is kept for later.
                return Err(UpdateError::BlockedWhileLive);
            }
        }
    }
    Ok(())
}

enum Progress {
    Percent(u8),
    Done(Result<Vec<u8>, UpdateFailure>),
}

fn download(release: Release, cx: &mut App) {
    let (progress, mut reports) = unbounded();
    let request = release.clone();
    let spawned = std::thread::Builder::new()
        .name("update-download".into())
        .spawn(move || {
            let result = fetch_package(&request, &progress);
            let _ = progress.unbounded_send(Progress::Done(result));
        });
    if spawned.is_err() {
        set(
            UpdateStatus::Failed {
                reason: UpdateFailure::Download,
            },
            cx,
        );
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        while let Some(report) = reports.next().await {
            cx.update(|cx| match report {
                Progress::Percent(percent) => set(
                    UpdateStatus::Downloading {
                        version: release.version.to_string(),
                        percent: Some(percent),
                    },
                    cx,
                ),
                // Installs unless something went live during the download; then the package
                // is kept as `ReadyToRestart` until the user installs it when idle.
                Progress::Done(Ok(package)) => {
                    install_now(release.clone(), package, cx);
                }
                Progress::Done(Err(reason)) => set(UpdateStatus::Failed { reason }, cx),
            });
        }
    })
    .detach();
}

/// What became of a verified package.
enum Installed<T, E> {
    /// Installed, or (macOS) the install started; with what `install` returned.
    Done(T),
    /// An output is on air: nothing was installed and the package is handed back.
    Kept(Vec<u8>),
    Failed(E),
}

/// Installs `package` unless an output is on air. On Windows it is called with the engine locked,
/// so that `live` stays true to the engine until `install` has returned.
fn install_unless_live<T, E>(
    live: bool,
    package: Vec<u8>,
    install: impl FnOnce(Vec<u8>) -> Result<T, E>,
) -> Installed<T, E> {
    if live {
        return Installed::Kept(package);
    }
    match install(package) {
        Ok(done) => Installed::Done(done),
        Err(error) => Installed::Failed(error),
    }
}

/// Installs the verified `package` and restarts, unless an output is on air: then the package is
/// kept and the status is `ReadyToRestart`. Returns `false` in that case.
#[cfg(not(target_os = "macos"))]
fn install_now(release: Release, package: Vec<u8>, cx: &mut App) -> bool {
    // The on-air check and the start of the installer share one hold of the engine lock: an output
    // can only start through the engine, so none starts in between. The package was verified when
    // it arrived and has not left this process since.
    let installed = EngineService::global(cx).with(|engine| {
        let live = is_live(&engine.snapshot().outputs);
        Ok(install_unless_live(live, package, |package| {
            // The installer ends the app: that is not a crash.
            session::end();
            platform_install(&package, &release.version).inspect_err(|_| session::resume())
        }))
    });
    match installed {
        Ok(Installed::Done(())) => {
            // Outside the lock: quitting takes it to save and shut the media engine down. The
            // installer starts the new version.
            cx.quit();
            true
        }
        Ok(Installed::Kept(package)) => {
            keep(release, package, cx);
            false
        }
        Ok(Installed::Failed(error)) => {
            failed(&error, cx);
            true
        }
        Err(error) => {
            failed(&error, cx);
            true
        }
    }
}

/// Installs the verified `package` and restarts, unless an output is on air: then the package is
/// kept and the status is `ReadyToRestart`. Returns `false` in that case. The bundle is put in
/// place off the UI thread; see the module's notes on going live.
#[cfg(target_os = "macos")]
fn install_now(release: Release, package: Vec<u8>, cx: &mut App) -> bool {
    let installing = install_unless_live(live_now(cx), package, |package| {
        let version = release.version.clone();
        Ok::<_, std::convert::Infallible>(off_thread(move || {
            let result = platform_install(&package, &version);
            (result, package)
        }))
    });
    let done = match installing {
        Installed::Done(done) => done,
        Installed::Failed(never) => match never {},
        Installed::Kept(package) => {
            keep(release, package, cx);
            return false;
        }
    };
    set(
        UpdateStatus::Installing {
            version: release.version.to_string(),
        },
        cx,
    );
    cx.spawn(async move |cx: &mut AsyncApp| {
        let outcome = done.await;
        cx.update(|cx| match outcome {
            Err(_) => failed(&"the install thread stopped", cx),
            Ok((Err(error), _)) => failed(&error, cx),
            // Went live while the bundle was replaced: the running app is untouched, and the
            // restart waits. Installing again later replaces the bundle with the same one.
            Ok((Ok(()), package)) if live_now(cx) => keep(release, package, cx),
            // macOS opens the new bundle once this process is gone; quitting saves first.
            Ok((Ok(()), _)) => cx.restart(),
        });
    })
    .detach();
    true
}

/// Whether an output is on air now; an engine that cannot say counts as on air.
#[cfg(target_os = "macos")]
fn live_now(cx: &App) -> bool {
    EngineService::global(cx)
        .with(|engine| Ok(is_live(&engine.snapshot().outputs)))
        .unwrap_or(true)
}

/// Keeps the verified package until nothing is on air.
fn keep(release: Release, package: Vec<u8>, cx: &mut App) {
    Updater::global(cx).update(cx, |updater, _| updater.package = Some(package));
    set(
        UpdateStatus::ReadyToRestart {
            version: release.version.to_string(),
        },
        cx,
    );
}

fn failed(error: &dyn std::fmt::Display, cx: &mut App) {
    log::error!("the update was not installed: {error}");
    set(
        UpdateStatus::Failed {
            reason: UpdateFailure::Install,
        },
        cx,
    );
}

/// Whether a stream or recording is on air (starting and stopping count), like the UI's `useIsLive`.
fn is_live(outputs: &streamgg_engine::Outputs) -> bool {
    outputs.stream != OutputState::Idle || outputs.recording != OutputState::Idle
}

fn percent(downloaded: u64, total: u64) -> u8 {
    (u128::from(downloaded.min(total)) * 100 / u128::from(total.max(1))) as u8
}

/// Runs blocking network work on a thread of its own; the UI awaits the answer.
fn off_thread<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> futures::channel::oneshot::Receiver<T> {
    let (answer, answered) = futures::channel::oneshot::channel();
    let spawned = std::thread::Builder::new()
        .name("update-check".into())
        .spawn(move || {
            let _ = answer.send(work());
        });
    if let Err(error) = spawned {
        log::warn!("the update check did not start: {error}");
    }
    answered
}

fn client() -> reqwest::Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .user_agent(format!("StreamGG/{VERSION}"))
        .connect_timeout(std::time::Duration::from_secs(20))
        .build()
}

/// The `{target}-{arch}` key of this system in a manifest, and the `{{target}}` and `{{arch}}`
/// values of an endpoint.
fn target_and_arch() -> (&'static str, &'static str) {
    let target = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    (target, std::env::consts::ARCH)
}

/// The endpoint with the updater's variables filled in.
fn endpoint_for(endpoint: &Url, current: &str, target: &str, arch: &str) -> Option<Url> {
    let filled = endpoint
        .as_str()
        .replace("%7B%7B", "{{")
        .replace("%7D%7D", "}}")
        .replace("{{current_version}}", current)
        .replace("{{target}}", target)
        .replace("{{arch}}", arch);
    Url::parse(&filled).ok()
}

fn fetch_release(endpoint: &Url) -> Result<Option<Release>, UpdateFailure> {
    let (target, arch) = target_and_arch();
    let fail = |error: &dyn std::fmt::Display| {
        log::warn!("the update check failed: {error}");
        UpdateFailure::Check
    };
    let url = endpoint_for(endpoint, VERSION, target, arch).ok_or(UpdateFailure::Check)?;
    let response = client()
        .and_then(|client| {
            client
                .get(url)
                .header(reqwest::header::ACCEPT, "application/json")
                .timeout(std::time::Duration::from_secs(30))
                .send()
        })
        .map_err(|error| fail(&error))?;
    if response.status() == reqwest::StatusCode::NO_CONTENT {
        return Ok(None);
    }
    let body = response
        .error_for_status()
        .and_then(|response| response.bytes())
        .map_err(|error| fail(&error))?;
    let current = Version::parse(VERSION).map_err(|error| fail(&error))?;
    newer_release(&body, &format!("{target}-{arch}"), &current).map_err(|error| fail(&error))
}

/// The release a manifest announces for `platform`, if it is newer than `current`. The manifest is
/// remote input: every field is checked, and only an `https` package is accepted (the signature
/// protects the package either way; HTTPS also keeps what is downloaded private).
fn newer_release(
    manifest: &[u8],
    platform: &str,
    current: &Version,
) -> Result<Option<Release>, ManifestError> {
    #[derive(serde::Deserialize)]
    struct Manifest {
        version: String,
        notes: Option<String>,
        #[serde(default)]
        platforms: std::collections::HashMap<String, Package>,
        #[serde(flatten)]
        package: Option<Package>,
    }
    #[derive(serde::Deserialize)]
    struct Package {
        url: String,
        signature: String,
    }
    let mut manifest: Manifest = serde_json::from_slice(manifest)?;
    let version = Version::from_str(manifest.version.trim_start_matches('v'))?;
    if version <= *current {
        return Ok(None);
    }
    let package = match manifest.platforms.remove(platform) {
        Some(package) => package,
        None => manifest.package.ok_or(ManifestError::NoPackage)?,
    };
    let url = Url::parse(&package.url).map_err(|_| ManifestError::NotHttps)?;
    if url.scheme() != "https" {
        return Err(ManifestError::NotHttps);
    }
    Ok(Some(Release {
        version,
        notes: manifest.notes,
        url,
        signature: package.signature,
    }))
}

#[derive(Debug, thiserror::Error)]
enum ManifestError {
    #[error("not an update manifest: {0}")]
    Json(#[from] serde_json::Error),
    #[error("not a version: {0}")]
    Version(#[from] semver::Error),
    #[error("no package for this system")]
    NoPackage,
    #[error("the package is not at an https URL")]
    NotHttps,
}

fn fetch_package(
    release: &Release,
    progress: &UnboundedSender<Progress>,
) -> Result<Vec<u8>, UpdateFailure> {
    let fail = |error: &dyn std::fmt::Display| {
        log::warn!("the update download failed: {error}");
        UpdateFailure::Download
    };
    let mut response = client()
        .and_then(|client| {
            client
                .get(release.url.clone())
                .header(reqwest::header::ACCEPT, "application/octet-stream")
                .send()
        })
        .and_then(reqwest::blocking::Response::error_for_status)
        .map_err(|error| fail(&error))?;
    let total = response.content_length();
    let package = read_package(&mut response, total, MAX_PACKAGE, |now| {
        let _ = progress.unbounded_send(Progress::Percent(now));
    })
    .map_err(|error| fail(&error))?;
    let config = build_config().ok_or(UpdateFailure::Download)?;
    verify(
        &package,
        &release.signature,
        config.pubkey,
        &release.version.to_string(),
    )
    .map_err(|error| {
        log::error!("the update package was refused: {error}");
        UpdateFailure::Signature
    })?;
    Ok(package)
}

/// Reads a package of `total` bytes (when the server said) from `from`, reporting each new whole
/// percent. Fails at once when it is, or grows, larger than `limit`.
fn read_package(
    mut from: impl std::io::Read,
    total: Option<u64>,
    limit: u64,
    mut report: impl FnMut(u8),
) -> std::io::Result<Vec<u8>> {
    let too_large = || std::io::Error::other(format!("the package is larger than {limit} bytes"));
    if total.is_some_and(|total| total > limit) {
        return Err(too_large());
    }
    let mut package = Vec::with_capacity(total.unwrap_or(0) as usize);
    let mut chunk = vec![0; 64 * 1024];
    let mut reported = None;
    loop {
        let read = from.read(&mut chunk)?;
        if read == 0 {
            return Ok(package);
        }
        if (package.len() + read) as u64 > limit {
            return Err(too_large());
        }
        package.extend_from_slice(&chunk[..read]);
        // One report per percent, not one per chunk.
        if let Some(total) = total {
            let now = percent(package.len() as u64, total);
            if reported != Some(now) {
                reported = Some(now);
                report(now);
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum SignatureError {
    #[error("not base64: {0}")]
    Base64(#[from] base64::DecodeError),
    #[error("not text")]
    Utf8,
    #[error(transparent)]
    Minisign(#[from] minisign_verify::Error),
    #[error("the signature does not say which version it was made for")]
    MissingSignedVersion,
    #[error("signed for {signed}, announced as {announced}")]
    SignedVersionMismatch { signed: String, announced: String },
}

/// Checks `data` against `signature` (the `.sig` file's content: base64 of a minisign signature)
/// and `pubkey` (the `.key.pub` file's content), and that the signature was made for the
/// `announced` version: the manifest is not signed, so a tampered one could otherwise pair a new
/// version number with an older signed package.
fn verify(
    data: &[u8],
    signature: &str,
    pubkey: &str,
    announced: &str,
) -> Result<(), SignatureError> {
    let text = |encoded: &str| {
        let bytes = base64::engine::general_purpose::STANDARD.decode(encoded.trim())?;
        String::from_utf8(bytes).map_err(|_| SignatureError::Utf8)
    };
    let public_key = minisign_verify::PublicKey::decode(&text(pubkey)?)?;
    let signature = minisign_verify::Signature::decode(&text(signature)?)?;
    public_key.verify(data, &signature, true)?;
    // Only now is the trusted comment usable: the global signature `verify` checked covers it.
    let signed = signature
        .trusted_comment()
        .split('\t')
        .find_map(|field| field.strip_prefix("version:"))
        .ok_or(SignatureError::MissingSignedVersion)?;
    let same = match (
        Version::from_str(signed.trim_start_matches('v')),
        Version::from_str(announced.trim_start_matches('v')),
    ) {
        (Ok(signed), Ok(announced)) => signed == announced,
        _ => signed == announced,
    };
    if !same {
        return Err(SignatureError::SignedVersionMismatch {
            signed: signed.to_owned(),
            announced: announced.to_owned(),
        });
    }
    Ok(())
}

/// Windows: writes the NSIS installer next to the other temporary files and starts it in passive
/// mode (`/P`), as an update (`/UPDATE`) that starts StreamGG again when it is done (`/R`), the
/// as earlier releases ran it. `/NS`: cargo-packager's installer ignores `/UPDATE` and
/// would make the Desktop and Start menu shortcuts again, bringing back the ones the user deleted;
/// those it made at the first install stay. The app then quits, and the installer replaces it.
#[cfg(windows)]
fn platform_install(package: &[u8], version: &Version) -> std::io::Result<()> {
    let dir = std::env::temp_dir().join("streamgg-update");
    std::fs::create_dir_all(&dir)?;
    let installer = dir.join(format!("StreamGG_{version}_x64-setup.exe"));
    std::fs::write(&installer, package)?;
    std::process::Command::new(&installer)
        .args(["/P", "/UPDATE", "/NS", "/R"])
        .spawn()
        .map(drop)
}

/// macOS: unpacks the `StreamGG.app.tar.gz` next to the running bundle and puts it in that
/// bundle's place; the old one is removed once the new one is there. Where the user may not
/// write to the bundle's folder, macOS asks for an administrator to move them.
#[cfg(target_os = "macos")]
fn platform_install(package: &[u8], _version: &Version) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt as _;

    let exe = std::env::current_exe()?;
    // `StreamGG.app/Contents/MacOS/streamgg`
    let bundle = exe
        .ancestors()
        .nth(3)
        .filter(|bundle| bundle.extension().is_some_and(|ext| ext == "app"))
        .ok_or_else(|| std::io::Error::other("StreamGG does not run from an app bundle"))?
        .to_path_buf();
    // Renames only work within one file system: the temporary folders go on the bundle's.
    let device = std::fs::symlink_metadata(&bundle)?.dev();
    let root = [Some(std::env::temp_dir()), bundle.parent().map(Into::into)]
        .into_iter()
        .flatten()
        .find(|dir| dir.metadata().is_ok_and(|meta| meta.dev() == device))
        .ok_or_else(|| std::io::Error::other("no temporary folder beside the app"))?;
    let unpacked = root.join(format!("streamgg-update-{}", std::process::id()));
    let backup = root.join(format!("streamgg-previous-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&unpacked);
    let _ = std::fs::remove_dir_all(&backup);
    if let Err(error) = unpack_bundle(package, &unpacked) {
        let _ = std::fs::remove_dir_all(&unpacked);
        return Err(error);
    }
    let moved = std::fs::rename(&bundle, &backup).and_then(|()| {
        std::fs::rename(&unpacked, &bundle).inspect_err(|_| {
            let _ = std::fs::rename(&backup, &bundle);
        })
    });
    let result = match moved {
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            install_as_administrator(&bundle, &unpacked)
        }
        other => other,
    };
    let _ = std::fs::remove_dir_all(&backup);
    let _ = std::fs::remove_dir_all(&unpacked);
    result
}

/// Unpacks the bundle archive into `into`, which becomes the bundle: the archive holds
/// `StreamGG.app/…`, and that first folder is dropped. The archive was verified, but an entry
/// that leaves `into` is still refused.
#[cfg(target_os = "macos")]
fn unpack_bundle(package: &[u8], into: &std::path::Path) -> std::io::Result<()> {
    use std::path::Component;

    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(package));
    std::fs::create_dir_all(into)?;
    let mut any = false;
    for entry in archive.entries()? {
        let mut entry = entry?;
        let inner: std::path::PathBuf = entry.path()?.components().skip(1).collect();
        if inner
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
        {
            return Err(std::io::Error::other("an archive entry leaves the bundle"));
        }
        if inner.as_os_str().is_empty() {
            continue;
        }
        let target = into.join(&inner);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        entry.unpack(&target)?;
        any = true;
    }
    if !any {
        return Err(std::io::Error::other("the archive holds no app"));
    }
    Ok(())
}

/// Swaps the bundles through `osascript` with administrator rights, which macOS asks the user for.
#[cfg(target_os = "macos")]
fn install_as_administrator(
    bundle: &std::path::Path,
    unpacked: &std::path::Path,
) -> std::io::Result<()> {
    let script = format!(
        "do shell script {} with administrator privileges",
        applescript_string(&admin_install_command(bundle, unpacked))
    );
    let status = std::process::Command::new("/usr/bin/osascript")
        .args(["-e", &script])
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "the administrator did not move the new app into place",
        ))
    }
}

/// The shell command root runs to put `unpacked` in place of `bundle`. `unpacked` sits in a folder
/// the signed-in user can write, so root copies it into its own folder first, checks the copy is
/// signed like the running app, and gives it the old bundle's owner without write access for
/// others. What the user changed in `unpacked` fails the signature check instead of landing in the
/// protected app folder.
#[cfg(any(target_os = "macos", test))]
fn admin_install_command(bundle: &std::path::Path, unpacked: &std::path::Path) -> String {
    let [bundle, unpacked] = [bundle, unpacked].map(sh_quote);
    format!(
        "set -e; staged=$(mktemp -d /private/tmp/streamgg-update.XXXXXX); trap 'rm -rf \"$staged\"' EXIT; \
         /usr/bin/ditto {unpacked} \"$staged/new.app\"; \
         req=$(/usr/bin/codesign -d -r- {bundle} 2>&1 | /usr/bin/sed -n 's/^\\(# \\)\\{{0,1\\}}designated => //p'); \
         test -n \"$req\"; \
         /usr/bin/codesign --verify --deep --strict -R=\"$req\" \"$staged/new.app\"; \
         /usr/sbin/chown -R \"$(/usr/bin/stat -f %u:%g {bundle})\" \"$staged/new.app\"; \
         /bin/chmod -R go-w \"$staged/new.app\"; \
         /bin/mv -f {bundle} \"$staged/previous.app\"; \
         /bin/mv -f \"$staged/new.app\" {bundle} || {{ /bin/mv -f \"$staged/previous.app\" {bundle}; exit 1; }}"
    )
}

/// `path` as one word of a POSIX shell command.
#[cfg(any(target_os = "macos", test))]
fn sh_quote(path: &std::path::Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', r"'\''"))
}

/// `text` as an AppleScript string literal.
#[cfg(any(target_os = "macos", test))]
fn applescript_string(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', r"\\").replace('"', "\\\""))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn platform_install(_package: &[u8], _version: &Version) -> std::io::Result<()> {
    Err(std::io::Error::other(
        "updates are installed on Windows and macOS only",
    ))
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;

    use super::*;

    const KEY: Option<&str> = Some("dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXkK");
    const STABLE: Option<&str> = Some("https://updates.example/stable/{{target}}/{{arch}}");
    const BETA: Option<&str> = Some("https://updates.example/beta/latest.json");

    /// A minisign key pair, and `pkg.bin` (the bytes below) signed for version 1.2.0, and once
    /// without a version.
    const TEST_PUBKEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDM1OUY1MTBCMkVGNzEyMUMKUldRY0V2Y3VDMUdmTlZHZ0xHc1pScjZnM0lQVjNHUVBxaFVDdUJzbTJmRFVYZWRwYmF2SlNNeWgK";
    const PACKAGE: &[u8] = b"streamgg update package";
    const SIGNED_1_2_0: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIHRhdXJpIHNlY3JldCBrZXkKUlVRY0V2Y3VDMUdmTldic0Q2SnBHcXZhb3J1Sm9sakNzQlRiOExJc1dRa2ZwQVp6dDhFMGMxN01TNkk4ZStZR0RhMms1UlM5bE40YnR2bURERHFVc1ZtR1dkTEVYYXluUWc4PQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzk2OTkzNjQyCWZpbGU6cGtnLmJpbgl2ZXJzaW9uOjEuMi4wCklObXluYkdUc3B4RHJvb1BSUUsybi8vSy94NTdnekpuVUtZaTdldjQxTS9VN3dsd0NYTktIS3htRk5aM2Rsd0ZlRTA2ekFzNlFFVXhhTGdmWHErMEJBPT0K";
    const SIGNED_WITHOUT_VERSION: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIHRhdXJpIHNlY3JldCBrZXkKUlVRY0V2Y3VDMUdmTmZJZmFsaTVma01yTGw3TUNwWG13Q2tocFc2S1hVTDA3dkhjWk1lcXc2VzQyMXRwT1ppN0Zrb2kxdVBhaVpOck9hUWpRYWFQVGk4TzBDc0xwN1l4endNPQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzk2OTkzNjQyCWZpbGU6b2xkLmJpbgo3NzhvUHk0cFQ4cklnTk1aYm5mQnpFM29nSVl1NFNIWDVvVHVnR1RuZ0ZRVnRjM3IzYXJPVlJpb1ZjRFhDVFJvWklXWDEyTGFtZmJHbU1pL1pGOVlDUT09Cg==";

    #[test]
    fn the_updater_is_configured_only_with_both_https_endpoints_and_a_key() {
        let configured = config(STABLE, BETA, KEY).expect("complete configuration");
        assert_eq!(configured.beta.as_str(), BETA.unwrap());

        assert!(config(None, None, None).is_none());
        assert!(config(STABLE, None, KEY).is_none());
        assert!(config(STABLE, BETA, None).is_none());
        assert!(config(STABLE, BETA, Some("  ")).is_none());
        assert!(config(Some("http://updates.example/stable"), BETA, KEY).is_none());
        assert!(config(STABLE, Some("not a url"), KEY).is_none());
        assert!(config(STABLE, Some("file:///tmp/latest.json"), KEY).is_none());
    }

    #[test]
    fn this_build_without_configuration_never_checks() {
        // Tests run without the build variables, like an ordinary local build.
        assert_eq!(Updater::new().status, UpdateStatus::NotConfigured);
        assert!(!UpdateStatus::NotConfigured.can_check());
    }

    #[test]
    fn a_check_starts_only_when_nothing_else_runs() {
        let available = UpdateStatus::Available {
            version: "1.2.0".into(),
            notes: None,
        };
        let failed = UpdateStatus::Failed {
            reason: UpdateFailure::Check,
        };
        for status in [
            UpdateStatus::Idle,
            UpdateStatus::UpToDate,
            available,
            failed,
        ] {
            assert!(status.can_check(), "{status:?}");
        }
        let downloading = UpdateStatus::Downloading {
            version: "1.2.0".into(),
            percent: Some(50),
        };
        let ready = UpdateStatus::ReadyToRestart {
            version: "1.2.0".into(),
        };
        for status in [UpdateStatus::Checking, downloading, ready] {
            assert!(!status.can_check(), "{status:?}");
        }
    }

    #[test]
    fn installing_downloads_first_then_installs_the_kept_package() {
        let available = UpdateStatus::Available {
            version: "1.2.0".into(),
            notes: Some("Fixes".into()),
        };
        assert_eq!(available.install_step(false).unwrap(), Step::Download);
        let ready = UpdateStatus::ReadyToRestart {
            version: "1.2.0".into(),
        };
        assert_eq!(ready.install_step(false).unwrap(), Step::Install);
        for status in [
            UpdateStatus::NotConfigured,
            UpdateStatus::Idle,
            UpdateStatus::UpToDate,
            UpdateStatus::Checking,
        ] {
            assert!(matches!(
                status.install_step(false),
                Err(UpdateError::NothingToInstall)
            ));
        }
    }

    #[test]
    fn installing_is_refused_while_live() {
        let available = UpdateStatus::Available {
            version: "1.2.0".into(),
            notes: None,
        };
        let ready = UpdateStatus::ReadyToRestart {
            version: "1.2.0".into(),
        };
        for status in [available, ready] {
            assert!(matches!(
                status.install_step(true),
                Err(UpdateError::BlockedWhileLive)
            ));
        }
    }

    #[test]
    fn a_package_is_kept_and_not_installed_when_something_went_live() {
        let package = vec![1, 2, 3];
        let kept = install_unless_live(true, package.clone(), |_| -> Result<(), ()> {
            panic!("nothing is installed while live")
        });
        assert!(matches!(kept, Installed::Kept(kept) if kept == package));

        let installed = install_unless_live(false, package.clone(), |bytes| {
            assert_eq!(bytes, [1, 2, 3]);
            Ok::<(), ()>(())
        });
        assert!(matches!(installed, Installed::Done(())));
        let failed = install_unless_live(false, package, |_| Err::<(), _>("disk full"));
        assert!(matches!(failed, Installed::Failed("disk full")));
    }

    #[test]
    fn a_stream_or_recording_in_any_state_but_idle_is_live() {
        let idle = streamgg_engine::Outputs {
            stream: OutputState::Idle,
            stream_finishing_seconds: 0,
            recording: OutputState::Idle,
            recording_paused: false,
            replay_buffer: OutputState::Idle,
        };
        assert!(!is_live(&idle));
        for state in [
            OutputState::Starting,
            OutputState::Active,
            OutputState::Reconnecting,
            OutputState::Stopping,
        ] {
            assert!(is_live(&streamgg_engine::Outputs {
                stream: state,
                ..idle
            }));
            assert!(is_live(&streamgg_engine::Outputs {
                recording: state,
                ..idle
            }));
        }
        // The replay buffer alone does not hold an update back.
        let replay_buffer = OutputState::Active;
        assert!(!is_live(&streamgg_engine::Outputs {
            replay_buffer,
            ..idle
        }));
    }

    #[test]
    fn a_download_stops_past_the_size_limit() {
        let read = |len: u64, total: Option<u64>| {
            read_package(std::io::repeat(7).take(len), total, 1000, |_| {})
        };
        assert_eq!(read(1000, None).unwrap().len(), 1000);
        // A server that says nothing, or less than it sends, is stopped at the limit.
        assert!(read(1001, None).is_err());
        assert!(read(1_000_000, Some(10)).is_err());
        // A server that announces too much is refused before anything is read.
        assert!(read(10, Some(1001)).is_err());
        let mut percents = Vec::new();
        read_package(std::io::repeat(7).take(1000), Some(1000), 1000, |now| {
            percents.push(now)
        })
        .unwrap();
        assert_eq!(percents, [100]);
    }

    #[test]
    fn download_progress_is_a_whole_percent() {
        assert_eq!(percent(0, 0), 0);
        assert_eq!(percent(1, 3), 33);
        assert_eq!(percent(5, 4), 100);
        assert_eq!(percent(u64::MAX / 2, u64::MAX / 2), 100);
    }

    #[test]
    fn a_package_signed_for_its_version_is_accepted() {
        verify(PACKAGE, SIGNED_1_2_0, TEST_PUBKEY, "1.2.0").expect("a good signature");
        verify(PACKAGE, SIGNED_1_2_0, TEST_PUBKEY, "v1.2.0").expect("`v` is the same version");
    }

    #[test]
    fn a_package_signed_by_the_release_tool_passes_the_updaters_check() {
        use base64::Engine as _;
        let b64 = |text: String| base64::engine::general_purpose::STANDARD.encode(text);
        // A key file as the release secret holds it: encrypted with a password, base64 as a whole.
        let pair = minisign::KeyPair::generate_encrypted_keypair(
            minisign::KeyAlgorithm::Ed25519,
            Some("pass".into()),
        )
        .unwrap();
        let secret = b64(pair.sk.to_box(None).unwrap().to_string());
        let public = b64(pair.pk.to_box().unwrap().to_string());
        let package = b"StreamGG.app.tar.gz bytes";
        let signature = crate::release_signing::sign(
            package,
            "StreamGG.app.tar.gz",
            "1.2.0",
            &secret,
            "pass",
            1_797_000_000,
        )
        .expect("signed");
        verify(package, &signature, &public, "1.2.0").expect("installed apps accept it");
        assert!(matches!(
            verify(package, &signature, &public, "1.3.0"),
            Err(SignatureError::SignedVersionMismatch { .. })
        ));
        assert!(verify(b"another package", &signature, &public, "1.2.0").is_err());
        assert!(
            crate::release_signing::sign(package, "p", "1.2.0", &secret, "wrong", 0).is_err(),
            "a wrong password signs nothing"
        );
    }

    #[test]
    fn a_wrong_package_version_or_key_is_refused() {
        assert!(matches!(
            verify(b"another package", SIGNED_1_2_0, TEST_PUBKEY, "1.2.0"),
            Err(SignatureError::Minisign(_))
        ));
        // A manifest that pairs a newer version number with an older signed package.
        assert!(matches!(
            verify(PACKAGE, SIGNED_1_2_0, TEST_PUBKEY, "1.3.0"),
            Err(SignatureError::SignedVersionMismatch { .. })
        ));
        // Signed before versions were bound into signatures: refused, as `requireSignedVersion` did.
        assert!(matches!(
            verify(PACKAGE, SIGNED_WITHOUT_VERSION, TEST_PUBKEY, "1.2.0"),
            Err(SignatureError::MissingSignedVersion)
        ));
        // Another minisign key.
        let other_key = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDFEMDJFOTYzOEE0NDc4NjIKUldSaWVFU0tZK2tDSFNmQU5BM3B1Yk1OWmZXWW9YR0d3VXZtY0NiY3lUdVo0cm5UL2tDdExJSFoK";
        assert!(matches!(
            verify(PACKAGE, SIGNED_1_2_0, other_key, "1.2.0"),
            Err(SignatureError::Minisign(_))
        ));
        assert!(verify(PACKAGE, "not base64!", TEST_PUBKEY, "1.2.0").is_err());
    }

    #[test]
    fn a_manifest_offers_only_a_newer_https_package_for_this_system() {
        let manifest = br#"{
          "version": "1.2.0",
          "notes": "<b>plain text</b>",
          "pub_date": "2026-12-01T09:00:00Z",
          "platforms": {
            "windows-x86_64": { "url": "https://example.test/StreamGG_1.2.0_x64-setup.exe", "signature": "w" },
            "darwin-aarch64": { "url": "https://example.test/StreamGG.app.tar.gz", "signature": "m" }
          }
        }"#;
        let current = Version::parse("1.1.0").unwrap();
        let release = newer_release(manifest, "darwin-aarch64", &current)
            .unwrap()
            .expect("1.2.0 is newer");
        assert_eq!(release.version, Version::new(1, 2, 0));
        assert_eq!(release.signature, "m");
        assert_eq!(release.notes.as_deref(), Some("<b>plain text</b>"));

        let same = Version::parse("1.2.0").unwrap();
        assert_eq!(
            newer_release(manifest, "darwin-aarch64", &same).unwrap(),
            None
        );
        let beta = Version::parse("1.2.0-beta.1").unwrap();
        assert!(
            newer_release(manifest, "windows-x86_64", &beta)
                .unwrap()
                .is_some()
        );
        assert!(matches!(
            newer_release(manifest, "darwin-x86_64", &current),
            Err(ManifestError::NoPackage)
        ));
        let http = br#"{"version":"2.0.0","url":"http://example.test/a.tar.gz","signature":"s"}"#;
        assert!(matches!(
            newer_release(http, "darwin-aarch64", &current),
            Err(ManifestError::NotHttps)
        ));
        assert!(newer_release(b"<html>", "darwin-aarch64", &current).is_err());
    }

    #[test]
    fn endpoints_get_this_system_and_version() {
        let endpoint =
            Url::parse("https://u.example/{{target}}/{{arch}}/{{current_version}}").unwrap();
        assert_eq!(
            endpoint_for(&endpoint, "0.2.1", "darwin", "aarch64")
                .unwrap()
                .as_str(),
            "https://u.example/darwin/aarch64/0.2.1"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_bundle_archive_unpacks_without_its_first_folder_and_never_outside() {
        let dir = std::env::temp_dir().join(format!("streamgg-unpack-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let archive = |entries: &[(&str, &[u8])]| {
            let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
                Vec::new(),
                flate2::Compression::fast(),
            ));
            for (path, data) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o755);
                header.set_cksum();
                // `append_data` refuses `..`; the raw name below is how a hostile archive gets one.
                header.as_gnu_mut().unwrap().name[..path.len()].copy_from_slice(path.as_bytes());
                header.set_cksum();
                builder.append(&header, *data).unwrap();
            }
            builder.into_inner().unwrap().finish().unwrap()
        };
        let good = archive(&[("StreamGG.app/Contents/MacOS/streamgg", b"binary")]);
        unpack_bundle(&good, &dir.join("ok")).unwrap();
        assert_eq!(
            std::fs::read(dir.join("ok/Contents/MacOS/streamgg")).unwrap(),
            b"binary"
        );
        let evil = archive(&[("StreamGG.app/../../escaped", b"x")]);
        assert!(unpack_bundle(&evil, &dir.join("evil")).is_err());
        assert!(!dir.join("escaped").exists());
        assert!(unpack_bundle(&archive(&[]), &dir.join("empty")).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_administrator_command_quotes_every_path() {
        let path = std::path::Path::new("/Applications/It's \"Stream\" GG.app");
        assert_eq!(sh_quote(path), r#"'/Applications/It'\''s "Stream" GG.app'"#);
        assert_eq!(applescript_string(r#"a "b" \c"#), r#""a \"b\" \\c""#);
    }

    /// Runs the administrator command as the signed-in user: its copy, signature check and swap
    /// work the same without root, as long as the owner it sets is the user's own.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_administrator_installs_only_a_bundle_signed_like_the_running_one() {
        use std::process::Command;
        let dir = std::env::temp_dir().join(format!("streamgg-admin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let make = |name: &str, marker: &str| {
            let bundle = dir.join(name);
            std::fs::create_dir_all(bundle.join("Contents/MacOS")).unwrap();
            std::fs::create_dir_all(bundle.join("Contents/Resources")).unwrap();
            std::fs::copy("/usr/bin/true", bundle.join("Contents/MacOS/streamgg")).unwrap();
            std::fs::write(bundle.join("Contents/Resources/marker"), marker).unwrap();
            let plist = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\
                <key>CFBundleExecutable</key><string>streamgg</string>\
                <key>CFBundleIdentifier</key><string>gg.stream.test</string>\
                <key>CFBundlePackageType</key><string>APPL</string></dict></plist>";
            std::fs::write(bundle.join("Contents/Info.plist"), plist).unwrap();
            let signed = Command::new("/usr/bin/codesign")
                .args(["-f", "-s", "-", "-i", "gg.stream.test"])
                .arg(&bundle)
                .output()
                .unwrap();
            assert!(signed.status.success(), "{signed:?}");
            bundle
        };
        let run = |bundle: &std::path::Path, unpacked: &std::path::Path| {
            let command = admin_install_command(bundle, unpacked);
            Command::new("/bin/sh")
                .args(["-c", &command])
                .status()
                .unwrap()
                .success()
        };
        let marker = |bundle: &std::path::Path| {
            std::fs::read_to_string(bundle.join("Contents/Resources/marker")).unwrap()
        };

        let installed = make("StreamGG.app", "old");
        // An ad-hoc signature's requirement is the code's own hash: an exact copy passes it.
        let same = dir.join("same.app");
        assert!(
            Command::new("/usr/bin/ditto")
                .arg(&installed)
                .arg(&same)
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(same.join("Contents/Resources/marker"), "tampered").unwrap();
        assert!(!run(&installed, &same));
        assert_eq!(marker(&installed), "old");

        let other = make("other.app", "other");
        assert!(!run(&installed, &other));
        assert_eq!(marker(&installed), "old");

        let copy = dir.join("copy.app");
        assert!(
            Command::new("/usr/bin/ditto")
                .arg(&installed)
                .arg(&copy)
                .status()
                .unwrap()
                .success()
        );
        assert!(run(&installed, &copy));
        assert_eq!(marker(&installed), "old");
        let _ = std::fs::remove_dir_all(dir);
    }
}
