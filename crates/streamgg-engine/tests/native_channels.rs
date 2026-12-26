//! The channel layouts of the mix (Settings › Audio › Channels) in real recordings: for each of
//! them the engine starts with it, records a made-up device with six channels (eight for 7.1), and the file is read
//! back. Its header has the right channel count, and FFmpeg, which none of the encoding went
//! through, decodes every channel with the sound that belongs on its speaker.
//!
//! Nothing is captured: the mixer hears `Engine::use_synthetic_audio`'s device. Run it with
//! `cargo test -p streamgg-engine --test native_channels`.

mod common;

fn main() {
    #[cfg(any(windows, target_os = "macos"))]
    native::run();
}

#[cfg(any(windows, target_os = "macos"))]
mod native {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use serde_json::json;
    use streamgg_engine::{
        ChannelLayout, Container, Engine, MediaConfig, NewSource, OutputConfig, OutputState,
        SourceKind,
    };
    use streamgg_ffmpeg::{Decoded, Demuxer};

    use super::common::{Matroska, TempDir, pump_for, pump_until};

    /// The device's channel `n` (from 1: front left, front right, centre, LFE, back left, back
    /// right, side left, side right) plays `n` times this, low enough for an LFE channel.
    const HZ: f64 = 30.0;
    const AMPLITUDE: f64 = 0.1;

    /// The channels of the device that are heard in each channel of the file.
    fn heard(layout: ChannelLayout) -> Vec<Vec<usize>> {
        use ChannelLayout::*;
        let all: &[&[usize]] = match (layout, layout.encoded()) {
            // The front pair of a device with more, and for a mono file both together.
            (Mono, _) => &[&[1, 2]],
            (Stereo, _) => &[&[1], &[2]],
            // In a 5.1 file, with nothing in the centre and at the back.
            (TwoPointOne, _) => &[&[1, 3, 5], &[2, 3, 6], &[], &[4], &[], &[]],
            (Four, Four) => &[&[1], &[2], &[3], &[5, 6]],
            // Windows encodes 4.0 as 5.1.
            (Four, _) => &[&[1], &[2], &[3], &[], &[5, 6], &[5, 6]],
            (FourPointOne, _) => &[&[1], &[2], &[3], &[4], &[5, 6], &[5, 6]],
            (SevenPointOne, SevenPointOne) => &[&[1], &[2], &[3], &[4], &[5], &[6], &[7], &[8]],
            // Windows encodes 7.1 as 5.1.
            (SevenPointOne, _) => &[&[1], &[2], &[3], &[4], &[5, 7], &[6, 8]],
            _ => &[&[1], &[2], &[3], &[4], &[5], &[6]],
        };
        all.iter().map(|channels| channels.to_vec()).collect()
    }

    pub fn run() {
        let dir = TempDir(
            std::env::temp_dir().join(format!("streamgg-native-channels-{}", std::process::id())),
        );
        for layout in ChannelLayout::ALL {
            let file = record(&dir.0, layout, Container::Mkv);
            let read = Matroska::read(&std::fs::read(&file).unwrap()).expect("a Matroska file");
            let channels = layout.encoded().channels();
            assert_eq!(read.channels, [channels as u64], "{layout:?}");
            check(&file, layout);
        }
        // FFmpeg's muxer, which MP4 and MOV recordings, clips and streams go through.
        let layout = ChannelLayout::FivePointOne;
        let file = record(&dir.0, layout, Container::Mp4);
        let bytes = std::fs::read(&file).unwrap();
        let entry = bytes.windows(4).position(|name| name == b"mp4a").unwrap();
        assert_eq!(
            bytes[entry + 20..entry + 22],
            [0, 6],
            "the sample entry's channels"
        );
        check(&file, layout);
        println!("native_channels: ok");
    }

    /// The channels of the device that is recorded.
    fn device(layout: ChannelLayout) -> usize {
        layout.channels().max(6)
    }

    /// Two seconds of the device, with the mix in `layout`.
    fn record(dir: &Path, layout: ChannelLayout, container: Container) -> PathBuf {
        let dir = dir.join(format!("{layout:?}-{}", container.extension()));
        let mut engine = Engine::open(dir.join("collections"), |_| {}).expect("the engine opens");
        let recordings = dir.join("recordings");
        engine
            .start_media(MediaConfig {
                fps: 30,
                recording_dir: recordings.clone(),
                browser_data_dir: dir.join("browser"),
                channels: layout,
            })
            .expect("the native engine starts");
        engine.use_synthetic_audio().expect("a made-up device");
        let settings = json!({ "test_tone_hz": HZ, "test_channels": device(layout) });
        let source = NewSource {
            kind: SourceKind::AudioInput,
            name: "Surround".into(),
            settings: settings.as_object().cloned().unwrap(),
            tipgg_widget: None,
        };
        let scene = engine.program_scene();
        engine.create_source(Some(scene), source).expect("a source");
        engine.configure_outputs(OutputConfig {
            recording_format: container,
            audio_kbps: 320,
            ..OutputConfig::in_folder(recordings.clone())
        });
        engine.start_recording().expect("the recording starts");
        pump_for(&mut engine, Duration::from_secs(2));
        engine.stop_recording().expect("the recording stops");
        let idle = |engine: &Engine| engine.snapshot().outputs.recording == OutputState::Idle;
        assert!(pump_until(&mut engine, Duration::from_secs(10), idle));
        let files = std::fs::read_dir(&recordings).unwrap();
        let files: Vec<_> = files.map(|entry| entry.unwrap().path()).collect();
        assert_eq!(files.len(), 1, "{files:?}");
        files.into_iter().next().unwrap()
    }

    /// Decodes `file` and looks for the device's tones in each of its channels.
    fn check(file: &Path, layout: ChannelLayout) {
        // The WAVE channel mask of what is in the file.
        let (mask, channels) = match layout.encoded() {
            // Mono comes out of the demuxer on both sides.
            ChannelLayout::Mono | ChannelLayout::Stereo => (0x3, 2),
            ChannelLayout::Four => (0x107, 4),
            ChannelLayout::SevenPointOne => (0x63f, 8),
            _ => (0x3f, 6),
        };
        let mut demuxer = Demuxer::open(
            file.to_str().unwrap(),
            false,
            Arc::new(AtomicBool::new(false)),
        )
        .expect("the file opens");
        demuxer.set_channel_mask(mask);
        let mut samples = Vec::new();
        while let Some(decoded) = demuxer.decode_next().expect("the file decodes") {
            if let Decoded::Audio(frame) = decoded {
                samples.extend(frame.samples);
            }
        }
        // Tenths of a second, whole periods of every tone. The median of them is what is heard: a
        // machine that stalls loses some of the sound, and those tenths with it.
        let tenths: Vec<_> = samples.chunks_exact(4_800 * channels).collect();
        assert!(tenths.len() >= 10, "a second of sound");
        // How loud the device's channel `n` is in a channel of the file: 1 is as it was.
        let level = |channel: usize, n: usize| {
            let step = std::f64::consts::TAU * HZ * n as f64 / 48_000.0;
            let mut levels: Vec<f64> = tenths
                .iter()
                .map(|tenth| {
                    let sound = tenth.iter().skip(channel).step_by(channels).enumerate();
                    let (sin, cos) = sound.fold((0.0, 0.0), |(sin, cos), (at, sample)| {
                        let (s, c) = (step * at as f64).sin_cos();
                        (sin + s * f64::from(*sample), cos + c * f64::from(*sample))
                    });
                    f64::hypot(sin, cos) / 2_400.0 / AMPLITUDE
                })
                .collect();
            levels.sort_by(f64::total_cmp);
            levels[levels.len() / 2]
        };
        let wanted = heard(layout);
        for channel in 0..channels {
            let levels: Vec<f64> = (1..=device(layout)).map(|n| level(channel, n)).collect();
            println!("native_channels: {layout:?}, channel {channel}: {levels:.2?}");
            let wanted = &wanted[channel.min(wanted.len() - 1)];
            for (n, level) in (1..).zip(levels) {
                assert_eq!(
                    level > 0.3,
                    wanted.contains(&n),
                    "{layout:?}, {channel}, {n}"
                );
                // Alone in its channel, it is as loud as it was.
                assert!(level < 0.1 || wanted.len() > 1 || (level - 1.0).abs() < 0.15);
            }
        }
    }
}
