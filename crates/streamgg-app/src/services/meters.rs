//! The audio meter emitter: one [`AudioMeters`] event for the whole mixer, about 30 times a
//! second, only while a window draws meters.
//!
//! CLAUDE.md, Hard rules: levels are one batched event, never one per channel, and
//! nothing runs for a window nobody sees. While nobody listens the thread is blocked and the media
//! backend meters nothing: the native engine then stops its mixer and closes the audio devices,
//! unless an output or a monitored channel still needs them.

use std::collections::HashSet;
use std::sync::{Condvar, Mutex, PoisonError};

/// One audio meter frame for the whole mixer, about 30 times a second while the media backend
/// runs and a window draws meters. The payload is the byte layout documented in
/// `streamgg_engine::meters`; decode it once per frame and paint it once per panel.
///
/// Nothing emits this in a build without a media backend.
#[derive(Debug, Clone)]
pub struct AudioMeters(pub Vec<u8>);

impl gpui::EventEmitter<AudioMeters> for crate::services::ServiceEvents {}

/// Which windows draw meters, by a name the window picks. Each window's meter view sets it when
/// its first meter panel appears and when the last one goes, and takes it out when the window
/// closes or is hidden.
#[derive(Default)]
pub struct MeterSwitch {
    listening: Mutex<HashSet<String>>,
    changed: Condvar,
}

impl MeterSwitch {
    pub fn set(&self, window: &str, listening: bool) {
        let mut windows = self
            .listening
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if listening {
            windows.insert(window.to_owned());
        } else {
            windows.remove(window);
        }
        self.changed.notify_all();
    }

    /// Blocks until the UI listens.
    #[cfg(media)]
    fn wait(&self) {
        let listening = self
            .listening
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        drop(
            self.changed
                .wait_while(listening, |listening| listening.is_empty()),
        );
    }

    /// The windows that draw meters.
    #[cfg(media)]
    fn listening(&self) -> Vec<String> {
        let windows = self
            .listening
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        windows.iter().cloned().collect()
    }
}

/// Starts the emitter thread. A build without a media backend has no levels and starts nothing.
#[cfg(media)]
pub fn start(app: &crate::services::AppHandle) {
    let app = app.clone();
    let spawned = std::thread::Builder::new()
        .name("audio-meters".into())
        .spawn(move || emit(&app));
    if let Err(error) = spawned {
        log::warn!("the audio meters will not move: {error}");
    }
}

#[cfg(media)]
fn emit(app: &crate::services::AppHandle) {
    use std::thread::sleep;
    use std::time::Duration;

    use crate::services::engine::EngineService;

    const FRAME: Duration = Duration::from_millis(33);
    const PAUSED: Duration = Duration::from_millis(500);

    let (switch, engine) = (app.state::<MeterSwitch>(), app.state::<EngineService>());
    // The media backend stops metering too, not only this thread.
    let stop = || {
        let _ = engine.with(|engine| {
            engine.stop_meters();
            Ok(())
        });
    };
    // A meter panel leaves the switch while its window cannot be seen (`mixer::Meters`), so this
    // pauses while every metering window is minimised or hidden.
    loop {
        if switch.listening().is_empty() {
            stop();
            switch.wait();
            continue;
        }
        match engine.with(|engine| Ok(engine.meter_frame())) {
            Ok(Some(frame)) => app.emit(AudioMeters(frame)),
            // The media backend does not run (it did not start, or the app is exiting).
            _ => sleep(PAUSED),
        }
        sleep(FRAME);
    }
}
