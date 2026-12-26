//! The native engine's audio through the engine's own operations: the meter frame, the device
//! lists and which audio sources the backend can hear.
//!
//! It opens no audio device. The collection has no audio source while the meters are read, and
//! the sources added afterwards are never listened to: nothing reads the meters, no output runs
//! and no channel monitors, so the mixer does not exist then. The mixer itself is tested with
//! made-up devices in `src/media/audio.rs`.
//!
//! It needs a graphics device, because the backend does not start without one; without it the
//! test says so and passes.

mod common;

use std::thread::sleep;
use std::time::Duration;

use common::TempDir;
use streamgg_engine::{Engine, MediaConfig, NewSource, SourceKind};

#[test]
fn the_engine_meters_the_mix_and_knows_which_audio_sources_it_hears() {
    if !streamgg_engine::MEDIA_BACKEND_AVAILABLE {
        println!("native_audio: this system has no native engine");
        return;
    }
    let folder = format!("streamgg-native-audio-{}", std::process::id());
    let dir = TempDir(std::env::temp_dir().join(folder));
    let mut engine = Engine::open(dir.0.join("collections"), |_| {}).expect("the engine opens");
    assert_eq!(engine.meter_frame(), None, "no levels without a backend");

    let config = MediaConfig {
        fps: 30,
        recording_dir: dir.0.join("recordings"),
        browser_data_dir: dir.0.join("browser"),
        channels: Default::default(),
    };
    if let Err(error) = engine.start_media(config) {
        println!("native_audio: skipped, the native engine did not start: {error}");
        return;
    }

    // Version 1, one channel: the stream mix (id 0), silent. Reading it starts the mixer, which
    // has nothing to capture here.
    let silent_mix = [1, 1, 0, 0, 0, 0, 255, 255, 255, 255];
    assert_eq!(engine.meter_frame().as_deref(), Some(&silent_mix[..]));
    sleep(Duration::from_millis(100));
    assert_eq!(engine.meter_frame().as_deref(), Some(&silent_mix[..]));
    engine.stop_meters();

    for kind in [
        SourceKind::AudioInput,
        SourceKind::AudioOutput,
        SourceKind::AppAudio,
    ] {
        let devices = engine
            .capture_devices(kind)
            .expect("the devices are listed");
        println!("native_audio: {kind:?} devices {devices:?}");
        // Applications are named by their bundle id, devices with the default first.
        let first_is_default = devices.first().is_none_or(|first| first.id == "default");
        assert!(kind == SourceKind::AppAudio || first_is_default);
    }

    let mut add = |kind: SourceKind, name: &str| {
        let source = NewSource {
            kind,
            name: name.into(),
            settings: Default::default(),
            tipgg_widget: None,
        };
        engine
            .create_source(None, source)
            .expect("the source is created")
    };
    let microphone = add(SourceKind::AudioInput, "Microphone");
    let desktop = add(SourceKind::AudioOutput, "Desktop");
    let application = add(SourceKind::AppAudio, "Application");
    let unavailable = engine.unavailable_sources();
    assert!(!unavailable.contains(&microphone));
    // Desktop audio is a WASAPI loopback on Windows and ScreenCaptureKit on macOS; application
    // audio is ScreenCaptureKit on macOS and a process loopback on Windows, where Windows has
    // that: there the engine lists the applications.
    assert!(!unavailable.contains(&desktop));
    let applications = engine.capture_devices(SourceKind::AppAudio).unwrap();
    if cfg!(target_os = "macos") || !applications.is_empty() {
        assert!(!unavailable.contains(&application));
    }

    engine.stop_media();
    assert_eq!(engine.meter_frame(), None);
}
