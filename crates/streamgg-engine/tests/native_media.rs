//! The media source in the native engine (ADR 0007): records a scene that plays a test movie and
//! reads the recording back.
//!
//! The movie is made for the test by the system's encoders (`make_media.swift` of the
//! `streamgg-ffmpeg` tests, macOS only): 3 s of 640x360 at 30 fps whose second n is red, green,
//! blue; a 1 kHz tone during the green second. The source loops, so the recording of 5 s goes
//! red, green, blue, red, green, with the tone twice.
//!
//! It checks that the pictures change at the movie's times, that the tone starts with the green
//! picture (the offset between sound and picture is within one block of the mix, 21.3 ms), that a
//! looping file goes on past its end, and that a picture decoded in software (`hw_decode` off)
//! shows too. Not a libtest case (`harness = false` in `Cargo.toml`): the backend starts on the
//! main thread.
//!
//! - `STREAMGG_NATIVE_KEEP`: a folder to copy the recordings to.
//! - `CI`: set on hosted runners, whose VMs cannot hold real time (pictures came 83 ms late and
//!   the tone 137 ms after its picture there); the timing is then held to a quarter second, which
//!   still catches a broken clock.

mod common;

#[cfg(not(target_os = "macos"))]
fn main() {
    println!("native_media: needs the native engine on macOS, where the test movie is made");
}

#[cfg(target_os = "macos")]
fn main() {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use common::{TempDir, pump_for, pump_until};
    use serde_json::json;
    use streamgg_engine::{Engine, MediaConfig, NewSource, OutputConfig, OutputState, SourceKind};
    use streamgg_ffmpeg::{Decoded, Demuxer};

    const SECOND: i64 = 1_000_000_000;
    /// One block of the mix: 1024 frames at 48 kHz.
    const BLOCK: i64 = 1024 * SECOND / 48_000;
    let slack = std::env::var_os("CI").map(|_| SECOND / 4);

    if !streamgg_engine::MEDIA_BACKEND_AVAILABLE {
        println!("native_media: this system has no native engine");
        return;
    }
    let dir = TempDir(std::env::temp_dir().join(format!("streamgg-media-{}", std::process::id())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let movie = dir.0.join("movie.mp4");
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../streamgg-ffmpeg/tests/fixtures/make_media.swift");
    let made = std::process::Command::new("swift")
        .arg(&script)
        .args(["movie".as_ref(), movie.as_os_str(), "3".as_ref()])
        .stderr(std::process::Stdio::null())
        .status()
        .expect("swift runs");
    assert!(made.success(), "the test movie was not made");

    let recordings = dir.0.join("recordings");
    let mut engine = Engine::open(dir.0.join("collections"), |_| {}).expect("the engine opens");
    let config = MediaConfig {
        fps: 60,
        recording_dir: recordings.clone(),
        browser_data_dir: dir.0.join("browser"),
        channels: Default::default(),
    };
    engine
        .start_media(config)
        .expect("the native engine starts");
    let scene = engine.program_scene();
    let settings = json!({ "local_file": movie.to_str().unwrap(), "looping": true });
    let source = engine
        .create_source(
            Some(scene),
            NewSource {
                kind: SourceKind::Media,
                name: "Movie".into(),
                settings: settings.as_object().cloned().unwrap(),
                tipgg_widget: None,
            },
        )
        .expect("the media source is created");
    assert!(
        !engine.unavailable_sources().contains(&source),
        "the native engine plays media files"
    );
    engine.configure_outputs(OutputConfig::in_folder(recordings.clone()));

    /// Records for `seconds` and returns the file.
    fn record(engine: &mut Engine, folder: &Path, seconds: u64) -> PathBuf {
        let _ = std::fs::remove_dir_all(folder);
        engine.start_recording().expect("the recording starts");
        pump_for(engine, Duration::from_secs(seconds));
        engine.stop_recording().expect("the recording stops");
        let idle = |engine: &Engine| engine.snapshot().outputs.recording == OutputState::Idle;
        assert!(pump_until(engine, Duration::from_secs(10), idle));
        let file = std::fs::read_dir(folder)
            .expect("a recording was written")
            .next()
            .unwrap()
            .unwrap()
            .path();
        if let Some(keep) = std::env::var_os("STREAMGG_NATIVE_KEEP") {
            std::fs::create_dir_all(&keep).unwrap();
            let kept = Path::new(&keep).join(file.file_name().unwrap());
            std::fs::copy(&file, &kept).unwrap();
            println!("native_media: kept {}", kept.display());
        }
        file
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Color {
        Red,
        Green,
        Blue,
        Other,
    }

    /// The colour of each picture near the top-left corner, where the movie is, and the media
    /// time of each tone's start (louder than a quarter of full scale after 0.2 s of quiet).
    fn read(file: &Path) -> (Vec<(i64, Color)>, Vec<i64>) {
        let path = file.to_str().unwrap();
        let mut demuxer = Demuxer::open(path, false, Arc::new(AtomicBool::new(false)))
            .expect("the recording opens");
        let (mut pictures, mut tones, mut quiet_since) = (Vec::new(), Vec::new(), Some(-SECOND));
        while let Some(decoded) = demuxer.decode_next().expect("the recording decodes") {
            match decoded {
                Decoded::Video(frame) => {
                    let bgra = frame.bgra().unwrap();
                    let at =
                        (bgra.height as usize / 27) * bgra.stride + (bgra.width as usize / 48) * 4;
                    let color = match bgra.data[at..at + 3] {
                        [b, g, r] if r > 200 && g < 60 && b < 60 => Color::Red,
                        [b, g, r] if g > 200 && r < 60 && b < 60 => Color::Green,
                        [b, g, r] if b > 200 && r < 60 && g < 60 => Color::Blue,
                        _ => Color::Other,
                    };
                    pictures.push((frame.pts_nanos, color));
                }
                Decoded::Audio(frame) => {
                    for (index, left) in frame.samples.iter().step_by(2).enumerate() {
                        let at = frame.pts_nanos + index as i64 * SECOND / 48_000;
                        if left.abs() > 0.25 {
                            if quiet_since.is_some_and(|quiet| at - quiet > SECOND / 5) {
                                tones.push(at);
                            }
                            quiet_since = None;
                        } else if quiet_since.is_none() && left.abs() < 0.01 {
                            quiet_since = Some(at);
                        }
                    }
                }
            }
        }
        (pictures, tones)
    }

    /// Where the colour changes: the time of the first picture of each new colour.
    fn color_changes(pictures: &[(i64, Color)]) -> Vec<(i64, Color)> {
        let mut changes: Vec<(i64, Color)> = Vec::new();
        for &(at, color) in pictures {
            if changes.last().is_none_or(|(_, last)| *last != color) {
                changes.push((at, color));
            }
        }
        changes
    }

    // Hardware decoding: the pictures are VideoToolbox's surfaces.
    let file = record(&mut engine, &recordings, 5);
    let (pictures, tones) = read(&file);
    let changes = color_changes(&pictures);
    println!("native_media: pictures change {changes:?}");
    println!("native_media: tones start at {tones:?}");
    let colors: Vec<Color> = changes.iter().map(|(_, color)| *color).collect();
    let start = colors
        .iter()
        .position(|color| *color == Color::Green)
        .expect("the movie's green second was recorded");
    assert!(
        colors[start..].starts_with(&[Color::Green, Color::Blue, Color::Red, Color::Green]),
        "the movie plays and loops: {changes:?}"
    );
    let green = changes[start].0;
    for (index, (at, _)) in changes[start..].iter().enumerate() {
        let expected = green + index as i64 * SECOND;
        // A picture shows at the canvas frame after its time: within a frame at 60 fps.
        assert!(
            (at - expected).abs() <= slack.unwrap_or(SECOND / 30),
            "a change at {at} instead of about {expected}: {changes:?}"
        );
    }
    assert_eq!(tones.len(), 2, "the tone of each green second: {tones:?}");
    for (tone, (picture, _)) in tones.iter().zip([changes[start], changes[start + 3]]) {
        // A picture shows at the first canvas frame at or after its time: half a frame late on
        // average. The sound is not held to frames.
        let offset = tone - (picture - SECOND / 120);
        println!(
            "native_media: the tone starts {:.1} ms after its picture (shown {:.1} ms later)",
            offset as f64 / 1e6,
            (picture - tone) as f64 / 1e6,
        );
        assert!(
            offset.abs() <= slack.unwrap_or(BLOCK),
            "sound and picture are {offset} ns apart"
        );
    }

    // Software decoding: the pictures are copied into a texture.
    engine
        .update_source_settings(
            source,
            json!({ "hw_decode": false }).as_object().cloned().unwrap(),
        )
        .unwrap();
    let file = record(&mut engine, &recordings, 3);
    let (pictures, _) = read(&file);
    let changes = color_changes(&pictures);
    println!("native_media: decoded in software, pictures change {changes:?}");
    let colors: Vec<Color> = changes.iter().map(|(_, color)| *color).collect();
    assert!(
        colors
            .windows(2)
            .any(|pair| pair == [Color::Red, Color::Green]),
        "{changes:?}"
    );

    engine.stop_media();
    println!("native_media: ok");
}
