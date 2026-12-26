//! The outputs of the native engine (ADR 0007, stage 2b): the recording, the stream's
//! destinations and the replay buffer, each the programme with the stream mix (audio track 1).
//!
//! # Threads, queues and who owns what
//!
//! ```text
//! render thread: VideoEncoder ─► channel ─► hub ─┬─► Queue ─► recording thread: file (mkv, mp4, mov)
//!                                               ├─► Queue ─► destination thread: RTMP(S)  (one each)
//! audio thread: tap ─► channel ─► AAC thread     ├─► Queue ─► …
//!                       ─► channel ─► hub ───────┴─► Ring (replay buffer) ─ save ─► clip thread: file
//! ```
//!
//! - **Encoders are shared.** An output asks for a video encoder of its settings and an AAC encoder
//!   of its bitrate; one that runs with the same settings is shared, so a stream and a recording
//!   at the stream's quality encode once each ([`Engine::encoders_in_use`] counts them). Not
//!   while "Lower bitrate when congested" is on: the stream's video encoder is then its own
//!   (`congestion.rs`). The render thread owns the video encoders, an encoder thread of its own
//!   each AAC encoder (see `sound.rs`); an encoder runs exactly as long as an output uses it.
//! - **A hub per encoder** is a thread that hands every packet to the outputs that listen to
//!   it, never waiting for any of them. It keeps the encoder's codec and configuration record for
//!   an output that joins later, which is how a file or a connection knows what it carries; one that joins a running encoder asks it for a keyframe and drops video
//!   until then ([`order::Order`]).
//! - **Audio tracks.** The stream and the replay buffer carry track 1, the stream mix. A recording
//!   with separate tracks ([`OutputConfig::separate_audio_tracks`]) also carries each other track
//!   that is a mix of its own ([`recorded_tracks`]), fixed when it starts: an AAC encoder and a
//!   mixer tap per track, shared by bitrate and track like the rest, and an audio track each in
//!   the file, in the order of the tracks.
//! - **One clock.** Every encoder of a session (from the first output that starts to the last that
//!   stops) stamps its packets on the session's clock; each output counts from its own first
//!   keyframe. See `sound.rs` for how the audio gets on that clock.
//! - **Each output has its own queue and thread**: a disk or a connection that is slow holds up
//!   nothing else. The main thread owns the bookkeeping here and never waits for the network; what
//!   the threads report arrives as [`Event`]s, which [`pump`] turns into state and notices.
//! - **No AAC encoder, no audio track.** When the platform's AAC encoder does not start, outputs
//!   are video only and the log says so once per output that starts. One that fails while it runs
//!   leaves its outputs without the rest of their audio, with a line in the log too, and is
//!   forgotten: the next output starts a new one.
//!   shortcut: a log line, not an `OutputNotice`; add a notice (and its UI text) if that happens
//!   on a machine people use, rather than only while the encoder is not built.
//! - **A codec the machine has no encoder for is H.264 instead.** The settings offer HEVC and
//!   AV1 whatever the machine has: when the platform says it has no encoder of the codec
//!   ([`MediaError::Unsupported`]), the output gets an H.264 encoder of the same settings and
//!   the notice of an encoder that fell back, never a failure. Outputs that ask for the same
//!   share that encoder.
//! - **A video encoder that fails ends its outputs**, each with a notice: an output never goes on
//!   with its audio alone.
//! - **A graphics device that is gone ends nothing.** The render thread makes each video encoder
//!   again on the new device (`render`), and the new one sends to the hub the old one sent to:
//!   the outputs see no end and no second configuration record, only a gap in the video, on a
//!   clock that ran on, and then a keyframe. When the new encoder's parameter sets are not the
//!   old one's (another driver, another adapter, the software encoder), the hub puts them in
//!   front of every keyframe from then on, so that a file, a connection or a clip that was
//!   given the first record decodes what follows. shortcut: no notice for the gap, a line in
//!   the log; add an `OutputNotice` (and its UI text) if people ask what happened to their
//!   recording. Only when no encoder can be made again do the outputs end, as above.

use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::audio::{Audio, TRACKS, TapId};
use super::render::{Event as RenderEvent, RenderStats, Renderer, Started};
use super::{Encoded, Media, MediaError, VideoSettings, bitstream, platform};
use crate::outputs::{add, emit_outputs, kept_notices, reported};
use crate::{
    CanvasKind, CanvasSize, Change, Container, Engine, Error, Monitoring, OutputConfig,
    OutputFailure, OutputNotice, OutputSignal, OutputState, OutputStats, RecordingQuality, Source,
    StreamTarget, VideoCodec,
};

mod congestion;
mod file;
mod order;
mod queue;
mod replay;
mod sound;
mod stream;

use congestion::Congestion;
use order::Frame;
use queue::{Limit, Queue};
use replay::Ring;
use stream::Link;

/// How long quitting waits for the stream's destinations to let go of their connections.
const QUIT_GRACE: Duration = Duration::from_secs(2);
/// The most video a recording queues while its disk does not keep up: beyond it, the recording
/// ends.
const RECORDING_LIMIT: i64 = 5_000_000_000;

/// What a hub hands an output.
#[derive(Clone)]
pub(crate) enum Item {
    /// What the video encoder encodes, and its configuration record (`Encoded::Header`).
    VideoHeader(VideoCodec, Arc<[u8]>),
    /// The audio track (0 is track 1), the AAC `AudioSpecificConfig` and the encoder's priming in
    /// frames.
    AudioHeader(u8, Arc<[u8]>, u32),
    Frame(Frame),
}

/// The configuration records an output has.
#[derive(Debug, Clone, Default)]
pub(crate) struct Headers {
    pub(crate) video: Option<(VideoCodec, Arc<[u8]>)>,
    /// Each audio track's, in the order of the tracks: what [`Item::AudioHeader`] carries.
    pub(crate) audio: Vec<(u8, Arc<[u8]>, u32)>,
}

impl Headers {
    /// Keeps the record of an audio track, the tracks in order.
    pub(crate) fn add_audio(&mut self, track: u8, config: Arc<[u8]>, delay: u32) {
        self.audio.retain(|(known, ..)| *known != track);
        let at = self.audio.partition_point(|(known, ..)| *known < track);
        self.audio.insert(at, (track, config, delay));
    }

    /// The audio tracks that have a record, as a mask: bit 0 is track 1.
    pub(crate) fn tracks(&self) -> u8 {
        self.audio
            .iter()
            .fold(0, |tracks, (track, ..)| tracks | 1 << track)
    }

    /// Where the frames of audio track `track` go among the audio streams of a file or a
    /// connection, which has one per record.
    pub(crate) fn audio_index(&self, track: u8) -> Option<usize> {
        self.audio.iter().position(|(known, ..)| *known == track)
    }
}

/// Where a hub delivers: an output. Both calls come from the hubs' threads and must not wait.
pub(crate) trait Sink: Send + Sync {
    fn push(&self, item: Item);
    /// One of the encoders the output listens to is done with it.
    fn close(&self);
}

/// What the outputs' threads tell the engine.
pub(crate) enum Event {
    /// The recording's file is complete, or as complete as the failure left it.
    Recording(Option<OutputFailure>),
    /// A file of the recording is complete: one of its parts, or the last when nothing failed.
    Finished(PathBuf, Container),
    /// A stream destination, by the id of its sink, with why it stopped and FFmpeg's error code.
    Destination(u64, OutputSignal, Option<(OutputFailure, Option<i32>)>),
    /// A clip of the replay buffer.
    Saved(Result<PathBuf, OutputFailure>),
    /// The AAC encoder of this id stopped on an error.
    SoundFailed(u64),
}

/// The video stream of an output for FFmpeg's muxer: the picture of `settings` in the codec
/// and with the configuration record the encoder said (which is H.264 when the machine has no
/// encoder of the codec in `settings`).
fn ffmpeg_video<'a>(
    settings: &VideoSettings,
    (codec, config): (VideoCodec, &'a [u8]),
) -> streamgg_ffmpeg::Video<'a> {
    streamgg_ffmpeg::Video {
        codec: match codec {
            VideoCodec::H264 => streamgg_ffmpeg::VideoCodec::H264,
            VideoCodec::Hevc => streamgg_ffmpeg::VideoCodec::Hevc,
            VideoCodec::Av1 => streamgg_ffmpeg::VideoCodec::Av1,
        },
        width: settings.size.width,
        height: settings.size.height,
        frame_rate: (settings.fps.max(1), 1),
        config,
    }
}

fn ffmpeg_audio((_, config, _): &(u8, Arc<[u8]>, u32)) -> streamgg_ffmpeg::Audio<'_> {
    streamgg_ffmpeg::Audio {
        sample_rate: super::audio::RATE,
        channels: super::bitstream::aac_channels(config),
        config,
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
struct HubState {
    headers: Vec<Item>,
    sinks: Vec<(u64, Arc<dyn Sink>)>,
    /// The encoder is done: an output that comes now gets nothing.
    ended: bool,
}

/// The outputs that listen to one encoder.
struct Hub(Arc<Mutex<HubState>>);

impl Hub {
    /// Starts the thread that hands what arrives on `packets` to the outputs, until the encoder
    /// lets go of its end of the channel. An audio encoder's packets are of audio `track`.
    fn start(name: &str, packets: Receiver<Encoded>, track: u8) -> Result<Self, MediaError> {
        let state = Arc::new(Mutex::new(HubState::default()));
        let shared = Arc::clone(&state);
        let thread = thread::Builder::new().name(name.into());
        thread
            .spawn(move || relay(&packets, &shared, track))
            .map_err(|error| MediaError::Platform(format!("the {name} thread: {error}")))?;
        Ok(Self(state))
    }

    fn subscribe(&self, id: u64, sink: Arc<dyn Sink>) {
        let mut state = lock(&self.0);
        if state.ended {
            sink.close();
            return;
        }
        for header in &state.headers {
            sink.push(header.clone());
        }
        state.sinks.push((id, sink));
    }

    fn unsubscribe(&self, id: u64) {
        let mut state = lock(&self.0);
        if let Some(index) = state.sinks.iter().position(|(known, _)| *known == id) {
            state.sinks.remove(index).1.close();
        }
    }

    /// Whether the encoder is done: nothing more comes from here.
    fn ended(&self) -> bool {
        lock(&self.0).ended
    }
}

/// A hub's thread.
fn relay(packets: &Receiver<Encoded>, state: &Mutex<HubState>, track: u8) {
    let mut delay = 0;
    // The configuration record the outputs were given, and the parameter sets every keyframe
    // carries in front once an encoder with other sets has taken over.
    let mut record: Option<Vec<u8>> = None;
    let mut sets: Option<Vec<u8>> = None;
    for encoded in packets {
        let item = match encoded {
            Encoded::Header { codec, config } => match &record {
                None => {
                    record = Some(config.clone());
                    Item::VideoHeader(codec, config.into())
                }
                // The encoder was made again after the graphics device was gone, from the same
                // settings and so of the same codec: the outputs keep the record they have.
                // Once the sets differed they are sent with the keyframes for good, also when a
                // later encoder has the first ones again: a decoder then holds the ones in
                // between.
                Some(first) => {
                    if sets.is_some() || *first != config {
                        sets = bitstream::in_band(codec, &config).or(sets);
                    }
                    continue;
                }
            },
            Encoded::Packet(mut packet) => {
                if packet.keyframe
                    && let Some(sets) = &sets
                {
                    packet.data.splice(0..0, sets.iter().copied());
                }
                Item::Frame(Frame {
                    video: true,
                    track: 0,
                    data: packet.data.into(),
                    pts: packet.pts_nanos,
                    keyframe: packet.keyframe,
                })
            }
            Encoded::AudioHeader {
                config,
                delay_frames,
            } => {
                delay = sound::nanos(delay_frames.into());
                Item::AudioHeader(track, config.into(), delay_frames)
            }
            // The decoder puts the priming out first: a frame is heard that much before its
            // block's time.
            Encoded::Audio { data, pts_nanos } => Item::Frame(Frame {
                video: false,
                track,
                data: data.into(),
                pts: pts_nanos - delay,
                keyframe: true,
            }),
        };
        let mut state = lock(state);
        if !matches!(item, Item::Frame(_)) {
            state.headers.push(item.clone());
        }
        for (_, sink) in &state.sinks {
            sink.push(item.clone());
        }
    }
    let mut state = lock(state);
    state.ended = true;
    for (_, sink) in state.sinks.drain(..) {
        sink.close();
    }
}

/// A running encoder and the outputs that use it.
struct Encoding<K> {
    id: u64,
    /// What it was made from: outputs that want the same share it.
    key: K,
    hub: Hub,
    users: usize,
    /// The mixer's tap that feeds an AAC encoder.
    tap: Option<TapId>,
    /// A video encoder's bitrate now, in kbps: its settings' unless a stream is congested.
    kbps: u32,
}

/// Which encoders an output listens to, as its sink.
#[derive(Debug, Clone, Copy)]
struct Uses {
    sink: u64,
    video: u64,
    /// The AAC encoder of each audio track it has, by track.
    audio: [Option<u64>; TRACKS],
}

struct Recording {
    /// `None` once it was let go of.
    uses: Option<Uses>,
    queue: Arc<Queue>,
    thread: Option<JoinHandle<()>>,
}

struct Destination {
    /// [`StreamTarget::id`].
    target: u32,
    /// The canvas it gets: a target can have an output of each.
    canvas: CanvasKind,
    /// The bitrate it asks for, when "Lower bitrate when congested" is on.
    congestion: Option<Congestion>,
    /// The id of its sink, which its thread's events carry.
    id: u64,
    state: OutputState,
    uses: Option<Uses>,
    link: Arc<Link>,
    thread: Option<JoinHandle<()>>,
}

struct Replay {
    uses: Option<Uses>,
    ring: Arc<Ring>,
    settings: VideoSettings,
}

/// What the main thread holds of the outputs.
pub(crate) struct Outputs {
    events: Sender<Event>,
    inbox: Receiver<Event>,
    /// The session's clock; a new one when an output starts while no encoder runs.
    clock: Arc<OnceLock<Instant>>,
    next_id: u64,
    /// By settings, and whether a congested stream keeps it apart ([`Outputs::attach`]).
    videos: Vec<Encoding<(VideoSettings, bool)>>,
    /// By bitrate in kbps and audio track.
    sounds: Vec<Encoding<(u32, u8)>>,
    recording: Option<Recording>,
    destinations: Vec<Destination>,
    replay: Option<Replay>,
    /// What the destinations that are gone sent, since the stream started.
    sent: OutputStats,
    /// The render thread's counts when the stream started.
    render_at_start: RenderStats,
    /// Clips being written.
    saving: usize,
    /// The threads that write clips.
    files: Vec<JoinHandle<()>>,
    /// The threads that make finished MP4 and MOV recordings regular files, and what stops them
    /// when the app quits (the files then stay fragmented, see `recording.rs`).
    rewrites: Vec<JoinHandle<()>>,
    cancel_rewrites: Arc<AtomicBool>,
    /// For tests: video encoders to treat as failed at the next [`pump`].
    #[cfg(test)]
    failing: Vec<u64>,
}

/// What two sets of destinations sent and dropped.
fn total(a: OutputStats, b: OutputStats) -> OutputStats {
    OutputStats {
        frames: a.frames + b.frames,
        dropped: a.dropped + b.dropped,
        bytes: a.bytes + b.bytes,
        ..a
    }
}

impl Outputs {
    pub(crate) fn new() -> Self {
        let (events, inbox) = mpsc::channel();
        Self {
            events,
            inbox,
            clock: Arc::default(),
            next_id: 0,
            videos: Vec::new(),
            sounds: Vec::new(),
            recording: None,
            destinations: Vec::new(),
            replay: None,
            sent: OutputStats::default(),
            render_at_start: RenderStats::default(),
            saving: 0,
            files: Vec::new(),
            rewrites: Vec::new(),
            cancel_rewrites: Arc::default(),
            #[cfg(test)]
            failing: Vec::new(),
        }
    }

    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// Now on the session's clock, which the frames' times count on; 0 before it is set.
    fn now(&self) -> i64 {
        let since = |start: &Instant| Instant::now().saturating_duration_since(*start);
        let now = self.clock.get().map(since).unwrap_or_default();
        now.as_nanos().try_into().unwrap_or(i64::MAX)
    }

    /// Makes the finished recording at `path` a regular MP4 or MOV on a thread of its own: the
    /// file was written in fragments, which some editors handle badly. A Matroska file is
    /// complete as it is.
    fn rewrite(&mut self, path: PathBuf, container: Container) {
        if container == Container::Mkv {
            return;
        }
        let cancel = Arc::clone(&self.cancel_rewrites);
        let rewrite = move || match crate::recording::rewrite(&path, &cancel) {
            Ok(()) => log::info!("{} was made a regular file", path.display()),
            Err(error) => log::warn!(
                "{} stays a fragmented file, which plays but some editors handle badly: {error}",
                path.display()
            ),
        };
        self.rewrites.retain(|thread| !thread.is_finished());
        match thread::Builder::new().name("rewrite".into()).spawn(rewrite) {
            Ok(thread) => self.rewrites.push(thread),
            Err(error) => log::warn!("the recording stays a fragmented file: {error}"),
        }
    }

    /// Starts an AAC encoder of `kbps` on a thread of its own and feeds it the mix of `track` (0
    /// is track 1, the stream mix). `None`, with a line in the log, when the platform has none.
    fn start_audio(&mut self, audio: &mut Audio, (kbps, track): (u32, u8)) -> Option<u64> {
        let layout = audio.layout().encoded();
        let make = move |packets| platform::AacEncoder::new(kbps, layout, packets);
        self.start_audio_with(audio, (kbps, track), make)
    }

    /// [`Outputs::start_audio`] with the encoder `make` makes, on the encoder's thread.
    fn start_audio_with<E: sound::Encode>(
        &mut self,
        audio: &mut Audio,
        (kbps, track): (u32, u8),
        make: impl FnOnce(Sender<Encoded>) -> Result<E, MediaError> + Send + 'static,
    ) -> Option<u64> {
        let (packets, received) = mpsc::channel();
        let (tap, blocks) = sound::channel(audio.layout().encoded().channels());
        let (ready, started) = mpsc::channel();
        let clock = Arc::clone(&self.clock);
        let (id, events) = (self.id(), self.events.clone());
        let started = Hub::start("audio-out", received, track).and_then(|hub| {
            let encode = move || match make(packets) {
                Ok(encoder) => {
                    let _ = ready.send(Ok(()));
                    if let Err(error) = sound::run(encoder, blocks, clock) {
                        log::error!(
                            "the AAC encoder stopped ({error}): its outputs have no \
                             more audio"
                        );
                        let _ = events.send(Event::SoundFailed(id));
                    }
                }
                Err(error) => {
                    let _ = ready.send(Err(error));
                }
            };
            let thread = thread::Builder::new().name("audio-encoder".into());
            thread
                .spawn(encode)
                .map_err(|error| MediaError::Platform(format!("the AAC thread: {error}")))?;
            let panicked = || Err(MediaError::Encoder("the AAC encoder panicked".into()));
            started.recv().unwrap_or_else(|_| panicked()).map(|()| hub)
        });
        let hub = match started {
            Ok(hub) => hub,
            Err(error) => {
                log::warn!("no AAC encoder ({error}): the output has no audio track");
                return None;
            }
        };
        let tap = audio.attach(track, Box::new(tap));
        self.sounds.push(Encoding {
            id,
            key: (kbps, track),
            hub,
            users: 0,
            tap: Some(tap),
            kbps,
        });
        Some(id)
    }

    /// Gives a new output its encoders, sharing what runs with the same settings and starting
    /// the rest, and its sink: an AAC encoder of `kbps` for each audio track in `tracks` (bit 0
    /// is track 1). `make(tracks, encoders, keyframes)` builds the sink for an output with the
    /// audio tracks that got an encoder, listening to `encoders` encoders, with a way to ask the
    /// video encoder for a keyframe. Also returns the notice to show when a new video encoder is
    /// not what the settings ask for: software for hardware or the other way round, or H.264
    /// because the machine has no encoder of the codec. The encoder is shared by what was asked for, so
    /// outputs that ask for a codec the machine does not have share the H.264 encoder they get.
    ///
    /// `apart`: the video encoder is a stream's whose bitrate may go down when it is congested
    /// (`congestion.rs`), so it is not shared with a recording or the replay buffer, which keep
    /// the settings' bitrate. Where one of the same settings runs on the other side (a stream's
    /// next to a recording's, or the other way round), the new one is started before the
    /// output listens: when it does not start as asked (a second hardware
    /// session, which NVENC limits on consumer cards), the output shares the one that runs after
    /// all, and that keeps the settings' bitrate.
    fn attach<S: Sink + 'static>(
        &mut self,
        renderer: &Renderer,
        audio: &mut Audio,
        settings: &VideoSettings,
        apart: bool,
        (kbps, tracks): (u32, u8),
        make: impl FnOnce(u8, usize, Box<dyn Fn() + Send + Sync>) -> S,
    ) -> Result<(Uses, Arc<S>, Option<OutputNotice>), MediaError> {
        if self.videos.is_empty() && self.sounds.is_empty() {
            self.clock = Arc::default();
        }
        let running = |videos: &[Encoding<(VideoSettings, bool)>], apart: bool| {
            let key = (settings.clone(), apart);
            videos
                .iter()
                .find(|video| video.key == key)
                .map(|video| video.id)
        };
        let mut shared = running(&self.videos, apart);
        let id = self.id();
        // A new encoder: its hub, and the channel to start it with or, when it was started
        // before the output listens, how it started.
        let mut new = None;
        if shared.is_none() {
            let (packets, received) = mpsc::channel();
            let hub = Hub::start("video-out", received, 0)?;
            match running(&self.videos, !apart) {
                None => new = Some((hub, Err(packets))),
                Some(other) => match self.start_video(renderer, id, settings, packets) {
                    Ok(started) if started.0.hardware == settings.hardware => {
                        new = Some((hub, Ok(started)));
                    }
                    started => {
                        let why = match &started {
                            Ok((started, _)) => format!("it would be {}", started.encoder),
                            Err(error) => error.to_string(),
                        };
                        if started.is_ok() {
                            renderer.end_encoder(id);
                        }
                        static LOGGED: AtomicBool = AtomicBool::new(false);
                        if !LOGGED.swap(true, Ordering::Relaxed) {
                            log::warn!(
                                "a second video encoder of the same settings did not start as \
                                 asked ({why}): the stream shares one with the recording or the \
                                 replay buffer, and keeps the settings' bitrate when congested"
                            );
                        }
                        shared = Some(other);
                    }
                },
            }
        }
        let video = shared.unwrap_or(id);
        let mut sounds = [None; TRACKS];
        for track in (0..TRACKS as u8).filter(|track| tracks & 1 << track != 0) {
            let key = (kbps, track);
            // One that failed is on its way out (`Event::SoundFailed`): not shared any more.
            let running = |sound: &&Encoding<(u32, u8)>| sound.key == key && !sound.hub.ended();
            let shared = self.sounds.iter().find(running).map(|sound| sound.id);
            sounds[usize::from(track)] = shared.or_else(|| self.start_audio(audio, key));
        }
        let heard = (0..TRACKS).filter(|track| sounds[*track].is_some());
        let heard = heard.fold(0u8, |heard, track| heard | 1 << track);
        let sink = self.id();
        let output = Arc::new(make(
            heard,
            1 + heard.count_ones() as usize,
            Box::new(renderer.keyframes(video)),
        ));
        for id in sounds.iter().flatten() {
            if let Some(encoding) = self.sounds.iter_mut().find(|known| known.id == *id) {
                encoding.users += 1;
                encoding.hub.subscribe(sink, output.clone());
            }
        }
        let uses = Uses {
            sink,
            video,
            audio: sounds,
        };
        let Some((hub, start)) = new else {
            if let Some(encoding) = self.videos.iter_mut().find(|known| known.id == video) {
                encoding.users += 1;
                encoding.hub.subscribe(sink, output.clone());
            }
            // A running encoder has its next keyframe seconds away: the output starts at one
            // that comes now.
            renderer.keyframes(video)();
            return Ok((uses, output, None));
        };
        // A new encoder starts once the output listens, so that it gets the first keyframe.
        hub.subscribe(sink, output.clone());
        let started = match start {
            // Started before: the output starts at a keyframe that comes now, as above.
            Ok(started) => {
                renderer.keyframes(video)();
                Ok(started)
            }
            Err(packets) => self.start_video(renderer, video, settings, packets),
        };
        let (started, fell_back) = started.inspect_err(|_| {
            // Lets go of the audio; the hub ends with its channel.
            let audio_only = Uses { video: 0, ..uses };
            self.release(renderer, audio, audio_only);
        })?;
        let notice = (fell_back || started.hardware != settings.hardware).then_some(
            OutputNotice::EncoderFallback {
                used: started.encoder,
                software: !started.hardware,
            },
        );
        self.videos.push(Encoding {
            id: video,
            key: (settings.clone(), apart),
            hub,
            users: 1,
            tap: None,
            kbps: settings.kbps,
        });
        Ok((uses, output, notice))
    }

    /// Starts the video encoder `id` of `settings` that sends to `packets`, or H.264 of the same
    /// settings when the machine has no encoder of their codec (then `true`).
    fn start_video(
        &self,
        renderer: &Renderer,
        id: u64,
        settings: &VideoSettings,
        packets: Sender<Encoded>,
    ) -> Result<(Started, bool), MediaError> {
        let clock = || Arc::clone(&self.clock);
        match renderer.add_encoder(id, settings, packets.clone(), clock()) {
            Err(MediaError::Unsupported(what)) if settings.codec != VideoCodec::H264 => {
                log::warn!("{what} does not exist: encoding H.264 instead");
                let h264 = VideoSettings {
                    codec: VideoCodec::H264,
                    ..settings.clone()
                };
                let started = renderer.add_encoder(id, &h264, packets, clock());
                started.map(|started| (started, true))
            }
            started => started.map(|started| (started, false)),
        }
    }

    /// Lets go of an output's encoders. An encoder another output uses goes on and closes the
    /// output's queue now; the last user's encoder is ended, and its hub closes the queue after
    /// the encoder's last packet.
    fn release(&mut self, renderer: &Renderer, audio: &mut Audio, uses: Uses) {
        if let Some(index) = self.videos.iter().position(|known| known.id == uses.video) {
            let encoding = &mut self.videos[index];
            encoding.users -= 1;
            if encoding.users == 0 {
                renderer.end_encoder(encoding.id);
                self.videos.remove(index);
            } else {
                encoding.hub.unsubscribe(uses.sink);
            }
        }
        for id in uses.audio.iter().flatten() {
            let Some(index) = self.sounds.iter().position(|known| known.id == *id) else {
                continue;
            };
            let encoding = &mut self.sounds[index];
            encoding.users -= 1;
            if encoding.users == 0 {
                // The tap goes, and with it the channel the encoder's thread reads: it flushes.
                if let Some(tap) = self.sounds.remove(index).tap {
                    audio.detach(tap);
                }
            } else {
                encoding.hub.unsubscribe(uses.sink);
            }
        }
    }

    /// Updates each destination's [`Congestion`] and gives every video encoder the bitrate its
    /// outputs ask for, by the rule in `congestion.rs`: the lowest of its destinations', and the
    /// settings' while a recording or the replay buffer uses it too.
    fn adapt_bitrates(&mut self, renderer: &Renderer, now: Instant) {
        let Self {
            videos,
            destinations,
            recording,
            replay,
            ..
        } = self;
        for destination in destinations.iter_mut() {
            let queue = &destination.link.queue;
            let Some(congestion) = destination.congestion.as_mut() else {
                continue;
            };
            if destination.state != OutputState::Active {
                continue;
            }
            let before = congestion.kbps();
            if let Some(kbps) = congestion.update(now, queue.waiting(), queue.dropped()) {
                let name = stream::name(destination.target, destination.canvas);
                match kbps < before {
                    true => log::info!(
                        "stream destination {name} does not keep up: it asks for {kbps} kbps"
                    ),
                    false => log::info!(
                        "stream destination {name} keeps up again: it asks for {kbps} kbps"
                    ),
                }
            }
        }
        for video in videos.iter_mut() {
            let id = video.id;
            let uses = |uses: Option<Uses>| uses.is_some_and(|uses| uses.video == id);
            let recorded = recording.as_ref().is_some_and(|it| uses(it.uses))
                || replay.as_ref().is_some_and(|it| uses(it.uses));
            let asked = destinations.iter().filter(|it| uses(it.uses));
            let asked = asked.filter_map(|it| it.congestion.as_ref().map(Congestion::kbps));
            let configured = video.key.0.kbps;
            let kbps = congestion::encoder_kbps(configured, recorded, asked);
            if kbps != video.kbps {
                log::info!(
                    "the stream's video encoder goes from {} to {kbps} kbps (the settings say {})",
                    video.kbps,
                    configured
                );
                renderer.set_bitrate(id, kbps);
                video.kbps = kbps;
            }
        }
    }

    fn start_destination(
        &mut self,
        renderer: &Renderer,
        audio: &mut Audio,
        config: &OutputConfig,
        settings: Option<&VideoSettings>,
        target: StreamTarget,
    ) -> Result<Option<OutputNotice>, (OutputFailure, String)> {
        let unsupported = |message: &str| (OutputFailure::Unsupported, message.to_owned());
        let settings = settings.ok_or_else(|| unsupported("the vertical canvas is off"))?;
        // shortcut: RTMP and RTMPS. SRT and WHIP come with those features.
        let url = stream::publish_url(&target.url, &target.key)
            .ok_or_else(|| unsupported("only rtmp:// and rtmps:// are streamed to"))?;
        let delay = Duration::from_secs(config.stream_delay_seconds.into());
        let make = |tracks, encoders, keyframe| {
            Queue::new(tracks, encoders, Limit::Shed(stream::QUEUE_LIMIT), keyframe).delayed(delay)
        };
        // Track 1, the stream mix.
        let sound = (config.audio_kbps, 1);
        let apart = config.lower_bitrate_when_congested;
        let attached = self.attach(renderer, audio, settings, apart, sound, make);
        let (uses, queue, notice) =
            attached.map_err(|error| (OutputFailure::Encoder, error.to_string()))?;
        let link = Arc::new(Link {
            queue,
            cancel: Arc::default(),
            frames: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
        });
        let (shared, events) = (Arc::clone(&link), self.events.clone());
        let congestion = config.lower_bitrate_when_congested;
        let congestion = congestion.then(|| Congestion::new(settings.kbps, Instant::now()));
        let (settings, reconnect, id) = (settings.clone(), config.reconnect, uses.sink);
        let name = stream::name(target.id, target.canvas);
        let thread = thread::Builder::new().name("stream".into());
        let run = move || stream::run(id, &name, &url, &settings, reconnect, &shared, &events);
        match thread.spawn(run) {
            Ok(thread) => {
                self.destinations.push(Destination {
                    target: target.id,
                    canvas: target.canvas,
                    congestion,
                    id,
                    state: OutputState::Starting,
                    uses: Some(uses),
                    link,
                    thread: Some(thread),
                });
                Ok(notice)
            }
            Err(error) => {
                self.release(renderer, audio, uses);
                Err((OutputFailure::Failed, error.to_string()))
            }
        }
    }
}

/// The keyframe interval of "Auto".
const AUTO_KEYFRAME_SECONDS: u32 = 2;

/// The encoder settings of an output that takes the programme of the horizontal canvas
/// `canvas`: it encodes at the output size, see [`super::output_size`].
fn video_settings(
    config: &OutputConfig,
    quality: RecordingQuality,
    canvas: CanvasSize,
    fps: u32,
) -> VideoSettings {
    // shortcut: the higher recording qualities are a multiple of the stream's bitrate; give the
    // platform encoders a constant-quality mode when the Output settings get their quality UI.
    let (kbps, constant_bitrate) = match quality {
        RecordingQuality::SameAsStream => (config.video_kbps, config.constant_bitrate),
        RecordingQuality::High => (config.video_kbps.saturating_mul(3), false),
        RecordingQuality::NearLossless => (config.video_kbps.saturating_mul(8), false),
    };
    VideoSettings {
        canvas: CanvasKind::Horizontal,
        codec: config.codec,
        size: config
            .output_size
            .map_or(canvas, |wanted| super::output_size(canvas, wanted)),
        fps,
        kbps,
        constant_bitrate,
        keyframe_seconds: match config.keyframe_seconds {
            // Auto is what the platforms ask for (YouTube: 2 s and never over 4; Twitch: 2 s), not
            // the encoder's own default, which on Windows is the Media Foundation encoder's.
            0 => AUTO_KEYFRAME_SECONDS,
            seconds => seconds,
        },
        preset: config.preset,
        hardware: config.hardware,
        scale: config.scale_filter,
    }
}

/// Makes a new, empty file in `dir`, named `stem` and the Unix time in milliseconds: a second one
/// within the same millisecond gets a number.
// shortcut: the settings have no name format yet.
fn new_file(dir: &Path, stem: &str, container: Container) -> Result<PathBuf, Error> {
    let io = |path: &Path, source| Error::Io {
        path: path.to_owned(),
        source,
    };
    std::fs::create_dir_all(dir).map_err(|source| io(dir, source))?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let millis = now.map_or(0, |now| now.as_millis());
    let extension = container.extension();
    for number in 1.. {
        let name = match number {
            1 => format!("{stem} {millis}.{extension}"),
            number => format!("{stem} {millis} ({number}).{extension}"),
        };
        let path = dir.join(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => return Ok(path),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(source) => return Err(io(&path, source)),
        }
    }
    unreachable!("some number is free")
}

/// Writes a file on a thread of its own and reports the result with `report`.
fn spawn_writer(
    name: &str,
    path: PathBuf,
    container: Container,
    settings: VideoSettings,
    queue: Arc<Queue>,
    events: Sender<Event>,
    report: fn(PathBuf, Option<OutputFailure>) -> Event,
) -> Result<JoinHandle<()>, Error> {
    let write = move || {
        let failure = file::write(&path, container, &settings, &queue, None, &|_| {});
        let _ = events.send(report(path, failure));
    };
    let thread = thread::Builder::new().name(name.into()).spawn(write);
    thread.map_err(|error| MediaError::Platform(format!("the {name} thread: {error}")).into())
}

/// The audio tracks of a recording, as a mask (bit 0 is track 1): track 1, the stream mix, and
/// with `separate` tracks each other track that some channel is in and whose mix is not one of
/// the tracks before it. A track that would be the same as another would only make the file
/// bigger. The file's audio tracks are these in order: with tracks 1 and 3, the second is track 3.
fn recorded_tracks(sources: &[Source], separate: bool) -> u8 {
    let in_mix = |source: &Source| {
        source
            .audio
            .filter(|a| a.monitoring != Monitoring::MonitorOnly)
    };
    let routes: Vec<u8> = sources
        .iter()
        .filter_map(in_mix)
        .map(|a| a.tracks)
        .collect();
    let same = |a: u8, b: u8| {
        routes
            .iter()
            .all(|tracks| (tracks >> a ^ tracks >> b) & 1 == 0)
    };
    let heard = |track: u8| routes.iter().any(|tracks| tracks >> track & 1 != 0);
    let own_mix = |track: &u8| heard(*track) && (0..*track).all(|other| !same(*track, other));
    let others = (1..TRACKS as u8).filter(|_| separate).filter(own_mix);
    others.fold(1, |mask, track| mask | 1 << track)
}

pub(crate) fn start_recording(engine: &mut Engine) -> Result<(), Error> {
    let before = reported(engine);
    let mut notices = kept_notices(engine, |notice| {
        matches!(notice, OutputNotice::RecordingFailed { .. })
    });
    let size = engine.doc.canvases.horizontal;
    let Some(media) = &mut engine.media else {
        return Err(Error::MediaBackendUnavailable);
    };
    let tracks = recorded_tracks(&engine.doc.sources, media.config.separate_audio_tracks);
    let starting = engine.recording.request_start()?;
    let Media {
        renderer,
        audio,
        outputs,
        config,
        fps,
        ..
    } = media;
    let container = config.recording_format;
    let path = new_file(&config.recording_dir, "Recording", container)?;
    let settings = video_settings(config, config.recording_quality, size, *fps);
    // The scale passes compile while the encoder starts, not in a frame.
    renderer.prepare_filters(settings.size != size);
    // The keyframe a paused recording resumes at is asked for.
    let make = |tracks, encoders, keyframe| {
        Queue::new(tracks, encoders, Limit::Fail(RECORDING_LIMIT), keyframe)
    };
    let (uses, queue, notice) = outputs
        .attach(
            renderer,
            audio,
            &settings,
            false,
            (config.audio_kbps, tracks),
            make,
        )
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&path);
        })?;
    let (events, split, writing) = (
        outputs.events.clone(),
        config.recording_split,
        queue.clone(),
    );
    let write = move || {
        let finished = |path| drop(events.send(Event::Finished(path, container)));
        let failure = file::write(&path, container, &settings, &writing, split, &finished);
        let _ = events.send(Event::Recording(failure));
    };
    let thread = thread::Builder::new().name("recording".into()).spawn(write);
    let thread = thread.map_err(|error| {
        outputs.release(renderer, audio, uses);
        Error::from(MediaError::Platform(format!(
            "the recording thread: {error}"
        )))
    })?;
    outputs.recording = Some(Recording {
        uses: Some(uses),
        queue,
        thread: Some(thread),
    });
    engine.recording_paused = false;
    // An encoder a congested stream lowered is back at the settings' bitrate for it.
    outputs.adapt_bitrates(renderer, Instant::now());
    notices.extend(notice);
    // The encoders run by the time `attach` returns.
    engine.recording = starting.after(OutputSignal::Started);
    engine.report.notices = notices;
    emit_outputs(engine, before);
    Ok(())
}

pub(crate) fn stop_recording(engine: &mut Engine) -> Result<(), Error> {
    let Some(media) = &mut engine.media else {
        return Err(Error::MediaBackendUnavailable);
    };
    let stopping = engine.recording.request_stop()?;
    let Media {
        renderer,
        audio,
        outputs,
        ..
    } = media;
    // The file is complete when its thread says so (`Event::Recording`).
    if let Some(uses) = outputs.recording.as_mut().and_then(|it| it.uses.take()) {
        outputs.release(renderer, audio, uses);
    }
    engine.recording = stopping;
    engine.emit(vec![Change::Outputs(engine.outputs())]);
    Ok(())
}

/// Pauses the running recording (`pause`) or resumes it, see `order.rs`.
pub(crate) fn pause_recording(engine: &mut Engine, pause: bool) -> Result<(), Error> {
    let Some(media) = &mut engine.media else {
        return Err(Error::MediaBackendUnavailable);
    };
    let outputs = &media.outputs;
    let running = outputs.recording.as_ref().filter(|it| it.uses.is_some());
    let (Some(recording), OutputState::Active) = (running, engine.recording) else {
        return Err(Error::OutputNotRunning);
    };
    if engine.recording_paused == pause {
        return Ok(());
    }
    match pause {
        true => recording.queue.pause(outputs.now()),
        false => recording.queue.resume(outputs.now()),
    }
    engine.recording_paused = pause;
    engine.emit(vec![Change::Outputs(engine.outputs())]);
    Ok(())
}

pub(crate) fn start_stream(engine: &mut Engine, targets: Vec<StreamTarget>) -> Result<(), Error> {
    let before = reported(engine);
    let mut notices = kept_notices(engine, |notice| {
        matches!(notice, OutputNotice::StreamFailed { .. })
    });
    let size = engine.doc.canvases.horizontal;
    let vertical = engine.doc.canvases.vertical;
    let Some(media) = &mut engine.media else {
        return Err(Error::MediaBackendUnavailable);
    };
    let starting = engine.stream.request_start()?;
    let Media {
        renderer,
        audio,
        outputs,
        config,
        fps,
        ..
    } = media;
    outputs.sent = OutputStats::default();
    outputs.render_at_start = renderer.stats();
    let settings = video_settings(config, RecordingQuality::SameAsStream, size, *fps);
    // The scale passes compile while the encoder starts, not in a frame.
    renderer.prepare_filters(settings.size != size);
    // The vertical canvas goes out at its own size: the output size is the horizontal one's.
    let vertical = vertical.map(|size| VideoSettings {
        canvas: CanvasKind::Vertical,
        size,
        fps: config.vertical_fps.min(*fps),
        ..settings.clone()
    });
    let mut failure = "there is no stream destination".to_owned();
    for target in targets {
        let (destination, canvas) = (target.id, target.canvas);
        let settings = match canvas {
            CanvasKind::Horizontal => Some(&settings),
            CanvasKind::Vertical => vertical.as_ref(),
        };
        match outputs.start_destination(renderer, audio, config, settings, target) {
            Ok(notice) => notices.extend(notice),
            Err((reason, message)) => {
                let name = stream::name(destination, canvas);
                log::error!("stream destination {name} did not start: {message}");
                let failed = OutputNotice::StreamFailed {
                    destination,
                    canvas,
                    reason,
                    code: None,
                };
                add(&mut notices, failed);
                failure = message;
            }
        }
    }
    // Nothing was started, so nothing changed: the caller gets the reason instead.
    if outputs.destinations.is_empty() {
        return Err(Error::Media(failure));
    }
    engine.stream = starting;
    engine.report.notices = notices;
    emit_outputs(engine, before);
    Ok(())
}

/// Whether a stream takes the vertical canvas now.
pub(crate) fn streams_vertical(engine: &Engine) -> bool {
    let media = engine.media.iter();
    media
        .flat_map(|media| &media.outputs.destinations)
        .any(|it| it.canvas == CanvasKind::Vertical)
}

/// Makes the notices say which destinations are reconnecting now.
fn note_reconnecting(notices: &mut Vec<OutputNotice>, destinations: &[Destination]) {
    notices.retain(|notice| !matches!(notice, OutputNotice::StreamReconnecting { .. }));
    let trying = |it: &&Destination| it.state == OutputState::Reconnecting;
    notices.extend(
        destinations
            .iter()
            .filter(trying)
            .map(|it| OutputNotice::StreamReconnecting {
                destination: it.target,
                canvas: it.canvas,
            }),
    );
}

pub(crate) fn stop_stream(engine: &mut Engine) -> Result<(), Error> {
    let before = reported(engine);
    let Some(media) = &mut engine.media else {
        return Err(Error::MediaBackendUnavailable);
    };
    engine.stream.request_stop()?;
    let Media {
        renderer,
        audio,
        outputs,
        ..
    } = media;
    let mut index = 0;
    while index < outputs.destinations.len() {
        let destination = &mut outputs.destinations[index];
        let uses = destination.uses.take();
        // A connection that is being made is abandoned, and forgotten at once: the network is
        // never waited for, and a name that is being resolved cannot be interrupted. Its thread
        // ends by itself; what it still reports is for an id `pump` does not know. One that is
        // up sends what is queued and closes.
        if matches!(
            destination.state,
            OutputState::Starting | OutputState::Reconnecting
        ) {
            destination.link.cancel.store(true, Ordering::Relaxed);
            let gone = outputs.destinations.remove(index);
            outputs.sent = total(outputs.sent, gone.link.stats());
        } else {
            index += 1;
        }
        if let Some(uses) = uses {
            outputs.release(renderer, audio, uses);
        }
    }
    let states: Vec<_> = outputs.destinations.iter().map(|it| it.state).collect();
    // Idle at once when every destination was still connecting: a new stream may start.
    engine.stream = stream::stream_state(true, &states);
    engine.stream_finishing_seconds = finishing_seconds(engine.stream, outputs);
    note_reconnecting(&mut engine.report.notices, &outputs.destinations);
    emit_outputs(engine, before);
    Ok(())
}

/// "Stop now" while the stream sends what its delay held: the connections that are up drop the
/// rest and close; one that is reconnecting is abandoned and forgotten, as by a stop.
pub(crate) fn stop_stream_now(engine: &mut Engine) -> Result<(), Error> {
    let before = reported(engine);
    let Some(media) = &mut engine.media else {
        return Err(Error::MediaBackendUnavailable);
    };
    if engine.stream != OutputState::Stopping {
        return Ok(());
    }
    let Outputs {
        destinations, sent, ..
    } = &mut media.outputs;
    destinations.retain(|destination| {
        destination.link.queue.abandon();
        let up = destination.state == OutputState::Active;
        if !up {
            destination.link.cancel.store(true, Ordering::Relaxed);
            *sent = total(*sent, destination.link.stats());
        }
        up
    });
    let states: Vec<_> = destinations.iter().map(|it| it.state).collect();
    engine.stream = stream::stream_state(true, &states);
    engine.stream_finishing_seconds = 0;
    note_reconnecting(&mut engine.report.notices, destinations);
    emit_outputs(engine, before);
    Ok(())
}

/// What [`crate::Outputs::stream_finishing_seconds`] says: the longest any destination still
/// has to send of what its delay held.
fn finishing_seconds(stream: OutputState, outputs: &Outputs) -> u32 {
    if stream != OutputState::Stopping {
        return 0;
    }
    let left = outputs.destinations.iter().map(|it| it.link.queue.left());
    let left = left.max().unwrap_or_default();
    left.as_millis().div_ceil(1000) as u32
}

pub(crate) fn start_replay_buffer(engine: &mut Engine) -> Result<(), Error> {
    let before = reported(engine);
    let mut notices = kept_notices(engine, |notice| {
        matches!(notice, OutputNotice::ReplayBufferFailed { .. })
    });
    let size = engine.doc.canvases.horizontal;
    let Some(media) = &mut engine.media else {
        return Err(Error::MediaBackendUnavailable);
    };
    let starting = engine.replay_buffer.request_start()?;
    let Media {
        renderer,
        audio,
        outputs,
        config,
        fps,
        ..
    } = media;
    let settings = video_settings(config, RecordingQuality::SameAsStream, size, *fps);
    // The scale passes compile while the encoder starts, not in a frame.
    renderer.prepare_filters(settings.size != size);
    let seconds = config.replay_seconds;
    let make = |tracks, _, _| Ring::new(tracks, seconds);
    // Track 1, the stream mix.
    let sound = (config.audio_kbps, 1);
    let (uses, ring, notice) = outputs.attach(renderer, audio, &settings, false, sound, make)?;
    outputs.replay = Some(Replay {
        uses: Some(uses),
        ring,
        settings,
    });
    // As for a recording.
    outputs.adapt_bitrates(renderer, Instant::now());
    notices.extend(notice);
    engine.replay_buffer = starting.after(OutputSignal::Started);
    engine.report.notices = notices;
    emit_outputs(engine, before);
    Ok(())
}

pub(crate) fn stop_replay_buffer(engine: &mut Engine) -> Result<(), Error> {
    let Some(media) = &mut engine.media else {
        return Err(Error::MediaBackendUnavailable);
    };
    let stopping = engine.replay_buffer.request_stop()?;
    let Media {
        renderer,
        audio,
        outputs,
        ..
    } = media;
    if let Some(uses) = outputs.replay.take().and_then(|replay| replay.uses) {
        outputs.release(renderer, audio, uses);
    }
    // A clip being written has its copy of the frames; the buffer is idle once it is reported.
    engine.replay_buffer = match outputs.saving {
        0 => stopping.after(OutputSignal::Stopped),
        _ => stopping,
    };
    engine.emit(vec![Change::Outputs(engine.outputs())]);
    Ok(())
}

pub(crate) fn save_replay(engine: &mut Engine) -> Result<(), Error> {
    let Some(media) = &mut engine.media else {
        return Err(Error::MediaBackendUnavailable);
    };
    let (Some(replay), OutputState::Active) = (&media.outputs.replay, engine.replay_buffer) else {
        return Err(Error::OutputNotRunning);
    };
    let container = media.config.recording_format;
    let path = new_file(&media.config.clips_dir, "Clip", container)?;
    let clip = Arc::new(replay.ring.clip());
    let settings = replay.settings.clone();
    let outputs = &mut media.outputs;
    let report = |path, failure: Option<OutputFailure>| Event::Saved(failure.map_or(Ok(path), Err));
    let events = outputs.events.clone();
    let thread = spawn_writer("clip", path, container, settings, clip, events, report)?;
    outputs.files.retain(|thread| !thread.is_finished());
    outputs.files.push(thread);
    outputs.saving += 1;
    Ok(())
}

pub(crate) fn stream_stats(engine: &Engine) -> OutputStats {
    let Some(media) = &engine.media else {
        return OutputStats::default();
    };
    let outputs = &media.outputs;
    let live = outputs.destinations.iter();
    let sent = live.fold(outputs.sent, |sum, it| total(sum, it.link.stats()));
    let (now, start) = (media.renderer.stats(), outputs.render_at_start);
    let streamed = |video: &&Encoding<(VideoSettings, bool)>| {
        let uses = |it: &Destination| it.uses.is_some_and(|uses| uses.video == video.id);
        outputs.destinations.iter().any(uses)
    };
    let video_kbps = outputs
        .videos
        .iter()
        .filter(streamed)
        .map(|video| video.kbps);
    OutputStats {
        late: now.late.saturating_sub(start.late),
        skipped: now.skipped.saturating_sub(start.skipped),
        held: now.held.saturating_sub(start.held),
        video_kbps: video_kbps.min().unwrap_or(0),
        ..sent
    }
}

pub(crate) fn encoders_in_use(engine: &Engine) -> usize {
    let outputs = engine.media.iter().map(|media| &media.outputs);
    outputs
        .map(|outputs| outputs.videos.len() + outputs.sounds.len())
        .sum()
}

/// Takes what the render thread and the outputs' threads reported into the engine state.
pub(crate) fn pump(engine: &mut Engine) {
    let Some(media) = &engine.media else {
        return;
    };
    let mut failed: Vec<u64> = Vec::new();
    let mut sizes = Vec::new();
    for event in media.renderer.events() {
        match event {
            RenderEvent::EncoderFailed(id) => failed.push(id),
            RenderEvent::SourceSize(source, size, default) => sizes.push((source, size, default)),
        }
    }
    // The item being cropped is drawn by its source's size.
    let resized = engine.uncropped.is_some() && !sizes.is_empty();
    for (source, size, default) in sizes {
        engine.source_sizes.insert(source, size);
        engine.box_scaled_items(source, size, default);
    }
    if resized {
        engine.follow_shown();
    }
    let Some(media) = &mut engine.media else {
        return;
    };
    media
        .outputs
        .adapt_bitrates(&media.renderer, Instant::now());
    #[cfg(test)]
    failed.extend(&media.outputs.failing);
    let events: Vec<Event> = media.outputs.inbox.try_iter().collect();
    if failed.is_empty() && events.is_empty() {
        // The countdown of a finishing stream moves without its threads saying anything.
        let seconds = finishing_seconds(engine.stream, &media.outputs);
        if seconds != engine.stream_finishing_seconds {
            engine.stream_finishing_seconds = seconds;
            engine.emit(vec![Change::Outputs(engine.outputs())]);
        }
        return;
    }
    let before = reported(engine);
    let Some(media) = &mut engine.media else {
        return;
    };
    let Media {
        renderer,
        audio,
        outputs,
        ..
    } = media;
    let notices = &mut engine.report.notices;
    #[cfg(test)]
    outputs.failing.clear();

    // An encoder that failed was ended by the render thread. Its outputs say why here and let go
    // of their audio encoder too: their queues then close, and their threads end them as after a
    // stop. Without that they would go on with the audio alone, on an encoder that keeps the
    // session's clock for whatever starts next. The replay buffer has no thread to end it.
    for id in failed {
        outputs.videos.retain(|video| video.id != id);
        let uses = |uses: &Option<Uses>| uses.is_some_and(|uses| uses.video == id);
        let reason = OutputFailure::Encoder;
        let recording = outputs.recording.as_mut().filter(|it| uses(&it.uses));
        if let Some(uses) = recording.and_then(|it| it.uses.take()) {
            add(notices, OutputNotice::RecordingFailed { reason });
            outputs.release(renderer, audio, uses);
        }
        for index in 0..outputs.destinations.len() {
            let destination = &mut outputs.destinations[index];
            if !uses(&destination.uses) {
                continue;
            }
            let (target, canvas) = (destination.target, destination.canvas);
            let uses = destination.uses.take();
            add(
                notices,
                OutputNotice::StreamFailed {
                    destination: target,
                    canvas,
                    reason,
                    code: None,
                },
            );
            if let Some(uses) = uses {
                outputs.release(renderer, audio, uses);
            }
        }
        if outputs.replay.as_ref().is_some_and(|it| uses(&it.uses)) {
            add(notices, OutputNotice::ReplayBufferFailed { reason });
            if let Some(uses) = outputs.replay.take().and_then(|replay| replay.uses) {
                outputs.release(renderer, audio, uses);
            }
            engine.replay_buffer = match outputs.saving {
                0 => OutputState::Idle,
                _ => OutputState::Stopping,
            };
        }
    }

    for event in events {
        match event {
            Event::Recording(failure) => {
                if let Some(reason) = failure {
                    add(notices, OutputNotice::RecordingFailed { reason });
                }
                // It may have ended by itself (the disk is full): its encoders are still to be
                // let go of.
                if let Some(mut recording) = outputs.recording.take() {
                    if let Some(uses) = recording.uses.take() {
                        outputs.release(renderer, audio, uses);
                    }
                    // Its last act was to send this.
                    let _ = recording.thread.take().map(JoinHandle::join);
                }
                engine.recording = engine.recording.after(OutputSignal::Stopped);
                engine.recording_paused = false;
            }
            Event::Destination(id, signal, failure) => {
                let found = outputs.destinations.iter().position(|it| it.id == id);
                let Some(index) = found else {
                    continue;
                };
                let destination = &mut outputs.destinations[index];
                destination.state = destination.state.after(signal);
                if let Some((reason, code)) = failure {
                    let (destination, canvas) = (destination.target, destination.canvas);
                    add(
                        notices,
                        OutputNotice::StreamFailed {
                            destination,
                            canvas,
                            reason,
                            code,
                        },
                    );
                }
                if destination.state == OutputState::Idle {
                    let mut gone = outputs.destinations.remove(index);
                    outputs.sent = total(outputs.sent, gone.link.stats());
                    if let Some(uses) = gone.uses.take() {
                        outputs.release(renderer, audio, uses);
                    }
                    let _ = gone.thread.take().map(JoinHandle::join);
                }
            }
            Event::Saved(result) => {
                outputs.saving = outputs.saving.saturating_sub(1);
                match result {
                    Ok(path) => {
                        engine.report.last_clip = Some(path.to_string_lossy().into_owned());
                        engine.report.clips_saved += 1;
                    }
                    Err(reason) => add(notices, OutputNotice::ReplayBufferFailed { reason }),
                }
                if engine.replay_buffer == OutputState::Stopping && outputs.saving == 0 {
                    engine.replay_buffer = OutputState::Idle;
                }
            }
            Event::Finished(path, container) => outputs.rewrite(path, container),
            Event::SoundFailed(id) => {
                // Its thread said why. The outputs that used it find it gone when they let go.
                let found = outputs.sounds.iter().position(|sound| sound.id == id);
                if let Some(tap) = found.and_then(|index| outputs.sounds.remove(index).tap) {
                    audio.detach(tap);
                }
            }
        }
    }
    let states: Vec<_> = outputs.destinations.iter().map(|it| it.state).collect();
    engine.stream = stream::stream_state(engine.stream == OutputState::Stopping, &states);
    engine.stream_finishing_seconds = finishing_seconds(engine.stream, outputs);
    note_reconnecting(notices, &outputs.destinations);
    emit_outputs(engine, before);
}

/// Ends every output before the backend stops: recordings and clips are finished (this waits for
/// their files), and stream destinations are abandoned, waited for no longer than a moment.
pub(crate) fn shutdown(media: &mut Media) {
    let Media {
        renderer,
        audio,
        outputs,
        ..
    } = media;
    for destination in &outputs.destinations {
        destination.link.cancel.store(true, Ordering::Relaxed);
    }
    let destinations = outputs.destinations.iter_mut().map(|it| it.uses.take());
    let mut uses: Vec<Uses> = destinations.flatten().collect();
    uses.extend(outputs.recording.as_mut().and_then(|it| it.uses.take()));
    uses.extend(outputs.replay.take().and_then(|it| it.uses));
    for uses in uses {
        outputs.release(renderer, audio, uses);
    }
    // Flushes the video encoders: their hubs then close the outputs' queues.
    renderer.shutdown();
    let recording = outputs.recording.take().and_then(|it| it.thread);
    for thread in recording.into_iter().chain(outputs.files.drain(..)) {
        let _ = thread.join();
    }
    // A file being rewritten stays as it was: the app does not wait for a copy of it.
    outputs.cancel_rewrites.store(true, Ordering::Relaxed);
    for thread in outputs.rewrites.drain(..) {
        let _ = thread.join();
    }
    let until = Instant::now() + QUIT_GRACE;
    for destination in outputs.destinations.drain(..) {
        let Some(thread) = destination.thread else {
            continue;
        };
        while !thread.is_finished() && Instant::now() < until {
            thread::sleep(Duration::from_millis(10));
        }
        match thread.is_finished() {
            true => drop(thread.join()),
            false => log::warn!(
                "stream destination {} is still closing: exiting without it",
                stream::name(destination.target, destination.canvas)
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::super::audio::{BLOCK_FRAMES, BLOCK_SAMPLES};
    use super::super::mkv;
    use super::super::mkv::tests::{elements, uint};
    use super::*;
    use crate::{EncoderPreset, RecordingSplit, ScaleFilter};

    #[test]
    fn auto_keyframes_are_two_seconds_apart_and_a_chosen_interval_is_kept() {
        let size = CanvasSize {
            width: 1920,
            height: 1080,
        };
        let keyframes = |seconds| {
            let config = OutputConfig {
                keyframe_seconds: seconds,
                ..OutputConfig::in_folder("recordings".into())
            };
            video_settings(&config, RecordingQuality::SameAsStream, size, 60).keyframe_seconds
        };
        assert_eq!(keyframes(0), 2);
        assert_eq!(keyframes(1), 1);
        assert_eq!(keyframes(2), 2);
    }

    #[test]
    fn the_outputs_encode_at_the_output_size_never_above_the_canvas_and_never_stretched() {
        let size = |width, height| CanvasSize { width, height };
        let encoded = |canvas, wanted| {
            let config = OutputConfig {
                output_size: wanted,
                scale_filter: ScaleFilter::Bicubic,
                ..OutputConfig::in_folder("recordings".into())
            };
            let settings = video_settings(&config, RecordingQuality::SameAsStream, canvas, 60);
            assert_eq!(settings.scale, ScaleFilter::Bicubic);
            settings.size
        };
        let qhd = size(2560, 1440);
        assert_eq!(encoded(qhd, None), qhd);
        assert_eq!(encoded(qhd, Some(qhd)), qhd);
        assert_eq!(encoded(qhd, Some(size(1920, 1080))), size(1920, 1080));
        // Listed downscales of the canvas are kept as they are, within rounding of its shape.
        assert_eq!(encoded(qhd, Some(size(1532, 862))), size(1532, 862));
        // Larger than the canvas: the canvas, unscaled.
        let hd = size(1280, 720);
        assert_eq!(encoded(hd, Some(size(1920, 1080))), hd);
        // Of another shape: its height, with the canvas' shape.
        assert_eq!(
            encoded(size(1440, 1080), Some(size(1280, 720))),
            size(960, 720)
        );
    }

    /// Frames of priming, as an AAC-LC encoder has.
    const DELAY: u32 = 2112;
    const FPS: i64 = 30;
    /// When the tone and the pattern start: frame 45, sample 72 000.
    const ONSET_MS: i64 = 1500;

    /// An AAC encoder as the contract has it, without the compression: its decoder would put out
    /// `DELAY` frames of priming and then the input, and each packet, stamped with the time of the
    /// block that went in with it, is one byte that says whether its 1024 decoded frames hold
    /// the tone.
    struct Primed {
        packets: Sender<Encoded>,
        decoded: VecDeque<f32>,
        stamps: VecDeque<i64>,
    }

    impl sound::Encode for Primed {
        fn encode(&mut self, block: &[f32], pts_nanos: i64) -> Result<(), MediaError> {
            if self.stamps.is_empty() && self.decoded.is_empty() {
                let header = Encoded::AudioHeader {
                    config: vec![0x11, 0x90],
                    delay_frames: DELAY,
                };
                let _ = self.packets.send(header);
                self.decoded
                    .extend(std::iter::repeat_n(0.0, DELAY as usize * 2));
            }
            self.decoded.extend(block);
            self.stamps.push_back(pts_nanos);
            // One packet per block: the priming stays in the encoder's tail.
            while let Some(pts_nanos) = self.stamps.pop_front() {
                let loud = self.decoded.drain(..BLOCK_SAMPLES).any(|s| s > 0.25);
                let data = vec![u8::from(loud)];
                let _ = self.packets.send(Encoded::Audio { data, pts_nanos });
            }
            Ok(())
        }

        fn finish(self) -> Result<(), MediaError> {
            Ok(())
        }
    }

    /// When frame `index` is shown, on the session's clock.
    fn frame_time(index: i64) -> i64 {
        index * 1_000_000_000 / FPS
    }

    /// The A/V offset of a recording, measured: a tone and a picture start at the same moment
    /// (1.5 s after the session's first frame), the audio blocks are not aligned to the frames,
    /// and the first block starts before the first frame. The file must play the tone's first
    /// packet within one audio block of the picture.
    #[test]
    fn a_tone_and_a_picture_that_start_together_are_in_the_file_within_one_audio_block() {
        let start = Instant::now() + Duration::from_millis(50);
        let clock = Arc::new(OnceLock::new());
        clock.set(start).unwrap();
        let queue = Arc::new(Queue::new(1, 2, Limit::None, Box::new(|| {})));

        let (video_packets, received) = mpsc::channel();
        Hub::start("video-test", received, 0)
            .unwrap()
            .subscribe(1, queue.clone());
        let (audio_packets, received) = mpsc::channel();
        Hub::start("audio-test", received, 0)
            .unwrap()
            .subscribe(1, queue.clone());
        let (mut tap, incoming) = sound::channel(2);
        let encoder = Primed {
            packets: audio_packets,
            decoded: VecDeque::new(),
            stamps: VecDeque::new(),
        };
        let encoding = thread::spawn(move || sound::run(encoder, incoming, clock));

        // The mixer's blocks start 7 ms before the first frame.
        let first_block = -7_000_000;
        let block_time = |index: i64| first_block + sound::nanos(index * BLOCK_FRAMES as i64);
        let onset = ONSET_MS * 1_000_000;
        let header = Encoded::Header {
            codec: VideoCodec::H264,
            config: vec![1, 0x64, 0, 0x1f, 0xff, 0xe0, 0],
        };
        video_packets.send(header).unwrap();
        let (mut frame, mut block) = (0, 0);
        while frame < 3 * FPS {
            if frame_time(frame) <= block_time(block) {
                let keyframe = frame % FPS == 0;
                let pattern = u8::from(frame_time(frame) >= onset);
                let nal = if keyframe { 0x65 } else { 0x41 };
                let packet = super::super::Packet {
                    data: vec![0, 0, 0, 2, nal, pattern],
                    pts_nanos: frame_time(frame),
                    keyframe,
                };
                video_packets.send(Encoded::Packet(packet)).unwrap();
                frame += 1;
            } else {
                let samples = (0..BLOCK_FRAMES as i64).flat_map(|at| {
                    let time = block_time(block) + sound::nanos(at);
                    let sample = if time >= onset { 0.5 } else { 0.0 };
                    [sample, sample]
                });
                let at = match block_time(block) {
                    nanos if nanos >= 0 => start + Duration::from_nanos(nanos as u64),
                    nanos => start - Duration::from_nanos(nanos.unsigned_abs()),
                };
                tap(&samples.collect::<Vec<_>>(), at);
                block += 1;
            }
            // Both encoders keep up, as live ones do.
            thread::sleep(Duration::from_micros(500));
        }
        drop((video_packets, tap));
        encoding.join().unwrap().unwrap();

        let path = std::env::temp_dir().join(format!("streamgg-av-{}.mkv", std::process::id()));
        let settings = VideoSettings {
            canvas: CanvasKind::Horizontal,
            codec: VideoCodec::H264,
            size: CanvasSize {
                width: 64,
                height: 64,
            },
            fps: FPS as u32,
            kbps: 1000,
            constant_bitrate: true,
            keyframe_seconds: 1,
            preset: EncoderPreset::Balanced,
            hardware: false,
            scale: crate::media::ScaleFilter::Lanczos,
        };
        assert_eq!(
            file::write(&path, Container::Mkv, &settings, &queue, None, &|_| {}),
            None
        );
        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        let child = |data: &[u8], id: u32| {
            let found = elements(data).into_iter().find(|element| element.id == id);
            found
                .map(|element| element.data.to_vec())
                .unwrap_or_default()
        };
        let segment = elements(&bytes).swap_remove(1).data;
        let tracks = child(segment, 0x1654_AE6B);
        let entries = elements(&tracks);
        let delay_ms = uint(&child(entries[1].data, 0x56AA)) as i64 / 1_000_000;
        assert_eq!(delay_ms, 44, "the codec delay is the priming");
        let (mut picture, mut tone, mut first) = (None, None, None);
        for cluster in elements(segment).iter().filter(|e| e.id == 0x1F43_B675) {
            let time = uint(&child(cluster.data, 0xE7)) as i64;
            for block in elements(cluster.data).iter().filter(|e| e.id == 0xA3) {
                let relative = i16::from_be_bytes([block.data[1], block.data[2]]);
                let at = time + i64::from(relative);
                let marked = block.data.last() == Some(&1);
                match block.data[0] {
                    0x81 => {
                        first.get_or_insert((at, block.data[3] == 0x80));
                        if marked {
                            picture.get_or_insert(at);
                        }
                    }
                    _ => {
                        // What a player does with the codec delay.
                        let played = at - delay_ms;
                        assert!(played >= 0, "no audio before the first frame: {played} ms");
                        if marked {
                            tone.get_or_insert(played);
                        }
                    }
                }
            }
        }
        assert_eq!(
            first,
            Some((0, true)),
            "the file starts with a keyframe at 0"
        );
        let (picture, tone) = (picture.unwrap(), tone.unwrap());
        let offset = tone - picture;
        println!("A/V offset: the picture at {picture} ms, the tone at {tone} ms: {offset} ms");
        assert_eq!(picture, ONSET_MS);
        // One block is 21.33 ms; Matroska's millisecond ticks round each side by half of one.
        assert!(offset.abs() <= 22, "{offset} ms apart");
    }

    #[test]
    fn a_recording_has_track_1_and_with_separate_tracks_each_other_mix_once() {
        let channel = |tracks: u8, monitoring| Source {
            id: crate::SourceId(0),
            uuid: String::new(),
            name: String::new(),
            kind: crate::SourceKind::AudioInput,
            obs_id: String::new(),
            tipgg_widget: None,
            settings: Default::default(),
            filters: Vec::new(),
            audio: Some(crate::AudioChannel {
                tracks,
                monitoring,
                ..Default::default()
            }),
            global_audio: None,
            raw: Default::default(),
        };
        let (all, off) = (crate::ALL_TRACKS, Monitoring::Off);
        // Every channel in every track: one mix, one track.
        assert_eq!(
            recorded_tracks(&[channel(all, off), channel(all, off)], true),
            1
        );
        // Alerts out of track 2: tracks 3 to 6 are track 1 again.
        let alerts_out = [channel(all, off), channel(0b11_1101, off)];
        assert_eq!(recorded_tracks(&alerts_out, true), 0b11);
        assert_eq!(recorded_tracks(&alerts_out, false), 1);
        // A mic on track 4 only. Nothing is in tracks 2, 3 and 6, and a channel that is only
        // monitored is in no track.
        let mic = [
            channel(0b00_0001, off),
            channel(0b00_1000, off),
            channel(0b01_0000, Monitoring::MonitorOnly),
        ];
        assert_eq!(recorded_tracks(&mic, true), 0b1001);
        // No channel at all: track 1, silent.
        assert_eq!(recorded_tracks(&[], true), 1);
    }

    /// The blocks of a Matroska file: whether each is video, and its time in milliseconds.
    fn blocks(bytes: &[u8]) -> Vec<(bool, i64)> {
        let segment = elements(bytes).swap_remove(1).data;
        let child = |data: &[u8], id: u32| {
            let found = elements(data).into_iter().find(|element| element.id == id);
            found.map(|element| element.data.to_vec()).unwrap()
        };
        let mut blocks = Vec::new();
        for cluster in elements(segment).iter().filter(|e| e.id == 0x1F43_B675) {
            let time = uint(&child(cluster.data, 0xE7)) as i64;
            for block in elements(cluster.data).iter().filter(|e| e.id == 0xA3) {
                let relative = i16::from_be_bytes([block.data[1], block.data[2]]);
                blocks.push((block.data[0] == 0x81, time + i64::from(relative)));
            }
        }
        blocks
    }

    /// A recording split every second is a file per second, each from a keyframe at 0, and every
    /// frame is in exactly one of them: the video and the audio go on in the next file where
    /// they ended in the one before, on the same timestamp, without a gap or an overlap.
    #[test]
    fn a_split_recording_goes_on_in_the_next_file_at_a_keyframe_without_a_gap() {
        let settings = VideoSettings {
            canvas: CanvasKind::Horizontal,
            codec: VideoCodec::H264,
            size: CanvasSize {
                width: 64,
                height: 64,
            },
            fps: FPS as u32,
            kbps: 1000,
            constant_bitrate: true,
            keyframe_seconds: 1,
            preset: EncoderPreset::Balanced,
            hardware: false,
            scale: crate::media::ScaleFilter::Lanczos,
        };
        let queue = Queue::new(1, 2, Limit::None, Box::new(|| {}));
        let record = vec![1, 0x64, 0, 0x1f, 0xff, 0xe0, 0];
        queue.push(Item::VideoHeader(VideoCodec::H264, record.into()));
        queue.push(Item::AudioHeader(0, [0x11, 0x90].into(), 0));
        let mut frames: Vec<Frame> = (0..3 * FPS)
            .map(|index| Frame {
                video: true,
                track: 0,
                data: [0, 0, 0, 2, if index % FPS == 0 { 0x65 } else { 0x41 }, 0].into(),
                pts: frame_time(index),
                keyframe: index % FPS == 0,
            })
            .collect();
        frames.extend((0..150).map(|index| Frame {
            video: false,
            track: 0,
            data: [0x21, 0].into(),
            pts: index * 20_000_000,
            keyframe: true,
        }));
        frames.sort_by_key(|frame| (frame.pts, !frame.video));
        let expected: Vec<(bool, i64)> = frames
            .iter()
            // Matroska rounds to the millisecond, and each part starts on a whole one.
            .map(|frame| (frame.video, (frame.pts + 500_000) / 1_000_000))
            .collect();
        frames
            .into_iter()
            .for_each(|frame| queue.push(Item::Frame(frame)));
        (0..2).for_each(|_| queue.close());

        let dir = std::env::temp_dir().join(format!("streamgg-split-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("Recording 1.mkv");
        let finished = Mutex::new(Vec::new());
        let split = Some(RecordingSplit::Time(Duration::from_secs(1)));
        let report = |path| lock(&finished).push(path);
        let failure = file::write(&path, Container::Mkv, &settings, &queue, split, &report);
        assert_eq!(failure, None);
        let parts = finished.into_inner().unwrap();
        let names: Vec<_> = parts.iter().map(|part| part.file_name().unwrap()).collect();
        assert_eq!(
            names,
            [
                "Recording 1.mkv",
                "Recording 1 part 2.mkv",
                "Recording 1 part 3.mkv"
            ]
        );
        let mut written = Vec::new();
        for (index, part) in parts.iter().enumerate() {
            let blocks = blocks(&std::fs::read(part).unwrap());
            assert_eq!(blocks.first(), Some(&(true, 0)), "part {index} starts at 0");
            let start = index as i64 * 1000;
            written.extend(blocks.into_iter().map(|(video, at)| (video, start + at)));
        }
        written.sort_by_key(|(video, at)| (*at, !*video));
        assert_eq!(written, expected);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Two seconds of frames in a file of `container`, written as a recording writes them.
    fn two_seconds(path: &Path, container: Container) {
        let settings = VideoSettings {
            canvas: CanvasKind::Horizontal,
            codec: VideoCodec::H264,
            size: CanvasSize {
                width: 64,
                height: 64,
            },
            fps: FPS as u32,
            kbps: 1000,
            constant_bitrate: true,
            keyframe_seconds: 1,
            preset: EncoderPreset::Balanced,
            hardware: false,
            scale: crate::media::ScaleFilter::Lanczos,
        };
        let queue = Queue::new(1, 2, Limit::None, Box::new(|| {}));
        let record = vec![1, 0x64, 0, 0x1f, 0xff, 0xe0, 0];
        queue.push(Item::VideoHeader(VideoCodec::H264, record.into()));
        queue.push(Item::AudioHeader(0, [0x11, 0x90].into(), DELAY));
        for index in 0..2 * FPS {
            let keyframe = index % FPS == 0;
            let data = [0, 0, 0, 2, if keyframe { 0x65 } else { 0x41 }, 0];
            for video in [true, false] {
                queue.push(Item::Frame(Frame {
                    video,
                    track: 0,
                    data: data.into(),
                    pts: frame_time(index),
                    keyframe: keyframe || !video,
                }));
            }
        }
        (0..2).for_each(|_| queue.close());
        assert_eq!(
            file::write(path, container, &settings, &queue, None, &|_| {}),
            None
        );
    }

    /// Whether the Matroska file's segment has an element `id`.
    fn has(bytes: &[u8], id: u32) -> bool {
        let segment = elements(bytes).swap_remove(1).data;
        elements(segment).iter().any(|element| element.id == id)
    }

    /// The Matroska file's duration in milliseconds, 0 when it has none.
    fn duration_ms(bytes: &[u8]) -> f64 {
        let segment = elements(bytes).swap_remove(1).data;
        let top = elements(segment);
        let info = top
            .iter()
            .find(|element| element.id == 0x1549_A966)
            .unwrap();
        let found = elements(info.data).into_iter().find(|e| e.id == 0x4489);
        found.map_or(0., |duration| match duration.data {
            [a, b, c, d] => f64::from(f32::from_be_bytes([*a, *b, *c, *d])),
            data => f64::from_be_bytes(data.try_into().unwrap()),
        })
    }

    /// A Matroska recording that a crash cut short has no index (cues) and no duration; the
    /// repair writes both, and a file that cannot be repaired stays as it was.
    #[test]
    fn a_cut_short_matroska_recording_is_repaired_to_one_with_cues_and_a_duration() {
        const CUES: u32 = 0x1C53_BB6B;
        let dir = std::env::temp_dir().join(format!("streamgg-repair-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // What a crash leaves: the clusters, without what a clean finish adds.
        let cut = dir.join("Recording 1.mkv");
        let track = mkv::VideoTrack {
            width: 64,
            height: 64,
            fps: FPS as u32,
            codec: VideoCodec::H264,
            config: vec![1, 0x64, 0, 0x1f, 0xff, 0xe0, 0],
        };
        let audio = [mkv::AudioTrack {
            config: vec![0x11, 0x90],
            delay_nanos: 0,
        }];
        let file = std::fs::File::create(&cut).unwrap();
        let mut writer = mkv::Writer::new(file, &track, &audio).unwrap();
        for index in 0..2 * FPS {
            let keyframe = index % FPS == 0;
            let data = [0, 0, 0, 2, if keyframe { 0x65 } else { 0x41 }, 0];
            writer.video(frame_time(index), keyframe, &data).unwrap();
            writer.audio(0, frame_time(index), &[0x21, 0]).unwrap();
        }
        drop(writer);
        let bytes = std::fs::read(&cut).unwrap();
        assert!(!has(&bytes, CUES));
        assert_eq!(duration_ms(&bytes), 0.);

        crate::recording::repair(&cut).unwrap();
        let repaired = std::fs::read(&cut).unwrap();
        assert!(has(&repaired, CUES), "seekable");
        let duration = duration_ms(&repaired);
        assert!((1900. ..=2100.).contains(&duration), "{duration} ms");
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            1,
            "no copy is left next to it"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A recording written as a fragmented MP4 becomes a regular one after it stops: one index
    /// (moov) in front of the samples, no fragments.
    #[test]
    fn a_fragmented_mp4_recording_is_made_a_regular_one_with_its_index_in_front() {
        let dir = std::env::temp_dir().join(format!("streamgg-faststart-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("Recording 1.mp4");
        two_seconds(&path, Container::Mp4);
        let find = |bytes: &[u8], tag: &[u8]| bytes.windows(4).position(|w| w == tag);
        let fragmented = std::fs::read(&path).unwrap();
        assert!(find(&fragmented, b"moof").is_some());

        crate::recording::rewrite(&path, &AtomicBool::new(false)).unwrap();
        let regular = std::fs::read(&path).unwrap();
        assert_eq!(find(&regular, b"moof"), None);
        let (moov, mdat) = (find(&regular, b"moov"), find(&regular, b"mdat"));
        assert!(moov.unwrap() < mdat.unwrap(), "faststart");

        // A cancelled rewrite (the app quits) leaves the file as it was.
        let cancelled = AtomicBool::new(true);
        assert!(crate::recording::rewrite(&path, &cancelled).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), regular);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The pauses of a recording leave the time they took out of its file: the video goes on at
    /// the keyframe asked for on resume, right where it paused, and the audio with it.
    #[test]
    fn a_paused_recording_asks_for_a_keyframe_on_resume_and_has_no_gap() {
        let asked = Arc::new(AtomicU64::new(0));
        let counted = Arc::clone(&asked);
        let keyframe = Box::new(move || {
            counted.fetch_add(1, Ordering::Relaxed);
        });
        let queue = Queue::new(1, 2, Limit::None, keyframe);
        let frame = |video: bool, ms: i64, keyframe: bool| {
            Item::Frame(Frame {
                video,
                track: 0,
                data: [0, 0, 0, 2, if keyframe { 0x65 } else { 0x41 }, 0].into(),
                pts: ms * 1_000_000,
                keyframe,
            })
        };
        queue.push(frame(true, 0, true));
        queue.push(frame(false, 0, true));
        queue.push(frame(true, 40, false));
        queue.push(frame(false, 20, true));
        queue.pause(60_000_000);
        queue.push(frame(true, 80, false));
        queue.push(frame(false, 80, true));
        queue.resume(5_000_000_000);
        assert_eq!(asked.load(Ordering::Relaxed), 1, "a keyframe to resume at");
        queue.push(frame(true, 5_040, false));
        queue.push(frame(true, 5_080, true));
        queue.push(frame(false, 5_090, true));
        queue.push(frame(true, 5_120, false));
        (0..2).for_each(|_| queue.close());
        let never = AtomicBool::new(false);
        let out: Vec<_> = std::iter::from_fn(|| queue.pop(&never))
            .map(|frame| (frame.video, frame.keyframe, frame.pts / 1_000_000))
            .collect();
        assert_eq!(
            out,
            [
                (true, true, 0),
                (false, true, 0),
                (false, true, 20),
                (true, false, 40),
                (true, true, 60),
                (false, true, 70),
                (true, false, 100),
            ]
        );
    }

    /// A recording of tracks 1 and 3 has two audio tracks, in that order, each with its own
    /// frames, in the engine's Matroska writer and in FFmpeg's MP4 muxer.
    #[test]
    fn a_recording_of_two_audio_tracks_writes_both_in_order() {
        let settings = VideoSettings {
            canvas: CanvasKind::Horizontal,
            codec: VideoCodec::H264,
            size: CanvasSize {
                width: 64,
                height: 64,
            },
            fps: FPS as u32,
            kbps: 1000,
            constant_bitrate: true,
            keyframe_seconds: 1,
            preset: EncoderPreset::Balanced,
            hardware: false,
            scale: crate::media::ScaleFilter::Lanczos,
        };
        for container in [Container::Mkv, Container::Mp4] {
            let queue = Queue::new(0b101, 3, Limit::None, Box::new(|| {}));
            let record = vec![1, 0x64, 0, 0x1f, 0xff, 0xe0, 0];
            queue.push(Item::VideoHeader(VideoCodec::H264, record.into()));
            // Track 3's record first: the file's tracks still go in the order of the tracks.
            for track in [2, 0] {
                queue.push(Item::AudioHeader(track, [0x11, 0x90].into(), DELAY));
            }
            for index in 0..FPS {
                let (pts, keyframe) = (frame_time(index), index == 0);
                let nal = if keyframe { 0x65 } else { 0x41 };
                queue.push(Item::Frame(Frame {
                    video: true,
                    track: 0,
                    data: [0, 0, 0, 2, nal, 0].into(),
                    pts,
                    keyframe,
                }));
                for track in [0, 2] {
                    queue.push(Item::Frame(Frame {
                        video: false,
                        track,
                        data: [0x21, track].into(),
                        pts,
                        keyframe: true,
                    }));
                }
            }
            (0..3).for_each(|_| queue.close());
            let name = format!("streamgg-tracks-{}", std::process::id());
            let path = std::env::temp_dir()
                .join(name)
                .with_extension(container.extension());
            assert_eq!(
                file::write(&path, container, &settings, &queue, None, &|_| {}),
                None
            );
            let bytes = std::fs::read(&path).unwrap();
            let _ = std::fs::remove_file(&path);

            if container == Container::Mp4 {
                let entries = bytes.windows(4).filter(|window| window == b"mp4a").count();
                assert_eq!(entries, 2, "an AAC sample entry per audio track");
                continue;
            }
            let segment = elements(&bytes).swap_remove(1).data;
            let find = |data: &[u8], id: u32| {
                let found = elements(data).into_iter().find(|element| element.id == id);
                found.map(|element| element.data.to_vec()).unwrap()
            };
            assert_eq!(elements(&find(segment, 0x1654_AE6B)).len(), 3);
            // Matroska track 2 has track 1's frames, track 3 track 3's.
            let mut blocks = Vec::new();
            for cluster in elements(segment).iter().filter(|e| e.id == 0x1F43_B675) {
                for block in elements(cluster.data).iter().filter(|e| e.id == 0xA3) {
                    if block.data[0] != 0x81 {
                        blocks.push((block.data[0], *block.data.last().unwrap()));
                    }
                }
            }
            assert_eq!(blocks.len(), 2 * FPS as usize);
            assert!(
                blocks
                    .iter()
                    .all(|block| matches!(block, (0x82, 0) | (0x83, 2)))
            );
        }
    }

    /// What a hub hands out.
    #[derive(Default)]
    struct Taken(Mutex<Vec<Item>>, Mutex<Option<Sender<()>>>);

    impl Sink for Taken {
        fn push(&self, item: Item) {
            lock(&self.0).push(item);
        }

        fn close(&self) {
            lock(&self.1).take();
        }
    }

    #[test]
    fn an_encoder_made_again_goes_on_under_the_first_record_with_its_own_sets_in_the_stream() {
        // For each codec: the record of an encoder whose parameter sets say `level`, and those
        // sets as they go in the stream.
        type Bytes = fn(u8) -> Vec<u8>;
        let codecs: [(VideoCodec, Bytes, Bytes); 3] = [
            (
                VideoCodec::H264,
                |level| bitstream::avc_config(&[0x67, 100, 0, level], &[0x68, level]).unwrap(),
                |level| vec![0, 0, 0, 4, 0x67, 100, 0, level, 0, 0, 0, 2, 0x68, level],
            ),
            (
                VideoCodec::Hevc,
                // An `hvcC` of 22 bytes and three arrays of one set each.
                |level| {
                    let mut record = vec![1; 22];
                    record.extend([3, 0xA0, 0, 1, 0, 2, 0x40, level]);
                    record.extend([0xA1, 0, 1, 0, 2, 0x42, level, 0xA2, 0, 1, 0, 2, 0x44, level]);
                    record
                },
                |level| {
                    let set = |header| [0, 0, 0, 2, header, level];
                    [set(0x40), set(0x42), set(0x44)].concat()
                },
            ),
            (
                VideoCodec::Av1,
                // An `av1C` of four bytes and the sequence header OBU.
                |level| vec![0x81, level, 0x0C, 0, 0x0A, 1, level],
                |level| vec![0x0A, 1, level],
            ),
        ];
        let packet = |frame: i64, keyframe: bool| {
            Encoded::Packet(super::super::Packet {
                data: vec![0, 0, 0, 2, if keyframe { 0x65 } else { 0x41 }, frame as u8],
                pts_nanos: frame_time(frame),
                keyframe,
            })
        };
        for (codec, record, sets) in codecs {
            let header = |level| Encoded::Header {
                codec,
                config: record(level),
            };
            let (closed, wait) = mpsc::channel();
            let taken = Arc::new(Taken(Mutex::default(), Mutex::new(Some(closed))));
            let (packets, received) = mpsc::channel();
            let hub = Hub::start("video-test", received, 0).unwrap();
            hub.subscribe(1, taken.clone());
            let sent = [
                header(31),
                packet(0, true),
                // The same encoder again, as after a reset of the same graphics device.
                header(31),
                packet(1, true),
                // Another one: its parameter sets go with its keyframes, and stay with them.
                header(40),
                packet(2, true),
                packet(3, false),
                header(31),
                packet(4, true),
            ];
            for encoded in sent {
                packets.send(encoded).unwrap();
            }
            drop(packets);
            assert!(wait.recv_timeout(Duration::from_secs(5)).is_err());
            assert!(hub.ended());

            let taken = std::mem::take(&mut *lock(&taken.0));
            let headers = taken.iter().filter_map(|item| match item {
                Item::VideoHeader(codec, config) => Some((*codec, config.to_vec())),
                _ => None,
            });
            let first = [(codec, record(31))];
            assert_eq!(headers.collect::<Vec<_>>(), first, "one record");
            let frames = taken.iter().filter_map(|item| match item {
                Item::Frame(frame) => Some(frame.data.to_vec()),
                _ => None,
            });
            let slice = |header: u8, frame: u8| vec![0, 0, 0, 2, header, frame];
            assert_eq!(
                frames.collect::<Vec<_>>(),
                [
                    slice(0x65, 0),
                    slice(0x65, 1),
                    [sets(40), slice(0x65, 2)].concat(),
                    slice(0x41, 3),
                    [sets(31), slice(0x65, 4)].concat(),
                ],
                "{codec:?}"
            );
        }
    }

    /// The real thing behind the test above: the platform's hardware encoder and then its
    /// software encoder send to one hub, as after a graphics device was replaced by one with
    /// another encoder, and the files that were given the first one's record play through. In
    /// H.264, and in HEVC where the platform has an encoder of each kind for it.
    #[test]
    fn a_file_plays_through_an_encoder_that_was_replaced_by_one_of_another_kind() {
        use super::super::{Fill, Quad};
        let Ok(gpu) = platform::Gpu::new() else {
            println!("SKIPPED: no graphics device");
            return;
        };
        if !h264_starts(&gpu) {
            println!("SKIPPED: no H.264 encoder starts here");
            return;
        }
        let size = CanvasSize {
            width: 640,
            height: 360,
        };
        let canvas = gpu.canvas(size).unwrap();
        let (width, height) = (size.width as f32, size.height as f32);
        let quad = Quad {
            fill: Fill::Color([0.2, 0.4, 0.6, 1.0]),
            corners: [[0.0, 0.0], [width, 0.0], [width, height], [0.0, height]],
            uv: [0.0, 0.0, 1.0, 1.0],
            opacity: 1.0,
            shape: crate::Shape::default(),
        };
        gpu.compose(&canvas, std::slice::from_ref(&quad));

        'codecs: for codec in [VideoCodec::H264, VideoCodec::Hevc] {
            let settings = |hardware| VideoSettings {
                canvas: CanvasKind::Horizontal,
                codec,
                size,
                fps: FPS as u32,
                kbps: 1000,
                constant_bitrate: false,
                keyframe_seconds: 1,
                preset: EncoderPreset::Balanced,
                hardware,
                scale: crate::media::ScaleFilter::Lanczos,
            };
            let (packets, received) = mpsc::channel();
            let hub = Hub::start("video-test", received, 0).unwrap();
            let containers = [Container::Mkv, Container::Mp4];
            let queues =
                containers.map(|_| Arc::new(Queue::new(0, 1, Limit::None, Box::new(|| {}))));
            for (id, queue) in queues.iter().enumerate() {
                hub.subscribe(id as u64, queue.clone());
            }
            let taken = Arc::new(Taken::default());
            hub.subscribe(9, taken.clone());
            let mut kinds = Vec::new();
            for (index, hardware) in [true, false].into_iter().enumerate() {
                let started =
                    platform::VideoEncoder::new(&gpu, &settings(hardware), packets.clone());
                let mut encoder = match started {
                    Ok(encoder) => encoder,
                    Err(MediaError::Unsupported(what)) if codec != VideoCodec::H264 => {
                        println!("SKIPPED {codec:?}: {what} does not exist");
                        continue 'codecs;
                    }
                    Err(error) => panic!("{codec:?}: {error}"),
                };
                kinds.push(encoder.hardware());
                for frame in 0..45 {
                    let pts = frame_time(index as i64 * 45 + frame);
                    let asked = Instant::now();
                    while encoder.encode(&gpu, &canvas, pts).unwrap()
                        != super::super::Taken::Encoded
                    {
                        assert!(asked.elapsed() < Duration::from_secs(5), "never any room");
                        thread::sleep(Duration::from_millis(1));
                    }
                    // As a live encoder gets them.
                    thread::sleep(Duration::from_millis(2));
                }
                encoder.finish().unwrap();
            }
            drop(packets);

            let dir = std::env::temp_dir().join(format!(
                "streamgg-replaced-{codec:?}-{}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            for (container, queue) in containers.into_iter().zip(&queues) {
                let path = dir.join(format!("replaced.{}", container.extension()));
                assert_eq!(
                    file::write(&path, container, &settings(true), queue, None, &|_| {}),
                    None
                );
                let url = path.to_str().unwrap();
                let mut file = streamgg_ffmpeg::Demuxer::open(url, false, Arc::default()).unwrap();
                let (mut frames, mut last) = (0, None);
                while let Some(decoded) = file.decode_next().expect("every frame decodes") {
                    if let streamgg_ffmpeg::Decoded::Video(frame) = decoded {
                        frames += 1;
                        last = Some(frame);
                    }
                }
                assert_eq!(frames, 90, "{codec:?} {container:?}: both encoders' frames");
                // The colour that went in, as the second encoder's last frame came out.
                let last = last.unwrap();
                let picture = last.bgra().expect("a picture in memory");
                let middle = (size.height / 2) as usize * picture.stride + size.width as usize * 2;
                let pixel = &picture.data[middle..middle + 3];
                let near =
                    |found: u8, expected: f32| (f32::from(found) - expected * 255.0).abs() < 12.0;
                assert!(
                    near(pixel[0], 0.6) && near(pixel[1], 0.4) && near(pixel[2], 0.2),
                    "{codec:?} {container:?}: {pixel:?}"
                );
            }
            let _ = std::fs::remove_dir_all(&dir);

            // Whether this machine had two kinds to test with, and so sets in the stream: an
            // SPS in front of an H.264 keyframe, a VPS in front of an HEVC one.
            let taken = lock(&taken.0);
            let frames = taken.iter().filter_map(|item| match item {
                Item::Frame(frame) => Some(frame),
                _ => None,
            });
            let sets = |frame: &&Frame| match codec {
                VideoCodec::H264 => frame.data[4] & 0x1F == 7,
                _ => (frame.data[4] >> 1) & 0x3F == 32,
            };
            let in_stream = frames.filter(sets).count();
            println!(
                "{codec:?} encoders: hardware {kinds:?}; {in_stream} keyframes carry parameter sets"
            );
            assert_eq!(in_stream > 0, kinds[0] != kinds[1]);
        }
    }

    /// Whether an H.264 encoder, hardware or software, starts on `gpu`. A hosted Windows Server
    /// runner has neither: Microsoft Basic Render Driver and no Media Foundation encoder.
    fn h264_starts(gpu: &platform::Gpu) -> bool {
        let settings = VideoSettings {
            canvas: CanvasKind::Horizontal,
            codec: VideoCodec::H264,
            size: CanvasSize {
                width: 640,
                height: 360,
            },
            fps: FPS as u32,
            kbps: 1000,
            constant_bitrate: false,
            keyframe_seconds: 1,
            preset: EncoderPreset::Balanced,
            hardware: true,
            scale: crate::media::ScaleFilter::Lanczos,
        };
        platform::VideoEncoder::new(gpu, &settings, mpsc::channel().0).is_ok()
    }

    /// The native engine with a colour source and a made-up tone, recording Matroska into a
    /// folder of its own. One at a time: each has a render thread and encoders.
    struct Studio {
        engine: Engine,
        dir: PathBuf,
        _alone: MutexGuard<'static, ()>,
    }

    impl Studio {
        /// `None`, with a line, where the native engine does not start (no graphics device).
        fn open(name: &str) -> Option<Self> {
            static ALONE: Mutex<()> = Mutex::new(());
            let alone = lock(&ALONE);
            if !platform::Gpu::new().is_ok_and(|gpu| h264_starts(&gpu)) {
                println!("SKIPPED {name}: no H.264 encoder starts here");
                return None;
            }
            let dir = std::env::temp_dir().join(format!("streamgg-{name}-{}", std::process::id()));
            let mut engine = Engine::open(dir.join("collections"), |_| {}).unwrap();
            let config = crate::MediaConfig {
                fps: FPS as u32,
                recording_dir: dir.join("recordings"),
                browser_data_dir: dir.join("browser"),
                channels: Default::default(),
            };
            if let Err(error) = engine.start_media(config) {
                println!("SKIPPED {name}: the native engine does not start: {error}");
                return None;
            }
            engine.use_synthetic_audio().unwrap();
            let scene = engine.program_scene();
            let sources = [
                (
                    crate::SourceKind::Color,
                    r#"{ "color": 4280311872, "width": 640, "height": 360 }"#,
                ),
                (
                    crate::SourceKind::AudioInput,
                    r#"{ "test_tone_hz": 440.0 }"#,
                ),
            ];
            for (kind, settings) in sources {
                let source = crate::NewSource {
                    kind,
                    name: format!("{kind:?}"),
                    settings: serde_json::from_str(settings).unwrap(),
                    tipgg_widget: None,
                };
                engine.create_source(Some(scene), source).unwrap();
            }
            engine.configure_outputs(OutputConfig {
                keyframe_seconds: 1,
                recording_format: Container::Mkv,
                clips_dir: dir.join("clips"),
                ..OutputConfig::in_folder(dir.join("recordings"))
            });
            Some(Self {
                engine,
                dir,
                _alone: alone,
            })
        }

        fn outputs(&mut self) -> &mut Outputs {
            &mut self.engine.media.as_mut().unwrap().outputs
        }

        /// Pumps until `done`, for five seconds at most. Whether it came to that.
        fn pump_until(&mut self, done: impl Fn(&mut Self) -> bool) -> bool {
            let until = Instant::now() + Duration::from_secs(5);
            loop {
                pump(&mut self.engine);
                if done(self) {
                    return true;
                }
                if Instant::now() > until {
                    return false;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }

        fn pump_for(&mut self, time: Duration) {
            let until = Instant::now() + time;
            self.pump_until(|_| Instant::now() > until);
        }
    }

    impl Drop for Studio {
        fn drop(&mut self) {
            self.engine.stop_media();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// Of a Matroska file: when each track's first and last block is played, in milliseconds.
    /// `[video, audio]`, `None` for a track without a block.
    fn played(path: &Path) -> [Option<(i64, i64)>; 2] {
        let bytes = std::fs::read(path).unwrap();
        let child = |data: &[u8], id: u32| {
            let found = elements(data).into_iter().find(|element| element.id == id);
            found.map_or(Vec::new(), |element| element.data.to_vec())
        };
        let segment = elements(&bytes).swap_remove(1).data;
        let tracks = child(segment, 0x1654_AE6B);
        let delay = elements(&tracks).get(1).map_or(0, |audio| {
            uint(&child(audio.data, 0x56AA)) as i64 / 1_000_000
        });
        let mut times = [None, None];
        for cluster in elements(segment).iter().filter(|e| e.id == 0x1F43_B675) {
            let time = uint(&child(cluster.data, 0xE7)) as i64;
            for block in elements(cluster.data).iter().filter(|e| e.id == 0xA3) {
                let at = time + i64::from(i16::from_be_bytes([block.data[1], block.data[2]]));
                let (track, at) = match block.data[0] {
                    0x81 => (0, at),
                    _ => (1, at - delay),
                };
                let (_, last) = times[track].get_or_insert((at, at));
                *last = at;
            }
        }
        times
    }

    #[test]
    fn a_video_encoder_that_fails_ends_its_recording_and_the_next_one_is_in_sync() {
        let Some(mut studio) = Studio::open("encoder-failure") else {
            return;
        };
        studio.engine.start_recording().unwrap();
        studio.pump_for(Duration::from_millis(1500));
        assert_eq!(studio.outputs().sounds.len(), 1, "it has an audio track");
        // What the render thread does with an encoder that fails: it ends it and says so.
        let media = studio.engine.media.as_mut().unwrap();
        let failed = media.outputs.videos[0].id;
        media.renderer.end_encoder(failed);
        media.outputs.failing.push(failed);

        let idle = |studio: &mut Studio| studio.engine.recording == OutputState::Idle;
        assert!(studio.pump_until(idle), "the recording ends");
        let reason = OutputFailure::Encoder;
        let notices = [OutputNotice::RecordingFailed { reason }];
        assert_eq!(studio.engine.report.notices, notices);
        assert_eq!(encoders_in_use(&studio.engine), 0, "the AAC encoder too");

        // The next recording gets encoders on a clock of its own: the tracks start together.
        thread::sleep(Duration::from_millis(500));
        studio.engine.start_recording().unwrap();
        studio.pump_for(Duration::from_secs(2));
        studio.engine.stop_recording().unwrap();
        assert!(studio.pump_until(idle), "the file is finished");
        let mut files: Vec<_> = std::fs::read_dir(studio.dir.join("recordings"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        files.sort();
        assert_eq!(
            files.len(),
            2,
            "what the failure left, and the next: {files:?}"
        );
        let [Some(video), Some(audio)] = played(&files[1]) else {
            panic!("a track is missing in {:?}", played(&files[1]));
        };
        println!("after a failure: video {video:?} ms, audio {audio:?} ms");
        assert_eq!(video.0, 0);
        assert!((0..=250).contains(&audio.0), "audio from {} ms", audio.0);
        assert!((video.1 - audio.1).abs() <= 250, "{video:?} {audio:?}");
        assert!(video.1 >= 1500, "{video:?}");
    }

    #[test]
    fn a_stop_does_not_wait_for_a_server_whose_name_is_being_resolved() {
        let Some(mut studio) = Studio::open("resolving") else {
            return;
        };
        let target = |id| StreamTarget {
            id,
            url: stream::tests::UNRESOLVED.into(),
            key: "key".into(),
            canvas: CanvasKind::Horizontal,
        };
        let resolvers = || stream::RESOLVERS.load(Ordering::Relaxed);
        stream::RESOLVING.store(true, Ordering::Relaxed);
        studio.engine.start_stream(vec![target(1)]).unwrap();
        assert!(studio.pump_until(|_| resolvers() == 1), "it connects");
        assert_eq!(studio.engine.stream, OutputState::Starting);

        // Its thread is stuck where the cancel flag is not looked at.
        let asked = Instant::now();
        studio.engine.stop_stream().unwrap();
        assert_eq!(studio.engine.stream, OutputState::Idle);
        assert_eq!(encoders_in_use(&studio.engine), 0);
        studio.engine.start_stream(vec![target(2)]).unwrap();
        let took = asked.elapsed();
        assert!(took < Duration::from_millis(500), "waited {took:?}");
        assert_eq!(studio.engine.stream, OutputState::Starting);
        assert!(studio.pump_until(|_| resolvers() == 2), "the next connects");
        studio.engine.stop_stream().unwrap();
        assert_eq!(studio.engine.stream, OutputState::Idle);

        // The names resolve at last: both threads end, and nobody hears what they say.
        stream::RESOLVING.store(false, Ordering::Relaxed);
        studio.pump_for(Duration::from_millis(500));
        assert_eq!(studio.engine.stream, OutputState::Idle);
        assert_eq!(studio.engine.report.notices, []);
    }

    #[test]
    fn both_canvases_of_one_destination_are_two_streams_that_the_notices_tell_apart() {
        let Some(mut studio) = Studio::open("both-canvases") else {
            return;
        };
        let target = |canvas| StreamTarget {
            id: 7,
            url: "rtmp://127.0.0.1:9/live".into(),
            key: format!("{canvas:?}"),
            canvas,
        };
        let (horizontal, vertical) = (CanvasKind::Horizontal, CanvasKind::Vertical);
        let sizes = |studio: &mut Studio| -> Vec<_> {
            let videos = studio.outputs().videos.iter();
            videos
                .map(|video| (video.key.0.canvas, video.key.0.size, video.key.0.fps))
                .collect()
        };

        // Without the canvas there is nothing to send, and nothing else is sent instead.
        let refused = studio.engine.start_stream(vec![target(vertical)]);
        assert!(matches!(refused, Err(Error::Media(_))), "{refused:?}");
        assert_eq!(encoders_in_use(&studio.engine), 0);

        studio.engine.set_vertical_canvas(true);
        let canvases = studio.engine.doc.canvases;
        let fps = FPS as u32;
        let targets = vec![target(horizontal), target(vertical)];
        studio.engine.start_stream(targets).unwrap();
        assert_eq!(
            sizes(&mut studio),
            [
                (horizontal, canvases.horizontal, fps),
                (vertical, canvases.vertical.unwrap(), fps.min(30)),
            ]
        );
        studio.engine.set_vertical_canvas(false);
        assert!(
            studio.engine.doc.canvases.vertical.is_some(),
            "it stays on while it is streamed"
        );

        // The vertical one alone drops: the notice names it, and goes when the stream stops.
        let outputs = studio.outputs();
        outputs.destinations[1].state = OutputState::Active;
        let (id, events) = (outputs.destinations[1].id, outputs.events.clone());
        let dropped = Event::Destination(id, OutputSignal::Reconnecting, None);
        events.send(dropped).unwrap();
        pump(&mut studio.engine);
        let trying = OutputNotice::StreamReconnecting {
            destination: 7,
            canvas: vertical,
        };
        assert!(studio.engine.report.notices.contains(&trying));
        studio.engine.stop_stream().unwrap();
        assert!(!studio.engine.report.notices.contains(&trying));
        assert_eq!(encoders_in_use(&studio.engine), 0);

        // Nobody listens there: each output fails under its own name.
        let targets = vec![target(horizontal), target(vertical)];
        studio.engine.start_stream(targets).unwrap();
        let idle = |studio: &mut Studio| studio.engine.stream == OutputState::Idle;
        let _ = studio.pump_until(idle);
        let mut failed: Vec<_> = studio
            .engine
            .report
            .notices
            .iter()
            .filter_map(|it| match it {
                OutputNotice::StreamFailed {
                    destination,
                    canvas,
                    ..
                } => Some((*destination, *canvas)),
                _ => None,
            })
            .collect();
        failed.sort_by_key(|(_, canvas)| *canvas == vertical);
        assert_eq!(failed, [(7, horizontal), (7, vertical)]);

        // The horizontal canvas alone makes no vertical encoder.
        studio
            .engine
            .start_stream(vec![target(horizontal)])
            .unwrap();
        assert_eq!(sizes(&mut studio).len(), 1);
        studio.engine.stop_stream().unwrap();
    }

    /// Takes ten blocks and fails.
    struct Failing {
        /// Its hub lives as long as it does.
        _packets: Sender<Encoded>,
        blocks: u32,
    }

    impl sound::Encode for Failing {
        fn encode(&mut self, _: &[f32], _: i64) -> Result<(), MediaError> {
            self.blocks += 1;
            match self.blocks {
                ..=10 => Ok(()),
                _ => Err(MediaError::Encoder("made to fail".into())),
            }
        }

        fn finish(self) -> Result<(), MediaError> {
            Ok(())
        }
    }

    #[test]
    fn an_aac_encoder_that_failed_is_forgotten_and_the_next_output_gets_a_new_one() {
        let Some(mut studio) = Studio::open("aac-failure") else {
            return;
        };
        // Where the recording looks for its audio encoder.
        let media = studio.engine.media.as_mut().unwrap();
        let kbps = media.config.audio_kbps;
        let make = |_packets| {
            Ok(Failing {
                _packets,
                blocks: 0,
            })
        };
        let dead = media
            .outputs
            .start_audio_with(&mut media.audio, (kbps, 0), make);
        studio.engine.start_recording().unwrap();
        let uses = studio.outputs().recording.as_ref().unwrap().uses.unwrap();
        assert_eq!(uses.audio[0], dead, "the recording shares it");

        // It has failed, and the engine has not heard of it yet: it is not shared any more.
        let until = Instant::now() + Duration::from_secs(5);
        while !studio.outputs().sounds[0].hub.ended() {
            assert!(Instant::now() < until, "the encoder fails");
            thread::sleep(Duration::from_millis(10));
        }
        studio.engine.start_replay_buffer().unwrap();
        let sounds = |studio: &mut Studio| -> Vec<u64> {
            let sounds = studio.outputs().sounds.iter();
            sounds.map(|sound| sound.id).collect()
        };
        let new = studio
            .outputs()
            .replay
            .as_ref()
            .unwrap()
            .uses
            .unwrap()
            .audio[0];
        assert!(new.is_some() && new != dead, "{new:?} is a new encoder");
        // And once it has: forgotten.
        assert!(studio.pump_until(|studio| sounds(studio) == Vec::from_iter(new)));
        let heard = |studio: &mut Studio| {
            let replay = studio.outputs().replay.as_ref().unwrap();
            !replay.ring.clip().headers().audio.is_empty()
        };
        assert!(studio.pump_until(heard), "the new encoder is heard");
        assert_eq!(
            studio.engine.recording,
            OutputState::Active,
            "video goes on"
        );

        studio.engine.stop_recording().unwrap();
        studio.engine.stop_replay_buffer().unwrap();
        let idle = |studio: &mut Studio| studio.engine.recording == OutputState::Idle;
        assert!(studio.pump_until(idle), "the file is finished");
        assert_eq!(encoders_in_use(&studio.engine), 0);
        assert_eq!(studio.engine.report.notices, []);
    }
}
