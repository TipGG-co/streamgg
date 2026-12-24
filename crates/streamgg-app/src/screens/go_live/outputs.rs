//! Starting and stopping the stream and the recording, and the clip buffer that follows them.
//! What the engine answers is what the UI shows: nothing here pretends an output
//! started, and the output states themselves come back as engine changes.

use std::sync::atomic::{AtomicBool, Ordering};

use gpui::{App, Global};

use crate::components::settings_mirror::SettingsMirror;
use crate::services::db::Store;
use crate::services::engine::EngineService;
use crate::services::error::ServiceError;
use crate::services::handle::AppHandle;
use crate::services::{library, outputs};
use crate::state::EngineState;

use super::session::is_running;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Output {
    Stream,
    Recording,
}

/// Why the clip buffer did not follow the last start or stop. The Studio's Clip button shows it.
// Read by the Studio's Clip button (the Studio's task).
#[allow(dead_code)]
#[derive(Default)]
pub struct ReplayBufferError(pub Option<String>);
impl Global for ReplayBufferError {}

/// The running recording was started by the stream, so it stops with it; one the user started
/// keeps going.
static RECORDING_FOLLOWS_STREAM: AtomicBool = AtomicBool::new(false);

fn records_with_stream(cx: &mut App) -> bool {
    SettingsMirror::global(cx)
        .read(cx)
        .settings
        .as_ref()
        .is_some_and(|settings| settings.general.record_every_stream)
}

/// Starts the stream or the recording. With a stream the recording starts too when "Record every
/// stream" is on and none runs yet, and the clip buffer starts with either when Settings › Output ›
/// Replay buffer is on.
pub fn start_output(what: Output, cx: &mut App) -> Result<(), ServiceError> {
    let app = AppHandle::global(cx).clone();
    let engine = EngineService::global(cx).clone();
    let store = app.state::<Store>();
    let recording = is_running(EngineState::global(cx).outputs.read(cx).outputs.recording);
    match what {
        Output::Stream => outputs::start_stream(&engine, &store)?,
        Output::Recording => outputs::start_recording(&engine, &store)?,
    }
    if what == Output::Recording {
        RECORDING_FOLLOWS_STREAM.store(false, Ordering::SeqCst);
    } else if records_with_stream(cx) && !recording {
        // A recording that cannot start does not undo the stream that did; one that fails later is
        // an output notice.
        let started = outputs::start_recording(&engine, &store).is_ok();
        RECORDING_FOLLOWS_STREAM.store(started, Ordering::SeqCst);
    }
    follow_replay_buffer(true, false, cx);
    Ok(())
}

/// "Stop now" while the stream sends what its delay held after the stop: drops the rest and
/// closes at once. The recording and clip buffer were dealt with by the stop.
pub fn stop_stream_now(cx: &mut App) -> Result<(), ServiceError> {
    let engine = EngineService::global(cx).clone();
    Ok(engine.with(|engine| engine.stop_stream_now())?)
}

/// Stops the stream (and the recording that runs with it) or the recording, and the clip buffer
/// once no output needs it.
pub fn stop_output(what: Output, cx: &mut App) -> Result<(), ServiceError> {
    let engine = EngineService::global(cx).clone();
    let outputs = EngineState::global(cx).outputs.read(cx).outputs;
    engine.with(|engine| match what {
        Output::Stream => engine.stop_stream(),
        Output::Recording => engine.stop_recording(),
    })?;
    let with_recording = what == Output::Stream
        && RECORDING_FOLLOWS_STREAM.load(Ordering::SeqCst)
        && is_running(outputs.recording);
    if what == Output::Recording || with_recording {
        RECORDING_FOLLOWS_STREAM.store(false, Ordering::SeqCst);
    }
    if with_recording {
        let _ = engine.with(|engine| engine.stop_recording());
    }
    let other = match what {
        Output::Stream => outputs.recording,
        Output::Recording => outputs.stream,
    };
    follow_replay_buffer(false, !with_recording && is_running(other), cx);
    Ok(())
}

fn follow_replay_buffer(started: bool, other_runs: bool, cx: &mut App) {
    let engine = EngineService::global(cx).clone();
    let buffering = is_running(
        EngineState::global(cx)
            .outputs
            .read(cx)
            .outputs
            .replay_buffer,
    );
    let wanted = SettingsMirror::global(cx)
        .read(cx)
        .settings
        .as_ref()
        .is_some_and(|settings| settings.output.replay_buffer);
    let result = if started {
        if buffering || !wanted {
            return;
        }
        engine.with(|engine| engine.start_replay_buffer())
    } else {
        if !buffering || other_runs {
            return;
        }
        engine.with(|engine| engine.stop_replay_buffer())
    };
    cx.set_global(ReplayBufferError(
        result
            .err()
            .map(|error| ServiceError::from(error).to_string()),
    ));
}

/// Asks the clip buffer for a clip. The file arrives later: saving does not wait for it, so "saved"
/// is only true when the engine reports the finished file (`OutputReport::clips_saved` moves).
pub fn save_clip(cx: &mut App) -> Result<(), ServiceError> {
    Ok(EngineService::global(cx).with(|engine| engine.save_replay())?)
}

/// A finished clip is indexed so the library lists it, however it was asked for (a button or the
/// hotkey). Call with the clip count before and after an engine change.
pub fn index_new_clips(before: u32, after: u32, cx: &App) {
    if after > before {
        let app = AppHandle::global(cx).clone();
        crate::services::handle::spawn_blocking(move || library::reconcile(&app));
    }
}
