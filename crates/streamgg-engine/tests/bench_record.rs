//! Records one fixed scene with the native engine and prints what it cost:
//! `cargo test -p streamgg-engine --release --test bench_record`, in a signed-in desktop session.
//!
//! The scene is a colour backdrop and the main display, scaled onto a 1920×1080 canvas, encoded
//! with the hardware H.264 encoder at 6000 kbps into Matroska.
//!
//! - `STREAMGG_BENCH_SECONDS`: how long to record (default 30).
//! - `STREAMGG_BENCH_FPS`: the canvas frame rate (default 60).
//! - `STREAMGG_BENCH_PRESET`: `quality` (default), `balanced` or `performance`.
//!
//! Not a libtest case (`harness = false` in `Cargo.toml`): a media backend starts once per
//! process, on the main thread.

mod common;

use std::time::{Duration, Instant};

use common::{Matroska, TempDir, process_usage, pump_for, pump_until};
use serde_json::json;
use streamgg_engine::{
    EncoderPreset, Engine, MediaConfig, NewSource, OutputConfig, OutputState, Settings, SourceKind,
};

fn main() {
    if !streamgg_engine::MEDIA_BACKEND_AVAILABLE {
        println!("bench_record: this build has no media backend");
        return;
    }
    let number = |name: &str, default: u32| {
        let value = std::env::var(name)
            .ok()
            .and_then(|value| value.parse().ok());
        value.unwrap_or(default)
    };
    let seconds = number("STREAMGG_BENCH_SECONDS", 30);
    let fps = number("STREAMGG_BENCH_FPS", 60);

    let dir = TempDir(std::env::temp_dir().join(format!("streamgg-bench-{}", std::process::id())));
    let recordings = dir.0.join("recordings");
    let mut engine = Engine::open(dir.0.join("collections"), |_| {}).expect("the engine opens");
    let asked = Instant::now();
    let config = MediaConfig {
        fps,
        recording_dir: recordings.clone(),
        browser_data_dir: dir.0.join("browser"),
        channels: Default::default(),
    };
    engine
        .start_media(config)
        .expect("the media backend starts");
    let start_ms = asked.elapsed().as_millis();

    let scene = engine.program_scene();
    let mut add = |kind: SourceKind, name: &str, settings: Settings| {
        let source = NewSource {
            kind,
            name: name.into(),
            settings,
            tipgg_widget: None,
        };
        engine
            .create_source(Some(scene), source)
            .expect("the source is created");
    };
    let backdrop = json!({ "color": 0xFF20_3040_u32, "width": 1920, "height": 1080 });
    add(
        SourceKind::Color,
        "Backdrop",
        backdrop.as_object().cloned().unwrap(),
    );
    add(SourceKind::Display, "Display", Settings::new());
    let missing = engine.snapshot().unavailable_sources.len();

    let mut outputs = OutputConfig::in_folder(recordings.clone());
    outputs.preset = match std::env::var("STREAMGG_BENCH_PRESET").as_deref() {
        Ok("balanced") => EncoderPreset::Balanced,
        Ok("performance") => EncoderPreset::Performance,
        _ => EncoderPreset::Quality,
    };
    engine.configure_outputs(outputs);
    engine.start_recording().expect("the recording starts");
    let running = |engine: &Engine| engine.snapshot().outputs.recording == OutputState::Active;
    assert!(
        pump_until(&mut engine, Duration::from_secs(10), running),
        "the recording did not start"
    );
    // The first second holds the encoder's start-up, which is not what a stream costs.
    pump_for(&mut engine, Duration::from_secs(1));
    let before = process_usage();
    let measured = Instant::now();
    pump_for(&mut engine, Duration::from_secs(seconds.into()));
    let after = process_usage();
    let measured = measured.elapsed().as_secs_f64();

    engine.stop_recording().expect("the recording stops");
    let idle = |engine: &Engine| engine.snapshot().outputs.recording == OutputState::Idle;
    assert!(
        pump_until(&mut engine, Duration::from_secs(15), idle),
        "the recording did not finish"
    );
    let mut files = std::fs::read_dir(&recordings).expect("the recording folder exists");
    let file = files
        .next()
        .expect("a recording was written")
        .unwrap()
        .path();
    let bytes = std::fs::read(&file).expect("the recording is readable");
    let matroska = Matroska::read(&bytes).expect("the recording is a Matroska file");
    engine.stop_media();

    let usage = match (before, after) {
        (Some((cpu_before, _)), Some((cpu_after, megabytes))) => {
            // Of one core: 100 is one core busy for the whole measurement.
            let percent = (cpu_after - cpu_before) / measured * 100.0;
            format!("cpu_percent_of_one_core={percent:.1} resident_mb={megabytes}")
        }
        _ => "cpu_percent_of_one_core=? resident_mb=?".to_owned(),
    };
    println!(
        "bench backend=native fps={fps} seconds={measured:.1} start_ms={start_ms} {usage} \
         file_seconds={:.1} file_frames={} file_mb={:.1} file_kbps={:.0} \
         unavailable_sources={missing}",
        matroska.seconds(),
        matroska.blocks,
        bytes.len() as f64 / 1e6,
        bytes.len() as f64 * 8.0 / 1000.0 / matroska.seconds(),
    );
}
