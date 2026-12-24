//! Engine status: the shell's mirror of whether the engine is up, published to the UI.
//!
//! This is the reference pattern for engine state. Rust holds the truth, a command returns the
//! current snapshot, and an event announces every change. The UI only mirrors it.

use std::sync::Mutex;

use crate::services::AppHandle;
use serde::{Deserialize, Serialize};

use crate::services::error::{MediaUnavailable, ServiceError};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EngineState {
    /// The engine is starting.
    #[default]
    Starting,
    /// The engine is running.
    Ready,
    /// No media backend: this build has none, or it did not start. Scenes, sources and the mixer
    /// can be edited, but nothing can be captured, streamed or recorded.
    Unavailable,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct EngineStatus {
    pub state: EngineState,
    /// Why the state is `Unavailable`; `None` in every other state.
    pub reason: Option<MediaUnavailable>,
    /// With `StartFailed`: what failed, in English, for the log and for support. The UI words
    /// the reason itself. Never a secret, and the home folder is written as `~`.
    pub detail: Option<String>,
}

/// Emitted whenever the engine status changes.
#[derive(Debug, Clone)]
pub struct EngineStatusChanged(pub EngineStatus);

impl gpui::EventEmitter<EngineStatusChanged> for crate::services::ServiceEvents {}

/// Managed holder of the current status.
#[derive(Default)]
pub struct EngineStatusStore(Mutex<EngineStatus>);

impl EngineStatusStore {
    pub fn get(&self) -> Result<EngineStatus, ServiceError> {
        self.0.lock().map(|status| status.clone()).map_err(poisoned)
    }

    fn set(&self, status: EngineStatus) -> Result<(), ServiceError> {
        *self.0.lock().map_err(poisoned)? = status;
        Ok(())
    }
}

fn poisoned<T>(_: std::sync::PoisonError<T>) -> ServiceError {
    ServiceError::internal("engine status lock poisoned".into())
}

/// Stores `status` and tells the UI about it.
pub fn publish(app: &AppHandle, status: EngineStatus) -> Result<(), ServiceError> {
    app.state::<EngineStatusStore>().set(status.clone())?;
    app.emit(EngineStatusChanged(status));
    Ok(())
}

/// How long a failure detail may be: it is a line for support, not a log.
const DETAIL_LIMIT: usize = 200;

/// The status for a media backend that runs or not. `failure` is why it did not start, when the
/// build has one; `home` is the user's home folder, which must not appear in the detail.
fn status(running: bool, failure: Option<&str>, home: Option<&str>) -> EngineStatus {
    if running {
        return EngineStatus {
            state: EngineState::Ready,
            ..EngineStatus::default()
        };
    }
    let reason = MediaUnavailable::in_this_build();
    let detail = failure.filter(|_| reason == MediaUnavailable::StartFailed);
    let detail = detail.map(|failure| {
        // The home folder carries the user's name.
        let shown = match home.filter(|home| !home.is_empty()) {
            Some(home) => failure.replace(home, "~"),
            None => failure.to_owned(),
        };
        shown.chars().take(DETAIL_LIMIT).collect()
    });
    EngineStatus {
        state: EngineState::Unavailable,
        reason: Some(reason),
        detail,
    }
}

/// Publishes whether the engine can capture and stream. Call it after `services::engine::start`
/// and, in a build with a media backend, after `services::engine::start_media`, with why that
/// failed.
pub fn start(app: &AppHandle, media_failure: Option<String>) -> Result<(), ServiceError> {
    let engine = app.state::<crate::services::engine::EngineService>();
    let running = engine.with(|engine| Ok(engine.media_running()))?;
    let home = dirs::home_dir();
    let home = home.as_deref().and_then(std::path::Path::to_str);
    publish(app, status(running, media_failure.as_deref(), home))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_starts_as_starting_and_returns_the_last_status_set() {
        let store = EngineStatusStore::default();
        assert_eq!(store.get().unwrap().state, EngineState::Starting);

        store.set(status(false, None, None)).unwrap();
        assert_eq!(store.get().unwrap().state, EngineState::Unavailable);
    }

    #[test]
    fn the_status_says_why_there_is_no_media_engine_and_keeps_the_home_folder_out() {
        let ready = status(true, Some("ignored"), None);
        assert_eq!(
            (ready.state, ready.reason, ready.detail),
            (EngineState::Ready, None, None)
        );

        let failure = "/Users/someone/Library/StreamGG/recordings is not UTF-8";
        let unavailable = status(false, Some(failure), Some("/Users/someone"));
        assert_eq!(unavailable.state, EngineState::Unavailable);
        assert_eq!(unavailable.reason, Some(MediaUnavailable::in_this_build()));
        // A build without a media engine has nothing that could have failed to start.
        let expected = streamgg_engine::MEDIA_BACKEND_AVAILABLE
            .then(|| "~/Library/StreamGG/recordings is not UTF-8".to_owned());
        assert_eq!(unavailable.detail, expected);

        let long = status(false, Some(&"x".repeat(1000)), None);
        assert!(
            long.detail
                .is_none_or(|detail| detail.len() == DETAIL_LIMIT)
        );
        assert_eq!(
            status(false, None, None).reason,
            Some(match streamgg_engine::MEDIA_BACKEND_AVAILABLE {
                true => MediaUnavailable::StartFailed,
                false => MediaUnavailable::NotInBuild,
            })
        );
    }
}
