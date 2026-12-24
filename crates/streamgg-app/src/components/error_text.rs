//! Words for a failure, in the user's language.
//! Engine errors are worded from their code; validation keeps the service's message because it
//! names the field and the allowed values. `message` of the other variants is English detail for
//! logs and support and is never shown.

use gpui::{App, SharedString};

use crate::i18n::{t, t_args};
use crate::services::error::{EngineErrorCode, MediaUnavailable, ServiceError};

fn engine_key(code: EngineErrorCode) -> &'static str {
    use EngineErrorCode::*;
    match code {
        NotFound => "notFound",
        NameTaken => "nameTaken",
        InvalidRequest => "invalidRequest",
        LastScene => "lastScene",
        NotInStudioMode => "notInStudioMode",
        VerticalCanvasDisabled => "verticalCanvasDisabled",
        NoAudio => "noAudio",
        OutputBusy => "outputBusy",
        OutputNotRunning => "outputNotRunning",
        OutputActive => "outputActive",
        CollectionInUse => "collectionInUse",
        NotACollection => "notACollection",
        Io => "io",
        MediaFailed => "mediaFailed",
    }
}

/// Why no media backend runs: this build has none, or it did not start.
pub fn media_cause(cx: &App, reason: MediaUnavailable) -> SharedString {
    let key = match reason {
        MediaUnavailable::NotInBuild => "common.mediaEngine.notInBuild",
        MediaUnavailable::StartFailed => "common.mediaEngine.startFailed",
    };
    t(cx, key)
}

/// The cause for a screen that has no error at hand: what is true of this build.
pub fn media_cause_now(cx: &App) -> SharedString {
    media_cause(cx, MediaUnavailable::in_this_build())
}

pub fn error_text(cx: &App, error: &ServiceError) -> String {
    match error {
        ServiceError::Engine { code, .. } => {
            t(cx, &format!("common.errors.engine.{}", engine_key(*code))).to_string()
        }
        ServiceError::Invalid { message } if !message.is_empty() => message.clone(),
        ServiceError::Invalid { .. } | ServiceError::Internal { .. } => {
            t(cx, "common.errors.generic").to_string()
        }
        ServiceError::Hotkeys { problem, shortcuts } => {
            let key = match problem {
                crate::services::hotkeys::HotkeyProblem::InvalidShortcut => "invalidShortcut",
                crate::services::hotkeys::HotkeyProblem::SameShortcut => "sameShortcut",
                crate::services::hotkeys::HotkeyProblem::ActionBoundTwice => "actionBoundTwice",
                crate::services::hotkeys::HotkeyProblem::OutOfRange => "outOfRange",
            };
            let first = shortcuts.first().cloned().unwrap_or_default();
            let other = shortcuts.get(1).cloned().unwrap_or_default();
            t_args(
                cx,
                &format!("common.errors.hotkeys.{key}"),
                &[("shortcut", &first), ("other", &other)],
            )
            .to_string()
        }
        ServiceError::MediaBackendUnavailable { reason } => {
            format!(
                "{} {}",
                t(cx, "common.errors.mediaUnavailable"),
                media_cause(cx, *reason)
            )
        }
        ServiceError::Keychain { .. } => t(cx, "common.errors.keychain").to_string(),
        ServiceError::TipggSignedOut => t(cx, "common.errors.tipggSignedOut").to_string(),
        ServiceError::Tipgg { .. } => t(cx, "common.errors.tipgg").to_string(),
        ServiceError::TipggFeatureUnavailable => {
            t(cx, "common.errors.tipggFeatureUnavailable").to_string()
        }
        ServiceError::UpdateBlockedWhileLive => {
            t(cx, "common.errors.updateBlockedWhileLive").to_string()
        }
    }
}
