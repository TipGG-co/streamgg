//! Starting the stream and recordings with what Settings says: the destinations, their keys from
//! the keychain and the output settings. A view
//! stops an output, lists encoders or measures the upload with one engine or `upload_test` call.

use streamgg_engine::{
    CanvasKind, CanvasSize, Container, EncoderPreset as Preset, Engine, MEDIA_BACKEND_AVAILABLE,
    OutputConfig, RecordingQuality as Quality, RecordingSplit, ScaleFilter, StreamTarget,
    VideoCodec,
};

use crate::services::db::Store;
use crate::services::engine::EngineService;
use crate::services::error::ServiceError;
use crate::services::keychain::{self, KeychainError};
use crate::services::settings::{
    DownscaleFilter, EncoderPreset, OutputSettings, RateControl, RecordingFormat, RecordingQuality,
    SplitRecording, StreamDestination, StreamKey, StreamService, StreamSettings, VideoEncoder,
    VideoSettings,
};

/// Why the saved destinations cannot be streamed to. It names the destination and never
/// carries a key.
#[derive(Debug, thiserror::Error)]
pub enum StreamTargetError {
    #[error("add a stream destination in Settings › Stream first")]
    NoDestinations,
    #[error("every stream destination is off; turn one on in Go Live")]
    AllOff,
    #[error("stream destination {id} ({service:?}) has the same stream key for both canvases")]
    SameKey { id: u32, service: StreamService },
    #[error("stream destination {id} ({service:?}) has no server address")]
    NoServer { id: u32, service: StreamService },
    #[error("stream destination {id} ({service:?}) has no stream key")]
    NoKey { id: u32, service: StreamService },
    #[error(transparent)]
    Keychain(#[from] KeychainError),
}

impl From<StreamTargetError> for ServiceError {
    fn from(error: StreamTargetError) -> Self {
        match error {
            StreamTargetError::Keychain(error) => error.into(),
            // `invalid` is the kind whose message the UI shows: it says which destination.
            error => Self::invalid(error.to_string()),
        }
    }
}

/// Where a stream goes: each canvas of every destination that is on, with its key from `key` (the
/// keychain). An output without a key is skipped, as the Go Live page says; one with a key that
/// cannot be streamed to is an error, never left out silently, and so is having none left.
pub fn stream_targets(
    destinations: &[StreamDestination],
    key: impl Fn(u32, StreamKey) -> Result<Option<String>, KeychainError>,
) -> Result<Vec<StreamTarget>, StreamTargetError> {
    if destinations.is_empty() {
        return Err(StreamTargetError::NoDestinations);
    }
    let Some(first) = destinations.iter().find(|d| d.enabled) else {
        return Err(StreamTargetError::AllOff);
    };
    let keyed: Vec<(&StreamDestination, CanvasKind, StreamKey)> = destinations
        .iter()
        .flat_map(|d| d.outputs().into_iter().map(move |output| (d, output)))
        .filter_map(|(d, (canvas, key))| Some((d, canvas, key?)))
        .collect();
    if keyed.is_empty() {
        return Err(StreamTargetError::NoKey {
            id: first.id,
            service: first.service,
        });
    }
    // Everything that can be wrong without a key comes first, so a setup that cannot go live
    // takes no key out of the keychain.
    for (destination, ..) in &keyed {
        if destination.server_url.is_empty() {
            return Err(StreamTargetError::NoServer {
                id: destination.id,
                service: destination.service,
            });
        }
    }
    let mut targets: Vec<StreamTarget> = Vec::with_capacity(keyed.len());
    for (destination, canvas, which) in keyed {
        let (id, service) = (destination.id, destination.service);
        let key = key(id, which)?.ok_or(StreamTargetError::NoKey { id, service })?;
        // Two streams on one key take each other down. Saving a key refuses this; a key changed outside the app may not.
        if targets
            .iter()
            .any(|other| other.id == id && other.key == key)
        {
            return Err(StreamTargetError::SameKey { id, service });
        }
        targets.push(StreamTarget {
            id,
            url: destination.server_url.clone(),
            key,
            canvas,
        });
    }
    Ok(targets)
}

/// What the engine needs from Settings › Output, Settings › Stream and Settings › Video to start
/// an output.
// shortcut: the network interface (Advanced) reaches no output yet. Map it here when its feature is built.
pub fn output_config(
    output: &OutputSettings,
    stream: &StreamSettings,
    video: &VideoSettings,
) -> OutputConfig {
    let (codec, hardware) = match output.video_encoder {
        VideoEncoder::HardwareH264 => (VideoCodec::H264, true),
        VideoEncoder::HardwareHevc => (VideoCodec::Hevc, true),
        VideoEncoder::HardwareAv1 => (VideoCodec::Av1, true),
        VideoEncoder::X264 => (VideoCodec::H264, false),
    };
    OutputConfig {
        codec,
        hardware,
        constant_bitrate: output.rate_control == RateControl::Cbr,
        video_kbps: output.video_bitrate_kbps,
        keyframe_seconds: output.keyframe_interval_seconds.into(),
        preset: match output.encoder_preset {
            EncoderPreset::Quality => Preset::Quality,
            EncoderPreset::Balanced => Preset::Balanced,
            EncoderPreset::Performance => Preset::Performance,
        },
        audio_kbps: output.audio_bitrate_kbps.into(),
        separate_audio_tracks: output.separate_audio_tracks,
        recording_dir: (&output.recording_folder).into(),
        recording_format: match output.recording_format {
            RecordingFormat::Mkv => Container::Mkv,
            RecordingFormat::Mp4 => Container::Mp4,
            RecordingFormat::Mov => Container::Mov,
        },
        recording_quality: match output.recording_quality {
            RecordingQuality::SameAsStream => Quality::SameAsStream,
            RecordingQuality::High => Quality::High,
            RecordingQuality::NearLossless => Quality::NearLossless,
        },
        clips_dir: (&output.clips_folder).into(),
        replay_seconds: output.clip_length_seconds.into(),
        reconnect: stream.reconnect_automatically,
        lower_bitrate_when_congested: stream.lower_bitrate_when_congested,
        stream_delay_seconds: stream.delay_seconds.into(),
        vertical_fps: video.vertical_fps.into(),
        output_size: Some(CanvasSize {
            width: video.output_size.width,
            height: video.output_size.height,
        }),
        scale_filter: match video.downscale_filter {
            DownscaleFilter::Lanczos => ScaleFilter::Lanczos,
            DownscaleFilter::Bicubic => ScaleFilter::Bicubic,
            DownscaleFilter::Bilinear => ScaleFilter::Bilinear,
        },
        recording_split: {
            let every = u64::from(output.split_every);
            match output.split_recording {
                SplitRecording::Off => None,
                SplitRecording::Minutes => Some(RecordingSplit::Time(
                    std::time::Duration::from_secs(every * 60),
                )),
                SplitRecording::Gigabytes => Some(RecordingSplit::Size(every << 30)),
            }
        },
    }
}

/// Runs `start` on the engine with the settings as they are now: an output starts with what
/// Settings shows at that moment.
pub fn start_configured(
    engine: &EngineService,
    store: &Store,
    start: impl FnOnce(&mut Engine) -> Result<(), streamgg_engine::Error>,
) -> Result<(), ServiceError> {
    if !MEDIA_BACKEND_AVAILABLE {
        return Err(ServiceError::media_unavailable());
    }
    let settings = store.settings()?;
    let config = output_config(&settings.output, &settings.stream, &settings.video);
    Ok(engine.with(|engine| {
        engine.configure_outputs(config);
        start(engine)
    })?)
}

/// Starts streaming to the destinations set up in Settings › Stream. It returns once the
/// connections are being made; the stream's state and any destination that fails arrive as
/// engine changes.
pub fn start_stream(engine: &EngineService, store: &Store) -> Result<(), ServiceError> {
    // Before anything is read: a stream that will not start takes no stream key out of the
    // keychain. Not with an engine that cannot stream, not when the media backend did not start,
    // and not on a second click while the stream already starts or runs.
    engine.with(|engine| {
        stream_can_start(engine.media_running(), engine.snapshot().outputs.stream)?;
        engine.streaming_supported()
    })?;
    let targets = stream_targets(&store.destinations()?, |id, key| {
        keychain::get_secret(&store.output_key_name(id, key))
    })?;
    // The servers only: `StreamTarget`'s Debug leaves the key out, and the log masks any in a URL.
    log::info!("starting the stream to {targets:?}");
    start_configured(engine, store, |engine| {
        // The canvas belongs to the scene collection, which may have changed since the destination was set up.
        if targets
            .iter()
            .any(|target| target.canvas == CanvasKind::Vertical)
        {
            engine.set_vertical_canvas(true);
        }
        engine.start_stream(targets)
    })
}

/// Whether asking the engine to start the stream can succeed at all: the media backend runs and
/// the stream is idle. The same errors the engine would give, before any key is read.
fn stream_can_start(
    media_running: bool,
    stream: streamgg_engine::OutputState,
) -> Result<(), streamgg_engine::Error> {
    if !media_running {
        return Err(streamgg_engine::Error::MediaBackendUnavailable);
    }
    stream.request_start().map(drop)
}

/// Starts recording with the output settings as they are now.
pub fn start_recording(engine: &EngineService, store: &Store) -> Result<(), ServiceError> {
    start_configured(engine, store, Engine::start_recording)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::path::Path;

    use super::*;

    #[test]
    fn the_output_settings_reach_the_engine_as_they_are() {
        let stream = StreamSettings::default();
        let video = VideoSettings::default();
        let config = output_config(&OutputSettings::default(), &stream, &video);
        // The defaults: the hardware H.264 encoder (never x264), Matroska, the stream's quality.
        assert_eq!((config.codec, config.hardware), (VideoCodec::H264, true));
        assert_eq!((config.video_kbps, config.audio_kbps), (6000, 160));
        assert_eq!(config.recording_format, Container::Mkv);
        assert_eq!(config.recording_quality, Quality::SameAsStream);
        assert_eq!(config.reconnect, stream.reconnect_automatically);
        assert!(config.lower_bitrate_when_congested);
        assert_eq!(config.stream_delay_seconds, 0, "live");
        let full_hd = CanvasSize {
            width: 1920,
            height: 1080,
        };
        assert_eq!(config.output_size, Some(full_hd));
        assert_eq!(config.scale_filter, ScaleFilter::Lanczos);
        assert_eq!(config.vertical_fps, 30);
        assert_eq!(config.recording_split, None, "one file");

        let output = OutputSettings {
            video_encoder: VideoEncoder::X264,
            rate_control: RateControl::Vbr,
            video_bitrate_kbps: 4500,
            keyframe_interval_seconds: 1,
            encoder_preset: EncoderPreset::Performance,
            audio_bitrate_kbps: 320,
            recording_folder: "/videos".into(),
            recording_format: RecordingFormat::Mp4,
            recording_quality: RecordingQuality::NearLossless,
            clip_length_seconds: 120,
            clips_folder: "/videos/Clips".into(),
            split_recording: SplitRecording::Gigabytes,
            split_every: 4,
            ..OutputSettings::default()
        };
        let stream = StreamSettings {
            reconnect_automatically: false,
            lower_bitrate_when_congested: false,
            delay_seconds: 15,
            ..stream
        };
        let video = VideoSettings {
            output_size: crate::services::settings::Size {
                width: 1280,
                height: 720,
            },
            downscale_filter: DownscaleFilter::Bicubic,
            ..video
        };
        let config = output_config(&output, &stream, &video);
        let hd = CanvasSize {
            width: 1280,
            height: 720,
        };
        assert_eq!(config.output_size, Some(hd));
        assert_eq!(config.scale_filter, ScaleFilter::Bicubic);
        assert_eq!(config.stream_delay_seconds, 15);
        assert_eq!((config.codec, config.hardware), (VideoCodec::H264, false));
        assert!(!config.constant_bitrate && !config.reconnect);
        assert!(!config.lower_bitrate_when_congested);
        assert_eq!((config.video_kbps, config.audio_kbps), (4500, 320));
        assert_eq!((config.keyframe_seconds, config.replay_seconds), (1, 120));
        assert_eq!(config.preset, Preset::Performance);
        assert_eq!(config.recording_format, Container::Mp4);
        assert_eq!(config.recording_quality, Quality::NearLossless);
        assert_eq!(config.recording_dir, Path::new("/videos"));
        assert_eq!(config.clips_dir, Path::new("/videos/Clips"));
        assert_eq!(config.recording_split, Some(RecordingSplit::Size(4 << 30)));
        let every_hour = OutputSettings {
            split_recording: SplitRecording::Minutes,
            split_every: 60,
            ..output
        };
        let config = output_config(&every_hour, &stream, &video);
        let hour = std::time::Duration::from_secs(3600);
        assert_eq!(config.recording_split, Some(RecordingSplit::Time(hour)));
    }

    #[test]
    fn a_stream_that_cannot_start_is_refused_before_any_key_is_read() {
        use streamgg_engine::{Error, OutputState};

        // The media backend did not start, or this build has none.
        assert!(matches!(
            stream_can_start(false, OutputState::Idle),
            Err(Error::MediaBackendUnavailable)
        ));
        // A second click while the stream starts, runs, reconnects or stops.
        for busy in [
            OutputState::Starting,
            OutputState::Active,
            OutputState::Reconnecting,
            OutputState::Stopping,
        ] {
            assert!(matches!(
                stream_can_start(true, busy),
                Err(Error::OutputBusy)
            ));
        }
        assert!(stream_can_start(true, OutputState::Idle).is_ok());
    }

    const KEY: &str = "live_123456_SuperSecretKey";

    fn destination(id: u32, service: StreamService, server_url: &str) -> StreamDestination {
        StreamDestination {
            id,
            service,
            server_url: server_url.into(),
            has_key: true,
            enabled: true,
            horizontal: true,
            vertical: false,
            has_vertical_key: false,
            ingest: None,
        }
    }

    #[test]
    fn every_destination_becomes_a_target_with_its_own_key() {
        let destinations = [
            destination(3, StreamService::Twitch, "rtmp://live.example.com/app"),
            destination(
                8,
                StreamService::CustomRtmp,
                "rtmps://ingest.example.org/live",
            ),
        ];
        let targets =
            stream_targets(&destinations, |id, _| Ok(Some(format!("{KEY}-{id}")))).unwrap();

        assert_eq!(
            targets.iter().map(|target| target.id).collect::<Vec<_>>(),
            [3, 8]
        );
        let sent: Vec<_> = targets
            .iter()
            .map(|target| (target.url.as_str(), target.key.as_str(), target.canvas))
            .collect();
        assert_eq!(
            sent,
            [
                (
                    "rtmp://live.example.com/app",
                    "live_123456_SuperSecretKey-3",
                    CanvasKind::Horizontal
                ),
                (
                    "rtmps://ingest.example.org/live",
                    "live_123456_SuperSecretKey-8",
                    CanvasKind::Horizontal
                ),
            ]
        );
        assert!(
            !format!("{targets:?}").contains(KEY),
            "a key in Debug output"
        );
    }

    #[test]
    fn the_chosen_youtube_ingest_server_is_what_the_stream_goes_to() {
        use crate::services::settings::YoutubeIngest;
        let store = Store::open_in_memory("/media".into());
        // An id no other test uses: the keychain mock is shared between parallel tests.
        store
            .conn()
            .unwrap()
            .execute(
                "INSERT INTO stream_destinations (id, service, server_url) VALUES (7200, 'youtube', '')",
                [],
            )
            .unwrap();
        let youtube = store
            .set_destination_ingest(7200, YoutubeIngest::Primary)
            .unwrap();
        // The key goes to the keychain and comes back from it at go-live time, never from the database.
        let mut youtube = store.set_stream_key(youtube.id, KEY).unwrap();
        let key = |id: u32, key| keychain::get_secret(&store.output_key_name(id, key));
        for (choice, url) in [
            (
                YoutubeIngest::Primary,
                "rtmps://a.rtmps.youtube.com:443/live2",
            ),
            (
                YoutubeIngest::Backup,
                "rtmps://b.rtmps.youtube.com:443/live2?backup=1",
            ),
            (
                YoutubeIngest::PrimaryRtmp,
                "rtmp://a.rtmp.youtube.com/live2",
            ),
        ] {
            youtube = store.set_destination_ingest(youtube.id, choice).unwrap();
            let targets = stream_targets(&store.destinations().unwrap(), key).unwrap();
            assert_eq!(
                targets
                    .iter()
                    .map(|target| (target.url.as_str(), target.key.as_str()))
                    .collect::<Vec<_>>(),
                [(url, KEY)]
            );
        }
    }

    #[test]
    fn both_canvases_are_separate_targets_with_their_own_keys_and_an_off_destination_has_none() {
        let both = StreamDestination {
            vertical: true,
            has_vertical_key: true,
            ..destination(1, StreamService::Youtube, "rtmp://a.example.com/live2")
        };
        let off = StreamDestination {
            enabled: false,
            ..destination(2, StreamService::Twitch, "rtmp://live.example.com/app")
        };
        let key = |id: u32, key: StreamKey| Ok(Some(format!("{id}-{key:?}")));
        let sent = |destinations: &[StreamDestination]| {
            stream_targets(destinations, key)
                .unwrap()
                .into_iter()
                .map(|target| (target.id, target.canvas, target.key))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            sent(&[both.clone(), off.clone()]),
            [
                (1, CanvasKind::Horizontal, "1-Main".to_owned()),
                (1, CanvasKind::Vertical, "1-Vertical".to_owned()),
            ]
        );
        assert!(matches!(
            stream_targets(&[off], key),
            Err(StreamTargetError::AllOff)
        ));

        // Without its own key the vertical canvas stays out, unless it is the only one.
        let no_second_key = StreamDestination {
            has_vertical_key: false,
            ..both.clone()
        };
        assert_eq!(
            sent(std::slice::from_ref(&no_second_key)),
            [(1, CanvasKind::Horizontal, "1-Main".to_owned())]
        );
        let vertical_only = StreamDestination {
            horizontal: false,
            ..no_second_key
        };
        assert_eq!(
            sent(&[vertical_only]),
            [(1, CanvasKind::Vertical, "1-Main".to_owned())]
        );

        // The keychain holding one key twice is refused, not sent.
        assert!(matches!(
            stream_targets(&[both], |_, _| Ok(Some(KEY.to_owned()))),
            Err(StreamTargetError::SameKey { id: 1, .. })
        ));
    }

    #[test]
    fn a_destination_that_cannot_be_used_is_an_error_that_names_it_and_reads_no_key() {
        let ready = destination(1, StreamService::Youtube, "rtmp://a.example.com/live2");
        let no_key = StreamDestination {
            has_key: false,
            ..destination(2, StreamService::Twitch, "rtmp://live.example.com/app")
        };
        let no_server = destination(4, StreamService::Kick, "");
        let lookups = Cell::new(0);
        let key = |_, _| {
            lookups.set(lookups.get() + 1);
            Ok(Some(KEY.to_owned()))
        };

        // Without a key it is skipped, as the Go Live page says; with none left it is an error.
        let targets = stream_targets(&[ready.clone(), no_key.clone()], key).unwrap();
        assert_eq!(targets.iter().map(|t| t.id).collect::<Vec<_>>(), [1]);
        lookups.set(0);
        let error = stream_targets(&[no_key], key).unwrap_err();
        assert!(matches!(
            error,
            StreamTargetError::NoKey {
                id: 2,
                service: StreamService::Twitch
            }
        ));
        let message = ServiceError::from(error);
        assert!(
            matches!(&message, ServiceError::Invalid { message } if message.contains("destination 2 (Twitch)")),
            "{message}"
        );

        let error = stream_targets(&[ready.clone(), no_server], key).unwrap_err();
        assert!(matches!(error, StreamTargetError::NoServer { id: 4, .. }));
        assert!(matches!(
            stream_targets(&[], key),
            Err(StreamTargetError::NoDestinations)
        ));
        // The ready destination came first each time, and still nothing was read.
        assert_eq!(lookups.get(), 0);

        // The database says there is a key and the keychain has none: same error, no skip.
        let ready = [ready];
        let missing = stream_targets(&ready, |_, _| Ok(None)).unwrap_err();
        assert!(matches!(missing, StreamTargetError::NoKey { id: 1, .. }));
        let denied = stream_targets(&ready, |_, _| Err(KeychainError::Denied)).unwrap_err();
        assert!(matches!(
            ServiceError::from(denied),
            ServiceError::Keychain { .. }
        ));
    }
}
