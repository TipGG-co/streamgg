//! A real camera and a real microphone in the native engine (ADR 0007): records a scene with both
//! for a few seconds and reads the recording back.
//!
//! **It opens the camera and the microphone**, so it does nothing unless
//! `STREAMGG_TEST_DEVICES=1`: `STREAMGG_TEST_DEVICES=1 cargo test -p streamgg-engine --test
//! native_devices`, in a signed-in desktop session on Windows, and on macOS from a program that
//! may use the camera and the microphone. A machine without a camera or without a microphone has
//! the other one tested, and the test says which.
//!
//! It checks that the camera delivers pictures (they show within [`STARTUP`], are not black and
//! change from frame to frame, as a sensor's noise makes them), that the microphone delivers
//! sound (not digital silence; nobody has to speak), that its meter moves, and that the video and
//! audio tracks are as long as the recording. Not a libtest case (`harness = false` in
//! `Cargo.toml`): the backend starts on the main thread and the report is the point.
//!
//! - `STREAMGG_TEST_CAMERA`: the id of the camera (default: the first one listed, which on a Mac is
//!   the built-in one, before a phone that is a camera).
//! - `STREAMGG_TEST_MIC`: the id of the audio input (default: the system's default input).
//!   Either can be `none`, for a device that another program holds.
//! - `STREAMGG_NATIVE_SECONDS`: how long to record (default 5).
//! - `STREAMGG_NATIVE_FPS`: the canvas frame rate (default 30).
//! - `STREAMGG_NATIVE_KEEP`: a folder to copy the recording to.

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::{Matroska, TempDir, pump_until};
use serde_json::json;
use streamgg_engine::{
    CaptureDevice, Engine, MediaConfig, NewSource, OutputConfig, OutputState, SourceId, SourceKind,
};

const SECOND: f64 = 1e9;
/// How long a camera or a microphone may take to deliver, in seconds.
const STARTUP: f64 = 3.0;
/// The backdrop behind the camera, as B, G, R: a colour no camera delivers, so that a pixel of
/// another colour is the camera's.
const BACKDROP: [u8; 3] = [255, 0, 255];
/// -80 dBFS: below any microphone's noise, above what an encoder makes of silence.
const QUIET: f32 = 1e-4;
/// Every how many pixels, across and down, a picture is looked at.
const STEP: usize = 8;

/// What the recording's video says about the camera.
#[derive(Default)]
struct Pictures {
    frames: usize,
    /// The canvas.
    size: (u32, u32),
    first_nanos: i64,
    end_nanos: i64,
    /// When the first picture of the camera shows, and its width and height on the canvas.
    camera_since: Option<i64>,
    camera_size: (usize, usize),
    /// Frames with a picture of the camera, how far each is from the frame before (the mean
    /// difference of a pixel, 0 to 255), and their mean brightness (0 to 255).
    camera_frames: usize,
    steps: Vec<f64>,
    brightness: f64,
}

impl Pictures {
    /// About how many frames show a new picture of the camera. A picture the canvas shows twice
    /// is not the same twice in the recording: the encoder goes on refining it, in steps smaller
    /// than those between two pictures of a sensor (0.1 to 0.5 against 0.8 and more, measured
    /// with a built-in camera). So: the steps that are at least a fifth of a large one (the
    /// 90th percentile), and none when even that is next to nothing. An estimate: a still scene
    /// has smaller steps than one that moves.
    fn new_pictures(&self) -> usize {
        let mut sorted = self.steps.clone();
        sorted.sort_by(f64::total_cmp);
        let large = sorted.get(sorted.len() * 9 / 10).copied().unwrap_or(0.0);
        let new = |step: &&f64| large >= 0.02 && **step >= large / 5.0;
        self.steps.iter().filter(new).count()
    }
}

/// What the recording's audio says about the microphone.
#[derive(Default)]
struct Sound {
    first_nanos: Option<i64>,
    end_nanos: i64,
    /// When the first sample louder than [`QUIET`] comes.
    signal_since: Option<i64>,
    /// Over the samples from there on.
    squares: f64,
    samples: usize,
    peak: f32,
}

fn decibels(level: f64) -> f64 {
    20.0 * level.max(1e-10).log10()
}

/// Decodes the whole recording.
fn read(file: &Path) -> (Pictures, Sound) {
    use streamgg_ffmpeg::{Decoded, Demuxer};

    let mut demuxer = Demuxer::open(file.to_str().unwrap(), false, Default::default())
        .expect("the recording opens");
    let (mut pictures, mut sound) = (Pictures::default(), Sound::default());
    let mut before: Vec<u8> = Vec::new();
    while let Some(decoded) = demuxer.decode_next().expect("the recording decodes") {
        match decoded {
            Decoded::Video(frame) => {
                let bgra = frame.bgra().expect("a picture in system memory");
                let (width, height) = (bgra.width as usize, bgra.height as usize);
                if pictures.frames == 0 {
                    pictures.first_nanos = frame.pts_nanos;
                    pictures.size = (bgra.width, bgra.height);
                }
                pictures.frames += 1;
                pictures.end_nanos = frame.pts_nanos + frame.duration_nanos;
                let pixel = |x: usize, y: usize| &bgra.data[y * bgra.stride + x * 4..][..3];
                // The encoder moves a colour by a little, a camera by a lot.
                let camera = |pixel: &[u8]| {
                    let away = |(a, b): (&u8, &u8)| a.abs_diff(*b) > 48;
                    pixel.iter().zip(&BACKDROP).any(away)
                };
                // Green is most of a pixel's brightness: 0 behind the camera, so that a picture
                // that comes or goes counts as a change too.
                let mut now = Vec::with_capacity(before.len());
                let (mut seen, mut sum) = (0usize, 0u64);
                for y in (0..height).step_by(STEP) {
                    for x in (0..width).step_by(STEP) {
                        let pixel = pixel(x, y);
                        let shown = camera(pixel);
                        seen += usize::from(shown);
                        sum += if shown { u64::from(pixel[1]) } else { 0 };
                        now.push(if shown { pixel[1] } else { 0 });
                    }
                }
                // A picture, not an edge of the backdrop that the encoder smeared.
                if seen * 100 > now.len() {
                    if pictures.camera_since.is_none() {
                        pictures.camera_since = Some(frame.pts_nanos);
                        let across = (0..width).filter(|x| camera(pixel(*x, STEP))).count();
                        let down = (0..height).filter(|y| camera(pixel(STEP, *y))).count();
                        pictures.camera_size = (across, down);
                    }
                    pictures.camera_frames += 1;
                    pictures.brightness += sum as f64 / seen as f64;
                    let apart = |(a, b): (&u8, &u8)| u64::from(a.abs_diff(*b));
                    let step: u64 = now.iter().zip(&before).map(apart).sum();
                    pictures.steps.push(step as f64 / now.len() as f64);
                }
                before = now;
            }
            Decoded::Audio(frame) => {
                sound.first_nanos.get_or_insert(frame.pts_nanos);
                sound.end_nanos = frame.end_nanos();
                for (index, sample) in frame.samples.iter().enumerate() {
                    if sound.signal_since.is_none() && sample.abs() > QUIET {
                        let at = frame.pts_nanos + (index / 2) as i64 * SECOND as i64 / 48_000;
                        sound.signal_since = Some(at);
                    }
                    if sound.signal_since.is_some() {
                        sound.squares += f64::from(*sample) * f64::from(*sample);
                        sound.samples += 1;
                        sound.peak = sound.peak.max(sample.abs());
                    }
                }
            }
        }
    }
    pictures.brightness /= pictures.camera_frames.max(1) as f64;
    (pictures, sound)
}

/// The left peak and the left RMS of `source` in a meter frame, in half decibels below full
/// scale (255: silence). A channel that is not in the frame has no signal.
fn levels(frame: &[u8], source: SourceId) -> (u8, u8) {
    let (channels, _) = frame[2..].as_chunks::<8>();
    let mut channels = channels.iter();
    let ours = channels.find(|channel| channel[..4] == source.0.to_le_bytes());
    ours.map_or((255, 255), |channel| (channel[4], channel[6]))
}

fn main() {
    if std::env::var("STREAMGG_TEST_DEVICES").as_deref() != Ok("1") {
        println!(
            "native_devices: skipped; it opens the camera and the microphone only with STREAMGG_TEST_DEVICES=1"
        );
        return;
    }
    if !streamgg_engine::MEDIA_BACKEND_AVAILABLE {
        println!("native_devices: this system has no native engine");
        return;
    }
    let number = |name: &str, default: u32| {
        let value = std::env::var(name)
            .ok()
            .and_then(|value| value.parse().ok());
        value.unwrap_or(default)
    };
    let seconds = number("STREAMGG_NATIVE_SECONDS", 5);
    let fps = number("STREAMGG_NATIVE_FPS", 30);

    let folder = format!("streamgg-devices-{}", std::process::id());
    let dir = TempDir(std::env::temp_dir().join(folder));
    let recordings = dir.0.join("recordings");
    let mut engine = Engine::open(dir.0.join("collections"), |_| {}).expect("the engine opens");
    let config = MediaConfig {
        fps,
        recording_dir: recordings.clone(),
        browser_data_dir: dir.0.join("browser"),
        channels: Default::default(),
    };
    engine
        .start_media(config)
        .expect("the native engine starts");
    println!("native_devices: {}", engine.graphics().unwrap_or_default());

    let list = |engine: &Engine, kind: SourceKind| -> Vec<CaptureDevice> {
        let devices = engine
            .capture_devices(kind)
            .expect("the devices are listed");
        println!("native_devices: {kind:?} devices {devices:?}");
        devices
    };
    let cameras = list(&engine, SourceKind::Camera);
    let inputs = list(&engine, SourceKind::AudioInput);
    // The one the variable names, even when it is not listed: then the test fails and says so.
    let chosen = |name: &str, default: Option<&CaptureDevice>| {
        std::env::var(name)
            .ok()
            .or_else(|| default.map(|device| device.id.clone()))
            .filter(|id| id != "none")
    };
    let camera = chosen("STREAMGG_TEST_CAMERA", cameras.first());
    let microphone = chosen("STREAMGG_TEST_MIC", inputs.first());
    println!("native_devices: camera {camera:?}, microphone {microphone:?}");
    if camera.is_none() && microphone.is_none() {
        println!("native_devices: no camera and no microphone; nothing is tested");
        engine.stop_media();
        return;
    }

    let scene = engine.program_scene();
    let mut add = |kind: SourceKind, name: &str, settings: serde_json::Value| {
        let source = NewSource {
            kind,
            name: name.into(),
            settings: settings.as_object().cloned().unwrap(),
            tipgg_widget: None,
        };
        engine
            .create_source(Some(scene), source)
            .expect("the source is created")
    };
    let [b, g, r] = BACKDROP.map(u32::from);
    let backdrop =
        json!({ "color": 0xFF00_0000 | b << 16 | g << 8 | r, "width": 1920, "height": 1080 });
    add(SourceKind::Color, "Backdrop", backdrop);
    let created = Instant::now();
    let camera_key = if cfg!(target_os = "macos") {
        "device"
    } else {
        "video_device_id"
    };
    let camera = camera.map(|id| add(SourceKind::Camera, "Camera", json!({ camera_key: id })));
    let microphone = microphone.map(|id| {
        add(
            SourceKind::AudioInput,
            "Microphone",
            json!({ "device_id": id }),
        )
    });
    let unavailable = engine.unavailable_sources();
    for source in camera.iter().chain(&microphone) {
        assert!(
            !unavailable.contains(source),
            "the native engine captures cameras and microphones"
        );
    }

    engine.configure_outputs(OutputConfig::in_folder(recordings.clone()));
    engine.start_recording().expect("the recording starts");
    let waited = created.elapsed();
    // The mixer's meters, read as the shell does while the mixer shows.
    let mut metered: Vec<(u8, u8)> = Vec::new();
    let recording = Instant::now();
    while recording.elapsed() < Duration::from_secs(seconds.into()) {
        engine.pump_media();
        let frame = engine.meter_frame().expect("the backend runs");
        if let Some(microphone) = microphone {
            metered.push(levels(&frame, microphone));
        }
        std::thread::sleep(Duration::from_millis(33));
    }
    let stats = engine.render_stats().expect("the backend runs");
    engine.stop_meters();
    engine.stop_recording().expect("the recording stops");
    let idle = |engine: &Engine| engine.snapshot().outputs.recording == OutputState::Idle;
    assert!(
        pump_until(&mut engine, Duration::from_secs(10), idle),
        "the recording did not finish its file"
    );
    println!(
        "native_devices: notices {:?}",
        engine.snapshot().output_report.notices
    );
    let ended = engine.unavailable_sources();
    engine.stop_media();

    let mut files = std::fs::read_dir(&recordings).expect("the recording folder exists");
    let file = files
        .next()
        .expect("a recording was written")
        .unwrap()
        .path();
    if let Some(keep) = std::env::var_os("STREAMGG_NATIVE_KEEP") {
        std::fs::create_dir_all(&keep).expect("the folder to keep the recording in");
        let kept = Path::new(&keep).join(file.file_name().unwrap());
        std::fs::copy(&file, &kept).expect("the recording is copied");
        println!("native_devices: kept {}", kept.display());
    }
    let bytes = std::fs::read(&file).expect("the recording is readable");
    let matroska = Matroska::read(&bytes).expect("the recording is a Matroska file");
    let (pictures, sound) = read(&file);
    let video_seconds = (pictures.end_nanos - pictures.first_nanos) as f64 / SECOND;
    let audio_seconds = sound
        .first_nanos
        .map(|first| (sound.end_nanos - first) as f64 / SECOND);
    println!(
        "native_devices: {} bytes, {:.2} s, {} video and {} audio tracks; video {}x{} {} frames \
         {video_seconds:.2} s, audio {audio_seconds:.2?} s; drawn {} late {} skipped {}",
        bytes.len(),
        matroska.seconds(),
        matroska.video_tracks,
        matroska.audio_tracks,
        pictures.size.0,
        pictures.size.1,
        pictures.frames,
        stats.frames,
        stats.late,
        stats.skipped,
    );

    let length = f64::from(seconds);
    assert_eq!(matroska.video_tracks, 1);
    assert!(
        pictures.frames as f64 >= f64::from(fps) * length * 0.9,
        "{} of about {} frames were written",
        pictures.frames,
        fps * seconds
    );
    assert!(
        (video_seconds - length).abs() < 0.5,
        "the video is {video_seconds:.2} s of a recording of {seconds} s"
    );

    if let Some(camera) = camera {
        assert!(
            !ended.contains(&camera),
            "the camera stopped during the recording"
        );
        let since = pictures
            .camera_since
            .expect("no picture of the camera is in the recording");
        let latency = (since - pictures.first_nanos) as f64 / SECOND;
        let shown = (pictures.end_nanos - since) as f64 / SECOND;
        let new = pictures.new_pictures();
        let rate = new as f64 / shown.max(0.1);
        println!(
            "native_devices: camera picture about {}x{}, first after {latency:.2} s of recording \
             (source made {:.2} s before it); {} frames with it, about {new} new pictures \
             ({rate:.1} a second), mean brightness {:.1} of 255",
            pictures.camera_size.0,
            pictures.camera_size.1,
            waited.as_secs_f64(),
            pictures.camera_frames,
            pictures.brightness,
        );
        assert!(latency < STARTUP, "the camera took {latency:.2} s to show");
        // Once it shows it stays: every frame from there on has the picture.
        let expected = shown * f64::from(fps);
        assert!(
            pictures.camera_frames as f64 >= expected * 0.9,
            "{} of about {expected:.0} frames have the camera's picture",
            pictures.camera_frames
        );
        assert!(pictures.brightness >= 4.0, "the camera's picture is black");
        // The slowest cameras deliver 7.5 pictures a second in the dark; a picture that stands
        // still delivers none.
        assert!(
            rate >= 5.0,
            "the camera's picture stands still: {new} new pictures in {shown:.2} s"
        );
    } else {
        println!("native_devices: no camera; the camera is not tested");
    }

    if microphone.is_some() {
        assert_eq!(matroska.audio_tracks, 1, "the recording has the stream mix");
        let audio_seconds = audio_seconds.expect("the recording has no sound");
        assert!(
            (audio_seconds - length).abs() < 0.5 && (audio_seconds - video_seconds).abs() < 0.25,
            "the sound is {audio_seconds:.2} s, the video {video_seconds:.2} s, of {seconds} s"
        );
        let since = sound
            .signal_since
            .expect("the recording's sound is digital silence: the microphone delivered nothing");
        let latency = (since - sound.first_nanos.unwrap_or(0)) as f64 / SECOND;
        let rms = decibels((sound.squares / sound.samples.max(1) as f64).sqrt());
        let peak = decibels(sound.peak.into());
        println!(
            "native_devices: microphone sound first after {latency:.2} s of recording, \
             RMS {rms:.1} dBFS, peak {peak:.1} dBFS"
        );
        assert!(
            latency < STARTUP,
            "the microphone took {latency:.2} s to sound"
        );
        assert!(
            rms > -70.0,
            "the microphone is as good as silent: {rms:.1} dBFS"
        );

        let heard: Vec<(u8, u8)> = metered
            .iter()
            .copied()
            .filter(|(peak, _)| *peak != 255)
            .collect();
        let db = |level: u8| -f64::from(level) / 2.0;
        let peaks = heard.iter().map(|(peak, _)| *peak);
        let rmss = heard.iter().map(|(_, rms)| *rms);
        let (loudest, quietest) = (peaks.clone().min(), peaks.clone().max());
        let mut values: Vec<u8> = peaks.collect();
        values.sort_unstable();
        values.dedup();
        println!(
            "native_devices: meter frames {}, with the microphone's level {}; peak {:?} to {:?} dBFS \
             ({} different values), RMS {:?} to {:?} dBFS",
            metered.len(),
            heard.len(),
            quietest.map(db),
            loudest.map(db),
            values.len(),
            rmss.clone().max().map(db),
            rmss.min().map(db),
        );
        assert!(
            heard.len() * 2 >= metered.len(),
            "the microphone's meter is silent in most frames"
        );
        assert!(values.len() >= 3, "the microphone's meter does not move");
    } else {
        println!("native_devices: no audio input; the microphone is not tested");
    }

    println!("native_devices: ok");
}
