//! The seam where the media backend attaches.
//!
//! Everything in this file needs a media backend: capture, encoding, outputs, device and encoder
//! discovery. On Windows and macOS the backend is StreamGG's own engine, below in this module
//! (ADR 0007), and what it does not do yet fails with [`Error::Media`]. A build for another
//! system has no backend: each operation fails with [`Error::MediaBackendUnavailable`] and changes
//! nothing. No operation reports success, a level or a live state it does not have.
//!
//! The outputs (stream, recording, replay buffer) only take the request in `start_*` / `stop_*`:
//! what the backend then reports reaches the state through [`Engine::pump_media`] and
//! [`OutputState::after`]. The preview is a native surface the backend draws into; no frame
//! reaches the WebView.
//!
//! # The backend
//!
//! StreamGG's own engine on the media APIs of the operating system (ADR 0007). No libobs.
//!
//! What is shared between the platforms is here and in the modules below: the state model turned
//! into pictures (`compose`), the render thread (`render`), the audio engine (`audio`), the
//! outputs (`outputs`: recordings, stream destinations and the replay buffer, with the files of
//! `mkv` and FFmpeg's muxer) and the engine operations of the seam above. What differs is one
//! module per platform, `win` or `mac`, used as `platform`.
//!
//! # What a platform module provides
//!
//! The two modules have the same items with the same signatures; the build of each platform is
//! what checks it. Everything stays on the GPU: no call here may copy a frame through system
//! memory.
//!
//! - `Gpu`: the graphics device and the compositor, `Send + Sync`. `Gpu::canvas` makes a BGRA
//!   render target, `Gpu::compose` clears it to opaque black and draws [`Quad`]s back to front
//!   with premultiplied-alpha blending and bilinear sampling. A quad's fill may be another
//!   canvas drawn earlier ([`Fill::Canvas`]): the scene a fade leaves, or a filtered source.
//!   `Gpu::lost(&self) -> bool` says that the device is gone (a driver that was replaced or
//!   reset, an adapter or an external GPU that went away); the render thread asks once per
//!   frame, so it is cheap. Nothing is made on or drawn with a `Gpu` that is lost: the render
//!   thread lets go of everything that was made on it and makes a new one with `Gpu::new`
//!   (`render`). `Gpu::lose(&self)` makes `lost` say so, for tests.
//! - `Gpu::filter(&self, input: &Fill, size: (u32, u32), passes: &[filters::Pass],
//!   targets: &mut [Option<Canvas>; 2]) -> Option<usize>`: draws a source's video filter chain
//!   (`filters`). Each pass samples the one before (the first samples `input` times its tint),
//!   and writes all of a target of `size` pixels with its effect's shader and no blending,
//!   premultiplied alpha in and out; the passes take the two targets in turn, which are made
//!   here when missing or of another size and kept by the caller for the next frame. Returns
//!   the index of the target that holds the result, `None` when nothing was drawn. The
//!   shaders compile on the first call, not before; `Gpu::prepare_filters(&self)` is that
//!   compilation alone, from any thread, and a call that comes while another thread compiles
//!   waits for it.
//! - `load_image(gpu: &Gpu, path: &Path) -> Option<Frame>`: a picture file as a texture, as
//!   the image source decodes it, for the mask and colour table filters. From any thread.
//! - `Frame`: a source's picture as a texture. `Frame::size` is what the source says its size
//!   is, `Frame::texture_size` the pixels the texture has, which is fewer for a picture that
//!   is stored smaller than it is.
//! - `Capture`: one running capture of a display or window. `Capture::start` reads the source's
//!   settings in the scene collection format (the keys of the source type `SourceSpec::obs_id`),
//!   `advance` takes the newest frame the OS has, without waiting, and `frame` is that frame as
//!   a texture. Dropping it ends the capture and frees what it held.
//! - `Preview`: a surface in the view the shell placed. Made and dropped on the main thread,
//!   drawn on the render thread: `present` scales the canvas to the whole view and never waits
//!   for the display. `Preview::rebind(&mut self, gpu: &Gpu) -> Result<(), MediaError>` binds
//!   the surface, in the view it has, to another device after the one it was made on is gone,
//!   on the render thread; a preview that could not be bound shows nothing until it is.
//! - `VideoEncoder`: takes the canvas at a timestamp and sends [`Encoded`] to a channel: one
//!   `Header`, then packets in presentation order (no frame reordering), in the codec of
//!   [`VideoSettings::codec`]; `VideoEncoder::new` fails with [`MediaError::Unsupported`] when
//!   the machine has no encoder of that codec. `encode` says what became of the frame
//!   ([`Taken`]): it never waits when the encoder has no room; `request_keyframe` makes the
//!   next frame it takes a keyframe; `set_bitrate(kbps)` changes the bitrate from about the next
//!   frame on, in the rate control it started with; `finish` returns after the last packet was
//!   sent.
//!   `ended` says that the capture is over for good, and the render thread starts a new one.
//! - `captures`, `capture_devices`, `video_encoders`: what the platform can capture and encode;
//!   the encoders of every codec it has one for.
//! - `keep_pages(sources: Vec<SourceId>)`: the browser sources whose page stays, hidden, while no
//!   picture that is drawn shows them: the ones whose `shutdown` setting is off. Any other page
//!   goes with its capture. Called from any thread whenever the sources change, and with none
//!   when the backend stops. A platform without browser sources has nothing to keep.
//! - `set_browser_data_dir(dir: PathBuf)`: where browser sources keep their web data, from
//!   [`MediaConfig::browser_data_dir`], when the backend starts.
//! - `offscreen_view`: a view in no window, for the tests.
//! - `render_thread_started`, `render_thread_active`: hooks for thread priority and timer
//!   resolution.
//! - `outputs_running(running: bool)`: called on the render thread when the first output starts
//!   and the last one ends; the machine and its display do not go to sleep in between.
//!
//! # Audio
//!
//! The audio engine is shared (`audio`): 48 kHz, `f32`, in blocks of 1024 frames, in stereo or the
//! layout of [`MediaConfig::channels`]. `cpal`
//! opens microphones and line inputs on both platforms and, on Windows, records what an output
//! device plays. What `cpal` does not do is the platform module's, in its `audio` module, with
//! the same items and signatures on both platforms. An item that is not built yet is a stub that
//! fails with [`MediaError::Unsupported`].
//!
//! - `audio_captures(obs_id: &str) -> bool`: whether the module itself captures audio sources of
//!   that type: `coreaudio_output_capture` and `sck_audio_capture` on macOS,
//!   `wasapi_process_output_capture` on Windows, where a `window_capture` or `game_capture` with
//!   `capture_audio` on is heard as the application of its window too. A source type that neither `cpal` nor the module
//!   captures is reported in `Snapshot::unavailable_sources`.
//! - `audio_devices(kind: SourceKind) -> Vec<CaptureDevice>`: what a new source of that kind
//!   could capture. An `id` is what the source's settings then name it by, under the key
//!   `collection::device_key` gives. Called on the main thread; it asks for no permission.
//! - `AudioCapture::start(source: &SourceSpec, sink: audio::Sink) -> Result<AudioCapture,
//!   MediaError>`, and `AudioCapture: Send`. Called on the audio thread, never on the main
//!   thread; the mix stands still until it returns, so it does not wait for a person (a
//!   permission prompt is asked for and the capture fails until it is answered; the mixer tries
//!   again every two seconds). It reads the source's settings in the scene collection format and
//!   delivers the sound to `sink` on whatever thread the OS calls back on, one call at a time:
//!   `Sink::write` for interleaved `f32`, `Sink::write_planar` for one buffer per side, each
//!   with the sample rate of that buffer. The sink converts to 48 kHz and the layout of the mix and
//!   queues. The
//!   engine made the queue; a write takes no lock, allocates nothing and never waits, and the
//!   module's callback must not either. A capture that is over for good stores `true` in
//!   `Sink::lost_flag()`, and the mixer starts a new one. Dropping the `AudioCapture` ends the
//!   capture and frees what it held.
//! - `AacEncoder`: AAC-LC from the mix, `Send`.
//!   `AacEncoder::new(kbps: u32, layout: ChannelLayout, packets: Sender<Encoded>) ->
//!   Result<AacEncoder, MediaError>` may take a moment and is called off the audio thread. The
//!   layout is one [`ChannelLayout::encoded`] gives, its channels in the order of
//!   `audio/layout.rs`; `kbps` is for all of them together.
//!   `encode(&mut self, block: &[f32], pts_nanos: i64) -> Result<(), MediaError>` takes one block
//!   of the mix (`audio::BLOCK_FRAMES` frames, interleaved) and the time of its first frame,
//!   counted like a video frame's. It is called once per block, in order, possibly on the audio
//!   thread: it encodes there and waits for nothing. On Windows `cpal` makes the audio thread a
//!   single-threaded COM apartment when it opens a device there, so the encoder must not depend
//!   on the apartment of the thread that calls it. The encoder sends one
//!   [`Encoded::AudioHeader`], then one [`Encoded::Audio`] per block, in order and stamped with
//!   the `pts_nanos` its block came with; a packet may come out some blocks after its block went
//!   in. The encoder's own delay (priming) is not in the timestamps: the header says how many
//!   frames it is. `finish(self) -> Result<(), MediaError>` returns after the packet of the last
//!   block was sent.
//!
//! # What is built
//!
//! The engine draws colour sources, displays and windows, web pages (browser sources; ADR 0010),
//! mixes and meters the audio devices
//! `cpal` opens, records H.264, HEVC or AV1 (what the machine has an encoder for) and AAC into
//! Matroska, MP4 and MOV, streams to RTMP and RTMPS servers and keeps a replay buffer (`outputs`). Sources of every other kind are reported in
//! `Snapshot::unavailable_sources`. The programme cuts or fades between scenes (`render`; a
//! stinger and a move fade for now), and the built-in video filters apply to a source's picture
//! (`filters`). SRT and WHIP are not here yet and say so.

use std::fmt;
use std::path::PathBuf;

use crate::{CanvasKind, CanvasSize, CaptureDevice, Encoder, Engine, Error, SourceId, SourceKind};

#[cfg(doc)]
use crate::OutputState;

/// Whether this build links a media backend. Whether one runs is [`Engine::media_running`],
/// which is what `Snapshot::media_backend` reports.
pub const MEDIA_BACKEND_AVAILABLE: bool = cfg!(media);

/// What the media backend takes from the app settings when it starts. The canvas size is the
/// engine's own.
#[derive(Debug, Clone)]
pub struct MediaConfig {
    /// Frames per second of the canvas.
    pub fps: u32,
    /// The folder recordings go to. Created when the first recording starts.
    pub recording_dir: PathBuf,
    /// Where browser sources keep their web data (cookies, storage, cache): on Windows the user
    /// data folder of their WebView2, apart from the app UI's (ADR 0010). WebKit on macOS keeps
    /// the app's own. Created when the first browser source starts.
    pub browser_data_dir: PathBuf,
    /// The channels of the mix, and with them of every recording and stream.
    pub channels: ChannelLayout,
}

/// The channels of the mix (Settings › Audio › Channels).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ChannelLayout {
    Mono,
    #[default]
    Stereo,
    /// Front left and right, and the low frequencies (LFE).
    #[serde(rename = "2.1")]
    TwoPointOne,
    /// Front left, right and centre, and one channel at the back.
    #[serde(rename = "4.0")]
    Four,
    /// 4.0 with the low frequencies.
    #[serde(rename = "4.1")]
    FourPointOne,
    /// Front left, right and centre, the low frequencies, and two channels at the back.
    #[serde(rename = "5.1")]
    FivePointOne,
    /// 5.1 with one more channel on each side.
    #[serde(rename = "7.1")]
    SevenPointOne,
}

impl ChannelLayout {
    /// Every layout, the fewest channels first.
    pub const ALL: [Self; 7] = [
        Self::Mono,
        Self::Stereo,
        Self::TwoPointOne,
        Self::Four,
        Self::FourPointOne,
        Self::FivePointOne,
        Self::SevenPointOne,
    ];

    /// The layout recordings and streams have when this one is chosen. The systems' AAC encoders
    /// do not take every layout: Windows' takes one, two or six channels ("AAC Encoder",
    /// Microsoft Learn), and macOS' neither 2.1 nor 4.1. What they do not take goes out as 5.1,
    /// which has a place for every channel of it but 7.1's sides, and those are mixed into the
    /// back.
    pub const fn encoded(self) -> Self {
        match self {
            Self::Mono | Self::Stereo | Self::FivePointOne => self,
            Self::Four | Self::SevenPointOne if !cfg!(windows) => self,
            _ => Self::FivePointOne,
        }
    }

    pub const fn channels(self) -> usize {
        match self {
            Self::Mono => 1,
            Self::Stereo => 2,
            Self::TwoPointOne => 3,
            Self::Four => 4,
            Self::FourPointOne => 5,
            Self::FivePointOne => 6,
            Self::SevenPointOne => 8,
        }
    }
}

/// How the outputs encode and where their files go: Settings › Output and Settings › Stream, as
/// the shell hands them over with [`Engine::configure_outputs`] right before an output starts.
/// An output that already runs keeps what it started with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputConfig {
    pub codec: VideoCodec,
    /// Use a hardware encoder. `false` asks for the software encoder (x264).
    pub hardware: bool,
    /// Constant bitrate; `false` is variable bitrate.
    pub constant_bitrate: bool,
    pub video_kbps: u32,
    /// Seconds between keyframes; 0 is "Auto": 2 seconds, what the platforms ask for.
    pub keyframe_seconds: u32,
    pub preset: EncoderPreset,
    pub audio_kbps: u32,
    /// Record the mixer's audio tracks that differ from track 1 as tracks of their own, next to
    /// track 1. Off, a recording has track 1 only. The stream and the replay buffer always have
    /// track 1, the stream mix.
    pub separate_audio_tracks: bool,
    pub recording_dir: PathBuf,
    /// The container of recordings and clips.
    pub recording_format: Container,
    pub recording_quality: RecordingQuality,
    pub clips_dir: PathBuf,
    /// How much the replay buffer keeps.
    pub replay_seconds: u32,
    /// Retry a stream connection that dropped (20 times, 2 seconds apart at first, then backing
    /// off). `false` ends that destination at once.
    pub reconnect: bool,
    /// Lower the stream's video bitrate while a destination's connection does not keep up, and
    /// raise it again once it does (see `outputs/congestion.rs`). Recordings keep theirs.
    pub lower_bitrate_when_congested: bool,
    /// Send the stream this many seconds late (Settings › Stream › Stream delay); 0 is live.
    /// Recordings, the replay buffer and the preview are not delayed. See `outputs/queue.rs`.
    pub stream_delay_seconds: u32,
    /// The size the stream, the recordings and the replay buffer encode at (Settings › Video ›
    /// Output resolution), as [`output_size`] fits it to the horizontal canvas; `None` is the
    /// canvas' own size.
    pub output_size: Option<CanvasSize>,
    /// The frame rate of the vertical canvas' stream (Settings › Video › Vertical frame rate),
    /// never above the canvases'. It is encoded at that canvas' own size.
    pub vertical_fps: u32,
    /// How the programme is scaled to an output size that is not the canvas'.
    pub scale_filter: ScaleFilter,
    /// Start a new file when the recording's file holds this much (Settings › Output › Split
    /// recording); `None` is one file.
    pub recording_split: Option<RecordingSplit>,
}

/// When a recording goes on in a new file: at the first keyframe after its file holds this much
/// time, or this many bytes of video and audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordingSplit {
    Time(std::time::Duration),
    Size(u64),
}

impl OutputConfig {
    /// The Settings › Output defaults, with recordings in `recording_dir` and clips in its
    /// `Clips` folder.
    pub fn in_folder(recording_dir: PathBuf) -> Self {
        Self {
            codec: VideoCodec::H264,
            hardware: true,
            constant_bitrate: true,
            video_kbps: 6000,
            keyframe_seconds: 2,
            preset: EncoderPreset::Quality,
            audio_kbps: 160,
            separate_audio_tracks: true,
            clips_dir: recording_dir.join("Clips"),
            recording_dir,
            recording_format: Container::Mkv,
            recording_quality: RecordingQuality::SameAsStream,
            replay_seconds: 30,
            reconnect: true,
            lower_bitrate_when_congested: true,
            stream_delay_seconds: 0,
            output_size: None,
            vertical_fps: 30,
            scale_filter: ScaleFilter::Lanczos,
            recording_split: None,
        }
    }
}

/// The filter that scales the programme to the output size, on the GPU once per frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ScaleFilter {
    #[default]
    Lanczos,
    Bicubic,
    Bilinear,
}

/// The size the outputs encode at when Settings asks for `wanted` and the canvas is `canvas`.
/// Never larger than the canvas: a size that does not fit below it is the canvas' own, and no
/// scaling happens. A size that fits keeps its height and, when it is not of the canvas' shape
/// (Settings kept it from an earlier canvas), takes the width of that shape, so the picture is
/// never stretched.
pub fn output_size(canvas: CanvasSize, wanted: CanvasSize) -> CanvasSize {
    if wanted.width >= canvas.width || wanted.height >= canvas.height || wanted.height < 2 {
        return canvas;
    }
    let shaped = u64::from(canvas.width) * u64::from(wanted.height) / u64::from(canvas.height);
    let shaped = ((shaped as u32).div_ceil(2) * 2).max(2);
    // Within rounding of the canvas' shape: the size as Settings lists it.
    if shaped.abs_diff(wanted.width) <= 4 {
        wanted
    } else {
        CanvasSize {
            width: shaped,
            height: wanted.height,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    Hevc,
    Av1,
}

/// The trade between picture quality and encoder load, for encoders that have one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderPreset {
    Quality,
    Balanced,
    Performance,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    /// Matroska: readable up to the last second when the app dies while recording.
    Mkv,
    /// Written fragmented, so it survives the same way.
    Mp4,
    Mov,
}

impl Container {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Mkv => "mkv",
            Self::Mp4 => "mp4",
            Self::Mov => "mov",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordingQuality {
    /// The stream's bitrate, and with it the stream's encoder: one encode for both.
    SameAsStream,
    /// Constant quality, encoded separately from the stream.
    High,
    NearLossless,
}

/// What the stream has sent so far, over all its destinations.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct OutputStats {
    /// Video frames handed to the destinations' connections.
    pub frames: u64,
    /// Video frames dropped because a connection was too slow.
    pub dropped: u64,
    pub bytes: u64,
    /// Since the stream started: canvas frames that were never drawn because drawing fell
    /// behind, frames a video encoder had no room for, and frames it left out to hold its
    /// bitrate. None of them reached any output.
    pub late: u64,
    pub skipped: u64,
    pub held: u64,
    /// The bitrate the stream's video is encoded at now, in kbps: lower than the settings' while
    /// a destination is congested. 0 when no destination streams.
    pub video_kbps: u32,
}

/// One place a stream goes. The shell builds it from the app settings and the OS keychain right
/// before the stream starts; it is not IPC data and cannot be serialised.
#[derive(Clone, PartialEq, Eq)]
pub struct StreamTarget {
    /// The destination's id in the app settings. The engine only hands it back, in
    /// [`crate::OutputNotice::StreamFailed`].
    pub id: u32,
    /// `rtmp://`, `rtmps://`, `srt://` or (WHIP) `https://`.
    pub url: String,
    /// The stream key or bearer token; empty when the URL needs none.
    pub key: String,
    /// The canvas this destination receives.
    pub canvas: CanvasKind,
}

impl fmt::Debug for StreamTarget {
    // The key must not reach a log or a crash report.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamTarget")
            .field("id", &self.id)
            .field("url", &self.url)
            .field("canvas", &self.canvas)
            .finish_non_exhaustive()
    }
}

/// Whether this system can capture a source of `kind` at all, so that the app does not offer one
/// that would stay silent: application audio needs Windows' process loopback (Windows 11).
pub fn kind_supported(kind: SourceKind) -> bool {
    #[cfg(windows)]
    if kind == SourceKind::AppAudio {
        return platform::app_audio_supported();
    }
    let _ = kind;
    true
}

/// The VST3 plugins in `folders`, by name. Only lists files, which is quick: nothing is loaded.
pub fn find_plugins(folders: &[PathBuf]) -> Vec<crate::PluginFile> {
    #[cfg(media)]
    return plugin::find(folders);
    #[cfg(not(media))]
    {
        let _ = folders;
        Vec::new()
    }
}

/// The effects in the plugin file `path`, which has to be in one of `folders`. Loads it, in a
/// process of its own, so this takes a moment: not on the UI thread.
pub fn inspect_plugin(
    path: &std::path::Path,
    folders: &[PathBuf],
) -> Result<Vec<crate::PluginClass>, crate::PluginFailure> {
    #[cfg(media)]
    return plugin::inspect(path, folders);
    #[cfg(not(media))]
    {
        let _ = (path, folders);
        Err(crate::PluginFailure::NotFound)
    }
}

/// The modes the camera or capture card `device` offers, the largest and fastest first: a
/// [`CaptureDevice::id`], or empty for the device a source without one opens. Empty when it is not
/// there or does not say. Starts no capture, but asks the device, which can take a moment: not on
/// the UI thread.
pub fn camera_modes(device: &str) -> Vec<crate::CameraMode> {
    #[cfg(media)]
    return platform::camera_modes(device);
    #[cfg(not(media))]
    {
        let _ = device;
        Vec::new()
    }
}

/// Runs this process as the host of a plugin, and never returns, when that is what it was started
/// for (`media/plugin.rs`). A program that uses the engine calls it first thing in `main`: the
/// engine starts the program itself again for every plugin.
pub fn run_plugin_host_if_asked() {
    #[cfg(media)]
    if std::env::args_os().nth(1).as_deref() == Some(plugin::HOST_ARGUMENT.as_ref()) {
        plugin::host::run();
    }
}

impl Engine {
    /// Starts the media backend on the horizontal canvas. Call it once, on the main thread, and
    /// drop the engine there too. Until it has run, and in a build without a media backend, every
    /// media operation fails with [`Error::MediaBackendUnavailable`].
    pub fn start_media(&mut self, config: MediaConfig) -> Result<(), Error> {
        #[cfg(media)]
        return start(self, config);
        #[cfg(not(media))]
        {
            let _ = config;
            Err(Error::MediaBackendUnavailable)
        }
    }

    /// Whether the media backend runs: [`Engine::start_media`] succeeded and
    /// [`Engine::stop_media`] has not been called. `Snapshot::media_backend` reports this.
    pub fn media_running(&self) -> bool {
        #[cfg(media)]
        return self.media.is_some();
        #[cfg(not(media))]
        false
    }

    /// The size of a source's picture in source pixels, which an item's [`crate::Crop`] is counted
    /// in: after the source's crop filters, before any item's crop. As the source was last drawn,
    /// so `None` until the backend has shown it once; a colour source's is always known.
    pub fn source_size(&self, source: SourceId) -> Option<(u32, u32)> {
        let source = self.doc.sources.iter().find(|known| known.id == source)?;
        let size = match source.kind {
            SourceKind::Color => Some(crate::collection::color_size(&source.settings)),
            #[cfg(media)]
            _ => self.source_sizes.get(&source.id).copied(),
            #[cfg(not(media))]
            _ => None,
        };
        #[cfg(media)]
        let size = size.map(|size| {
            let filters = filters::video_filters(&source.filters);
            let [left, top, right, bottom] = filters::crop(&filters, size);
            (size.0 - left - right, size.1 - top - bottom)
        });
        size
    }

    /// Takes what the backend did on its own threads since the last call into the engine state
    /// and emits the changes. Those threads never touch the engine; this is where their effects
    /// arrive.
    ///
    /// Call it on the main thread, about ten times a second, for as long as the media backend
    /// runs. It never blocks, and when nothing happened it only polls: keep it that way, the
    /// shell calls it while the app is idle. Without a running backend it does nothing.
    pub fn pump_media(&mut self) {
        #[cfg(media)]
        pump(self);
    }

    /// Shuts the media backend down. Call it on the main thread before the app exits: the
    /// previews are released there, and the engine itself may never be dropped.
    ///
    /// A recording or replay buffer that still runs is finished first, which waits for its file.
    /// A stream destination is closed too, but one that is in the middle of connecting is not
    /// waited for longer than a moment, instead of blocking the exit for as long as the network
    /// takes.
    pub fn stop_media(&mut self) {
        #[cfg(media)]
        stop(self);
    }

    /// One audio meter frame (the layout is in [`crate::meters`]) for the stream mix and every
    /// mixer channel, with the highest levels since the previous call. `None` without a running
    /// media backend.
    ///
    /// The first call starts the metering, and it runs until [`Engine::stop_meters`]: call this
    /// only while something shows the levels, about 30 times a second. The metering is what keeps
    /// the mixer and the audio devices running while nothing else listens
    /// (`media/audio.rs`).
    pub fn meter_frame(&mut self) -> Option<Vec<u8>> {
        #[cfg(media)]
        return meter_frame(self);
        #[cfg(not(media))]
        None
    }

    /// Stops the metering [`Engine::meter_frame`] started.
    pub fn stop_meters(&mut self) {
        #[cfg(media)]
        stop_meters(self);
    }

    /// Sets how the next output that starts encodes and where its file goes. Without a running
    /// media backend there is nothing to configure.
    pub fn configure_outputs(&mut self, config: OutputConfig) {
        #[cfg(media)]
        configure_outputs(self, config);
        #[cfg(not(media))]
        let _ = config;
    }

    /// Starts streaming to `targets`, one connection each, and returns once the connections are
    /// being made: the stream is `Starting` until [`Engine::pump_media`] hears from them. The
    /// stream runs while at least one target is up; one that fails is reported in
    /// `OutputReport::notices` and the others carry on. An error means no target could be
    /// started at all.
    ///
    /// The engine hands each key to its connection and keeps none.
    pub fn start_stream(&mut self, targets: Vec<StreamTarget>) -> Result<(), Error> {
        #[cfg(media)]
        return start_stream(self, targets);
        #[cfg(not(media))]
        {
            let _ = targets;
            Err(Error::MediaBackendUnavailable)
        }
    }

    /// Whether this backend can stream at all. The shell asks before it takes a stream key out
    /// of the keychain.
    pub fn streaming_supported(&self) -> Result<(), Error> {
        #[cfg(media)]
        return Ok(());
        #[cfg(not(media))]
        Err(Error::MediaBackendUnavailable)
    }

    /// Asks the stream to stop. It is `Stopping` until every connection is closed. With a stream
    /// delay nothing more is captured but what the delay holds is still sent, at its pace:
    /// [`crate::Outputs::stream_finishing_seconds`] counts it down.
    pub fn stop_stream(&mut self) -> Result<(), Error> {
        #[cfg(media)]
        return stop_stream(self);
        #[cfg(not(media))]
        Err(Error::MediaBackendUnavailable)
    }

    /// Ends a stream that is finishing what its delay holds at once: the rest is dropped and the
    /// connections closed. Does nothing when the stream is not stopping.
    pub fn stop_stream_now(&mut self) -> Result<(), Error> {
        #[cfg(media)]
        return stop_stream_now(self);
        #[cfg(not(media))]
        Err(Error::MediaBackendUnavailable)
    }

    /// What the stream has sent so far, over all its targets.
    pub fn stream_stats(&self) -> OutputStats {
        #[cfg(media)]
        return stream_stats(self);
        #[cfg(not(media))]
        OutputStats::default()
    }

    /// How many encoders run. Outputs with the same settings share one, so a stream and a
    /// recording at the stream's quality come to two: one for video, one for audio.
    pub fn encoders_in_use(&self) -> usize {
        #[cfg(media)]
        return encoders_in_use(self);
        #[cfg(not(media))]
        0
    }

    /// Starts recording the programme into a new file in the recording folder.
    pub fn start_recording(&mut self) -> Result<(), Error> {
        #[cfg(media)]
        return start_recording(self);
        #[cfg(not(media))]
        Err(Error::MediaBackendUnavailable)
    }

    /// Asks the recording to stop. It is `Stopping` until the file is finished; a
    /// recording that ended by itself is reported as `OutputNotice::RecordingFailed`.
    pub fn stop_recording(&mut self) -> Result<(), Error> {
        #[cfg(media)]
        return stop_recording(self);
        #[cfg(not(media))]
        Err(Error::MediaBackendUnavailable)
    }

    /// Pauses the recording: nothing is written until [`Engine::resume_recording`], while the
    /// stream and the replay buffer go on. Pausing a paused recording changes nothing.
    pub fn pause_recording(&mut self) -> Result<(), Error> {
        #[cfg(media)]
        return pause_recording(self, true);
        #[cfg(not(media))]
        Err(Error::MediaBackendUnavailable)
    }

    /// Goes on writing a paused recording, from the next keyframe (asked for now), its time
    /// counting on from where it paused.
    pub fn resume_recording(&mut self) -> Result<(), Error> {
        #[cfg(media)]
        return pause_recording(self, false);
        #[cfg(not(media))]
        Err(Error::MediaBackendUnavailable)
    }

    /// Starts keeping the last `OutputConfig::replay_seconds` of the programme in memory.
    pub fn start_replay_buffer(&mut self) -> Result<(), Error> {
        #[cfg(media)]
        return start_replay_buffer(self);
        #[cfg(not(media))]
        Err(Error::MediaBackendUnavailable)
    }

    pub fn stop_replay_buffer(&mut self) -> Result<(), Error> {
        #[cfg(media)]
        return stop_replay_buffer(self);
        #[cfg(not(media))]
        Err(Error::MediaBackendUnavailable)
    }

    /// Asks the replay buffer to write what it holds to a new file in the clips folder. The
    /// file is complete when `OutputReport::last_clip` names it.
    pub fn save_replay(&mut self) -> Result<(), Error> {
        #[cfg(media)]
        return save_replay(self);
        #[cfg(not(media))]
        Err(Error::MediaBackendUnavailable)
    }

    /// The sources the media backend could not create; see `Snapshot::unavailable_sources`.
    pub fn unavailable_sources(&self) -> Vec<crate::SourceId> {
        #[cfg(media)]
        return unavailable_sources(self);
        #[cfg(not(media))]
        Vec::new()
    }

    /// Changes the frame rate of the canvases. Like a canvas size, it cannot change while an
    /// output runs: that fails with [`Error::OutputActive`] and changes nothing.
    pub fn set_media_fps(&mut self, fps: u32) -> Result<(), Error> {
        self.require_idle()?;
        if fps == 0 {
            return Err(Error::Invalid("the frame rate cannot be 0".into()));
        }
        #[cfg(media)]
        return set_fps(self, fps);
        #[cfg(not(media))]
        Err(Error::MediaBackendUnavailable)
    }

    /// Lists what a capture source of `kind` can capture: displays, windows, cameras, audio
    /// devices. A kind that captures nothing has an empty list. What the OS has not allowed the
    /// app to see is simply not listed.
    pub fn capture_devices(&self, kind: SourceKind) -> Result<Vec<CaptureDevice>, Error> {
        #[cfg(media)]
        if self.media.is_some() {
            return Ok(capture_devices(kind));
        }
        let _ = kind;
        Err(Error::MediaBackendUnavailable)
    }

    /// Where the monitor output plays: an id from `capture_devices(SourceKind::AudioOutput)`, or
    /// `None` (or `"default"`) for the system's default output. Works with or without the
    /// backend running; it is kept until changed. A device that is not there is not replaced by
    /// the default output: monitoring stays silent and is tried again every two seconds.
    pub fn set_monitor_device(&mut self, device: Option<String>) {
        #[cfg(media)]
        set_monitor_device(self, device);
        #[cfg(not(media))]
        let _ = device;
    }

    /// The folders VST3 plugins are loaded from: a filter whose plugin is in none of them is not
    /// loaded, as a scene collection can come from someone else. None until the app says; works
    /// with or without the backend running and is kept until changed.
    pub fn set_plugin_folders(&mut self, folders: Vec<PathBuf>) {
        #[cfg(media)]
        if self.plugins.set_folders(folders) {
            follow_monitor(self);
        }
        #[cfg(not(media))]
        let _ = folders;
    }

    /// Whether a TipGG tip alert or soundboard that sounds turns the game down: the desktop's
    /// sound, an application's, a captured window, game or display. Off until the app says;
    /// works with or without the backend running and is kept until changed.
    pub fn set_duck_alerts(&mut self, on: bool) {
        #[cfg(media)]
        {
            self.duck_alerts = on;
            follow_monitor(self);
        }
        #[cfg(not(media))]
        let _ = on;
    }

    /// Whether the TipGG widgets that sound (tip alert, mediashare, soundboard) are heard in the
    /// monitor output as well as in the mix: on sends them there, off keeps them out, whatever
    /// each channel's own monitoring says (which stays as the user set it, for when the app no
    /// longer decides). Works with or without the backend running and is kept until changed.
    pub fn set_hear_alerts(&mut self, on: bool) {
        self.hear_alerts = Some(on);
        #[cfg(media)]
        follow_monitor(self);
    }

    /// What [`Engine::set_hear_alerts`] last said; `None` before it was called.
    pub fn hear_alerts(&self) -> Option<bool> {
        self.hear_alerts
    }

    /// The app's volume for a TipGG widget's sound, linear from 0 to 1 (clamped), on top of the
    /// channel's fader: the fader stays the user's. A change glides like a fader move. Works with
    /// or without the backend running and is kept until changed.
    pub fn set_widget_volume(&mut self, widget: crate::TipggWidget, volume: f64) {
        let volume = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            1.0
        };
        self.widget_volumes.insert(widget, volume);
        #[cfg(media)]
        follow_monitor(self);
    }

    /// What [`Engine::set_widget_volume`] last said for `widget`; 1 before it was called.
    pub fn widget_volume(&self, widget: crate::TipggWidget) -> f64 {
        self.widget_volumes.get(&widget).copied().unwrap_or(1.0)
    }

    /// The muted microphones that pick up a voice now: the user may have forgotten to unmute.
    /// A voice is listened for only while the mixer runs (an output runs, meters are read or a
    /// channel monitors); empty otherwise, and without a running backend.
    pub fn talking_while_muted(&self) -> Vec<crate::SourceId> {
        #[cfg(media)]
        if let Some(media) = &self.media {
            return media.audio.talking_while_muted();
        }
        Vec::new()
    }

    /// Saves the programme as its last frame shows it, and the vertical canvas while that is
    /// drawn, as PNG files in `folder`: `stem.png` and `stem vertical.png` (a number is added to
    /// a name that is taken). Returns at once; the receiver gets the files once they are written,
    /// off the render thread and the caller's, or why there are none. The programme is drawn
    /// while a preview of it shows or an output runs; otherwise this fails.
    pub fn take_screenshot(
        &mut self,
        folder: std::path::PathBuf,
        stem: String,
    ) -> Result<std::sync::mpsc::Receiver<Result<Vec<std::path::PathBuf>, Error>>, Error> {
        #[cfg(media)]
        {
            let media = self.media.as_ref().ok_or(Error::MediaBackendUnavailable)?;
            screenshot::write(media.renderer.screenshot(), folder, stem)
        }
        #[cfg(not(media))]
        {
            let _ = (folder, stem);
            Err(Error::MediaBackendUnavailable)
        }
    }

    /// Lists the video encoders that work on this machine, hardware encoders first.
    pub fn encoders(&self) -> Result<Vec<Encoder>, Error> {
        #[cfg(media)]
        return encoders(self);
        #[cfg(not(media))]
        Err(Error::MediaBackendUnavailable)
    }
}

// The backend (ADR 0007). Built on Windows and macOS only.
#[cfg(media)]
use std::collections::HashMap;
#[cfg(media)]
use std::ffi::c_void;
#[cfg(media)]
use std::ptr::NonNull;
#[cfg(media)]
use std::sync::Arc;
#[cfg(media)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(media)]
use std::thread::JoinHandle;
#[cfg(media)]
use std::time::{Duration, Instant};

#[cfg(media)]
use serde_json::Value;

#[cfg(media)]
use crate::collection::Document;
#[cfg(media)]
use crate::{Change, PreviewKind, Source};

#[cfg(media)]
mod audio;
#[cfg(media)]
mod bitstream;
#[cfg(media)]
mod compose;
#[cfg(media)]
mod filters;
#[cfg(media)]
mod media_source;
#[cfg(media)]
mod mkv;
#[cfg(media)]
mod outputs;
#[cfg(media)]
mod pacing;
#[cfg(media)]
pub(crate) mod plugin;
#[cfg(media)]
mod probe;
#[cfg(media)]
mod render;
#[cfg(media)]
mod screenshot;
#[cfg(media)]
mod text_file;
#[cfg(media)]
mod text_look;

#[cfg(target_os = "macos")]
#[cfg(media)]
mod mac;
#[cfg(target_os = "macos")]
#[cfg(media)]
use mac as platform;
#[cfg(windows)]
#[cfg(media)]
mod win;
// The pure parts of the Windows audio code (bitrate, AudioSpecificConfig, PCM, window settings),
// so their tests run on every system and not only on Windows.
#[cfg(all(test, not(windows)))]
#[allow(dead_code)]
#[path = "media/win/audio/format.rs"]
#[cfg(media)]
mod win_audio_format;
// The same for the rules of showing a window as its screen's picture (`win/screen.rs`).
#[cfg(all(test, not(windows)))]
#[allow(dead_code)]
#[path = "media/win/screen/fullscreen.rs"]
#[cfg(media)]
mod win_screen_fullscreen;
// The same for the rules of telling a game's window from others (`win/screen.rs`).
#[cfg(all(test, not(windows)))]
#[allow(dead_code)]
#[path = "media/win/screen/games.rs"]
#[cfg(media)]
mod win_screen_games;
#[cfg(windows)]
#[cfg(media)]
use win as platform;

#[cfg(media)]
pub(crate) use outputs::streams_vertical;
#[cfg(media)]
use outputs::{
    encoders_in_use, pause_recording, save_replay, start_recording, start_replay_buffer,
    start_stream, stop_recording, stop_replay_buffer, stop_stream, stop_stream_now, stream_stats,
};
#[cfg(media)]
pub use render::RenderStats;

/// The CPU time this process has used so far, user and kernel; `None` if the system did not say.
#[cfg(media)]
pub fn process_cpu_time() -> Option<std::time::Duration> {
    platform::process_cpu_time()
}

/// The bytes free for this user's files on the volume of `path`, or of the nearest folder above
/// it that exists: a recording folder is made by the first recording. `None` if the system did not
/// say. It asks the file system, which can take a moment on a network drive: not on the UI thread.
#[cfg(media)]
pub fn free_space(path: &std::path::Path) -> Option<u64> {
    let existing = path.ancestors().find(|folder| folder.is_dir())?;
    platform::free_space(existing)
}
#[cfg(media)]
pub(crate) use compose::{keep_place, source_place};
#[cfg(media)]
use render::Renderer;

/// The native view a preview draws into: an `NSView` on macOS, an `HWND` on Windows.
#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg(media)]
pub struct NativeView(NonNull<c_void>);

// SAFETY: the address of a view. Only `platform::Preview::new` uses it, on the main thread.
#[cfg(media)]
unsafe impl Send for NativeView {}

#[cfg(media)]
impl NativeView {
    /// # Safety
    /// `view` is an `NSView` (macOS) or `HWND` (Windows) that stays alive until every preview
    /// attached with this handle has been detached.
    pub unsafe fn new(view: NonNull<c_void>) -> Self {
        Self(view)
    }

    pub(crate) fn as_ptr(self) -> *mut c_void {
        self.0.as_ptr()
    }

    /// A view in no window, `size` device pixels, for tests: a preview draws into it and nothing
    /// shows it. It is never released. `None` when the system has no place for one. Main thread
    /// only.
    #[doc(hidden)]
    pub fn offscreen(size: (u32, u32)) -> Option<Self> {
        platform::offscreen_view(size)
    }
}

/// What a preview has drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(media)]
pub struct PreviewStats {
    /// The view's size in device pixels.
    pub size: (u32, u32),
    /// Frames presented since the engine started.
    pub frames: u64,
}

/// Why the native backend could not do something. The engine reports it as [`Error::Media`].
#[derive(Debug, thiserror::Error)]
#[cfg(media)]
pub enum MediaError {
    #[error("no graphics device: {0}")]
    Gpu(String),
    #[error("nothing to capture: {0}")]
    Capture(String),
    /// The video encoder did not start, or stopped while it ran.
    #[error("the video encoder: {0}")]
    Encoder(String),
    #[error("{0} is not in the native engine yet")]
    Unsupported(&'static str),
    /// An operating system call failed; the text names the call and its error code.
    #[error("{0}")]
    Platform(String),
}

#[cfg(media)]
impl From<MediaError> for Error {
    fn from(error: MediaError) -> Self {
        Self::Media(error.to_string())
    }
}

/// What a quad is filled with.
#[cfg(media)]
pub(crate) enum Fill<'a> {
    /// Straight (not premultiplied) red, green, blue and alpha in 0..=1.
    Color([f32; 4]),
    /// A captured frame; its alpha is premultiplied.
    Texture(&'a platform::Frame),
    /// A canvas drawn earlier in the frame, premultiplied.
    Canvas(&'a platform::Canvas),
}

/// One picture on a canvas.
#[cfg(media)]
pub(crate) struct Quad<'a> {
    pub fill: Fill<'a>,
    /// Canvas pixels, y down: top-left, top-right, bottom-right, bottom-left.
    pub corners: [[f32; 2]; 4],
    /// The part of the texture shown: left, top, right, bottom in 0..=1. Left is greater than
    /// right for a mirrored picture.
    pub uv: [f32; 4],
    /// 0..=1, multiplied into the fill.
    pub opacity: f32,
    /// Rounded corners or a circle, a border and a fading edge, fitted to `corners`.
    pub shape: crate::Shape,
}

/// What the item shader needs to draw a [`crate::Shape`] (`mac/gpu.rs`, `win/gpu.rs`).
#[cfg(media)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Outline {
    /// The quad's width and height, its border width and how far its edge fades out, in target
    /// pixels. All zero: a plain picture.
    pub shape: [f32; 4],
    /// The radius of each corner, clockwise from the top left; negative: an ellipse.
    pub radii: [f32; 4],
    /// The border's colour, premultiplied and times the quad's opacity.
    pub border: [f32; 4],
}

#[cfg(media)]
impl Outline {
    pub(crate) const PLAIN: Self = Self {
        shape: [0.0; 4],
        radii: [0.0; 4],
        border: [0.0; 4],
    };
}

#[cfg(media)]
impl Quad<'_> {
    /// The quad's [`Outline`], for corners in target pixels.
    pub(crate) fn outline(&self) -> Outline {
        let shape = &self.shape;
        if shape.is_plain() {
            return Outline::PLAIN;
        }
        let [top_left, top_right, _, bottom_left] = self.corners;
        let length = |[x, y]: [f32; 2]| (x - top_left[0]).hypot(y - top_left[1]);
        let (width, height) = (length(top_right), length(bottom_left));
        let radii = if shape.circle {
            [-1.0; 4]
        } else {
            shape.radii().map(|radius| radius as f32)
        };
        let [red, green, blue, alpha] = shape
            .border_color
            .to_le_bytes()
            .map(|byte| f32::from(byte) / 255.0);
        let alpha = alpha * self.opacity.clamp(0.0, 1.0);
        Outline {
            shape: [
                width,
                height,
                shape.border_width as f32,
                shape.feather as f32 / 100.0 * width.min(height) / 2.0,
            ],
            radii,
            border: [red * alpha, green * alpha, blue * alpha, alpha],
        }
    }
}

/// How a video encoder is set up.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg(media)]
pub(crate) struct VideoSettings {
    /// What to encode. A platform that has no encoder of the codec fails with
    /// [`MediaError::Unsupported`], and the outputs encode H.264 instead and say so.
    pub codec: VideoCodec,
    /// The canvas the render thread hands it: the programme, or the scene on air laid out on the
    /// vertical canvas.
    pub canvas: CanvasKind,
    pub size: CanvasSize,
    pub fps: u32,
    pub kbps: u32,
    /// Constant bitrate; `false` is variable bitrate around `kbps`.
    pub constant_bitrate: bool,
    /// Seconds between keyframes; 0 leaves it to the encoder.
    pub keyframe_seconds: u32,
    pub preset: EncoderPreset,
    /// A hardware encoder is wanted. The platform uses what it has either way, and
    /// `VideoEncoder::hardware` says which it is.
    pub hardware: bool,
    /// How the render thread scales the programme to `size` when the canvas has another.
    pub scale: ScaleFilter,
}

/// One encoded frame.
#[cfg(media)]
pub(crate) struct Packet {
    /// H.264 and HEVC: every NAL unit behind its length in four big-endian bytes, no parameter
    /// sets. AV1: the OBUs of one temporal unit, each with its size, no temporal delimiter.
    pub data: Vec<u8>,
    /// When the frame is shown, counted from the encoder's first frame.
    pub pts_nanos: i64,
    pub keyframe: bool,
}

/// What a video encoder did with a frame it was handed.
#[cfg(media)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Taken {
    Encoded,
    /// Skipped: the encoder was still busy with earlier frames.
    NoRoom,
    /// Skipped to hold the bitrate: the picture is too detailed for it (Windows' `Budget`).
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    HeldBack,
}

/// What an encoder sends: the video encoder the first two, the audio encoder the others.
#[cfg(media)]
pub(crate) enum Encoded {
    /// Once, before the first packet: what the packets are, and the codec's decoder
    /// configuration record with the parameter sets: an `AVCDecoderConfigurationRecord` (`avcC`),
    /// an `HEVCDecoderConfigurationRecord` (`hvcC`, four-byte NAL lengths) or an
    /// `AV1CodecConfigurationRecord` (`av1C`). See `bitstream`.
    Header {
        codec: VideoCodec,
        config: Vec<u8>,
    },
    Packet(Packet),
    /// Once, before the first audio packet.
    AudioHeader {
        /// The AAC `AudioSpecificConfig`.
        config: Vec<u8>,
        /// Frames the decoder puts out before the first frame that went in: the encoder's
        /// priming, for the container to write down (Matroska's codec delay).
        delay_frames: u32,
    },
    /// One raw AAC frame (no ADTS header): the 1024 frames of one block of the mix.
    Audio {
        data: Vec<u8>,
        /// The time of the block's first frame, as it was given to the encoder.
        pts_nanos: i64,
    },
}

/// What the engine holds while the native backend runs.
#[cfg(media)]
pub(crate) struct Media {
    renderer: Renderer,
    /// The mixer. It runs only while something listens; see `audio.rs`.
    audio: audio::Audio,
    outputs: outputs::Outputs,
    config: OutputConfig,
    fps: u32,
    /// The attached previews and their sizes in device pixels.
    previews: HashMap<PreviewKind, (u32, u32)>,
    paused: bool,
    /// What `Snapshot::unavailable_sources` said last.
    unavailable: Vec<SourceId>,
}

/// Whether the backend can draw `source`.
#[cfg(media)]
fn drawable(source: &Source) -> bool {
    source.kind == SourceKind::Color || platform::captures(&source.obs_id)
}

/// Whether the backend can hear `source`.
#[cfg(media)]
fn audible(source: &Source) -> bool {
    audio::captures(source.kind)
        || platform::audio_captures(&source.obs_id)
        || source.obs_id == media_source::SOURCE
}

/// Whether the backend can show or hear `source`.
#[cfg(media)]
fn supported(source: &Source) -> bool {
    drawable(source) || audible(source)
}

#[cfg(media)]
fn unavailable(doc: &Document) -> Vec<SourceId> {
    let missing = doc.sources.iter().filter(|source| !supported(source));
    missing.map(|source| source.id).collect()
}

#[cfg(media)]
pub(crate) fn spec(engine: &Engine, fps: u32) -> compose::FrameSpec {
    let mut spec = compose::frame_spec(&engine.doc, fps, &engine.vertical_layout, &drawable);
    for kind in engine.media.iter().flat_map(|media| media.previews.keys()) {
        if let PreviewKind::Source(id) = kind {
            let source = engine.doc.sources.iter().find(|source| source.id == *id);
            source.into_iter().for_each(|source| spec.add(source));
        }
    }
    if let Some((scene, item, canvas)) = engine.uncropped {
        let items = engine.doc.scenes.iter().find(|known| known.id == scene);
        let mut items = items.iter().flat_map(|scene| &scene.items);
        let shown = items.find(|known| known.id == item);
        let size = shown.and_then(|item| engine.source_size(item.source));
        let picture = size.and_then(|size| {
            let item = (scene, item, canvas);
            compose::uncropped(&engine.doc, item, size, &engine.vertical_layout, &drawable)
        });
        spec.uncropped = picture.map(|picture| (canvas, picture));
    }
    if let Some((scene, item, canvas)) = engine.shaped {
        let items = engine.doc.scenes.iter().find(|known| known.id == scene);
        let mut items = items.iter().flat_map(|scene| &scene.items);
        let shown = items.find(|known| known.id == item);
        spec.shaped = shown.and_then(|shown| {
            let (width, _) = engine.source_size(shown.source)?;
            let (x, y) = engine.source_place(scene, item, canvas)?.across;
            let on_canvas = f64::from(width) * x.hypot(y);
            (on_canvas > 0.0).then(|| (shown.source, shown.shape.scaled(1.0 / on_canvas)))
        });
    }
    // A browser source shows the address `browser_url` gives: a TipGG widget's is not in the
    // collection, as it holds a token. Another address is another page.
    for source in &mut spec.sources {
        if source.kind == SourceKind::Browser {
            let url = engine
                .browser_url(source.id)
                .map_or(Value::Null, Value::from);
            source.settings.insert("url".into(), url);
            // A reload is another page too: the source starts again with a new one.
            if let Some(reloads) = engine.browser_reloads.get(&source.id) {
                source
                    .settings
                    .insert("reload".into(), Value::from(*reloads));
            }
        }
    }
    spec
}

/// The browser sources whose page stays while nothing shows it: `shutdown` is off, as it is by
/// default in the scene collection format.
#[cfg(media)]
fn kept_pages(doc: &Document) -> Vec<SourceId> {
    let shutdown = |source: &Source| source.settings.get("shutdown") == Some(&Value::Bool(true));
    let kept = doc.sources.iter();
    let kept = kept.filter(|source| source.kind == SourceKind::Browser && !shutdown(source));
    kept.map(|source| source.id).collect()
}

/// What the mixer does for the engine's model and the app's audio settings: the monitor's device
/// ([`Engine::set_monitor_device`]), whether it plays the stream mix, whether alerts are heard
/// there ([`Engine::set_hear_alerts`]), the widgets' volumes ([`Engine::set_widget_volume`]) and
/// whether alerts duck the game ([`Engine::set_duck_alerts`]).
fn audio_spec(engine: &Engine) -> audio::AudioSpec {
    let doc = &engine.doc;
    let mut spec = audio::AudioSpec {
        monitor_device: engine.monitor_device.clone(),
        ..audio::audio_spec(doc, &audible, &|filter| engine.plugins.of(filter))
    };
    // The stinger's sound, in every track of the mix. Its file stays open while the transition
    // is a stinger, so the video is ready the moment a transition starts; it is silent until
    // the render thread draws the video, whose clock it shares (`media_source`).
    if let Some(stinger) = compose::stinger(&doc.studio.transition, 30) {
        spec.channels.push(audio::ChannelSpec {
            source: stinger.source,
            filters: Vec::new(),
            gain: 1.0,
            muted: false,
            duck: audio::Duck::None,
            widget: None,
            in_mix: true,
            monitor: false,
            delay: audio::frames(audio::lead_ms(doc)),
            balance: 0.0,
            mono: false,
            tracks: crate::ALL_TRACKS,
        });
    }
    spec.route_monitor(engine.stream_mix_monitored, engine.hear_alerts);
    spec.widget_volumes(|widget| engine.widget_volume(widget) as f32);
    spec.duck_alerts(engine.duck_alerts);
    spec
}

#[cfg(media)]
fn set_monitor_device(engine: &mut Engine, device: Option<String>) {
    engine.monitor_device = device;
    follow_monitor(engine);
}

/// Hands the mixer the app's audio settings after one changed: the monitor's device, what the
/// monitor plays, whether alerts duck the game.
#[cfg(media)]
pub(crate) fn follow_monitor(engine: &mut Engine) {
    if engine.media.is_some() {
        let spec = audio_spec(engine);
        if let Some(media) = &mut engine.media {
            media.audio.set_spec(spec);
        }
    }
}

#[cfg(media)]
fn start(engine: &mut Engine, config: MediaConfig) -> Result<(), Error> {
    if engine.media.is_some() {
        return Ok(());
    }
    let renderer = Renderer::start(spec(engine, config.fps))?;
    log::info!("drawing on {}", renderer.gpu().name());
    platform::set_browser_data_dir(config.browser_data_dir);
    engine.media = Some(Media {
        renderer,
        audio: audio::Audio::new(audio_spec(engine), config.channels),
        outputs: outputs::Outputs::new(),
        config: OutputConfig::in_folder(config.recording_dir),
        fps: config.fps,
        previews: HashMap::new(),
        paused: false,
        unavailable: Vec::new(),
    });
    platform::keep_pages(kept_pages(&engine.doc));
    // Tells the UI that the backend runs and which sources it cannot show.
    engine.emit_snapshot();
    Ok(())
}

/// Ends the outputs (finishing their files) and the render thread.
#[cfg(media)]
fn stop(engine: &mut Engine) {
    if let Some(mut media) = engine.media.take() {
        outputs::shutdown(&mut media);
        engine.plugins.close_editors();
        platform::keep_pages(Vec::new());
    }
}

/// Takes what the render thread and the outputs reported into the engine state.
#[cfg(media)]
fn pump(engine: &mut Engine) {
    outputs::pump(engine);
    engine.follow_plugins();
}

#[cfg(media)]
fn configure_outputs(engine: &mut Engine, config: OutputConfig) {
    if let Some(media) = &mut engine.media {
        media.config = config;
    }
}

#[cfg(media)]
fn set_fps(engine: &mut Engine, fps: u32) -> Result<(), Error> {
    let spec = spec(engine, fps);
    let Some(media) = &mut engine.media else {
        return Err(Error::MediaBackendUnavailable);
    };
    media.fps = fps;
    media.renderer.set_spec(spec);
    Ok(())
}

#[cfg(media)]
fn capture_devices(kind: SourceKind) -> Vec<CaptureDevice> {
    match kind {
        kind if audio::captures(kind) => audio::devices(kind),
        SourceKind::AudioInput | SourceKind::AudioOutput | SourceKind::AppAudio => {
            platform::audio_devices(kind)
        }
        _ => platform::capture_devices(kind),
    }
}

#[cfg(media)]
fn meter_frame(engine: &mut Engine) -> Option<Vec<u8>> {
    Some(engine.media.as_mut()?.audio.meter_frame())
}

#[cfg(media)]
fn stop_meters(engine: &mut Engine) {
    if let Some(media) = &mut engine.media {
        media.audio.stop_meters();
    }
}

#[cfg(media)]
fn encoders(engine: &Engine) -> Result<Vec<Encoder>, Error> {
    let media = engine
        .media
        .as_ref()
        .ok_or(Error::MediaBackendUnavailable)?;
    Ok(platform::video_encoders(&media.renderer.gpu()))
}

#[cfg(media)]
fn unavailable_sources(engine: &Engine) -> Vec<SourceId> {
    match &engine.media {
        Some(_) => unavailable(&engine.doc),
        None => Vec::new(),
    }
}

/// Where the render thread and the mixer follow the model.
#[cfg(media)]
impl Engine {
    /// Hands the model to the render thread and the mixer after `changes`, and returns them with
    /// what that changed in the engine's state.
    pub(crate) fn mirror_changes(&mut self, mut changes: Vec<Change>) -> Vec<Change> {
        let Some(fps) = self.media.as_ref().map(|media| media.fps) else {
            return changes;
        };
        let draws = |change: &Change| {
            matches!(
                change,
                Change::Scene(_)
                    | Change::SceneRemoved(_)
                    | Change::Source(_)
                    | Change::SourceRemoved(_)
                    | Change::Studio(_)
                    | Change::Canvases(_)
            )
        };
        // Before `media` is borrowed: the spec reads the engine's page addresses.
        // The same changes decide what sounds: sources, items and the scene on air.
        let specs = changes
            .iter()
            .any(draws)
            .then(|| (spec(self, fps), audio_spec(self)));
        let Some(media) = &mut self.media else {
            return changes;
        };
        if let Some((spec, audio)) = specs {
            media.renderer.set_spec(spec);
            media.audio.set_spec(audio);
        }
        let sources =
            |change: &Change| matches!(change, Change::Source(_) | Change::SourceRemoved(_));
        if changes.iter().any(sources) {
            platform::keep_pages(kept_pages(&self.doc));
            let now = unavailable(&self.doc);
            if now != media.unavailable {
                media.unavailable.clone_from(&now);
                changes.push(Change::UnavailableSources(now));
            }
        }
        changes
    }

    /// Hands the render thread what is shown after something outside the model changed that: the
    /// vertical canvas' layout, or a preview of one source.
    pub(crate) fn follow_shown(&mut self) {
        let Some(fps) = self.media.as_ref().map(|media| media.fps) else {
            return;
        };
        let spec = spec(self, fps);
        if let Some(media) = &self.media {
            media.renderer.set_spec(spec);
        }
    }

    /// Hands the whole model to the render thread and the mixer: the collection was replaced.
    pub(crate) fn rebuild_mirror(&mut self) {
        let Some(fps) = self.media.as_ref().map(|media| media.fps) else {
            return;
        };
        let (spec, audio) = (spec(self, fps), audio_spec(self));
        platform::keep_pages(kept_pages(&self.doc));
        if let Some(media) = &mut self.media {
            media.unavailable = unavailable(&self.doc);
            media.renderer.set_spec(spec);
            media.audio.set_spec(audio);
        }
    }

    /// What the render thread has done; `None` while the backend does not run.
    pub fn render_stats(&self) -> Option<RenderStats> {
        let media = self.media.as_ref()?;
        Some(RenderStats {
            fps: media.fps,
            ..media.renderer.stats()
        })
    }

    /// The graphics device the backend draws on, for logs.
    pub fn graphics(&self) -> Option<String> {
        Some(self.media.as_ref()?.renderer.gpu().name())
    }
}

/// The previews. All of these belong to the main thread: a preview's surface is made and
/// released there.
#[cfg(media)]
impl Engine {
    /// Draws the preview `kind` into `view`, `size` device pixels, until
    /// [`Engine::detach_preview`]; a view the preview already had is let go. The whole canvas
    /// fills the whole view, so the caller gives the view the canvas' shape. A preview of one
    /// source ([`PreviewKind::Source`]) takes a view of any shape and fits the source into it; it
    /// fails for a source that does not exist or has no picture the backend can draw.
    pub fn attach_preview(
        &mut self,
        kind: PreviewKind,
        view: NativeView,
        size: (u32, u32),
    ) -> Result<(), Error> {
        let media = self.media.as_mut().ok_or(Error::MediaBackendUnavailable)?;
        if let PreviewKind::Source(id) = kind {
            let source = self.doc.sources.iter().find(|source| source.id == id);
            let source = source.ok_or_else(|| Error::NotFound(format!("source {}", id.0)))?;
            if !drawable(source) {
                return Err(Error::Invalid(format!(
                    "\"{}\" has no picture to preview",
                    source.name
                )));
            }
        }
        media.renderer.attach(kind, view, size)?;
        media.previews.insert(kind, size);
        if matches!(kind, PreviewKind::Source(_)) {
            self.follow_shown();
        }
        Ok(())
    }

    /// Tells the preview `kind` that its view is `size` device pixels now.
    pub fn resize_preview(&mut self, kind: PreviewKind, size: (u32, u32)) {
        if let Some(media) = &mut self.media
            && let Some(known) = media.previews.get_mut(&kind)
        {
            *known = size;
            media.renderer.resize(kind, size);
        }
    }

    /// Stops drawing the preview `kind`. Its view can be removed after this returns.
    pub fn detach_preview(&mut self, kind: PreviewKind) {
        if let Some(media) = &mut self.media
            && media.previews.remove(&kind).is_some()
        {
            media.renderer.detach(kind);
            if matches!(kind, PreviewKind::Source(_)) {
                self.follow_shown();
            }
        }
    }

    /// Stops drawing every preview while nobody can see the window (`true`), and starts them
    /// again (`false`). Cheap to call with the state it already has.
    pub fn pause_previews(&mut self, paused: bool) {
        if let Some(media) = &mut self.media
            && media.paused != paused
        {
            media.paused = paused;
            media.renderer.pause(paused);
        }
    }

    /// What was drawn for the preview `kind`; `None` while it is detached or paused.
    pub fn preview_stats(&self, kind: PreviewKind) -> Option<PreviewStats> {
        let media = self.media.as_ref()?;
        let size = *media.previews.get(&kind).filter(|_| !media.paused)?;
        Some(PreviewStats {
            size,
            frames: media.renderer.presented(kind),
        })
    }
}

/// Made-up audio devices for tests: every audio input source plays a sine of the
/// `test_tone_hz` in its settings (440 Hz when it has none) at half of full scale, 480 frames
/// every 10 ms like a real device. With `test_channels` it is a device of that many channels, whose
/// channel `n` (from 0) plays `n + 1` times that frequency, at a tenth of full scale. Nothing is
/// opened and nothing asks for a permission.
#[cfg(media)]
struct Synthetic;

/// A synthetic device's thread; dropping it ends the thread.
#[cfg(media)]
struct Tone(Arc<AtomicBool>, Option<JoinHandle<()>>);

#[cfg(media)]
impl Drop for Tone {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
        let _ = self.1.take().map(JoinHandle::join);
    }
}

#[cfg(media)]
impl audio::Devices for Synthetic {
    fn capture(
        &self,
        source: &compose::SourceSpec,
        mut sink: audio::Sink,
    ) -> Result<Box<dyn Send>, MediaError> {
        let hz = source.settings.get("test_tone_hz").and_then(Value::as_f64);
        let step = hz.unwrap_or(440.0) * std::f64::consts::TAU / f64::from(audio::RATE);
        let channels = source.settings.get("test_channels").and_then(Value::as_u64);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let play = move || {
            let (mut next, mut index) = (Instant::now(), 0u64);
            while !stopped.load(Ordering::Relaxed) {
                if let Some(channels) = channels {
                    let samples = (index..index + 480).flat_map(|at| {
                        (1..=channels).map(move |n| ((at * n) as f64 * step).sin() as f32 * 0.1)
                    });
                    let samples: Vec<f32> = samples.collect();
                    sink.write(&samples, channels as usize, audio::RATE);
                } else {
                    let frames = (index..index + 480).map(|at| {
                        let sample = ((at as f64 * step).sin() * 0.5) as f32;
                        [sample, sample]
                    });
                    sink.frames(frames, audio::RATE);
                }
                index += 480;
                next += Duration::from_millis(10);
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
            }
        };
        let thread = std::thread::Builder::new().name("synthetic-audio".into());
        let thread = thread
            .spawn(play)
            .map_err(|error| MediaError::Platform(format!("a synthetic device: {error}")))?;
        Ok(Box::new(Tone(stop, Some(thread))))
    }

    fn monitor(
        &self,
        _: Option<&str>,
        _: ChannelLayout,
    ) -> Result<(Box<dyn Send>, audio::Sink), MediaError> {
        Err(MediaError::Unsupported("monitoring synthetic audio"))
    }
}

#[cfg(media)]
impl Engine {
    /// For tests: from now on the mixer hears [`Synthetic`] devices instead of the machine's, so
    /// that an output has sound without a microphone. Only while no output runs.
    #[doc(hidden)]
    pub fn use_synthetic_audio(&mut self) -> Result<(), Error> {
        self.require_idle()?;
        let spec = audio_spec(self);
        let media = self.media.as_mut().ok_or(Error::MediaBackendUnavailable)?;
        let devices: Arc<dyn audio::Devices> = Arc::new(Synthetic);
        let layout = media.audio.layout();
        media.audio = audio::Audio::with_devices(spec, layout, devices);
        Ok(())
    }

    /// For tests: the graphics device counts as gone from the render thread's next frame on, and
    /// no new one can be made for `outage`, as while a driver is being replaced. The engine then
    /// starts over on a new one by itself (`render`); [`RenderStats::resets`] counts that.
    #[doc(hidden)]
    pub fn lose_graphics_device(&mut self, outage: Duration) {
        if let Some(media) = &self.media {
            media.renderer.lose_device(outage);
        }
    }
}
