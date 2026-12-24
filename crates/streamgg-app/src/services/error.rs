//! The services' error: the one error the services return, so a view can word a failure from its
//! variant and code.

/// `message` is English detail for logs and support; the UI words failures from the variant and
/// `code`, never from `message`.
#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    /// The engine rejected or failed the request.
    #[error("engine error: {message}")]
    Engine {
        code: EngineErrorCode,
        message: String,
    },
    /// The request needs the media backend and none runs; `reason` says why.
    #[error("the media backend is not running")]
    MediaBackendUnavailable { reason: MediaUnavailable },
    /// The OS keychain failed. The message never contains secret material.
    #[error("keychain error: {message}")]
    Keychain { message: String },
    /// The request needs a TipGG account and nobody is signed in.
    #[error("not signed in to TipGG")]
    TipggSignedOut,
    /// TipGG refused or could not be reached. The message never contains a token or code.
    #[error("TipGG error: {message}")]
    Tipgg { message: String },
    /// The TipGG feature needs a TipGG web session; a paired StreamGG app can use only `/api/streamgg/*`,
    /// so it is not available in the app until TipGG offers it there.
    #[error("this TipGG feature is not available to StreamGG yet")]
    TipggFeatureUnavailable,
    /// The request failed validation (out of range, conflicting, unknown id). Never echoes secrets.
    #[error("invalid request: {message}")]
    Invalid { message: String },
    /// Hotkey bindings were refused; `shortcuts` are the spellings involved, as the UI sent them.
    #[error("invalid hotkeys: {problem:?} {shortcuts:?}")]
    Hotkeys {
        problem: crate::services::hotkeys::HotkeyProblem,
        shortcuts: Vec<String>,
    },
    /// Installing an update restarts StreamGG, so it waits until nothing is streaming or recording.
    #[error("stop streaming and recording before updating")]
    UpdateBlockedWhileLive,
    /// A bug or broken invariant inside the shell.
    #[error("internal error: {message}")]
    Internal { message: String },
}

/// Why no media backend runs, so the UI can say what is true: "this build has none" and "it
/// failed to start" call for different things from the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaUnavailable {
    /// This build does not link a media backend.
    NotInBuild,
    /// The build has one and it does not run: it did not start, or the app is exiting.
    StartFailed,
}

impl MediaUnavailable {
    /// Why a media operation found no backend in this build.
    pub fn in_this_build() -> Self {
        match streamgg_engine::MEDIA_BACKEND_AVAILABLE {
            true => Self::StartFailed,
            false => Self::NotInBuild,
        }
    }
}

/// Which engine rule a request broke, so the UI can say it in the user's language.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineErrorCode {
    NotFound,
    NameTaken,
    InvalidRequest,
    LastScene,
    NotInStudioMode,
    VerticalCanvasDisabled,
    NoAudio,
    OutputBusy,
    OutputNotRunning,
    OutputActive,
    CollectionInUse,
    NotACollection,
    Io,
    /// The media backend runs and failed at the request.
    MediaFailed,
}

impl ServiceError {
    pub fn invalid(message: String) -> Self {
        Self::Invalid { message }
    }

    pub fn media_unavailable() -> Self {
        Self::MediaBackendUnavailable {
            reason: MediaUnavailable::in_this_build(),
        }
    }

    pub fn internal(message: String) -> Self {
        Self::Internal { message }
    }

    pub fn tipgg(message: String) -> Self {
        Self::Tipgg { message }
    }

    pub fn keychain(message: String) -> Self {
        Self::Keychain { message }
    }
}

impl From<streamgg_engine::Error> for ServiceError {
    fn from(error: streamgg_engine::Error) -> Self {
        use streamgg_engine::Error as E;
        let code = match &error {
            E::MediaBackendUnavailable => return Self::media_unavailable(),
            E::NotFound(_) => EngineErrorCode::NotFound,
            E::NameTaken(_) => EngineErrorCode::NameTaken,
            E::Invalid(_) => EngineErrorCode::InvalidRequest,
            E::LastScene => EngineErrorCode::LastScene,
            E::NotInStudioMode => EngineErrorCode::NotInStudioMode,
            E::VerticalCanvasDisabled => EngineErrorCode::VerticalCanvasDisabled,
            E::NoAudio(_) => EngineErrorCode::NoAudio,
            E::OutputBusy => EngineErrorCode::OutputBusy,
            E::OutputNotRunning => EngineErrorCode::OutputNotRunning,
            E::OutputActive => EngineErrorCode::OutputActive,
            E::CollectionInUse => EngineErrorCode::CollectionInUse,
            E::Collection(_) => EngineErrorCode::NotACollection,
            E::Io { .. } => EngineErrorCode::Io,
            E::Media(_) => EngineErrorCode::MediaFailed,
        };
        Self::Engine {
            code,
            message: error.to_string(),
        }
    }
}

impl From<crate::services::keychain::KeychainError> for ServiceError {
    fn from(error: crate::services::keychain::KeychainError) -> Self {
        Self::keychain(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_errors_carry_a_code_and_keep_the_detail() {
        let error = ServiceError::from(streamgg_engine::Error::NameTaken("Ending".into()));
        assert!(matches!(
            &error,
            ServiceError::Engine { code: EngineErrorCode::NameTaken, message }
                if message == "the name \"Ending\" is already in use"
        ));
        assert!(matches!(
            ServiceError::from(streamgg_engine::Error::MediaBackendUnavailable),
            ServiceError::MediaBackendUnavailable { reason } if reason == MediaUnavailable::in_this_build()
        ));
        // A media backend that runs and fails is an engine error with its own code, not "no backend".
        let failed = ServiceError::from(streamgg_engine::Error::Media("no encoder".into()));
        assert!(matches!(
            &failed,
            ServiceError::Engine { code: EngineErrorCode::MediaFailed, message }
                if message == "the media backend failed: no encoder"
        ));
    }
}
