//! Records the programme with the native engine (ADR 0007) for a few seconds, checks the file and
//! reports what the render thread did.
//!
//! Not a libtest case (`harness = false` in `Cargo.toml`): the backend starts on the main thread
//! and the report is the point. Run it with `cargo test -p streamgg-engine --test native_record`,
//! in a signed-in desktop session on Windows.
//!
//! - `STREAMGG_NATIVE_SECONDS`: how long to record (default 3).
//! - `STREAMGG_NATIVE_FPS`: the canvas frame rate (default 60).
//! - `STREAMGG_NATIVE_NO_CAPTURE`: record the colour source only, for a machine without a
//!   display or without the permission to capture it.
//! - `STREAMGG_NATIVE_KEEP`: a folder to copy the recording to.
//! - `STREAMGG_NATIVE_FILTERS`: the 1080p backdrop gets two video filters (colour correction and
//!   sharpen), for the cost of a filter chain.

mod common;

fn main() {
    use std::time::{Duration, Instant};

    use common::{Matroska, TempDir, process_usage, pump_for, pump_until};
    use serde_json::json;
    use streamgg_engine::{
        Engine, Error, FilterKind, MediaConfig, NativeView, NewFilter, NewSource, OutputConfig,
        OutputState, PreviewKind, Settings, SourceKind,
    };

    if !streamgg_engine::MEDIA_BACKEND_AVAILABLE {
        println!("native_record: this system has no native engine");
        return;
    }
    let number = |name: &str, default: u32| {
        let value = std::env::var(name)
            .ok()
            .and_then(|value| value.parse().ok());
        value.unwrap_or(default)
    };
    let seconds = number("STREAMGG_NATIVE_SECONDS", 3);
    let fps = number("STREAMGG_NATIVE_FPS", 60);
    let capture = std::env::var_os("STREAMGG_NATIVE_NO_CAPTURE").is_none();
    let filters = std::env::var_os("STREAMGG_NATIVE_FILTERS").is_some();

    let dir = TempDir(std::env::temp_dir().join(format!("streamgg-native-{}", std::process::id())));
    let recordings = dir.0.join("recordings");
    let mut engine = Engine::open(dir.0.join("collections"), |_| {}).expect("the engine opens");
    assert!(matches!(
        engine.start_recording(),
        Err(Error::MediaBackendUnavailable)
    ));

    let asked = Instant::now();
    let config = MediaConfig {
        fps,
        recording_dir: recordings.clone(),
        browser_data_dir: dir.0.join("browser"),
        channels: Default::default(),
    };
    engine
        .start_media(config)
        .expect("the native engine starts");
    println!(
        "native: {} started in {} ms",
        engine.graphics().unwrap_or_default(),
        asked.elapsed().as_millis()
    );
    let encoders = engine.encoders().expect("the encoders are listed");
    println!("native: encoders {encoders:?}");
    assert!(!encoders.is_empty(), "no H.264 encoder on this machine");
    for kind in [SourceKind::Display, SourceKind::Window] {
        let devices = engine
            .capture_devices(kind)
            .expect("the devices are listed");
        println!("native: {kind:?} devices {devices:?}");
    }

    // A backdrop, and the main display over it.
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
            .expect("the source is created")
    };
    let backdrop = json!({ "color": 0xFF20_3040_u32, "width": 1920, "height": 1080 });
    let backdrop = add(
        SourceKind::Color,
        "Backdrop",
        backdrop.as_object().cloned().unwrap(),
    );
    if capture {
        add(SourceKind::Display, "Display", Settings::new());
    }
    assert!(
        engine.snapshot().unavailable_sources.is_empty(),
        "colour and display sources are what stage 1 draws"
    );
    if filters {
        let filter = |kind, settings: serde_json::Value| NewFilter {
            kind,
            name: format!("{kind:?}"),
            settings: settings.as_object().cloned().unwrap(),
        };
        let color = json!({ "saturation": 0.5, "gamma": 0.2, "hue_shift": 10.0 });
        let sharpen = json!({ "sharpness": 0.3 });
        for (kind, settings) in [
            (FilterKind::ColorCorrection, color),
            (FilterKind::Sharpen, sharpen),
        ] {
            engine
                .add_filter(backdrop, filter(kind, settings))
                .expect("the filter is added");
        }
        println!("native: the 1080p backdrop has two video filters");
    }

    // Nothing is drawn until something consumes frames.
    pump_for(&mut engine, Duration::from_millis(300));
    assert_eq!(engine.render_stats().expect("the backend runs").frames, 0);

    engine.configure_outputs(OutputConfig::in_folder(recordings.clone()));
    let usage_before = process_usage();
    let recording = Instant::now();
    engine.start_recording().expect("the recording starts");
    assert_eq!(engine.snapshot().outputs.recording, OutputState::Active);
    assert!(matches!(engine.start_recording(), Err(Error::OutputBusy)));
    pump_for(&mut engine, Duration::from_secs(seconds.into()));
    let stats = engine.render_stats().expect("the backend runs");
    let recorded = recording.elapsed();
    let usage_after = process_usage();
    engine.stop_recording().expect("the recording stops");
    let idle = |engine: &Engine| engine.snapshot().outputs.recording == OutputState::Idle;
    assert!(
        pump_until(&mut engine, Duration::from_secs(10), idle),
        "the recording did not finish its file"
    );
    let report = engine.snapshot().output_report;
    println!("native: notices {:?}", report.notices);

    let mut files = std::fs::read_dir(&recordings).expect("the recording folder exists");
    let file = files
        .next()
        .expect("a recording was written")
        .unwrap()
        .path();
    let bytes = std::fs::read(&file).expect("the recording is readable");
    let matroska = Matroska::read(&bytes).expect("the recording is a Matroska file");
    println!(
        "native: {} bytes, {:.2} s, {} frames in {}",
        bytes.len(),
        matroska.seconds(),
        matroska.blocks,
        file.display()
    );
    if let Some(keep) = std::env::var_os("STREAMGG_NATIVE_KEEP") {
        std::fs::create_dir_all(&keep).expect("the folder to keep the recording in");
        let kept = std::path::Path::new(&keep).join(file.file_name().unwrap());
        std::fs::copy(&file, &kept).expect("the recording is copied");
        println!("native: kept {}", kept.display());
    }

    let frames = stats.frames.max(1);
    println!(
        "native-bench fps={fps} seconds={:.2} frames={} late={} encoded={} skipped={} \
         frame_ms_mean={:.3} frame_ms_worst={:.3}",
        recorded.as_secs_f64(),
        stats.frames,
        stats.late,
        stats.encoded,
        stats.skipped,
        stats.busy_nanos as f64 / frames as f64 / 1e6,
        stats.worst_nanos as f64 / 1e6,
    );
    if let (Some((cpu_before, _)), Some((cpu_after, megabytes))) = (usage_before, usage_after) {
        // Of one core: 100 is one core busy for the whole recording.
        let percent = (cpu_after - cpu_before) / recorded.as_secs_f64() * 100.0;
        println!("native-bench cpu_percent_of_one_core={percent:.1} resident_mb={megabytes}");
    }

    assert_eq!(matroska.doc_type, "matroska");
    // The stream mix (silent here) goes with every recording where the platform has an AAC
    // encoder: macOS has one, Windows not yet.
    assert_eq!(matroska.video_tracks, 1);
    let audio = matroska.audio_tracks;
    assert!(
        audio == 1 || (audio == 0 && !cfg!(target_os = "macos")),
        "{audio} audio tracks"
    );
    assert!(
        matroska.starts_with_keyframe,
        "a recording starts with a keyframe"
    );
    let expected = u64::from(fps * seconds);
    // The first frames wait for the encoder to start; nothing else may be missing.
    assert!(
        matroska.blocks as u64 >= expected * 9 / 10,
        "{} of about {expected} frames were written",
        matroska.blocks
    );
    assert!(
        (matroska.seconds() - f64::from(seconds)).abs() < 0.5,
        "the file says {:.2} s for a recording of {seconds} s",
        matroska.seconds()
    );
    assert!(
        stats.late * 20 <= stats.frames,
        "more than 5% of the frames were late: {stats:?}"
    );

    // After the recording nothing consumes frames, and nothing is drawn.
    pump_for(&mut engine, Duration::from_millis(300));
    let settled = engine.render_stats().unwrap().frames;
    pump_for(&mut engine, Duration::from_millis(500));
    assert_eq!(
        engine.render_stats().unwrap().frames,
        settled,
        "an idle engine draws nothing"
    );

    // A preview alone makes the engine draw, into a view the shell would have placed.
    match NativeView::offscreen((640, 360)) {
        Some(view) => {
            let kind = PreviewKind::Program;
            engine
                .attach_preview(kind, view, (640, 360))
                .expect("the preview attaches");
            pump_for(&mut engine, Duration::from_secs(1));
            let shown = engine.preview_stats(kind).expect("the preview draws");
            println!(
                "native: the preview drew {} frames at {:?}",
                shown.frames, shown.size
            );
            assert!(
                shown.frames >= u64::from(fps) / 2,
                "the preview drew {shown:?}"
            );
            engine.resize_preview(kind, (320, 180));
            engine.pause_previews(true);
            assert_eq!(
                engine.preview_stats(kind),
                None,
                "a paused preview reports nothing"
            );
            pump_for(&mut engine, Duration::from_millis(300));
            let paused = engine.render_stats().unwrap().frames;
            pump_for(&mut engine, Duration::from_millis(300));
            assert_eq!(
                engine.render_stats().unwrap().frames,
                paused,
                "paused previews draw nothing"
            );
            engine.pause_previews(false);
            pump_for(&mut engine, Duration::from_millis(300));
            assert_eq!(
                engine.preview_stats(kind).map(|shown| shown.size),
                Some((320, 180))
            );
            engine.detach_preview(kind);
        }
        None => println!("native: no view to draw a preview into; the preview is not checked"),
    }

    engine.stop_media();
    println!("native_record: ok");
}
