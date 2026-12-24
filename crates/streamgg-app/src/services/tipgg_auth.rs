//! TipGG sign-in by device pairing (ADR 0009). The app starts a pairing, shows the short user code, opens
//! TipGG's approval page in the system browser and polls until the streamer approves. TipGG then hands over a
//! revocable device token once; it lives only in the OS keychain (and in memory while the app runs) and is sent
//! as `X-StreamGG-Token`, which TipGG accepts only on `/api/streamgg/*`.
//!
//! This service owns the token and the secret device code. Views read [`TipggAccount`] (status, handle, the
//! user code while pairing, never a token) and follow `TipggAccountChanged`; TipGG calls go through [`request`]
//! (typed in `tipgg_api`).

use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::services::AppHandle;
use serde::{Deserialize, Serialize};
use tokio::sync::{oneshot, watch};
use url::Url;

use crate::services::error::ServiceError;
use crate::services::keychain::{self, KeychainError};
use crate::services::{platforms, tipgg_config};

const DEVICE_TOKEN: &str = "tipgg.device_token";
const TOKEN_HEADER: &str = "X-StreamGG-Token";
/// TipGG keeps a pairing for 10 minutes; this local cap only stops a poll loop whose answers never say so.
const PAIRING_CAP: Duration = Duration::from_secs(15 * 60);
/// How often an expired pairing starts again by itself, showing the new code, before the UI offers Try again.
const MAX_RESTARTS: u32 = 3;
const MAX_POLL_INTERVAL: Duration = Duration::from_secs(60);
/// Added to the poll interval after a 429, as RFC 8628 §3.5 does for `slow_down`.
const SLOW_DOWN: Duration = Duration::from_secs(5);
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
/// Signing out on TipGG is best effort; the local sign-out never waits long for it.
const SIGN_OUT_TIMEOUT: Duration = Duration::from_secs(5);
/// The generated client's request bodies are small JSON documents.
const MAX_REQUEST_BODY: usize = 256 * 1024;
/// Room for a page of overlays or widgets; anything bigger is not a response the UI should hold.
const MAX_RESPONSE_BODY: usize = 4 * 1024 * 1024;
const MAX_PATH: usize = 2048;
/// TipGG's `deviceName` limit.
const MAX_DEVICE_NAME: usize = 100;
/// User codes, handles and names from TipGG are untrusted text; anything longer is cut.
const MAX_TEXT: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AccountStatus {
    SignedOut,
    /// A pairing is open: the UI shows `pairing.userCode` and the browser is on TipGG's approval page.
    Pairing,
    SignedIn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SignInFailure {
    /// Nobody approved the pairing in time.
    Expired,
    /// TipGG refused or could not be reached.
    Failed,
    /// TipGG no longer accepts this app's token: revoked on TipGG, signed out elsewhere or profile archived.
    Revoked,
}

/// What the UI shows while a pairing is open. The secret device code is never part of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingCode {
    /// The short code the streamer checks on TipGG's page, for example `M9YX-L2MA`.
    pub user_code: String,
    /// TipGG's approval page with the code filled in; already opened in the system browser.
    pub verification_url: String,
    /// When the pairing ends, as TipGG's RFC 3339 timestamp.
    pub expires_at: String,
}

// Serialize only, so the binding is one type with required (nullable) fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TipggAccount {
    pub status: AccountStatus,
    /// The streamer username from TipGG. Untrusted text; `None` until fetched.
    pub handle: Option<String>,
    /// The streamer display name from TipGG. Untrusted text; `None` until fetched.
    pub display_name: Option<String>,
    /// The public tip page (TipGG's Creator Page). `None` until fetched, or when TipGG sent none or not a web URL.
    pub page_url: Option<String>,
    /// Whether that page is public yet. Tips work either way.
    pub page_published: bool,
    /// Set while `status` is `pairing`.
    pub pairing: Option<PairingCode>,
    /// Why the last sign-in ended without signing in, or why the app was signed out.
    pub sign_in_failure: Option<SignInFailure>,
    /// Signed in, but the last call to TipGG did not get through. Streaming carries on.
    pub offline: bool,
}

impl TipggAccount {
    const SIGNED_OUT: Self = Self {
        status: AccountStatus::SignedOut,
        handle: None,
        display_name: None,
        page_url: None,
        page_published: false,
        pairing: None,
        sign_in_failure: None,
        offline: false,
    };

    fn failed(failure: SignInFailure) -> Self {
        Self {
            sign_in_failure: Some(failure),
            ..Self::SIGNED_OUT
        }
    }
}

/// Emitted whenever the account state changes.
#[derive(Debug, Clone, Serialize)]
pub struct TipggAccountChanged(pub TipggAccount);

impl gpui::EventEmitter<TipggAccountChanged> for crate::services::ServiceEvents {}

/// One TipGG API call (`tipgg_api`). Every field is validated before the device token is attached;
/// no headers are taken from the caller.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TipggRequest {
    /// `GET`, `POST`, `PUT`, `PATCH` or `DELETE`: the verbs the generated client uses.
    pub method: String,
    /// Root-relative path with query, appended to the configured API base.
    pub path: String,
    /// A JSON document, sent as `application/json`.
    pub body: Option<String>,
}

/// TipGG's answer as raw text (normally JSON). Untrusted: parsed by `tipgg_api`, never rendered as markup.
#[derive(Debug, Serialize)]
pub struct TipggResponse {
    pub status: u16,
    pub body: String,
}

/// A token or device code. Its `Debug` never shows the value.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(pub(crate) String);

impl Secret {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(..)")
    }
}

#[derive(Debug)]
pub enum AuthError {
    SignedOut,
    /// TipGG answered 401 to this token: it no longer works.
    Revoked,
    Unreachable,
    Keychain(KeychainError),
    Internal(&'static str),
}

impl From<KeychainError> for AuthError {
    fn from(error: KeychainError) -> Self {
        Self::Keychain(error)
    }
}

impl From<AuthError> for ServiceError {
    fn from(error: AuthError) -> Self {
        match error {
            AuthError::SignedOut | AuthError::Revoked => Self::TipggSignedOut,
            AuthError::Unreachable => Self::tipgg("TipGG is unreachable".into()),
            AuthError::Keychain(error) => error.into(),
            AuthError::Internal(message) => Self::internal(message.into()),
        }
    }
}

/// Managed sign-in state.
pub struct TipggAuth {
    core: Mutex<Core>,
    account: watch::Sender<TipggAccount>,
    http: reqwest::Client,
}

/// The in-memory half of the session.
#[derive(Default)]
struct Core {
    token: Option<Secret>,
    /// The open pairing's id and cancel switch. Dropping the sender stops its poll loop.
    pairing: Option<(u64, oneshot::Sender<()>)>,
    next_pairing: u64,
}

impl TipggAuth {
    pub fn account(&self) -> TipggAccount {
        self.account.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<TipggAccount> {
        self.account.subscribe()
    }

    pub(crate) fn http(&self) -> &reqwest::Client {
        &self.http
    }

    fn core(&self) -> Result<MutexGuard<'_, Core>, AuthError> {
        self.core
            .lock()
            .map_err(|_| AuthError::Internal("TipGG auth lock poisoned"))
    }

    /// Changes the account state and tells the UI, unless nothing changed.
    fn update(&self, app: &AppHandle, change: impl FnOnce(&mut TipggAccount)) {
        let changed = self.account.send_if_modified(|account| {
            let before = account.clone();
            change(account);
            *account != before
        });
        if changed {
            // The UI re-reads the snapshot on start, so a lost event only delays the update.
            app.emit(TipggAccountChanged(self.account()));
        }
    }
}

/// Registers the auth state with the saved device token, if any. Call [`restore`] once the platform state
/// is registered too.
pub fn start(app: &AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    let http = reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let token = keychain::get_secret(DEVICE_TOKEN)
        .ok()
        .flatten()
        .map(Secret);
    let signed_in = token.is_some();
    app.manage(TipggAuth {
        core: Mutex::new(Core {
            token,
            ..Core::default()
        }),
        account: watch::Sender::new(TipggAccount {
            status: if signed_in {
                AccountStatus::SignedIn
            } else {
                AccountStatus::SignedOut
            },
            ..TipggAccount::SIGNED_OUT
        }),
        http,
    });
    Ok(())
}

/// Checks a saved device token against TipGG in the background.
pub fn restore(app: &AppHandle) {
    if device_token(app).is_ok() {
        let app = app.clone();
        crate::services::handle::spawn(async move {
            let _ = refresh(&app).await;
        });
    }
}

/// The device token, or `SignedOut`.
pub fn device_token(app: &AppHandle) -> Result<Secret, AuthError> {
    app.state::<TipggAuth>()
        .core()?
        .token
        .clone()
        .ok_or(AuthError::SignedOut)
}

/// Starts a pairing: TipGG's approval page opens in the system browser and the UI shows the user code.
/// The outcome arrives as `TipggAccountChanged`. A pairing already open is replaced.
pub async fn sign_in(app: &AppHandle) -> Result<(), ServiceError> {
    let auth = app.state::<TipggAuth>();
    if auth.account().status == AccountStatus::SignedIn {
        return Ok(());
    }
    let (api, web) = endpoints()?;
    let started = start_pairing(&auth.http, &api, &device_name())
        .await
        .map_err(|error| match error {
            StartError::RateLimited => {
                ServiceError::tipgg("TipGG refused: too many pairings from this network".into())
            }
            StartError::Failed => ServiceError::tipgg("TipGG did not start a pairing".into()),
        })?;
    let code = pairing_code(&started, &web)
        .ok_or_else(|| ServiceError::tipgg("TipGG sent an unexpected approval page".into()))?;

    let (cancel, mut cancelled) = oneshot::channel();
    let id = {
        let mut core = auth.core()?;
        core.next_pairing += 1;
        // Replacing the sender cancels an earlier pairing.
        core.pairing = Some((core.next_pairing, cancel));
        core.next_pairing
    };
    let verification = code.verification_url.clone();
    auth.update(app, |account| {
        *account = TipggAccount {
            status: AccountStatus::Pairing,
            pairing: Some(code),
            ..TipggAccount::SIGNED_OUT
        }
    });
    // The UI shows the code and the link too, so a browser that will not open is not fatal.
    app.open_url(&verification);

    let app = app.clone();
    let http = auth.http.clone();
    crate::services::handle::spawn(async move {
        let mut started = started;
        let mut restarts = 0;
        let outcome = loop {
            let interval = poll_interval(started.interval);
            let outcome = tokio::select! {
                // Cancelled or replaced: whoever did that has already set the status.
                _ = &mut cancelled => return,
                outcome = poll_until_done(&http, &api, &started.device_code, interval) => outcome,
            };
            if !restarts_after(&outcome, restarts) {
                break outcome;
            }
            restarts += 1;
            // The code expired while the streamer was still on it (signing up on TipGG takes a while): a new one
            // replaces it in the UI. The browser is not opened again, so a sign-up in progress there is not lost.
            let next = start_pairing(&http, &api, &device_name()).await.ok();
            let Some((next, code)) =
                next.and_then(|next| pairing_code(&next, &web).map(|code| (next, code)))
            else {
                break outcome;
            };
            if !show_code(&app, id, code) {
                return;
            }
            started = next;
        };
        finish_pairing(&app, id, outcome).await;
    });
    Ok(())
}

/// The code the UI shows for a started pairing, or `None` when TipGG's approval page is not the expected one.
fn pairing_code(started: &PairingStart, web: &Url) -> Option<PairingCode> {
    Some(PairingCode {
        user_code: started.user_code.chars().take(MAX_TEXT).collect(),
        verification_url: verification_url(&started.verification_url, web)?.to_string(),
        expires_at: started.expires_at.chars().take(MAX_TEXT).collect(),
    })
}

/// Whether a pairing that ended with `outcome` starts again by itself: only an expired one, [`MAX_RESTARTS`] times.
fn restarts_after(outcome: &Result<Secret, SignInFailure>, restarts: u32) -> bool {
    matches!(outcome, Err(SignInFailure::Expired)) && restarts < MAX_RESTARTS
}

/// Shows a restarted pairing's code, if pairing `id` is still the open one. False when it was cancelled or replaced.
fn show_code(app: &AppHandle, id: u64, code: PairingCode) -> bool {
    let auth = app.state::<TipggAuth>();
    let open = auth
        .core()
        .is_ok_and(|core| core.pairing.as_ref().is_some_and(|(open, _)| *open == id));
    if open {
        auth.update(app, |account| account.pairing = Some(code));
    }
    open
}

/// Cancels an open pairing. Nothing happens when none is open.
pub fn cancel_sign_in(app: &AppHandle) -> Result<(), ServiceError> {
    let auth = app.state::<TipggAuth>();
    if auth.core()?.pairing.take().is_some() {
        auth.update(app, |account| *account = TipggAccount::SIGNED_OUT);
    }
    Ok(())
}

async fn finish_pairing(app: &AppHandle, id: u64, outcome: Result<Secret, SignInFailure>) {
    let auth = app.state::<TipggAuth>();
    {
        let Ok(mut core) = auth.core() else { return };
        // Cancelled or replaced while the last poll was in flight.
        if !core.pairing.as_ref().is_some_and(|(open, _)| *open == id) {
            return;
        }
        core.pairing = None;
    }
    let token = match outcome {
        Ok(token) => token,
        Err(failure) => {
            return auth.update(app, |account| *account = TipggAccount::failed(failure));
        }
    };
    if keychain::set_secret(DEVICE_TOKEN, token.expose()).is_err() {
        return auth.update(app, |account| {
            *account = TipggAccount::failed(SignInFailure::Failed)
        });
    }
    if let Ok(mut core) = auth.core() {
        core.token = Some(token);
    }
    auth.update(app, |account| {
        *account = TipggAccount {
            status: AccountStatus::SignedIn,
            ..TipggAccount::SIGNED_OUT
        }
    });
    let _ = refresh(app).await;
    crate::services::live_chat::connect_after_sign_in(app).await;
}

/// Re-reads `/api/streamgg/me`: the profile for the header and the linked platforms. A 401 signs out with
/// `revoked`; an unreachable TipGG keeps the session and marks it offline.
pub async fn refresh(app: &AppHandle) -> Result<(), AuthError> {
    let auth = app.state::<TipggAuth>();
    let token = device_token(app)?;
    let api = tipgg_config::api_url().ok_or(AuthError::Internal("TipGG API URL is invalid"))?;
    match fetch_me(&auth.http, &api, &token).await {
        Ok(me) => {
            auth.update(app, |account| {
                if account.status == AccountStatus::SignedIn {
                    account.handle = Some(me.profile.username.chars().take(MAX_TEXT).collect());
                    account.display_name =
                        Some(me.profile.display_name.chars().take(MAX_TEXT).collect());
                    account.page_url = me.profile.page_url.as_deref().and_then(web_page);
                    account.page_published = me.profile.page_published;
                    account.offline = false;
                }
            });
            platforms::apply(app, Some(&me.connections)).await;
            Ok(())
        }
        Err(AuthError::Revoked) => {
            revoked(app, &token);
            Err(AuthError::Revoked)
        }
        Err(error) => {
            auth.update(app, |account| {
                if account.status == AccountStatus::SignedIn {
                    account.offline = true;
                }
            });
            Err(error)
        }
    }
}

/// TipGG refused `rejected`: forget it and sign out with `revoked`. A token that already changed stays.
pub fn revoked(app: &AppHandle, rejected: &Secret) {
    let auth = app.state::<TipggAuth>();
    {
        let Ok(mut core) = auth.core() else { return };
        if core.token.as_ref() != Some(rejected) {
            return;
        }
        core.token = None;
    }
    let _ = keychain::delete_secret(DEVICE_TOKEN);
    let _ = keychain::delete_secret(CHAT_CONNECTOR);
    auth.update(app, |account| {
        *account = TipggAccount::failed(SignInFailure::Revoked)
    });
    platforms::signed_out(app);
}

/// Signs out: the token leaves this machine first, then TipGG is told to revoke it (best effort).
pub async fn sign_out(app: &AppHandle) -> Result<(), ServiceError> {
    let auth = app.state::<TipggAuth>();
    let token = {
        let mut core = auth.core()?;
        core.pairing = None;
        core.token.take()
    };
    keychain::delete_secret(DEVICE_TOKEN)?;
    // The chat token belongs to this profile; best effort, as the next sign-in replaces it anyway.
    let _ = keychain::delete_secret(CHAT_CONNECTOR);
    auth.update(app, |account| *account = TipggAccount::SIGNED_OUT);
    platforms::signed_out(app);
    if let (Some(token), Some(api)) = (token, tipgg_config::api_url())
        && let Ok(url) = api_url_for(&api, "/api/streamgg/me")
    {
        let _ = auth
            .http
            .delete(url)
            .header(TOKEN_HEADER, token.expose())
            .timeout(SIGN_OUT_TIMEOUT)
            .send()
            .await;
    }
    Ok(())
}

/// Sends one API call for the UI. Only `/api/streamgg/*` routes accept the device token; everything else
/// needs a TipGG web session, which a paired app never has, so it is refused before any network call.
pub async fn request(
    app: &AppHandle,
    request: TipggRequest,
) -> Result<TipggResponse, ServiceError> {
    let base =
        tipgg_config::api_url().ok_or(ServiceError::internal("TipGG API URL is invalid".into()))?;
    let call = prepare(&app.state::<TipggAuth>().http, &base, &request)?;
    let token = device_token(app)?;
    let response = call
        .header(TOKEN_HEADER, token.expose())
        .send()
        .await
        .map_err(|_| AuthError::Unreachable)?;
    let response = read_response(response).await?;
    if response.status == 401 && is_unauthenticated(response.body.as_bytes()) {
        revoked(app, &token);
        return Err(ServiceError::TipggSignedOut);
    }
    Ok(response)
}

/// Which UI paths the proxy forwards with the device token.
#[derive(Debug, PartialEq, Eq)]
enum Route {
    Device,
    /// Rust owns these: pairing carries the secret device code, sign-out must update the account state,
    /// and platform access tokens and chat connector tokens must never reach the WebView.
    ShellOnly,
    /// Needs a TipGG web session.
    NeedsWebSession,
}

fn route(method: &str, path: &str) -> Route {
    let route = path.split(['?', '#']).next().unwrap_or_default();
    // Checked after decoding, ignoring case and empty segments, so `%63onnections` or `//` cannot hide a route.
    let decoded = String::from_utf8_lossy(&percent_decode(route)).to_ascii_lowercase();
    let segments: Vec<&str> = decoded.split('/').filter(|s| !s.is_empty()).collect();
    match segments.as_slice() {
        ["api", "streamgg", "pairings" | "connections", ..]
        | ["api", "streamgg", "widgets", _, "chat-connector-token", ..] => Route::ShellOnly,
        ["api", "streamgg", "me", ..] if method == "DELETE" => Route::ShellOnly,
        _ if route
            .strip_prefix("/api/streamgg/")
            .is_some_and(|rest| !rest.is_empty()) =>
        {
            Route::Device
        }
        _ => Route::NeedsWebSession,
    }
}

fn percent_decode(raw: &str) -> Vec<u8> {
    let hex = |b: Option<&u8>| b.and_then(|b| char::from(*b).to_digit(16));
    let bytes = raw.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(bytes.len()), 0);
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let (Some(high), Some(low)) = (hex(bytes.get(i + 1)), hex(bytes.get(i + 2)))
        {
            out.push((high * 16 + low) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

/// Validates a UI request and builds it without the token. Only `Accept` and `Content-Type` are set.
fn prepare(
    http: &reqwest::Client,
    base: &Url,
    request: &TipggRequest,
) -> Result<reqwest::RequestBuilder, ServiceError> {
    use reqwest::Method;
    use reqwest::header::{ACCEPT, CONTENT_TYPE};

    let method = match request.method.as_str() {
        "GET" => Method::GET,
        "POST" => Method::POST,
        "PUT" => Method::PUT,
        "PATCH" => Method::PATCH,
        "DELETE" => Method::DELETE,
        _ => {
            return Err(ServiceError::invalid(
                "TipGG request method is not allowed".into(),
            ));
        }
    };
    let url = api_url_for(base, &request.path)?;
    match route(&request.method, &request.path) {
        Route::Device => {}
        Route::ShellOnly => {
            return Err(ServiceError::invalid(
                "this TipGG route is handled by the shell".into(),
            ));
        }
        Route::NeedsWebSession => return Err(ServiceError::TipggFeatureUnavailable),
    }
    let call = http.request(method, url).header(ACCEPT, "application/json");
    let Some(body) = &request.body else {
        return Ok(call);
    };
    if body.len() > MAX_REQUEST_BODY {
        return Err(ServiceError::invalid(
            "TipGG request body is too large".into(),
        ));
    }
    serde_json::from_str::<serde::de::IgnoredAny>(body)
        .map_err(|_| ServiceError::invalid("TipGG request body is not JSON".into()))?;
    Ok(call
        .header(CONTENT_TYPE, "application/json")
        .body(body.clone()))
}

/// The absolute URL for a root-relative API path, refusing anything that could leave the API origin.
fn api_url_for(base: &Url, path: &str) -> Result<Url, ServiceError> {
    let invalid = || ServiceError::invalid("not a TipGG API path".into());
    let route = path.split(['?', '#']).next().unwrap_or_default();
    // `..` could climb out of a base path prefix; `%2e` is decoded as a dot by URL parsers.
    let dot_segment = route.split('/').any(|segment| {
        matches!(
            segment.to_ascii_lowercase().replace("%2e", ".").as_str(),
            "." | ".."
        )
    });
    if !path.starts_with('/')
        || path.starts_with("//")
        || path.len() > MAX_PATH
        || path.contains('\\')
        || path.chars().any(char::is_control)
        || dot_segment
    {
        return Err(invalid());
    }
    // Appended rather than joined, so a base with a path prefix keeps it.
    let url = Url::parse(&format!("{}{path}", base.as_str().trim_end_matches('/')))
        .map_err(|_| invalid())?;
    if url.origin() != base.origin() {
        return Err(invalid());
    }
    Ok(url)
}

/// Reads at most `MAX_RESPONSE_BODY` bytes. Errors never carry the URL or the token.
async fn read_response(mut response: reqwest::Response) -> Result<TipggResponse, ServiceError> {
    let too_large = || ServiceError::tipgg("TipGG response is too large".into());
    if response
        .content_length()
        .is_some_and(|length| length > MAX_RESPONSE_BODY as u64)
    {
        return Err(too_large());
    }
    let status = response.status().as_u16();
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| AuthError::Unreachable)? {
        if body.len() + chunk.len() > MAX_RESPONSE_BODY {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(TipggResponse {
        status,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

/// TipGG's error code, from `{ "error": { "code" } }`.
fn error_code(body: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct Envelope {
        error: Code,
    }
    #[derive(Deserialize)]
    struct Code {
        code: String,
    }
    serde_json::from_slice::<Envelope>(body)
        .ok()
        .map(|e| e.error.code)
}

/// Only TipGG's own `UNAUTHENTICATED` answer means the token is dead. A 401 from a gateway or a captive
/// portal must not delete a token that still works.
fn is_unauthenticated(body: &[u8]) -> bool {
    error_code(body).as_deref() == Some("UNAUTHENTICATED")
}

/// The configured API and web origins.
fn endpoints() -> Result<(Url, Url), ServiceError> {
    let api =
        tipgg_config::api_url().ok_or(ServiceError::internal("TipGG API URL is invalid".into()))?;
    let web =
        tipgg_config::web_url().ok_or(ServiceError::internal("TipGG web URL is invalid".into()))?;
    Ok((api, web))
}

/// TipGG's approval page, accepted only on the configured web origin and at the pairing path, so a
/// tampered or misrouted answer cannot send the browser elsewhere.
fn verification_url(raw: &str, web: &Url) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    let ok = matches!(url.scheme(), "https" | "http")
        && url.origin() == web.origin()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && url.path().ends_with("/dashboard/streamgg/link");
    ok.then_some(url)
}

/// The computer's name for TipGG's device list, from the OS, without a new dependency.
fn device_name() -> String {
    #[cfg(windows)]
    let name = std::env::var("COMPUTERNAME").ok();
    #[cfg(target_os = "macos")]
    let name = command_output("scutil", &["--get", "ComputerName"]);
    #[cfg(not(any(windows, target_os = "macos")))]
    let name = command_output("hostname", &[]);
    clean_device_name(name.as_deref())
}

#[cfg(not(windows))]
fn command_output(program: &str, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new(program)
        .args(args)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

fn clean_device_name(raw: Option<&str>) -> String {
    let name: String = raw
        .unwrap_or_default()
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_DEVICE_NAME)
        .collect();
    if name.is_empty() {
        "StreamGG".into()
    } else {
        name
    }
}

// ---------------------------------------------------------------------------------------------
// TipGG calls, free of app state so tests and the live check can drive them.

/// A started pairing. No `Debug`: `device_code` is secret.
pub(crate) struct PairingStart {
    pub(crate) device_code: Secret,
    pub(crate) user_code: String,
    pub(crate) verification_url: String,
    pub(crate) expires_at: String,
    pub(crate) interval: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StartError {
    RateLimited,
    Failed,
}

pub(crate) async fn start_pairing(
    http: &reqwest::Client,
    api: &Url,
    device_name: &str,
) -> Result<PairingStart, StartError> {
    let url = api_url_for(api, "/api/streamgg/pairings").map_err(|_| StartError::Failed)?;
    let response = http
        .post(url)
        .json(&serde_json::json!({ "deviceName": device_name }))
        .send()
        .await
        .map_err(|_| StartError::Failed)?;
    let status = response.status().as_u16();
    let body = response.bytes().await.map_err(|_| StartError::Failed)?;
    match status {
        200..300 => parse_pairing(&body).ok_or(StartError::Failed),
        429 => Err(StartError::RateLimited),
        _ => Err(StartError::Failed),
    }
}

fn parse_pairing(body: &[u8]) -> Option<PairingStart> {
    // No `Debug`: `device_code` is secret.
    #[derive(Deserialize)]
    struct Envelope {
        data: Pairing,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Pairing {
        device_code: String,
        user_code: String,
        verification_url: String,
        expires_at: String,
        interval: u64,
    }
    let p = serde_json::from_slice::<Envelope>(body).ok()?.data;
    if p.device_code.is_empty() || p.user_code.is_empty() {
        return None;
    }
    Some(PairingStart {
        device_code: Secret(p.device_code),
        user_code: p.user_code,
        verification_url: p.verification_url,
        expires_at: p.expires_at,
        interval: p.interval,
    })
}

/// One poll's meaning.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Poll {
    Pending,
    Approved(Secret),
    /// Unknown, expired or already collected: start again.
    Expired,
    /// 429: wait longer between polls.
    SlowDown,
    /// A network error or a 5xx: try again at the next tick.
    Retry,
    Failed,
}

pub(crate) fn poll_step(status: u16, body: &[u8]) -> Poll {
    // No `Debug`: `token` is secret.
    #[derive(Deserialize)]
    struct Envelope {
        data: Status,
    }
    #[derive(Deserialize)]
    struct Status {
        status: String,
        token: Option<String>,
    }
    match status {
        200..300 => match serde_json::from_slice::<Envelope>(body).map(|e| e.data) {
            Ok(Status { status, .. }) if status == "pending" => Poll::Pending,
            Ok(Status {
                status,
                token: Some(token),
            }) if status == "approved" && !token.is_empty() => Poll::Approved(Secret(token)),
            _ => Poll::Failed,
        },
        404 => Poll::Expired,
        429 => Poll::SlowDown,
        500..600 => Poll::Retry,
        _ => Poll::Failed,
    }
}

pub(crate) async fn poll_once(http: &reqwest::Client, api: &Url, device_code: &Secret) -> Poll {
    let Ok(url) = api_url_for(api, "/api/streamgg/pairings/token") else {
        return Poll::Failed;
    };
    let sent = http
        .post(url)
        .json(&serde_json::json!({ "deviceCode": device_code.expose() }))
        .send()
        .await;
    let Ok(response) = sent else {
        return Poll::Retry;
    };
    let status = response.status().as_u16();
    match response.bytes().await {
        Ok(body) => poll_step(status, &body),
        Err(_) => Poll::Retry,
    }
}

/// TipGG's interval, kept within 1 s and [`MAX_POLL_INTERVAL`].
pub(crate) fn poll_interval(seconds: u64) -> Duration {
    Duration::from_secs(seconds).clamp(Duration::from_secs(1), MAX_POLL_INTERVAL)
}

/// The interval after `poll`: longer after a 429, unchanged otherwise.
pub(crate) fn next_interval(interval: Duration, poll: &Poll) -> Duration {
    match poll {
        Poll::SlowDown => (interval + SLOW_DOWN).min(MAX_POLL_INTERVAL),
        _ => interval,
    }
}

/// Polls every `interval` until TipGG approves, the pairing ends, or [`PAIRING_CAP`] passes.
pub(crate) async fn poll_until_done(
    http: &reqwest::Client,
    api: &Url,
    device_code: &Secret,
    mut interval: Duration,
) -> Result<Secret, SignInFailure> {
    let deadline = Instant::now() + PAIRING_CAP;
    loop {
        tokio::time::sleep(interval).await;
        if Instant::now() > deadline {
            return Err(SignInFailure::Expired);
        }
        let poll = poll_once(http, api, device_code).await;
        interval = next_interval(interval, &poll);
        match poll {
            Poll::Approved(token) => return Ok(token),
            Poll::Expired => return Err(SignInFailure::Expired),
            Poll::Failed => return Err(SignInFailure::Failed),
            Poll::Pending | Poll::SlowDown | Poll::Retry => {}
        }
    }
}

/// `GET /api/streamgg/me`.
#[derive(Debug, Deserialize)]
pub(crate) struct Me {
    pub(crate) profile: Profile,
    pub(crate) connections: Vec<Connection>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Profile {
    pub(crate) username: String,
    pub(crate) display_name: String,
    // Defaults: a TipGG without the Creator Page fields still signs in.
    #[serde(default)]
    pub(crate) page_published: bool,
    #[serde(default)]
    pub(crate) page_url: Option<String>,
}

/// A page address from TipGG, kept only when it is a plain http(s) URL of sane length: the UI shows and copies it.
fn web_page(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    (url.len() <= 2048
        && matches!(parsed.scheme(), "https" | "http")
        && parsed.host_str().is_some())
    .then(|| parsed.into())
}

/// One TipGG platform connection. `platform` stays text, so a platform TipGG adds later does not break
/// the whole answer.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct Connection {
    pub(crate) platform: String,
    pub(crate) available: bool,
    pub(crate) account: Option<LinkedAccount>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LinkedAccount {
    pub(crate) account_id: String,
    pub(crate) account_name: String,
}

pub(crate) fn parse_me(body: &[u8]) -> Option<Me> {
    #[derive(Deserialize)]
    struct Envelope {
        data: Me,
    }
    serde_json::from_slice::<Envelope>(body)
        .ok()
        .map(|e| e.data)
}

pub(crate) async fn fetch_me(
    http: &reqwest::Client,
    api: &Url,
    token: &Secret,
) -> Result<Me, AuthError> {
    let url = api_url_for(api, "/api/streamgg/me")
        .map_err(|_| AuthError::Internal("TipGG API URL is invalid"))?;
    let response = http
        .get(url)
        .header(TOKEN_HEADER, token.expose())
        .send()
        .await
        .map_err(|_| AuthError::Unreachable)?;
    let status = response.status().as_u16();
    let body = response.bytes().await.map_err(|_| AuthError::Unreachable)?;
    match status {
        200..300 => parse_me(&body).ok_or(AuthError::Unreachable),
        401 if is_unauthenticated(&body) => Err(AuthError::Revoked),
        _ => Err(AuthError::Unreachable),
    }
}

/// Why TipGG lent no platform access token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AccessError {
    /// 404: the platform is not linked on TipGG.
    NotLinked,
    /// 409: the platform refused the stored grant; link it again on TipGG.
    Relink,
    /// 503: the platform did not answer, or TipGG has no app for it.
    PlatformUnavailable,
    /// 401: the device token no longer works.
    Revoked,
    Unreachable,
}

pub(crate) fn access_error(status: u16, body: &[u8]) -> AccessError {
    match status {
        404 => AccessError::NotLinked,
        409 => AccessError::Relink,
        503 => AccessError::PlatformUnavailable,
        401 if is_unauthenticated(body) => AccessError::Revoked,
        _ => AccessError::Unreachable,
    }
}

/// `POST /api/streamgg/connections/{platform}/access-token`: a short-lived platform token, kept in memory
/// only by the caller.
pub(crate) async fn platform_access_token(
    http: &reqwest::Client,
    api: &Url,
    token: &Secret,
    platform: &str,
) -> Result<Secret, AccessError> {
    platform_access(http, api, token, platform)
        .await
        .map(|access| access.access_token)
}

/// A lent platform token with the linked account and TipGG's app ID on the platform. `Debug` hides the token.
#[derive(Debug)]
pub(crate) struct PlatformAccess {
    pub(crate) access_token: Secret,
    pub(crate) account_id: String,
    /// Twitch wants it as `Client-Id` beside the token.
    pub(crate) client_id: String,
}

pub(crate) async fn platform_access(
    http: &reqwest::Client,
    api: &Url,
    token: &Secret,
    platform: &str,
) -> Result<PlatformAccess, AccessError> {
    let url = api_url_for(
        api,
        &format!("/api/streamgg/connections/{platform}/access-token"),
    )
    .map_err(|_| AccessError::Unreachable)?;
    let response = http
        .post(url)
        .header(TOKEN_HEADER, token.expose())
        .send()
        .await
        .map_err(|_| AccessError::Unreachable)?;
    let status = response.status().as_u16();
    let body = response
        .bytes()
        .await
        .map_err(|_| AccessError::Unreachable)?;
    if !(200..300).contains(&status) {
        return Err(access_error(status, &body));
    }
    parse_access(&body).ok_or(AccessError::Unreachable)
}

fn parse_access(body: &[u8]) -> Option<PlatformAccess> {
    // No `Debug`: the field is a token.
    #[derive(Deserialize)]
    struct Envelope {
        data: Access,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Access {
        access_token: String,
        #[serde(default)]
        account_id: String,
        #[serde(default)]
        client_id: String,
    }
    // Both end up in platform URLs and request bodies; an ID that is not plain is dropped, not escaped.
    let plain = |raw: String| {
        let ok = raw.len() <= MAX_TEXT
            && raw
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
        if ok { raw } else { String::new() }
    };
    let access = serde_json::from_slice::<Envelope>(body).ok()?.data;
    (!access.access_token.is_empty()).then(|| PlatformAccess {
        access_token: Secret(access.access_token),
        account_id: plain(access.account_id),
        client_id: plain(access.client_id),
    })
}

/// Keychain entry for the Live Chat widget's chat connector: `"<widgetId> <token>"`.
pub(crate) const CHAT_CONNECTOR: &str = "tipgg.chat_connector";

/// `POST /api/streamgg/widgets/{widgetId}/chat-connector-token`: a new `/connector` token for the profile's Live
/// Chat widget, returned once. TipGG revokes the widget's previous token in the same step, so call it only when
/// this app has no working token.
pub(crate) async fn chat_connector_token(
    app: &AppHandle,
    widget_id: &str,
) -> Result<Secret, ServiceError> {
    #[derive(Deserialize)]
    struct Envelope {
        data: Issued,
    }
    #[derive(Deserialize)]
    struct Issued {
        token: String,
    }
    let api =
        tipgg_config::api_url().ok_or(ServiceError::internal("TipGG API URL is invalid".into()))?;
    let url = api_url_for(
        &api,
        &format!("/api/streamgg/widgets/{widget_id}/chat-connector-token"),
    )?;
    let token = device_token(app)?;
    let response = app
        .state::<TipggAuth>()
        .http
        .post(url)
        .header(TOKEN_HEADER, token.expose())
        .send()
        .await
        .map_err(|_| AuthError::Unreachable)?;
    let response = read_response(response).await?;
    let body = response.body.as_bytes();
    match response.status {
        200..=299 => serde_json::from_slice::<Envelope>(body)
            .ok()
            .map(|e| e.data.token)
            .filter(|t| !t.is_empty() && t.len() <= 200 && t.bytes().all(|b| b.is_ascii_graphic()))
            .map(Secret)
            .ok_or_else(|| ServiceError::tipgg("TipGG sent no usable chat token".into())),
        401 if is_unauthenticated(body) => {
            revoked(app, &token);
            Err(ServiceError::TipggSignedOut)
        }
        404 => Err(ServiceError::invalid(
            "not a Live Chat widget of this TipGG profile".into(),
        )),
        _ => Err(ServiceError::tipgg(format!(
            "TipGG could not issue a chat token (HTTP {})",
            response.status
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://api.tipgg.co").unwrap()
    }

    fn call(
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> Result<reqwest::Request, ServiceError> {
        let request = TipggRequest {
            method: method.into(),
            path: path.into(),
            body: body.map(Into::into),
        };
        Ok(prepare(&reqwest::Client::new(), &base(), &request)?
            .build()
            .unwrap())
    }

    #[test]
    fn poll_answers_map_to_pending_approved_expired_and_slow_down() {
        assert_eq!(
            poll_step(200, br#"{"data":{"status":"pending","token":null}}"#),
            Poll::Pending
        );
        assert_eq!(
            poll_step(200, br#"{"data":{"status":"approved","token":"dev_tok"}}"#),
            Poll::Approved(Secret("dev_tok".into()))
        );
        // Approved without a token, an unknown status or a broken body is not something to keep polling.
        assert_eq!(
            poll_step(200, br#"{"data":{"status":"approved","token":null}}"#),
            Poll::Failed
        );
        assert_eq!(
            poll_step(200, br#"{"data":{"status":"denied","token":null}}"#),
            Poll::Failed
        );
        assert_eq!(poll_step(200, b"<html>"), Poll::Failed);
        assert_eq!(
            poll_step(404, br#"{"error":{"code":"NOT_FOUND"}}"#),
            Poll::Expired
        );
        assert_eq!(poll_step(429, b""), Poll::SlowDown);
        assert_eq!(poll_step(502, b"Bad Gateway"), Poll::Retry);
        assert_eq!(poll_step(400, b""), Poll::Failed);
    }

    #[test]
    fn only_an_expired_pairing_restarts_and_only_three_times() {
        let expired = Err(SignInFailure::Expired);
        assert!((0..MAX_RESTARTS).all(|restarts| restarts_after(&expired, restarts)));
        assert!(!restarts_after(&expired, MAX_RESTARTS));
        assert_eq!(MAX_RESTARTS, 3);
        assert!(!restarts_after(&Err(SignInFailure::Failed), 0));
        assert!(!restarts_after(&Ok(Secret("token".into())), 0));
        // A restarted pairing's code is cut like the first one, and a foreign approval page ends the restarts.
        let web = Url::parse("https://tipgg.co").unwrap();
        let started = |page: &str| PairingStart {
            device_code: Secret("dev".into()),
            user_code: "A".repeat(MAX_TEXT + 5),
            verification_url: page.into(),
            expires_at: "2030-01-01T12:00:00Z".into(),
            interval: 5,
        };
        let code = pairing_code(
            &started("https://tipgg.co/dashboard/streamgg/link?code=AAAA"),
            &web,
        )
        .unwrap();
        assert_eq!(code.user_code.len(), MAX_TEXT);
        assert!(pairing_code(&started("https://evil.example/pair"), &web).is_none());
    }

    #[test]
    fn poll_interval_is_clamped_and_grows_after_429() {
        assert_eq!(poll_interval(0), Duration::from_secs(1));
        assert_eq!(poll_interval(5), Duration::from_secs(5));
        assert_eq!(poll_interval(3600), MAX_POLL_INTERVAL);
        let five = Duration::from_secs(5);
        assert_eq!(
            next_interval(five, &Poll::SlowDown),
            Duration::from_secs(10)
        );
        assert_eq!(next_interval(five, &Poll::Pending), five);
        assert_eq!(next_interval(five, &Poll::Retry), five);
        assert_eq!(
            next_interval(MAX_POLL_INTERVAL, &Poll::SlowDown),
            MAX_POLL_INTERVAL
        );
    }

    #[test]
    fn pairing_answer_is_parsed_and_its_device_code_stays_secret() {
        let body = br#"{"data":{"deviceCode":"secret-device-code","userCode":"M9YX-L2MA","verificationUrl":"http://localhost:3000/dashboard/streamgg/link?code=M9YX-L2MA","expiresAt":"2026-12-02T07:14:26.507478Z","interval":5}}"#;
        let pairing = parse_pairing(body).unwrap();
        assert_eq!(pairing.user_code, "M9YX-L2MA");
        assert_eq!(pairing.interval, 5);
        assert_eq!(pairing.expires_at, "2026-12-02T07:14:26.507478Z");
        assert!(!format!("{:?}", pairing.device_code).contains("secret-device-code"));
        assert!(parse_pairing(br#"{"data":{}}"#).is_none());
        assert!(
            parse_pairing(br#"{"data":{"deviceCode":"","userCode":"A","verificationUrl":"","expiresAt":"","interval":5}}"#)
                .is_none()
        );
    }

    #[test]
    fn verification_url_must_be_tipggs_approval_page() {
        let web = Url::parse("https://tipgg.co").unwrap();
        assert!(
            verification_url("https://tipgg.co/dashboard/streamgg/link?code=AB-CD", &web).is_some()
        );
        // A locale prefix is still TipGG's page.
        assert!(
            verification_url("https://tipgg.co/en/dashboard/streamgg/link?code=A", &web).is_some()
        );
        for raw in [
            "https://evil.example/dashboard/streamgg/link?code=A",
            "http://tipgg.co/dashboard/streamgg/link?code=A",
            "https://tipgg.co.evil.example/dashboard/streamgg/link",
            "https://user@tipgg.co/dashboard/streamgg/link",
            "https://tipgg.co/dashboard/other",
            "https://tipgg.co/dashboard/streamgg/link#x",
            "javascript:alert(1)",
            "file:///dashboard/streamgg/link",
            "not a url",
        ] {
            assert!(verification_url(raw, &web).is_none(), "{raw}");
        }
        let local = Url::parse("http://localhost:3000").unwrap();
        assert!(
            verification_url(
                "http://localhost:3000/dashboard/streamgg/link?code=M9YX-L2MA",
                &local
            )
            .is_some()
        );
        assert!(
            verification_url("http://localhost:8080/dashboard/streamgg/link", &local).is_none()
        );
    }

    #[test]
    fn me_carries_the_creator_page_and_only_a_web_address_is_kept() {
        let body = br#"{"data":{
            "device":{"id":"dev_1","name":"Studio PC","createdAt":"2026-12-01T00:00:00Z","lastUsedAt":null},
            "profile":{"id":"sp_1","username":"raka","displayName":"Raka","pagePublished":true,"pageUrl":"https://tipgg.co/raka"},
            "connections":[]}}"#;
        let me = parse_me(body).unwrap();
        assert!(me.profile.page_published);
        assert_eq!(
            me.profile.page_url.as_deref().and_then(web_page).as_deref(),
            Some("https://tipgg.co/raka")
        );
        for raw in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "not a url",
            "data:text/html,x",
        ] {
            assert_eq!(web_page(raw), None, "{raw}");
        }
    }

    #[test]
    fn me_is_parsed_with_connections_and_unknown_platforms_kept_as_text() {
        let body = br#"{"data":{
            "device":{"id":"dev_1","name":"Studio PC","createdAt":"2026-12-01T00:00:00Z","lastUsedAt":null},
            "profile":{"id":"sp_1","username":"raka","displayName":"Raka Plays"},
            "connections":[
                {"platform":"youtube","available":true,"account":{"accountId":"UC1","accountName":"Raka","connectedAt":"2026-12-01T00:00:00Z","refreshExpiresAt":null}},
                {"platform":"tiktok","available":false,"account":null},
                {"platform":"twitch","available":true,"account":null}
            ]}}"#;
        let me = parse_me(body).unwrap();
        assert_eq!(me.profile.username, "raka");
        assert_eq!(me.profile.display_name, "Raka Plays");
        // An older TipGG without the Creator Page fields.
        assert!(!me.profile.page_published);
        assert_eq!(me.profile.page_url, None);
        assert_eq!(me.connections.len(), 3);
        assert_eq!(
            me.connections[0].account.as_ref().unwrap().account_name,
            "Raka"
        );
        assert!(!me.connections[1].available);
        assert_eq!(me.connections[2].platform, "twitch");
        assert!(parse_me(br#"{"data":{"profile":{}}}"#).is_none());
    }

    #[test]
    fn only_tipggs_unauthenticated_answer_counts_as_revoked() {
        let unauthenticated =
            br#"{"error":{"code":"UNAUTHENTICATED","message":"x","requestId":"r"}}"#;
        assert!(is_unauthenticated(unauthenticated));
        assert!(!is_unauthenticated(b"<html>401</html>"));
        assert!(!is_unauthenticated(br#"{"error":{"code":"FORBIDDEN"}}"#));
        assert_eq!(access_error(401, unauthenticated), AccessError::Revoked);
        assert_eq!(access_error(401, b""), AccessError::Unreachable);
        assert_eq!(access_error(404, b""), AccessError::NotLinked);
        assert_eq!(access_error(409, b""), AccessError::Relink);
        assert_eq!(access_error(503, b""), AccessError::PlatformUnavailable);
        assert_eq!(access_error(500, b""), AccessError::Unreachable);
    }

    #[test]
    fn device_routes_get_the_token_others_are_refused_with_a_typed_error() {
        assert_eq!(route("GET", "/api/streamgg/me"), Route::Device);
        assert_eq!(route("GET", "/api/streamgg/widgets?x=1"), Route::Device);
        for (method, path) in [
            ("DELETE", "/api/streamgg/me"),
            ("POST", "/api/streamgg/pairings"),
            ("POST", "/api/streamgg/pairings/token"),
            ("POST", "/api/streamgg/connections/youtube/access-token"),
            (
                "POST",
                "/api/streamgg/widgets/wgt_01JD7Z5Q8K0000000000000000/chat-connector-token",
            ),
            // Encodings, case and empty segments cannot hide a credential route.
            ("POST", "/api/streamgg/%63onnections/twitch/access-token"),
            ("POST", "/api/streamgg/widgets/w/chat-connector-token%2F"),
            ("POST", "/api/streamgg/widgets/w/Chat-Connector-Token"),
            ("POST", "/api/streamgg//pairings"),
            ("POST", "/api/streamgg/widgets//w/chat-connector-token?x=1"),
            ("POST", "/api/streamgg/widgets/w%2Fchat-connector-token"),
        ] {
            assert_eq!(route(method, path), Route::ShellOnly, "{method} {path}");
        }
        assert_eq!(route("GET", "/api/streamgg/widgets"), Route::Device);
        for path in [
            "/api/streamer/widgets",
            "/api/account/streamer-profile",
            "/api/streamgg",
            "/api/streamggx/me",
            "/healthz",
        ] {
            assert_eq!(route("GET", path), Route::NeedsWebSession, "{path}");
        }

        assert!(matches!(
            call("GET", "/api/streamer/widgets", None),
            Err(ServiceError::TipggFeatureUnavailable)
        ));
        assert!(matches!(
            call(
                "POST",
                "/api/streamgg/connections/youtube/access-token",
                None
            ),
            Err(ServiceError::Invalid { .. })
        ));
        assert!(call("GET", "/api/streamgg/me", None).is_ok());
    }

    #[test]
    fn api_paths_stay_on_the_api_origin() {
        let url = api_url_for(&base(), "/api/widgets?cursor=a%2Fb&kind=tip").unwrap();
        assert_eq!(
            url.as_str(),
            "https://api.tipgg.co/api/widgets?cursor=a%2Fb&kind=tip"
        );
        // `@` in the path is a path character, not userinfo.
        let url = api_url_for(&base(), "/@evil.example/x").unwrap();
        assert_eq!(url.host_str(), Some("api.tipgg.co"));
        assert_eq!(url.path(), "/@evil.example/x");

        for path in [
            "",
            "api/widgets",
            "//evil.example/x",
            "/\\evil.example",
            "/api\\..\\x",
            "https://evil.example/x",
            "/x/../..",
            "/x/%2E%2e/y",
            "/./x",
            "/x\ny",
            "/x\ty",
        ] {
            assert!(api_url_for(&base(), path).is_err(), "{path:?}");
        }
        assert!(api_url_for(&base(), &format!("/{}", "a".repeat(MAX_PATH))).is_err());
        // Climbing from a device route into a web-session route is refused before routing.
        assert!(call("GET", "/api/streamgg/../streamer/widgets", None).is_err());
    }

    #[test]
    fn a_base_path_prefix_is_kept() {
        let base = Url::parse("http://localhost:8080/tipgg/").unwrap();
        let url = api_url_for(&base, "/api/x").unwrap();
        assert_eq!(url.as_str(), "http://localhost:8080/tipgg/api/x");
        for path in ["/../x", "/api/../../x", "/%2e%2E/x", "/api/./x"] {
            assert!(api_url_for(&base, path).is_err(), "{path:?}");
        }
    }

    #[test]
    fn only_the_generated_clients_verbs_are_allowed() {
        for method in ["GET", "POST", "PUT", "PATCH"] {
            assert_eq!(
                call(method, "/api/streamgg/me", None)
                    .unwrap()
                    .method()
                    .as_str(),
                method
            );
        }
        for method in ["get", "HEAD", "OPTIONS", "TRACE", "CONNECT", "", "GET "] {
            assert!(
                call(method, "/api/streamgg/me", None).is_err(),
                "{method:?}"
            );
        }
    }

    #[test]
    fn only_accept_and_content_type_are_set_before_the_token() {
        let request = call("POST", "/api/streamgg/x", Some(r#"{"a":1}"#)).unwrap();
        let mut names: Vec<_> = request.headers().keys().map(|name| name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["accept", "content-type"]);
        let request = call("GET", "/api/streamgg/x", None).unwrap();
        let names: Vec<_> = request.headers().keys().map(|name| name.as_str()).collect();
        assert_eq!(names, ["accept"]);
        assert!(request.body().is_none());
    }

    #[test]
    fn request_bodies_must_be_json_and_small() {
        assert!(call("POST", "/api/streamgg/x", Some("not json")).is_err());
        assert!(call("POST", "/api/streamgg/x", Some("")).is_err());
        let big = format!(r#"{{"a":"{}"}}"#, "x".repeat(MAX_REQUEST_BODY));
        assert!(call("POST", "/api/streamgg/x", Some(&big)).is_err());
        let fits = format!(r#""{}""#, "x".repeat(MAX_REQUEST_BODY - 2));
        assert!(call("POST", "/api/streamgg/x", Some(&fits)).is_ok());
    }

    #[test]
    fn device_names_are_cleaned_and_never_empty() {
        assert_eq!(clean_device_name(Some("  Raka's Mac\n")), "Raka's Mac");
        assert_eq!(clean_device_name(Some("")), "StreamGG");
        assert_eq!(clean_device_name(None), "StreamGG");
        assert_eq!(
            clean_device_name(Some(&"a".repeat(500))).len(),
            MAX_DEVICE_NAME
        );
        assert!(!device_name().is_empty());
    }

    #[test]
    fn secrets_never_show_in_debug_or_errors() {
        assert!(!format!("{:?}", Secret("hunter2".into())).contains("hunter2"));
        assert!(!format!("{:?}", Poll::Approved(Secret("hunter2".into()))).contains("hunter2"));
        let error: ServiceError = AuthError::Revoked.into();
        assert!(!format!("{error:?} {error}").contains("hunter2"));
        let account = TipggAccount {
            status: AccountStatus::Pairing,
            pairing: Some(PairingCode {
                user_code: "AB-CD".into(),
                verification_url: "https://tipgg.co/dashboard/streamgg/link?code=AB-CD".into(),
                expires_at: "2026-12-02T00:00:00Z".into(),
            }),
            ..TipggAccount::SIGNED_OUT
        };
        let json = serde_json::to_value(&account).unwrap();
        assert_eq!(json["status"], "pairing");
        assert_eq!(json["pairing"]["userCode"], "AB-CD");
        assert!(json.get("deviceCode").is_none() && json["pairing"].get("deviceCode").is_none());
    }

    #[test]
    fn lent_platform_tokens_carry_the_account_and_the_platform_app() {
        let body = br#"{"data":{"accessToken":"tw-x","expiresAt":"2026-12-02T11:00:00Z","scopes":"user:read:chat","accountId":"12826","clientId":"abc123"}}"#;
        let access = parse_access(body).unwrap();
        assert_eq!(access.access_token.expose(), "tw-x");
        assert_eq!(
            (access.account_id.as_str(), access.client_id.as_str()),
            ("12826", "abc123")
        );
        assert!(!format!("{access:?}").contains("tw-x"));
        // An ID that could change a URL or a request body is dropped rather than used.
        let odd =
            br#"{"data":{"accessToken":"t","accountId":"1&broadcaster_id=2","clientId":"a b"}}"#;
        let access = parse_access(odd).unwrap();
        assert_eq!(
            (access.account_id.as_str(), access.client_id.as_str()),
            ("", "")
        );
        assert!(parse_access(br#"{"data":{"accessToken":""}}"#).is_none());
    }

    /// Live check against a local TipGG (`make dev`): starts a real pairing, prints the user code and the
    /// approval link, and polls for up to two minutes. Approve it at the link while signed in as a streamer.
    /// `STREAMGG_LIVE_TIPGG=http://localhost:8080 cargo test -p streamgg live_pairing -- --ignored --nocapture`
    #[test]
    #[ignore = "needs a running TipGG"]
    fn live_pairing_against_local_tipgg() {
        let api = std::env::var("STREAMGG_LIVE_TIPGG").unwrap_or("http://localhost:8080".into());
        let api = Url::parse(&api).unwrap();
        let http = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .build()
            .unwrap();
        crate::services::handle::block_on(async {
            let pairing = start_pairing(&http, &api, &device_name())
                .await
                .expect("pairing starts");
            println!(
                "user code {} | approve at {} | expires {} | interval {}s",
                pairing.user_code, pairing.verification_url, pairing.expires_at, pairing.interval
            );
            let mut interval = poll_interval(pairing.interval);
            let deadline = Instant::now() + Duration::from_secs(120);
            while Instant::now() < deadline {
                tokio::time::sleep(interval).await;
                let poll = poll_once(&http, &api, &pairing.device_code).await;
                println!("poll: {poll:?}");
                interval = next_interval(interval, &poll);
                if let Poll::Approved(token) = poll {
                    let me = fetch_me(&http, &api, &token).await.expect("me");
                    println!(
                        "signed in as @{} with {:?}",
                        me.profile.username, me.connections
                    );
                    for platform in ["youtube", "tiktok"] {
                        let access = platform_access_token(&http, &api, &token, platform).await;
                        println!("{platform} access token: {:?}", access.map(|_| "<lent>"));
                    }
                    let _ = http
                        .delete(api_url_for(&api, "/api/streamgg/me").unwrap())
                        .header(TOKEN_HEADER, token.expose())
                        .send()
                        .await;
                    println!("signed out again");
                    return;
                }
                assert!(
                    matches!(poll, Poll::Pending | Poll::SlowDown | Poll::Retry),
                    "pairing ended: {poll:?}"
                );
            }
            println!("nobody approved within two minutes; the start and poll path works");
        });
    }
}
