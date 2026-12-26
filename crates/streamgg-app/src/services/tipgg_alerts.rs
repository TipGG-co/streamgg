//! Tip control: replays, skips and pauses the profile's alerts through TipGG, which passes each action to every
//! overlay of the profile (in StreamGG and in OBS). Buttons, hotkeys and control decks all come through [`run`].
//!
//! TipGG does not report whether alerts are paused, so [`AlertControls::paused`] is what this session knows: its own
//! actions and the web studio's, which arrive on the realtime connection.
// shortcut: an overlay page forgets a pause when it reloads, and the app when it restarts; read the state from TipGG once it keeps one

use std::sync::{Mutex, PoisonError};

use serde::Serialize;

use crate::services::AppHandle;
use crate::services::error::ServiceError;
use crate::services::tipgg_api::{self, ApiError};
use crate::services::tipgg_auth::{AccountStatus, TipggAuth};

/// TipGG's `StreamggAlertAction`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertAction {
    ReplayLast,
    Skip,
    Pause,
    Resume,
    SkipMedia,
}

/// Why the last action did nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertFailure {
    /// No published widget of the kind, or no alert to replay.
    NothingToDo,
    /// A TipGG without the endpoint.
    Unsupported,
    TooFast,
    Other,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AlertControls {
    pub paused: bool,
    /// An action is on its way; another one waits for its answer.
    pub pending: bool,
    pub failure: Option<AlertFailure>,
}

#[derive(Debug, Clone, Copy)]
pub struct AlertControlsChanged(pub AlertControls);

impl gpui::EventEmitter<AlertControlsChanged> for crate::services::ServiceEvents {}

/// Managed holder of the state.
#[derive(Default)]
pub struct TipggAlerts(Mutex<AlertControls>);

impl TipggAlerts {
    pub fn get(&self) -> AlertControls {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Changes the state and tells the UI, unless nothing changed.
fn update<T>(app: &AppHandle, change: impl FnOnce(&mut AlertControls) -> T) -> Option<T> {
    let state = app.try_state::<TipggAlerts>()?;
    let mut controls = state.0.lock().unwrap_or_else(PoisonError::into_inner);
    let before = *controls;
    let result = change(&mut controls);
    if *controls != before {
        // Sent under the lock, so the UI gets the changes in their order.
        app.emit(AlertControlsChanged(*controls));
    }
    Some(result)
}

/// Sends `action` in the background; the outcome arrives as [`AlertControlsChanged`].
pub fn run(app: &AppHandle, action: AlertAction) {
    let begun = update(app, |controls| {
        let idle = !controls.pending;
        if idle {
            controls.pending = true;
            controls.failure = None;
        }
        idle
    });
    if begun != Some(true) {
        return;
    }
    let app = app.clone();
    crate::services::handle::spawn(async move {
        let result = if signed_in(&app) {
            tipgg_api::control_alerts(&app, action).await
        } else {
            Err(ServiceError::TipggSignedOut.into())
        };
        if let Err(error) = &result {
            log::warn!("the alert action {action:?} failed: {error}");
        }
        // Signed out meanwhile: the pause was another account's.
        let signed_in = signed_in(&app);
        update(&app, |controls| {
            controls.pending = false;
            match result {
                Ok(()) if signed_in => match action {
                    AlertAction::Pause => controls.paused = true,
                    AlertAction::Resume => controls.paused = false,
                    _ => {}
                },
                Ok(()) => {}
                Err(error) => controls.failure = Some(failure(&error)),
            }
        });
    });
}

/// Pauses the alerts, or resumes them when they are paused.
pub fn toggle_paused(app: &AppHandle) {
    let paused = app
        .try_state::<TipggAlerts>()
        .is_some_and(|alerts| alerts.get().paused);
    run(
        app,
        if paused {
            AlertAction::Resume
        } else {
            AlertAction::Pause
        },
    );
}

/// TipGG relayed a pause or resume, from this app or the web studio.
pub fn relayed(app: &AppHandle, paused: bool) {
    update(app, |controls| controls.paused = paused);
}

/// Nobody is signed in: nothing of the last account stays.
pub fn signed_out(app: &AppHandle) {
    update(app, |controls| {
        controls.paused = false;
        controls.failure = None;
    });
}

pub fn signed_in(app: &AppHandle) -> bool {
    app.try_state::<TipggAuth>()
        .is_some_and(|auth| auth.account().status == AccountStatus::SignedIn)
}

fn failure(error: &ApiError) -> AlertFailure {
    match error {
        ApiError::Api { status: 409, .. } => AlertFailure::NothingToDo,
        ApiError::Api { status: 404, .. } => AlertFailure::Unsupported,
        ApiError::Api { status: 429, .. } => AlertFailure::TooFast,
        _ => AlertFailure::Other,
    }
}
