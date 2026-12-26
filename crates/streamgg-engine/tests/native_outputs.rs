//! The native engine's outputs (ADR 0007, stage 2b) through the engine's own operations, the way
//! the shell uses them: requests that return at once, and `Engine::pump_media` to hear the rest.
//!
//! - recordings into Matroska, MP4 and MOV of a colour source and a synthetic tone, each with a
//!   video and an audio track of the same length (within 0.1 s);
//! - separate audio tracks: with the tone in track 2 only, a recording has tracks 1 and 2 (an
//!   AAC encoder each), both as long as the video; without separate tracks, track 1 only;
//! - the replay buffer, saved twice within a second into two clips, sharing its encoders with a
//!   recording at the same quality;
//! - the graphics device goes (`Engine::lose_graphics_device`) while a preview is shown and a
//!   recording runs, and there is none for a second and a half: the engine starts over on a
//!   new device, the preview draws again and the recording stays Active and gets a file with
//!   both tracks over the whole time and that gap in its video;
//! - a stop while a destination connects, which does not wait for the network;
//! - with "Lower bitrate when congested" on, a stream and the replay buffer at the same quality
//!   each have a video encoder (the stream's bitrate may go down, the buffer's does not); off,
//!   they share one;
//! - with an RTMP server: a stream to it and to a port where nothing listens goes Active, reports
//!   the other destination as refused (timed out on Windows) and runs on, also over a graphics device that
//!   goes; the server is killed and started again (`Reconnecting`, then `Active`), and what it
//!   received is read back from its recording;
//! - with MediaMTX started by the test: a stream with a stream delay reaches the server the delay
//!   after its start and no faster than it was encoded, reconnects, and when it stops still sends
//!   what it holds, at its pace, counting the seconds down; "Stop now" drops that and closes;
//! - HEVC, where the machine has an encoder for it (every Mac has): a recording in each
//!   container, a clip of the replay buffer, a recording over a graphics device that goes and,
//!   with an RTMP server, a stream (enhanced RTMP). Each is decoded again with FFmpeg: its
//!   frames, and the colour that went in;
//! - AV1 where the machine has no encoder for it: the recording is H.264, with the notice of an
//!   encoder that fell back, and decodes;
//! - quitting while a destination connects and a recording runs returns promptly and still
//!   finishes the file.
//!
//! No microphone, camera or screen is used: the mixer hears `Engine::use_synthetic_audio`'s
//! made-up device. Run it with `cargo test -p streamgg-engine --test native_outputs`.
//!
//! The streaming part needs MediaMTX (`scripts/fetch-mediamtx.sh <folder outside the repo>`):
//! `STREAMGG_TEST_MEDIAMTX=<folder>/mediamtx` lets the test start, kill and restart it itself,
//! with its recording on. Without it a server that listens on 127.0.0.1:1935 is used for what
//! does not need a restart; without either that part is skipped with a message.
//! `STREAMGG_NATIVE_KEEP=<folder>` keeps a copy of every recording and clip there.
//! `CI` (set on hosted runners, whose VMs start the sound late: 101 ms on a macOS runner) lets
//! the tracks of a recording end up to a quarter second apart instead of 0.1 s.

mod common;

fn main() {
    native::run();
}

mod native {
    use std::fs;
    use std::net::{TcpListener, TcpStream};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::{Arc, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    use serde_json::json;
    use streamgg_engine::{
        ALL_TRACKS, CanvasKind, Container, Engine, Error, MediaConfig, NativeView, NewSource,
        OutputConfig, OutputFailure, OutputNotice, OutputState, Outputs, PreviewKind, SourceKind,
        StreamTarget, VideoCodec,
    };
    use streamgg_ffmpeg::{Decoded, Demuxer};

    use super::common::{TempDir, pump_for, pump_until};

    const SECOND: Duration = Duration::from_secs(1);
    const SERVER: &str = "rtmp://127.0.0.1:1935/live";
    /// Nothing listens on the discard port: the connection is refused at once.
    const NOWHERE: &str = "rtmp://127.0.0.1:9/live";
    const KEY: &str = "sk_test_never_logged";
    const FPS: u32 = 30;

    /// How far apart, in seconds, the video and audio tracks of a recording may end.
    fn tracks_apart() -> f64 {
        if std::env::var_os("CI").is_some() {
            // A hosted machine's virtual GPU can stall for half a second, and the engine skips
            // the frames it has no room for.
            0.6
        } else {
            0.1
        }
    }

    pub fn run() {
        if !streamgg_engine::MEDIA_BACKEND_AVAILABLE {
            println!("native_outputs: this system has no native engine");
            return;
        }
        let dir = TempDir(
            std::env::temp_dir().join(format!("streamgg-native-outputs-{}", std::process::id())),
        );
        let mut engine = Engine::open(dir.0.join("collections"), |_| {}).expect("the engine opens");
        let config = MediaConfig {
            fps: FPS,
            recording_dir: dir.0.join("recordings"),
            browser_data_dir: dir.0.join("browser"),
            channels: Default::default(),
        };
        engine
            .start_media(config)
            .expect("the native engine starts");
        engine
            .use_synthetic_audio()
            .expect("the mixer hears made-up devices");

        let scene = engine.program_scene();
        let mut add = |kind, name: &str, settings: serde_json::Value| {
            let source = NewSource {
                kind,
                name: name.into(),
                settings: settings.as_object().cloned().unwrap(),
                tipgg_widget: None,
            };
            engine
                .create_source(Some(scene), source)
                .expect("the source is created");
        };
        let colour = json!({ "color": 0xFF20_6040_u32, "width": 1920, "height": 1080 });
        add(SourceKind::Color, "Colour", colour);
        add(
            SourceKind::AudioInput,
            "Tone",
            json!({ "test_tone_hz": 440.0 }),
        );
        assert!(engine.unavailable_sources().is_empty());

        let config = OutputConfig {
            keyframe_seconds: 1,
            clips_dir: dir.0.join("clips"),
            replay_seconds: 3,
            ..OutputConfig::in_folder(dir.0.join("recordings"))
        };
        assert_eq!(engine.streaming_supported().ok(), Some(()));
        source_preview(&mut engine);
        let audio = recordings(&mut engine, &config, &dir.0);
        separate_tracks(&mut engine, &config, &dir.0, audio);
        replay_buffer(&mut engine, &config, audio);
        device_loss(&mut engine, &config, &dir.0, audio);
        let hevc = hevc(&mut engine, &config, &dir.0, audio);
        av1(&mut engine, &config, &dir.0, audio);
        stop_while_connecting(&mut engine, &config);
        own_encoder(&mut engine, &config, audio);
        let mediamtx = std::env::var_os("STREAMGG_TEST_MEDIAMTX").map(PathBuf::from);
        match (mediamtx, listening()) {
            (Some(program), false) => {
                let server = Server::start(&program, &dir.0.join("received"));
                stream(&mut engine, &config, Some(&server), audio);
                delayed_stream(&mut engine, &config, &server);
                both_canvases(&mut engine, &config, &server);
                if hevc {
                    hevc_stream(&mut engine, &config, &server, audio);
                }
                server.stop();
            }
            (_, true) => {
                println!("native_outputs: an RTMP server already listens; it is not restarted");
                stream(&mut engine, &config, None, audio);
            }
            (None, false) => println!(
                "SKIPPED the streaming part: no RTMP server on 127.0.0.1:1935 and no \
                 STREAMGG_TEST_MEDIAMTX"
            ),
        }
        quit_while_connecting(engine, &config, &dir.0, audio);
        println!("native_outputs: ok");
    }

    fn notices(engine: &Engine) -> Vec<OutputNotice> {
        engine.snapshot().output_report.notices
    }

    fn is(of: fn(&Outputs) -> OutputState, state: OutputState) -> impl Fn(&Engine) -> bool {
        move |engine| of(&engine.snapshot().outputs) == state
    }

    fn only_file(folder: &Path) -> PathBuf {
        let files: Vec<_> = fs::read_dir(folder)
            .expect("the folder exists")
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(
            files.len(),
            1,
            "one file in {}: {files:?}",
            folder.display()
        );
        files.into_iter().next().unwrap()
    }

    /// The tracks of a recording: video and audio seconds.
    fn tracks(path: &Path) -> (Option<f64>, Option<f64>) {
        let bytes = fs::read(path).expect("the file can be read");
        let tracks = match path.extension().and_then(|it| it.to_str()) {
            Some("mkv") => media::matroska(&bytes),
            _ => media::mp4(&bytes),
        };
        let find = |video| tracks.iter().find(|track| track.0 == video).map(|t| t.1);
        (find(true), find(false))
    }

    /// Checks that a file has a video track of about `seconds` and, with `audio`, an audio track
    /// of the same length. Returns the video's length.
    fn check(path: &Path, audio: bool, seconds: std::ops::RangeInclusive<f64>) -> f64 {
        if let Some(keep) = std::env::var_os("STREAMGG_NATIVE_KEEP") {
            let kept = Path::new(&keep).join(path.file_name().unwrap());
            fs::create_dir_all(&keep).expect("the folder to keep the files in");
            fs::copy(path, &kept).expect("the file is copied");
        }
        let (video, sound) = tracks(path);
        let name = path.file_name().unwrap().to_string_lossy();
        println!("native_outputs: {name}: video {video:.3?} s, audio {sound:.3?} s");
        let video = video.expect("a video track");
        assert!(seconds.contains(&video), "{name}: {video:.2} s of video");
        if audio {
            let sound = sound.expect("an audio track");
            assert!(
                (video - sound).abs() <= tracks_apart(),
                "{name}: the tracks are {:.3} s apart",
                video - sound
            );
        } else {
            assert_eq!(sound, None);
        }
        video
    }

    /// One recording in each container. Returns whether they have audio: the platform's AAC
    /// encoder exists (on macOS it must).
    fn recordings(engine: &mut Engine, config: &OutputConfig, dir: &Path) -> bool {
        let mut audio = None;
        for container in [Container::Mkv, Container::Mp4, Container::Mov] {
            let folder = dir.join(format!("recordings-{}", container.extension()));
            engine.configure_outputs(OutputConfig {
                recording_format: container,
                recording_dir: folder.clone(),
                ..config.clone()
            });
            let asked = Instant::now();
            engine.start_recording().expect("the recording starts");
            println!(
                "native_outputs: start_recording took {} ms",
                asked.elapsed().as_millis()
            );
            assert_eq!(engine.snapshot().outputs.recording, OutputState::Active);
            assert!(matches!(engine.start_recording(), Err(Error::OutputBusy)));
            let used = engine.encoders_in_use();
            pump_for(engine, 3 * SECOND);
            let asked = Instant::now();
            engine.stop_recording().expect("the recording stops");
            assert!(
                asked.elapsed() < SECOND / 2,
                "stopping does not wait for the file"
            );
            let idle = is(|outputs| outputs.recording, OutputState::Idle);
            assert!(
                pump_until(engine, 10 * SECOND, idle),
                "the file was finished"
            );
            assert_eq!(
                engine.encoders_in_use(),
                0,
                "the encoders stop with the output"
            );
            let file = only_file(&folder);
            let has_audio = *audio.get_or_insert_with(|| {
                let has = tracks(&file).1.is_some();
                println!("native_outputs: the recordings have audio: {has} ({used} encoders)");
                assert_eq!(used, 1 + usize::from(has));
                has
            });
            check(&file, has_audio, 2.5..=3.6);
        }
        let audio = audio.unwrap();
        assert!(
            audio || !cfg!(target_os = "macos"),
            "macOS has an AAC encoder"
        );
        assert!(notices(engine).is_empty(), "{:?}", notices(engine));
        audio
    }

    /// With the tone in track 2 only, a recording with separate tracks has tracks 1 (silent) and
    /// 2, each from its own AAC encoder and as long as the video; without, track 1 only.
    fn separate_tracks(engine: &mut Engine, config: &OutputConfig, dir: &Path, audio: bool) {
        if !audio {
            return;
        }
        let sources = engine.snapshot().sources;
        let tone = sources
            .iter()
            .find(|source| source.name == "Tone")
            .unwrap()
            .id;
        engine.set_audio_tracks(tone, 0b10).unwrap();
        for (separate, expected) in [(true, 2), (false, 1)] {
            for container in [Container::Mkv, Container::Mp4] {
                let name = format!("tracks-{separate}.{}", container.extension());
                let folder = dir.join(name);
                engine.configure_outputs(OutputConfig {
                    recording_format: container,
                    recording_dir: folder.clone(),
                    separate_audio_tracks: separate,
                    ..config.clone()
                });
                engine.start_recording().expect("the recording starts");
                let used = engine.encoders_in_use();
                pump_for(engine, 2 * SECOND);
                engine.stop_recording().expect("the recording stops");
                let idle = is(|outputs| outputs.recording, OutputState::Idle);
                assert!(
                    pump_until(engine, 10 * SECOND, idle),
                    "the file was finished"
                );
                let file = only_file(&folder);
                let bytes = fs::read(&file).expect("the file can be read");
                let tracks = match container {
                    Container::Mkv => media::matroska(&bytes),
                    _ => media::mp4(&bytes),
                };
                let video = tracks
                    .iter()
                    .find(|track| track.0)
                    .expect("a video track")
                    .1;
                let sounds: Vec<f64> = tracks.iter().filter(|t| !t.0).map(|t| t.1).collect();
                let name = file.file_name().unwrap().to_string_lossy();
                println!("native_outputs: {name}: video {video:.3} s, audio {sounds:.3?} s");
                assert_eq!((sounds.len(), used), (expected, 1 + expected), "{name}");
                let apart = |sound: &f64| (video - sound).abs() <= tracks_apart();
                assert!(sounds.iter().all(apart), "{name}: {video} s and {sounds:?}");
            }
        }
        engine.set_audio_tracks(tone, ALL_TRACKS).unwrap();
        assert!(notices(engine).is_empty(), "{:?}", notices(engine));
    }

    fn replay_buffer(engine: &mut Engine, config: &OutputConfig, audio: bool) {
        engine.configure_outputs(config.clone());
        assert!(matches!(engine.save_replay(), Err(Error::OutputNotRunning)));
        engine
            .start_replay_buffer()
            .expect("the replay buffer starts");
        assert_eq!(engine.snapshot().outputs.replay_buffer, OutputState::Active);
        // A recording at the stream's quality shares the replay buffer's encoders.
        engine.start_recording().expect("the recording starts");
        assert_eq!(engine.encoders_in_use(), 1 + usize::from(audio));
        pump_for(engine, 5 * SECOND);
        engine.save_replay().expect("the save is requested");
        pump_for(engine, SECOND * 3 / 10);
        engine.save_replay().expect("a second save is requested");
        let saved = |engine: &Engine| engine.snapshot().output_report.clips_saved == 2;
        assert!(
            pump_until(engine, 10 * SECOND, saved),
            "both clips are reported"
        );
        let clips: Vec<_> = fs::read_dir(&config.clips_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(clips.len(), 2, "two files: {clips:?}");
        let last = engine.snapshot().output_report.last_clip.expect("a clip");
        assert!(clips.contains(&PathBuf::from(last)));
        for clip in &clips {
            // Whole groups of pictures of one second: the three seconds asked for, and at most
            // one group more.
            check(clip, audio, 2.95..=4.3);
        }
        engine.stop_recording().expect("the recording stops");
        engine
            .stop_replay_buffer()
            .expect("the replay buffer stops");
        let both = |engine: &Engine| {
            let outputs = engine.snapshot().outputs;
            outputs.recording == OutputState::Idle && outputs.replay_buffer == OutputState::Idle
        };
        assert!(pump_until(engine, 10 * SECOND, both));
        assert_eq!(engine.encoders_in_use(), 0);
        assert!(notices(engine).is_empty(), "{:?}", notices(engine));
        // The recording folder of `config` gets the recording; it is not looked at again.
        let _ = fs::remove_dir_all(&config.recording_dir);
    }

    /// A preview of a source no scene on screen shows, while nothing else is drawn: it runs from
    /// the attach to the detach.
    fn source_preview(engine: &mut Engine) {
        let Some(view) = NativeView::offscreen((320, 320)) else {
            println!("native_outputs: no view to draw a source's preview into");
            return;
        };
        let elsewhere = engine.create_scene("Elsewhere").expect("a scene");
        let source = NewSource {
            kind: SourceKind::Color,
            name: "Alone".into(),
            settings: json!({ "width": 640, "height": 360 })
                .as_object()
                .cloned()
                .unwrap(),
            tipgg_widget: None,
        };
        let source = engine.create_source(Some(elsewhere), source).unwrap();
        let tone = engine.sources().iter().find(|source| source.name == "Tone");
        let tone = PreviewKind::Source(tone.expect("the tone").id);
        assert!(
            matches!(
                engine.attach_preview(tone, view, (320, 320)),
                Err(Error::Invalid(_))
            ),
            "a sound has no picture"
        );

        let kind = PreviewKind::Source(source);
        let drawn = |engine: &Engine| engine.render_stats().expect("the backend runs").frames;
        engine
            .attach_preview(kind, view, (320, 320))
            .expect("the preview attaches");
        let shown = |engine: &Engine| engine.preview_stats(kind).is_some_and(|it| it.frames > 5);
        assert!(pump_until(engine, 5 * SECOND, shown), "it is drawn");
        engine.resize_preview(kind, (200, 100));
        assert_eq!(engine.preview_stats(kind).unwrap().size, (200, 100));
        engine.detach_preview(kind);
        assert!(engine.preview_stats(kind).is_none());
        let after = drawn(engine);
        pump_for(engine, SECOND / 4);
        assert!(drawn(engine) <= after + 1, "nothing is drawn any more");
        engine.delete_scene(elsewhere).expect("the scene goes");
    }

    /// How long no graphics device can be made after one went. The engine's tries come 0.25,
    /// 0.75 and 1.75 s after the loss: the last of these finds one.
    const OUTAGE: Duration = Duration::from_millis(1500);

    /// The graphics device goes while a preview is shown and a recording runs, once for each
    /// of the two ways a file is written.
    fn device_loss(engine: &mut Engine, config: &OutputConfig, dir: &Path, audio: bool) {
        let kind = PreviewKind::Program;
        let view = NativeView::offscreen((640, 360));
        match view {
            Some(view) => engine
                .attach_preview(kind, view, (640, 360))
                .expect("the preview attaches"),
            None => println!("native_outputs: no view to draw a preview into"),
        }
        for container in [Container::Mkv, Container::Mp4] {
            device_loss_in(engine, config, dir, audio, container, view.is_some());
        }
        if view.is_some() {
            engine.detach_preview(kind);
        }
    }

    fn device_loss_in(
        engine: &mut Engine,
        config: &OutputConfig,
        dir: &Path,
        audio: bool,
        container: Container,
        preview: bool,
    ) {
        let kind = PreviewKind::Program;
        let folder = dir.join(format!("recordings-device-loss-{}", container.extension()));
        engine.configure_outputs(OutputConfig {
            recording_format: container,
            recording_dir: folder.clone(),
            ..config.clone()
        });
        engine.start_recording().expect("the recording starts");
        pump_for(engine, 2 * SECOND);
        // Frames the preview showed and frames the encoder took, and the devices so far.
        let drawn = |engine: &Engine| {
            let stats = engine.render_stats().expect("the backend runs");
            let shown = engine.preview_stats(kind).map_or(0, |shown| shown.frames);
            (shown, stats.encoded, stats.resets)
        };
        let before = drawn(engine);

        let lost = Instant::now();
        engine.lose_graphics_device(OUTAGE);
        // Nothing is drawn while there is no device, and the recording waits.
        pump_for(engine, SECOND);
        let without = drawn(engine);
        assert!(without.0 <= before.0 + 2 && without.1 <= before.1 + 2);
        assert_eq!(without.2, before.2, "no device yet");
        assert_eq!(engine.snapshot().outputs.recording, OutputState::Active);
        let again = |engine: &Engine| drawn(engine).2 == before.2 + 1;
        assert!(
            pump_until(engine, 5 * SECOND, again),
            "the engine starts over on a new device"
        );
        let took = lost.elapsed();
        let at_reset = drawn(engine);
        pump_for(engine, 2 * SECOND);
        let after = drawn(engine);
        println!(
            "native_outputs: device loss: a new device after {} ms; shown, encoded, resets \
             {before:?} → {at_reset:?} → {after:?}",
            took.as_millis()
        );
        assert!(took > OUTAGE && took < OUTAGE + SECOND, "{took:?}");
        assert_eq!(engine.snapshot().outputs.recording, OutputState::Active);
        assert!(notices(engine).is_empty(), "{:?}", notices(engine));
        assert_eq!(engine.encoders_in_use(), 1 + usize::from(audio));
        assert_eq!(after.2, before.2 + 1, "one loss, one new device");
        // Two seconds at 30 frames a second, less what a start costs.
        assert!(
            after.1 - at_reset.1 >= 45,
            "the recording gets frames again"
        );
        assert!(
            !preview || after.0 - at_reset.0 >= 45,
            "the preview draws again"
        );

        engine.stop_recording().expect("the recording stops");
        let idle = is(|outputs| outputs.recording, OutputState::Idle);
        assert!(
            pump_until(engine, 10 * SECOND, idle),
            "the file was finished"
        );
        assert_eq!(engine.encoders_in_use(), 0);
        assert!(notices(engine).is_empty(), "{:?}", notices(engine));
        // Both tracks over the whole time: the clock ran on through the gap.
        let file = only_file(&folder);
        check(&file, audio, 5.3..=6.8);
        if container != Container::Mkv {
            return;
        }
        let (gap, keyframes) = media::video_gap(&fs::read(&file).unwrap());
        println!(
            "native_outputs: device loss: the longest time without a video frame is {gap:.3} s; \
             {keyframes} keyframes"
        );
        assert!((1.5..2.5).contains(&gap), "the video's gap: {gap}");
    }

    /// What FFmpeg decodes of a file's video track: how many frames, and the last one's middle
    /// pixel as blue, green and red.
    fn decoded(path: &Path) -> (usize, [u8; 3]) {
        let url = path.to_str().expect("a UTF-8 path");
        let mut file = Demuxer::open(url, false, Arc::default()).expect("FFmpeg opens the file");
        let (mut frames, mut last) = (0, None);
        while let Some(decoded) = file.decode_next().expect("every frame decodes") {
            if let Decoded::Video(frame) = decoded {
                frames += 1;
                last = Some(frame);
            }
        }
        let last = last.expect("a video frame");
        let (width, height) = last.size();
        let picture = last.bgra().expect("a picture in memory");
        let middle = (height / 2) as usize * picture.stride + (width / 2) as usize * 4;
        let pixel = &picture.data[middle..middle + 3];
        (frames, [pixel[0], pixel[1], pixel[2]])
    }

    /// Checks that FFmpeg decodes at least `frames` frames of `path` and that they show the
    /// colour source, and that the file says `marks` of its video track and none of `others`.
    fn check_decoded(path: &Path, frames: usize, marks: &[&str], others: &[&str]) {
        let bytes = fs::read(path).expect("the file can be read");
        let has = |mark: &&str| {
            bytes
                .windows(mark.len())
                .any(|found| found == mark.as_bytes())
        };
        let name = path.file_name().unwrap().to_string_lossy();
        assert!(marks.iter().all(has), "{name}: no {marks:?}");
        assert!(!others.iter().any(has), "{name}: one of {others:?}");
        let (decoded, pixel) = decoded(path);
        println!(
            "native_outputs: {name}: {marks:?}, {decoded} frames decoded, the middle {pixel:?}"
        );
        // A hosted machine can stall for most of a second, and the engine skips those frames.
        let stalled = std::env::var_os("CI").map_or(0, |_| FPS as usize);
        assert!(decoded >= frames - stalled, "{name}: {decoded} frames");
        // The colour source: 0xFF206040 is blue 0x20, green 0x60, red 0x40.
        let near = |found: u8, expected: u8| found.abs_diff(expected) <= 12;
        assert!(
            near(pixel[0], 0x20) && near(pixel[1], 0x60) && near(pixel[2], 0x40),
            "{name}: {pixel:?}"
        );
    }

    /// How a file of each container names an HEVC track, and how it would name another.
    fn hevc_marks(container: Container) -> (&'static [&'static str], &'static [&'static str]) {
        match container {
            Container::Mkv => (&["V_MPEGH/ISO/HEVC"], &["V_MPEG4/ISO/AVC"]),
            // `hvc1`, which Apple's players want, not the `hev1` FFmpeg writes by itself.
            _ => (&["hvc1", "hvcC"], &["hev1", "avc1"]),
        }
    }

    /// HEVC into each container, into a clip of the replay buffer and over a graphics device
    /// that goes. Returns whether the machine encodes HEVC: where it does not, the first
    /// recording is H.264 with a notice, and the rest is skipped.
    fn hevc(engine: &mut Engine, config: &OutputConfig, dir: &Path, audio: bool) -> bool {
        let config = OutputConfig {
            codec: VideoCodec::Hevc,
            recording_dir: dir.join("hevc"),
            clips_dir: dir.join("hevc-clips"),
            ..config.clone()
        };
        let idle = is(|outputs| outputs.recording, OutputState::Idle);
        for container in [Container::Mkv, Container::Mp4, Container::Mov] {
            let folder = dir.join(format!("hevc-{}", container.extension()));
            engine.configure_outputs(OutputConfig {
                recording_format: container,
                recording_dir: folder.clone(),
                ..config.clone()
            });
            engine.start_recording().expect("the recording starts");
            let fell_back = notices(engine);
            pump_for(engine, 3 * SECOND);
            engine.stop_recording().expect("the recording stops");
            assert!(
                pump_until(engine, 10 * SECOND, &idle),
                "the file was finished"
            );
            let file = only_file(&folder);
            check(&file, audio, 2.5..=3.6);
            assert!(
                fell_back.is_empty() || !cfg!(target_os = "macos"),
                "a Mac encodes HEVC: {fell_back:?}"
            );
            if let [OutputNotice::EncoderFallback { used, .. }] = &fell_back[..] {
                println!("SKIPPED the HEVC part: no HEVC encoder here, {used} ran instead");
                check_decoded(&file, 75, &["V_MPEG4/ISO/AVC"], &[]);
                return false;
            }
            assert!(fell_back.is_empty(), "{fell_back:?}");
            let (marks, others) = hevc_marks(container);
            check_decoded(&file, 75, marks, others);
        }

        // The replay buffer keeps HEVC as it keeps H.264: a clip is an MP4 with an `hvc1` track.
        engine.configure_outputs(OutputConfig {
            recording_format: Container::Mp4,
            ..config.clone()
        });
        engine
            .start_replay_buffer()
            .expect("the replay buffer starts");
        pump_for(engine, 4 * SECOND);
        let before = engine.snapshot().output_report.clips_saved;
        engine.save_replay().expect("the save is requested");
        let saved = |engine: &Engine| engine.snapshot().output_report.clips_saved == before + 1;
        assert!(
            pump_until(engine, 10 * SECOND, saved),
            "the clip is reported"
        );
        engine
            .stop_replay_buffer()
            .expect("the replay buffer stops");
        let stopped = is(|outputs| outputs.replay_buffer, OutputState::Idle);
        assert!(pump_until(engine, 10 * SECOND, stopped));
        let clip = only_file(&config.clips_dir);
        check(&clip, audio, 2.95..=4.3);
        let (marks, others) = hevc_marks(Container::Mp4);
        check_decoded(&clip, 85, marks, others);
        assert!(notices(engine).is_empty(), "{:?}", notices(engine));

        // The encoder that is made again on the new device is an HEVC encoder again, and the
        // file plays through.
        device_loss_in(
            engine,
            &config,
            &dir.join("hevc"),
            audio,
            Container::Mkv,
            false,
        );
        let file = only_file(&dir.join("hevc").join("recordings-device-loss-mkv"));
        let (marks, others) = hevc_marks(Container::Mkv);
        // Six seconds less the 1.75 s without a device.
        check_decoded(&file, 100, marks, others);
        true
    }

    /// AV1: encoded where the machine has an encoder for it, and H.264 with a notice where it
    /// has none, never a failed recording.
    fn av1(engine: &mut Engine, config: &OutputConfig, dir: &Path, audio: bool) {
        let folder = dir.join("av1");
        engine.configure_outputs(OutputConfig {
            codec: VideoCodec::Av1,
            recording_dir: folder.clone(),
            ..config.clone()
        });
        engine.start_recording().expect("the recording starts");
        assert_eq!(engine.snapshot().outputs.recording, OutputState::Active);
        let told = notices(engine);
        pump_for(engine, 3 * SECOND);
        engine.stop_recording().expect("the recording stops");
        let idle = is(|outputs| outputs.recording, OutputState::Idle);
        assert!(
            pump_until(engine, 10 * SECOND, idle),
            "the file was finished"
        );
        let file = only_file(&folder);
        check(&file, audio, 2.5..=3.6);
        match &told[..] {
            [OutputNotice::EncoderFallback { used, .. }] => {
                println!("native_outputs: AV1 asked for, no AV1 encoder here: {used} ran instead");
                check_decoded(&file, 75, &["V_MPEG4/ISO/AVC"], &["V_AV1"]);
            }
            // shortcut: an AV1 file is not decoded here, the FFmpeg build has no AV1 decoder;
            // decode it with the system's when the engine is tested on a machine that encodes it.
            [] => {
                println!("native_outputs: this machine encodes AV1");
                let bytes = fs::read(&file).unwrap();
                assert!(bytes.windows(5).any(|found| found == b"V_AV1"));
            }
            told => panic!("{told:?}"),
        }
        assert_eq!(
            notices(engine),
            told,
            "the notice stays, and nothing failed"
        );
        assert_eq!(engine.encoders_in_use(), 0);
    }

    /// One destination that takes both canvases: the server gets two streams under two keys, one
    /// wide and one tall, and the vertical canvas costs an encoder only while it is streamed.
    fn both_canvases(engine: &mut Engine, config: &OutputConfig, server: &Server) {
        engine.configure_outputs(config.clone());
        engine.set_vertical_canvas(true);
        assert_eq!(
            engine.encoders_in_use(),
            0,
            "the canvas alone encodes nothing"
        );
        let output = |key: &str, canvas| StreamTarget {
            key: key.into(),
            canvas,
            ..target(6, SERVER)
        };
        let targets = vec![
            output("wide", CanvasKind::Horizontal),
            output("tall", CanvasKind::Vertical),
        ];
        engine.start_stream(targets).expect("the stream starts");
        let active = is(|outputs| outputs.stream, OutputState::Active);
        assert!(pump_until(engine, 15 * SECOND, active), "it is taken");
        pump_for(engine, 4 * SECOND);
        engine.set_vertical_canvas(false);
        assert!(
            engine.snapshot().canvases.vertical.is_some(),
            "it stays on while it is streamed"
        );
        engine.stop_stream().expect("the stop is requested");
        let idle = is(|outputs| outputs.stream, OutputState::Idle);
        assert!(pump_until(engine, 15 * SECOND, idle), "the stream stops");
        assert!(notices(engine).is_empty(), "{:?}", notices(engine));
        assert_eq!(engine.encoders_in_use(), 0);
        engine.set_vertical_canvas(false);

        for (key, tall) in [("wide", false), ("tall", true)] {
            let folder = server.received.join("live").join(key);
            let written = |_: &Engine| fs::read_dir(&folder).is_ok_and(|files| files.count() == 1);
            assert!(pump_until(engine, 5 * SECOND, written), "{key} arrived");
            pump_for(engine, SECOND / 2);
            let received = only_file(&folder);
            let url = received.to_str().expect("a UTF-8 path");
            let file = Demuxer::open(url, false, Arc::default()).expect("FFmpeg opens the file");
            let (width, height) = file.info().video.expect("a video track");
            let (video, _) = tracks(&received);
            println!("native_outputs: received {key}: {width}x{height}, {video:.3?} s");
            assert_eq!(height > width, tall, "{key}: {width}x{height}");
            assert!(video.is_some_and(|video| video > 2.0), "{key}: {video:?}");
        }
    }

    /// An HEVC stream to MediaMTX, which takes it as enhanced RTMP, read back from the
    /// server's recording.
    fn hevc_stream(engine: &mut Engine, config: &OutputConfig, server: &Server, audio: bool) {
        engine.configure_outputs(OutputConfig {
            codec: VideoCodec::Hevc,
            ..config.clone()
        });
        let hevc = StreamTarget {
            key: "hevc".into(),
            ..target(5, SERVER)
        };
        engine
            .start_stream(vec![hevc])
            .expect("the stream is requested");
        let active = is(|outputs| outputs.stream, OutputState::Active);
        assert!(
            pump_until(engine, 15 * SECOND, active),
            "the server takes the HEVC stream: {:?}",
            notices(engine)
        );
        pump_for(engine, 4 * SECOND);
        let stats = engine.stream_stats();
        println!(
            "native_outputs: HEVC stream: {} frames ({} dropped), {} bytes",
            stats.frames, stats.dropped, stats.bytes
        );
        assert!(stats.frames >= 90, "about 120 frames: {stats:?}");
        engine.stop_stream().expect("the stop is requested");
        let idle = is(|outputs| outputs.stream, OutputState::Idle);
        assert!(pump_until(engine, 15 * SECOND, idle), "the stream stops");
        assert!(notices(engine).is_empty(), "{:?}", notices(engine));
        assert_eq!(engine.encoders_in_use(), 0);

        // What MediaMTX received, as it recorded it once the publisher was gone.
        let folder = server.received.join("live").join("hevc");
        let written = |_: &Engine| fs::read_dir(&folder).is_ok_and(|files| files.count() == 1);
        assert!(pump_until(engine, 5 * SECOND, written), "MediaMTX recorded");
        pump_for(engine, SECOND / 2);
        let received = only_file(&folder);
        let (video, sound) = tracks(&received);
        println!("native_outputs: received {video:.3?} s of HEVC and {sound:.3?} s of audio");
        assert_eq!(sound.is_some(), audio);
        // MediaMTX's recording can begin a frame after the connection's first keyframe (it does
        // for H.264 after a reconnect too), and what precedes the next one does not decode: of
        // the four seconds, two are sure.
        check_decoded(&received, 60, &["hvcC"], &["avcC"]);
    }

    fn target(id: u32, url: &str) -> StreamTarget {
        StreamTarget {
            id,
            url: url.into(),
            key: KEY.into(),
            canvas: CanvasKind::Horizontal,
        }
    }

    /// A server that accepts a connection and never answers. Each connection it holds is
    /// reported on the channel.
    fn silent_server() -> (String, mpsc::Receiver<TcpStream>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
        let port = listener.local_addr().unwrap().port();
        let (held, connections) = mpsc::channel();
        thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let _ = held.send(client);
            }
        });
        (format!("rtmp://127.0.0.1:{port}/live"), connections)
    }

    fn stop_while_connecting(engine: &mut Engine, config: &OutputConfig) {
        engine.configure_outputs(config.clone());
        // Not streamed to yet: refused before anything starts.
        let srt = engine.start_stream(vec![target(9, "srt://127.0.0.1:9000")]);
        assert!(srt.is_err(), "SRT is not streamed to yet");
        assert_eq!(engine.snapshot().outputs.stream, OutputState::Idle);

        let (url, connections) = silent_server();
        engine
            .start_stream(vec![target(3, &url)])
            .expect("the stream is requested");
        assert_eq!(engine.snapshot().outputs.stream, OutputState::Starting);
        // Held open, never answered, until the end of this function.
        let _held = connections
            .recv_timeout(10 * SECOND)
            .expect("the destination connects");
        pump_for(engine, SECOND);
        assert_eq!(engine.snapshot().outputs.stream, OutputState::Starting);
        let asked = Instant::now();
        engine.stop_stream().expect("the stop is requested");
        let took = asked.elapsed();
        assert!(
            took < SECOND / 2,
            "the stop waited {took:?} for the connection"
        );
        // The attempt is abandoned at once: its thread is not waited for.
        assert_eq!(engine.snapshot().outputs.stream, OutputState::Idle);
        println!(
            "native_outputs: a stop while connecting returned in {:.3} s",
            took.as_secs_f32()
        );
        pump_for(engine, SECOND);
        assert!(notices(engine).is_empty(), "{:?}", notices(engine));
        assert_eq!(engine.encoders_in_use(), 0);
    }

    fn listening() -> bool {
        TcpStream::connect_timeout(&"127.0.0.1:1935".parse().unwrap(), SECOND).is_ok()
    }

    /// MediaMTX, started by the test with its recording on.
    struct Server {
        program: PathBuf,
        received: PathBuf,
        config: PathBuf,
        child: std::cell::RefCell<Child>,
    }

    impl Server {
        fn start(program: &Path, received: &Path) -> Self {
            // Its own configuration, not whatever lies next to the program: a MediaMTX without
            // one (Homebrew's) has no paths and refuses every publisher. RTMP only and on this
            // machine only: what listens to the network makes Windows Firewall ask its user, and
            // its QUIC server writes a certificate into the folder the test runs in.
            let config = received.with_file_name("mediamtx.yml");
            let settings = "rtmp: yes\nrtmpAddress: 127.0.0.1:1935\nrtsp: no\nhls: no\n\
                            webrtc: no\nsrt: no\nmoq: no\npaths:\n  all_others:\n";
            fs::write(&config, settings).expect("the configuration is written");
            let server = Self {
                program: program.to_owned(),
                received: received.to_owned(),
                config: config.clone(),
                child: std::cell::RefCell::new(Self::spawn(program, &config, received)),
            };
            server.wait_until_listening();
            server
        }

        fn spawn(program: &Path, config: &Path, received: &Path) -> Child {
            let record = received.join("%path/%Y-%m-%d_%H-%M-%S-%f");
            Command::new(program)
                .arg(config)
                .env("MTX_PATHDEFAULTS_RECORD", "yes")
                .env("MTX_PATHDEFAULTS_RECORDPATH", record)
                .env("MTX_PATHDEFAULTS_RECORDFORMAT", "fmp4")
                .env("MTX_LOGLEVEL", "warn")
                .stdout(Stdio::null())
                .spawn()
                .expect("MediaMTX starts")
        }

        fn wait_until_listening(&self) {
            let until = Instant::now() + 10 * SECOND;
            while !listening() {
                assert!(Instant::now() < until, "MediaMTX does not listen on 1935");
                thread::sleep(Duration::from_millis(50));
            }
        }

        fn kill(&self) {
            let mut child = self.child.borrow_mut();
            let _ = child.kill();
            let _ = child.wait();
        }

        fn restart(&self) {
            *self.child.borrow_mut() = Self::spawn(&self.program, &self.config, &self.received);
            self.wait_until_listening();
        }

        fn stop(self) {
            self.kill();
        }
    }

    /// A test that panics does not leave MediaMTX running.
    impl Drop for Server {
        fn drop(&mut self) {
            self.kill();
        }
    }

    fn stream(engine: &mut Engine, config: &OutputConfig, server: Option<&Server>, audio: bool) {
        engine.configure_outputs(config.clone());
        engine
            .start_stream(vec![target(1, SERVER), target(2, NOWHERE)])
            .expect("the stream is requested");
        assert_eq!(engine.snapshot().outputs.stream, OutputState::Starting);
        let active = is(|outputs| outputs.stream, OutputState::Active);
        assert!(
            pump_until(engine, 15 * SECOND, &active),
            "the server takes the stream"
        );
        // Nothing listens there: refused, with FFmpeg's code. Windows retries a refused connect
        // for longer than FFmpeg waits, so there it times out.
        let reason = match cfg!(windows) {
            true => OutputFailure::TimedOut,
            false => OutputFailure::ConnectionRefused,
        };
        let refused = |engine: &Engine| {
            matches!(
                notices(engine)[..],
                [OutputNotice::StreamFailed {
                    destination: 2,
                    canvas: CanvasKind::Horizontal,
                    reason: got,
                    code: Some(_),
                }] if got == reason
            )
        };
        assert!(
            pump_until(engine, 15 * SECOND, refused),
            "{:?}",
            notices(engine)
        );
        let failed = notices(engine)[0].clone();
        assert_eq!(engine.snapshot().outputs.stream, OutputState::Active);

        // A recording at the stream's quality has a video encoder of its own while the stream's
        // bitrate may go down ("Lower bitrate when congested", on by default), and the AAC
        // encoder of the stream.
        assert!(config.lower_bitrate_when_congested);
        engine.configure_outputs(OutputConfig {
            recording_dir: config.recording_dir.join("while-streaming"),
            ..config.clone()
        });
        engine.start_recording().expect("the recording starts");
        assert_eq!(engine.encoders_in_use(), 2 + usize::from(audio));
        pump_for(engine, 3 * SECOND);
        engine.stop_recording().expect("the recording stops");
        let stats = engine.stream_stats();
        println!(
            "native_outputs: stream: {} frames ({} dropped), {} bytes",
            stats.frames, stats.dropped, stats.bytes
        );
        assert!(
            stats.frames >= 60,
            "about 90 frames in three seconds: {stats:?}"
        );
        assert!(stats.bytes > 10_000, "{stats:?}");

        // The graphics device goes: the connection stays, and frames go on after the gap.
        let resets = engine.render_stats().expect("the backend runs").resets;
        engine.lose_graphics_device(OUTAGE);
        let down = |engine: &Engine| engine.snapshot().outputs.stream != OutputState::Active;
        assert!(
            !pump_until(engine, 4 * SECOND, down),
            "the stream stays up over a device that goes"
        );
        assert_eq!(engine.render_stats().unwrap().resets, resets + 1);
        let sent = engine.stream_stats().frames - stats.frames;
        println!("native_outputs: stream: {sent} frames in the 4 s around a device loss");
        // Four seconds less the 1.75 s without a device.
        assert!(
            (45..=75).contains(&sent),
            "the stream gets frames again: {sent}"
        );
        assert_eq!(notices(engine), std::slice::from_ref(&failed));

        if let Some(server) = server {
            server.kill();
            let reconnecting = is(|outputs| outputs.stream, OutputState::Reconnecting);
            assert!(
                pump_until(engine, 15 * SECOND, reconnecting),
                "the drop is noticed"
            );
            let trying = OutputNotice::StreamReconnecting {
                destination: 1,
                canvas: CanvasKind::Horizontal,
            };
            assert!(notices(engine).contains(&trying), "{:?}", notices(engine));
            let dropped = Instant::now();
            pump_for(engine, SECOND);
            server.restart();
            assert!(
                pump_until(engine, 30 * SECOND, &active),
                "the stream reconnects"
            );
            println!(
                "native_outputs: Reconnecting → Active {:.1} s after the server went",
                dropped.elapsed().as_secs_f32()
            );
            pump_for(engine, 3 * SECOND);
        }

        let asked = Instant::now();
        engine.stop_stream().expect("the stop is requested");
        assert!(asked.elapsed() < SECOND / 2);
        assert_eq!(engine.snapshot().outputs.stream, OutputState::Stopping);
        let both = |engine: &Engine| {
            let outputs = engine.snapshot().outputs;
            outputs.stream == OutputState::Idle && outputs.recording == OutputState::Idle
        };
        assert!(pump_until(engine, 15 * SECOND, both), "the stream stops");
        println!(
            "native_outputs: stream stopped in {:.2} s",
            asked.elapsed().as_secs_f32()
        );
        assert_eq!(
            notices(engine),
            [failed],
            "a clean stop reports nothing new"
        );
        assert_eq!(engine.encoders_in_use(), 0);
        let total = engine.stream_stats();
        assert!(
            total.frames >= stats.frames && total.bytes >= stats.bytes,
            "the totals stay when the destinations are gone: {total:?}"
        );

        let Some(server) = server else {
            return;
        };
        let received = received(server);
        let keyed = received
            .iter()
            .all(|path| path.to_string_lossy().contains(KEY));
        assert!(
            keyed && received.len() >= 2,
            "a file for each connection, under the key's path"
        );
        for path in &received {
            let (video, sound) = tracks(path);
            println!("native_outputs: received {video:.3?} s of video and {sound:.3?} s of audio");
            assert!(video.is_some_and(|video| video > 1.0), "{path:?}");
            assert_eq!(sound.is_some(), audio, "{path:?}");
        }
    }

    /// What MediaMTX received, as it recorded it: one file per connection.
    fn received(server: &Server) -> Vec<PathBuf> {
        let mut received = Vec::new();
        let mut folders = vec![server.received.clone()];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(&folder).into_iter().flatten().flatten() {
                match entry.path() {
                    path if path.is_dir() => folders.push(path),
                    path => received.push(path),
                }
            }
        }
        received.sort();
        println!("native_outputs: MediaMTX recorded {received:?}");
        received
    }

    /// A stream with a stream delay: the server gets it the delay after its start and no faster
    /// than it was encoded, a reconnect goes on with what is held, a stop sends what is held at its
    /// pace and nothing captured after it, and "Stop now" drops what is held.
    fn delayed_stream(engine: &mut Engine, config: &OutputConfig, server: &Server) {
        const DELAY: Duration = Duration::from_secs(5);
        const DELAYED: &str = "delayed";
        engine.configure_outputs(OutputConfig {
            stream_delay_seconds: DELAY.as_secs() as u32,
            ..config.clone()
        });
        let target = StreamTarget {
            key: DELAYED.into(),
            ..target(1, SERVER)
        };
        let asked = Instant::now();
        engine
            .start_stream(vec![target])
            .expect("the stream starts");
        let active = is(|outputs| outputs.stream, OutputState::Active);
        pump_for(engine, DELAY - SECOND);
        assert_eq!(engine.snapshot().outputs.stream, OutputState::Starting);
        assert_eq!(engine.stream_stats().frames, 0, "nothing is sent yet");
        assert!(
            pump_until(engine, 10 * SECOND, &active),
            "the server takes the delayed stream"
        );
        let live = asked.elapsed();
        println!(
            "native_outputs: a stream delayed by {DELAY:?} reached the server {:.2} s after its start",
            live.as_secs_f32()
        );
        assert!(live >= DELAY && live < DELAY + 3 * SECOND, "{live:?}");
        pump_for(engine, 3 * SECOND);
        let sent = engine.stream_stats().frames;
        println!("native_outputs: delayed stream: {sent} frames in its first 3 s on the server");
        assert!(
            (60..=120).contains(&sent),
            "about 90 frames, not the 150 that are held as well: {sent}"
        );

        server.kill();
        let reconnecting = is(|outputs| outputs.stream, OutputState::Reconnecting);
        assert!(
            pump_until(engine, 15 * SECOND, reconnecting),
            "the drop is noticed"
        );
        pump_for(engine, SECOND);
        server.restart();
        assert!(
            pump_until(engine, 30 * SECOND, &active),
            "the delayed stream reconnects"
        );
        pump_for(engine, 3 * SECOND);

        let stopped = Instant::now();
        let ran = asked.elapsed();
        let before = engine.stream_stats().frames;
        engine.stop_stream().expect("the stop is requested");
        let outputs = engine.snapshot().outputs;
        assert_eq!(outputs.stream, OutputState::Stopping);
        // A second more at most: the first frame's encoder warmed up, and the rest keep its pace.
        assert!(
            (4..=6).contains(&outputs.stream_finishing_seconds),
            "the delay's seconds are still to send: {}",
            outputs.stream_finishing_seconds
        );
        pump_for(engine, 2 * SECOND);
        let outputs = engine.snapshot().outputs;
        assert_eq!(outputs.stream, OutputState::Stopping, "still sending");
        assert!(
            (2..=4).contains(&outputs.stream_finishing_seconds),
            "counted down: {}",
            outputs.stream_finishing_seconds
        );
        let idle = is(|outputs| outputs.stream, OutputState::Idle);
        assert!(pump_until(engine, 8 * SECOND, &idle), "the stream stops");
        let finished = stopped.elapsed();
        let total = engine.stream_stats().frames;
        println!(
            "native_outputs: delayed stream finished in {:.2} s, {total} frames sent in {:.1} s",
            finished.as_secs_f32(),
            ran.as_secs_f32()
        );
        assert!(finished >= DELAY - SECOND, "at its pace: {finished:?}");
        assert_eq!(engine.snapshot().outputs.stream_finishing_seconds, 0);
        // The held five seconds went out as well, and nothing from after the stop.
        let held = (total - before) as f64;
        let expected = DELAY.as_secs_f64() * f64::from(FPS);
        assert!(
            (expected - 20.0..=expected + 15.0).contains(&held),
            "{held} frames after the stop, about {expected}"
        );

        // Stop now: what is held is dropped and the connection closed at once.
        const CUT: &str = "cut";
        let cut = StreamTarget {
            key: CUT.into(),
            ..self::target(1, SERVER)
        };
        engine.start_stream(vec![cut]).expect("the stream starts");
        assert!(
            pump_until(engine, 10 * SECOND, &active),
            "the server takes it"
        );
        pump_for(engine, SECOND);
        engine.stop_stream().expect("the stop is requested");
        assert!(engine.snapshot().outputs.stream_finishing_seconds >= 4);
        let cut = Instant::now();
        engine.stop_stream_now().expect("stop now is requested");
        assert_eq!(engine.snapshot().outputs.stream_finishing_seconds, 0);
        assert!(
            pump_until(engine, 2 * SECOND, &idle),
            "the stream stops at once"
        );
        println!(
            "native_outputs: stop now closed the delayed stream in {:.2} s",
            cut.elapsed().as_secs_f32()
        );

        let received = received(server);
        let named = |key: &'static str| move |path: &&PathBuf| path.to_string_lossy().contains(key);
        assert!(
            received.iter().filter(named(CUT)).count() <= 1,
            "at most one connection for the stream stopped at once"
        );
        let received: Vec<_> = received.iter().filter(named(DELAYED)).collect();
        assert_eq!(received.len(), 2, "a file for each connection");
        for path in received {
            let (video, _) = tracks(path);
            println!("native_outputs: received {video:.3?} s of delayed video");
            assert!(video.is_some_and(|video| video > 1.0), "{path:?}");
        }
    }

    /// The replay buffer, then a stream at the same quality, as Go Live starts them: with "Lower
    /// bitrate when congested" on the stream gets a video encoder of its own, off it shares the
    /// buffer's. Either way they share the AAC encoder.
    fn own_encoder(engine: &mut Engine, config: &OutputConfig, audio: bool) {
        for (congestion, videos) in [(true, 2), (false, 1)] {
            engine.configure_outputs(OutputConfig {
                lower_bitrate_when_congested: congestion,
                ..config.clone()
            });
            engine
                .start_replay_buffer()
                .expect("the replay buffer starts");
            let (url, connections) = silent_server();
            engine
                .start_stream(vec![target(4, &url)])
                .expect("the stream is requested");
            let _held = connections
                .recv_timeout(10 * SECOND)
                .expect("the destination connects");
            assert_eq!(
                engine.encoders_in_use(),
                videos + usize::from(audio),
                "lower bitrate when congested: {congestion}"
            );
            engine.stop_stream().expect("the stop is requested");
            engine
                .stop_replay_buffer()
                .expect("the replay buffer stops");
            let idle = |engine: &Engine| {
                let outputs = engine.snapshot().outputs;
                outputs.stream == OutputState::Idle && outputs.replay_buffer == OutputState::Idle
            };
            assert!(pump_until(engine, 10 * SECOND, idle));
            assert_eq!(engine.encoders_in_use(), 0);
        }
        println!(
            "native_outputs: a congestion-adapted stream encodes apart from the replay buffer"
        );
    }

    /// Quitting while a destination connects and a recording runs.
    fn quit_while_connecting(mut engine: Engine, config: &OutputConfig, dir: &Path, audio: bool) {
        let folder = dir.join("recordings-at-quit");
        engine.configure_outputs(OutputConfig {
            recording_dir: folder.clone(),
            ..config.clone()
        });
        let (url, connections) = silent_server();
        engine
            .start_stream(vec![target(4, &url)])
            .expect("the stream is requested");
        engine.start_recording().expect("the recording starts");
        let _held = connections
            .recv_timeout(10 * SECOND)
            .expect("the destination connects");
        pump_for(&mut engine, 2 * SECOND);
        assert_eq!(engine.snapshot().outputs.stream, OutputState::Starting);
        let asked = Instant::now();
        engine.stop_media();
        let took = asked.elapsed();
        println!(
            "native_outputs: quit while a stream connects: {:.2} s",
            took.as_secs_f32()
        );
        assert!(took < 3 * SECOND, "quitting waited {took:?}");
        check(&only_file(&folder), audio, 1.5..=3.0);
    }

    /// Just enough of Matroska and MP4 to say how long each track is.
    mod media {
        /// (is video, seconds) of each track of a Matroska file: from its first block's time to
        /// its last block's end, audio as a player plays it (its codec delay taken off).
        pub fn matroska(bytes: &[u8]) -> Vec<(bool, f64)> {
            tracks(bytes)
                .into_iter()
                .map(|track| (track.0, track.1))
                .collect()
        }

        /// The longest time between two video blocks of a Matroska file that follow each
        /// other, in seconds, and how many of its video blocks are keyframes.
        pub fn video_gap(bytes: &[u8]) -> (f64, usize) {
            let video = tracks(bytes).into_iter().find(|track| track.0);
            let (_, _, times, keyframes) = video.expect("a video track");
            let gap = times.windows(2).map(|pair| pair[1] - pair[0]).max();
            (gap.unwrap_or(0) as f64 / 1000.0, keyframes)
        }

        /// Each track of a Matroska file: whether it is video, its seconds, when each of its
        /// blocks is played (milliseconds) and how many of them are keyframes.
        fn tracks(bytes: &[u8]) -> Vec<(bool, f64, Vec<i64>, usize)> {
            let segment = find(&elements(bytes), 0x1853_8067).expect("a segment");
            let children = elements(segment);
            let tracks = elements(find(&children, 0x1654_AE6B).expect("tracks"));
            // (number, video, codec delay ms, block times, keyframes)
            let mut found: Vec<(u64, bool, i64, Vec<i64>, usize)> = tracks
                .iter()
                .map(|(_, entry)| {
                    let fields = elements(entry);
                    let number = find(&fields, 0xD7).map_or(0, uint);
                    let video = find(&fields, 0x83).map(uint) == Some(1);
                    let delay = find(&fields, 0x56AA).map_or(0, uint) as i64 / 1_000_000;
                    (number, video, delay, Vec::new(), 0)
                })
                .collect();
            for (id, cluster) in &children {
                if *id != 0x1F43_B675 {
                    continue;
                }
                let blocks = elements(cluster);
                let time = find(&blocks, 0xE7).map_or(0, uint) as i64;
                for (_, block) in blocks.iter().filter(|(id, _)| *id == 0xA3) {
                    let number = u64::from(block[0] & 0x7F);
                    let relative = i64::from(i16::from_be_bytes([block[1], block[2]]));
                    if let Some(track) = found.iter_mut().find(|track| track.0 == number) {
                        track.3.push(time + relative - track.2);
                        track.4 += usize::from(block[3] & 0x80 != 0);
                    }
                }
            }
            found
                .into_iter()
                .filter_map(|(_, video, _, times, keyframes)| {
                    let length = if video { 1000.0 / 30.0 } else { 1024.0 / 48.0 };
                    let (first, last) = (times.iter().min()?, times.iter().max()?);
                    let span = (last - first) as f64 + length;
                    Some((video, span / 1000.0, times, keyframes))
                })
                .collect()
        }

        /// (is video, seconds) of each track of an MP4 or MOV file, fragmented or not: the sum of
        /// its samples' durations.
        pub fn mp4(bytes: &[u8]) -> Vec<(bool, f64)> {
            let top = boxes(bytes);
            let moov = find_box(&top, b"moov").expect("a moov box");
            let moov = boxes(moov);
            // (track id, video, timescale, ticks, default duration)
            let mut tracks: Vec<(u32, bool, u32, u64, u32)> = Vec::new();
            for (_, trak) in moov.iter().filter(|(kind, _)| kind == b"trak") {
                let trak = boxes(trak);
                let tkhd = find_box(&trak, b"tkhd").expect("tkhd");
                let id = be32(tkhd, if tkhd[0] == 1 { 20 } else { 12 });
                let mdia = boxes(find_box(&trak, b"mdia").expect("mdia"));
                let mdhd = find_box(&mdia, b"mdhd").expect("mdhd");
                let timescale = be32(mdhd, if mdhd[0] == 1 { 20 } else { 12 });
                let handler = &find_box(&mdia, b"hdlr").expect("hdlr")[8..12];
                if handler != b"vide" && handler != b"soun" {
                    continue;
                }
                // Samples in the moov itself: `stts` of a file that is not fragmented.
                let stbl = find_box(&mdia, b"minf")
                    .map(boxes)
                    .and_then(|minf| find_box(&minf, b"stbl").map(boxes))
                    .and_then(|stbl| find_box(&stbl, b"stts").map(<[u8]>::to_vec));
                let ticks = stbl.map_or(0, |stts| {
                    (0..be32(&stts, 4) as usize)
                        .map(|entry| {
                            let at = 8 + entry * 8;
                            u64::from(be32(&stts, at)) * u64::from(be32(&stts, at + 4))
                        })
                        .sum()
                });
                tracks.push((id, handler == b"vide", timescale, ticks, 0));
            }
            if let Some(mvex) = find_box(&moov, b"mvex") {
                for (_, trex) in boxes(mvex).iter().filter(|(kind, _)| kind == b"trex") {
                    let id = be32(trex, 4);
                    if let Some(track) = tracks.iter_mut().find(|track| track.0 == id) {
                        track.4 = be32(trex, 12);
                    }
                }
            }
            for (_, moof) in top.iter().filter(|(kind, _)| kind == b"moof") {
                for (_, traf) in boxes(moof).iter().filter(|(kind, _)| kind == b"traf") {
                    let traf = boxes(traf);
                    let tfhd = find_box(&traf, b"tfhd").expect("tfhd");
                    let flags = be32(tfhd, 0) & 0xFF_FFFF;
                    let id = be32(tfhd, 4);
                    let Some(track) = tracks.iter_mut().find(|track| track.0 == id) else {
                        continue;
                    };
                    let mut at = 8;
                    at += if flags & 0x01 != 0 { 8 } else { 0 };
                    at += if flags & 0x02 != 0 { 4 } else { 0 };
                    let default = match flags & 0x08 {
                        0 => track.4,
                        _ => be32(tfhd, at),
                    };
                    for (_, trun) in traf.iter().filter(|(kind, _)| kind == b"trun") {
                        let flags = be32(trun, 0) & 0xFF_FFFF;
                        let count = be32(trun, 4) as usize;
                        let mut at = 8;
                        at += if flags & 0x01 != 0 { 4 } else { 0 };
                        at += if flags & 0x04 != 0 { 4 } else { 0 };
                        let fields = [0x100, 0x200, 0x400, 0x800];
                        let per_sample = fields.iter().filter(|field| flags & **field != 0).count();
                        for sample in 0..count {
                            let duration = match flags & 0x100 {
                                0 => default,
                                _ => be32(trun, at + sample * per_sample * 4),
                            };
                            track.3 += u64::from(duration);
                        }
                    }
                }
            }
            tracks
                .into_iter()
                .map(|(_, video, timescale, ticks, _)| (video, ticks as f64 / f64::from(timescale)))
                .collect()
        }

        fn be32(bytes: &[u8], at: usize) -> u32 {
            u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap())
        }

        /// The boxes in `bytes`: kind and body.
        fn boxes(mut bytes: &[u8]) -> Vec<([u8; 4], &[u8])> {
            let mut found = Vec::new();
            while bytes.len() >= 8 {
                let size = be32(bytes, 0) as usize;
                let kind: [u8; 4] = bytes[4..8].try_into().unwrap();
                let (header, size) = match size {
                    0 => (8, bytes.len()),
                    1 => (
                        16,
                        u64::from_be_bytes(bytes[8..16].try_into().unwrap()) as usize,
                    ),
                    size => (8, size),
                };
                // A box cut off by the end of the file: what there is of it.
                let size = size.min(bytes.len());
                found.push((kind, &bytes[header.min(size)..size]));
                bytes = &bytes[size.max(8)..];
            }
            found
        }

        fn find_box<'a>(boxes: &[([u8; 4], &'a [u8])], kind: &[u8; 4]) -> Option<&'a [u8]> {
            boxes
                .iter()
                .find(|(known, _)| known == kind)
                .map(|(_, body)| *body)
        }

        /// The EBML elements in `bytes`, one level: id and data.
        fn elements(mut bytes: &[u8]) -> Vec<(u32, &[u8])> {
            let mut found = Vec::new();
            while !bytes.is_empty() {
                let id_length = bytes[0].leading_zeros() as usize + 1;
                let id = bytes[..id_length]
                    .iter()
                    .fold(0u32, |id, byte| id << 8 | u32::from(*byte));
                let size_length = bytes[id_length].leading_zeros() as usize + 1;
                let sized = &bytes[id_length..id_length + size_length];
                let mut size = u64::from(sized[0]) & (0xFF >> size_length);
                for byte in &sized[1..] {
                    size = size << 8 | u64::from(*byte);
                }
                let start = id_length + size_length;
                let unknown = size == (1 << (7 * size_length)) - 1;
                let end = if unknown {
                    bytes.len()
                } else {
                    (start + size as usize).min(bytes.len())
                };
                found.push((id, &bytes[start..end]));
                bytes = &bytes[end..];
            }
            found
        }

        fn find<'a>(elements: &[(u32, &'a [u8])], id: u32) -> Option<&'a [u8]> {
            elements
                .iter()
                .find(|(known, _)| *known == id)
                .map(|(_, data)| *data)
        }

        fn uint(data: &[u8]) -> u64 {
            data.iter()
                .fold(0, |value, byte| value << 8 | u64::from(*byte))
        }
    }
}
