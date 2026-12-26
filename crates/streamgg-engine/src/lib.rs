//! The StreamGG engine: the source of truth for scenes, sources, canvases, audio channels and
//! outputs, and the only crate that talks to the media APIs of the operating system.
//!
//! - [`Engine`] owns the state. Every operation reports what it changed as a [`ChangeSet`]; the
//!   shell forwards those to the UI, which only mirrors them. [`Engine::snapshot`] is the mirror's
//!   starting point.
//! - Scene collections are OBS-compatible JSON files ([`Engine::import_collection`] reads OBS
//!   Studio and Streamlabs Desktop collections).
//! - Operations that need a media backend live in `media.rs`. On Windows and macOS the backend is
//!   StreamGG's own engine (`media.rs`, ADR 0007); elsewhere there is none and they fail
//!   with [`Error::MediaBackendUnavailable`].
//! - The audio meter frame is specified in [`meters`].

mod camera;
pub mod clip;
mod collection;
mod engine;
mod media;
pub mod meters;
mod model;
mod outputs;
mod preview;
pub mod recording;
mod streamlabs;
#[cfg(test)]
mod tests;

use std::path::PathBuf;

pub use camera::{
    CameraChoice, CameraMode, FrameRate, KEEP_ACTIVE, camera_choice, camera_mode_settings,
    recommended_rate, recommended_size,
};
pub use engine::{Engine, find_importable};
pub use media::{
    ChannelLayout, Container, EncoderPreset, MEDIA_BACKEND_AVAILABLE, MediaConfig, OutputConfig,
    OutputStats, RecordingQuality, RecordingSplit, ScaleFilter, StreamTarget, VideoCodec,
    camera_modes, find_plugins, inspect_plugin, kind_supported, output_size,
    run_plugin_host_if_asked,
};
#[cfg(media)]
pub use media::{MediaError, NativeView, PreviewStats, RenderStats, free_space, process_cpu_time};
pub use meters::{ChannelLevels, METER_FRAME_VERSION, STREAM_MIX, encode_meter_frame};
pub use model::*;
pub use outputs::{OutputFailure, OutputSignal, OutputState};
pub use preview::{PixelRect, PreviewKind, PreviewRect};

/// Errors returned by the engine.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The operation needs the media backend, and none runs: this build has none, or it did not
    /// start.
    #[error("the media backend is not running")]
    MediaBackendUnavailable,
    #[error("{0} does not exist")]
    NotFound(String),
    #[error("the name \"{0}\" is already in use")]
    NameTaken(String),
    /// The request itself is wrong; the message says how.
    #[error("{0}")]
    Invalid(String),
    #[error("a scene collection needs at least one scene")]
    LastScene,
    #[error("studio mode is off")]
    NotInStudioMode,
    #[error("the vertical canvas is not enabled")]
    VerticalCanvasDisabled,
    #[error("\"{0}\" has no audio")]
    NoAudio(String),
    #[error("the output is already starting or running")]
    OutputBusy,
    #[error("the output is not running")]
    OutputNotRunning,
    #[error("stop streaming, recording and the replay buffer first")]
    OutputActive,
    #[error("the scene collection in use cannot be deleted")]
    CollectionInUse,
    #[error("not a scene collection: {0}")]
    Collection(String),
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    /// The media backend runs and failed at this; the message is its own. Not a wrong request.
    #[error("the media backend failed: {0}")]
    Media(String),
}
