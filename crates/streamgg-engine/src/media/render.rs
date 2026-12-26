//! The render thread: the one place that draws.
//!
//! Once per canvas frame it takes the newest picture of every source that is shown, composes the
//! scenes that someone looks at or that go to an output, presents the previews and hands the
//! programme to the encoder. Everything stays on the GPU; the platform layer (`platform`) says how.
//!
//! **Pay only for what is used** (CLAUDE.md, Hard rules): while no preview is visible and no output runs
//! the thread sleeps on its command queue and holds no capture and no canvas, except the cameras and
//! capture cards of previews that are only out of sight (see [`State::idle`]). A source is
//! captured only while a picture that is being drawn shows it. The one exception is a camera or
//! capture card set to stay active ([`FrameSpec::keep_active`]): it runs as long as the model has
//! it, and while nothing is drawn the thread wakes every [`RETRY`] to look after it
//! ([`State::tend`]).
//!
//! **A preview of one source** ([`PreviewKind::Source`]) is a canvas of its own with that source
//! on it, of the size of the view. It counts as a picture that shows the source, so it starts one
//! that nothing else shows and shares the capture of one that is running.
//!
//! **Fades.** When the programme's scene changes and the transition fades, the old scene keeps
//! being drawn, into a canvas of its own, until the fade is over, and is laid over the new one
//! with falling opacity: old·(1 − w) + new·w, with `w` from [`compose::Fade::weight`]. The fade
//! counts canvas frames, not wall-clock time, so a recording gets exactly its frames of blend.
//! Only the programme (the outputs and the Program preview) fades; studio mode's edit preview
//! does not. A change during a fade starts a new fade from the picture on screen at that
//! moment, held still.
//!
//! **Video filters.** A source with enabled video filters is drawn through them once per frame,
//! before any canvas places it: a chain of shader passes into two textures of the size of the
//! source's texture that the source keeps from frame to frame and lets go with it. A source
//! without filters has no chain and costs nothing more. A crop filter cuts the texture rectangle
//! at placement. Nothing of it blocks a frame: the shaders compile on a thread of their own when
//! the first spec with a filter arrives ([`Renderer::prepare_filters`]), and the picture of a
//! mask or a colour table is read on a thread of its own ([`Images`]).
//!
//! **Output size.** An encoder whose size is not the programme canvas' takes the programme
//! scaled once per frame by one shader pass of its scale filter (bilinear, bicubic or Lanczos;
//! see `filters::scale`) into a texture of its size, shared by every encoder of that size and
//! filter and let go with the last of them. An encoder at the canvas' size takes the canvas
//! itself: no pass, no texture.
//!
//! **A vertical stream.** An encoder of the vertical canvas takes that canvas as it is, with the
//! scene on air (not studio mode's scene being edited), at its own frame rate. The canvas is drawn
//! while such an encoder runs or its preview is visible, and the programme is not drawn for it
//! unless its layout shows the programme.
//! shortcut: a scene change cuts on the vertical canvas while the programme fades, and a stinger
//! changes its scene without the video over it; draw both there when vertical viewers miss them.
//!
//! **What outlives its scene.** A source is let go with the last picture that draws it, and a
//! capture (a display, a window, a camera, a media file) always is: pay only for what is used.
//! A source that is one picture made once (an image, a text) and the picture a filter reads
//! are kept for [`KEPT`] after the last frame that used them, so that a cut back within that
//! time shows them in its first frame instead of a few frames later. The kept sources hold
//! [`KEPT_BYTES`] of textures at most (the ones drawn longest ago go first), and everything
//! goes when the thread goes idle.
//!
//! **A graphics device that is gone** (a driver that was replaced or reset, an adapter or an
//! external GPU that went away) is noticed by the first frame after it ([`Gpu::lost`], once per
//! frame), and the thread starts over by itself ([`State::recover`]). Everything made on the old
//! device goes at once: the captures, the filter chains and the pictures they read, the
//! canvases, a fade that was underway, and the video encoders. Then a new [`Gpu`] is made, the
//! way the first was, and every preview is bound to it where it is, on this thread
//! ([`Preview::rebind`]); the frames that follow make the rest again as they need it, as after
//! an idle time. While no device can be made the thread tries again, first after
//! [`RETRY_FIRST`] and then after twice as long each time, up to [`RETRY_LONGEST`], and draws
//! nothing.
//!
//! The outputs go on. Each video encoder is made again on the new device, from the settings
//! it was started with, and sends to the hub it sent to before: the old one is dropped first,
//! which sends or gives up what it still had, so its packets are all ahead of the new one's,
//! and the new one starts with a keyframe. The frame clock and the session's clock run on
//! through the gap, so the timestamps go on where the time is: a recording has no video for
//! that long (a player holds the last picture) and its audio throughout, and a stream keeps
//! its connection. An encoder that does not start on the new device, and every encoder when no
//! device could be made for [`OUTPUT_PATIENCE`], is reported as failed, which ends its outputs
//! with the notice the UI has for that.
//!
//! The thread never touches the engine. The main thread sends [`Command`]s and reads [`Event`]s
//! in `Engine::pump_media`.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::compose::{
    self, Fade, FrameSpec, HORIZONTAL, Picture, STINGER, SourceSpec, StingerSpec, Switch,
};
use super::filters::{self, VideoFilter};
use super::platform::{self, Canvas, Capture, Frame, Gpu, Preview, VideoEncoder};
use super::{
    Encoded, Fill, MediaError, NativeView, Quad, ScaleFilter, Taken, VideoSettings, media_source,
    probe,
};
use crate::collection::color_size;
use crate::{CanvasKind, CanvasSize, PreviewKind, SourceId, SourceKind};

/// How long a capture that did not start (its window is not open yet, the OS has not allowed it)
/// waits before the next try.
const RETRY: Duration = Duration::from_secs(2);

/// How long the thread waits before it tries again to make a graphics device after the one it
/// had is gone, the first time; twice as long after each try that fails, up to
/// [`RETRY_LONGEST`].
const RETRY_FIRST: Duration = Duration::from_millis(250);
const RETRY_LONGEST: Duration = Duration::from_secs(4);
/// How long the outputs wait for a new graphics device before they end with a failure: a
/// driver that is being replaced is back within a few seconds.
const OUTPUT_PATIENCE: Duration = Duration::from_secs(10);

/// How long an image or text source, and the picture a filter reads, is kept after the last
/// frame that used it; see the top of the file.
const KEPT: Duration = Duration::from_secs(10);
/// What the textures of the kept sources that nothing draws may hold together: four pictures
/// of the largest size a still has on macOS (4096 × 4096).
const KEPT_BYTES: u64 = 256 << 20;

/// What a colour source shows when its settings do not say: the format's own default.
const DEFAULT_COLOR: u64 = 0xFFD1_D1D1;

/// What the render thread has done, for the benchmark and the tests.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RenderStats {
    /// Frames drawn.
    pub frames: u64,
    /// Frame times that passed without a frame, because drawing fell behind.
    pub late: u64,
    /// Time spent drawing, in total and for the slowest frame.
    pub busy_nanos: u64,
    pub worst_nanos: u64,
    /// Frames handed to the video encoder, frames it had no room for, and frames it left out to
    /// hold its bitrate.
    pub encoded: u64,
    pub skipped: u64,
    pub held: u64,
    /// Times the graphics device was gone and everything was made again on a new one.
    pub resets: u64,
    /// The canvas' frame rate: `frames + late` grows by this much each second it draws.
    pub fps: u32,
}

#[derive(Default)]
struct Counters {
    frames: AtomicU64,
    late: AtomicU64,
    busy_nanos: AtomicU64,
    worst_nanos: AtomicU64,
    encoded: AtomicU64,
    skipped: AtomicU64,
    held: AtomicU64,
    resets: AtomicU64,
    /// Frames presented per preview, in the order of [`slot`]; the previews of single sources
    /// count together.
    presented: [AtomicU64; 4],
}

fn slot(kind: PreviewKind) -> usize {
    match kind {
        PreviewKind::Program => 0,
        PreviewKind::Horizontal => 1,
        PreviewKind::Vertical => 2,
        PreviewKind::Source(_) => 3,
    }
}

/// A video encoder that started.
pub(crate) struct Started {
    /// The encoder's display name.
    pub encoder: String,
    pub hardware: bool,
}

enum Command {
    Spec(Arc<FrameSpec>),
    Attach {
        kind: PreviewKind,
        preview: Preview,
        /// The device the preview was made on, which may be gone by the time this arrives.
        made_on: Arc<Gpu>,
        /// The preview `kind` had before, for the main thread to drop.
        replaced: Sender<Option<Preview>>,
    },
    Resize(PreviewKind, (u32, u32)),
    Detach(PreviewKind, Sender<Option<Preview>>),
    Pause(bool),
    /// An encoder that already runs: it takes the programme from the next frame on. `clock` is
    /// the output session's; see [`Renderer::add_encoder`]. `settings` and `packets` are what
    /// it was made from and `made_on` the device it was made on: after that device is gone
    /// the render thread makes the encoder again.
    Encode {
        id: u64,
        encoder: Box<VideoEncoder>,
        settings: VideoSettings,
        packets: Sender<Encoded>,
        made_on: Arc<Gpu>,
        clock: Arc<OnceLock<Instant>>,
    },
    /// Flushes and drops the encoder `id`.
    EndEncoder(u64),
    /// The next frame the encoder `id` takes is a keyframe.
    Keyframe(u64),
    /// The encoder `id` encodes at this many kbps from now on.
    Bitrate(u64, u32),
    /// For tests: see [`Renderer::lose_device`].
    LoseDevice(Duration),
    /// Reads the canvases for [`Renderer::screenshot`].
    Screenshot(Sender<Vec<Shot>>),
    Shutdown,
}

/// A canvas as it was last drawn, read back for a screenshot.
pub(crate) struct Shot {
    pub size: CanvasSize,
    /// Blue, green, red and alpha, row by row from the top.
    pub bgra: Vec<u8>,
    pub vertical: bool,
}

impl Command {
    /// For the benchmark's timing (`probe`).
    fn name(&self) -> &'static str {
        match self {
            Self::Spec(_) => "spec",
            Self::Attach { .. } => "attach",
            Self::Resize(..) => "resize",
            Self::Detach(..) => "detach",
            Self::Pause(_) => "pause",
            Self::Encode { .. } => "encode",
            Self::EndEncoder(_) => "end_encoder",
            Self::Keyframe(_) => "keyframe",
            Self::Bitrate(..) => "bitrate",
            Self::LoseDevice(_) => "lose_device",
            Self::Screenshot(_) => "screenshot",
            Self::Shutdown => "shutdown",
        }
    }
}

/// What the render thread tells the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Event {
    /// The video encoder `id` failed and was ended; what it sent so far stays sent.
    EncoderFailed(u64),
    /// The size a source says its picture has, and for a camera the size of the device's
    /// default format: sent when first known and when it changes.
    SourceSize(SourceId, (u32, u32), Option<(u32, u32)>),
}

/// What [`Event::SourceSize`] says: a source's picture size, and its default size.
type SourceSizes = ((u32, u32), Option<(u32, u32)>);

/// The graphics device everything is made on. The render thread puts a new one in when the old
/// one is gone; the main thread takes the one that is there for a preview or an encoder.
type Device = Arc<Mutex<Arc<Gpu>>>;

/// The main thread's handle to the render thread.
pub(crate) struct Renderer {
    gpu: Device,
    commands: Sender<Command>,
    events: Receiver<Event>,
    counters: Arc<Counters>,
    thread: Option<JoinHandle<Vec<Preview>>>,
    /// Whether the filter shaders were sent to compile.
    filters_prepared: AtomicBool,
}

impl Renderer {
    /// Opens the graphics device and starts the thread, which then waits for something to draw.
    pub(crate) fn start(spec: FrameSpec) -> Result<Self, MediaError> {
        let gpu: Device = Arc::new(Mutex::new(Arc::new(Gpu::new()?)));
        let (commands, inbox) = mpsc::channel();
        let (outbox, events) = mpsc::channel();
        let counters = Arc::new(Counters::default());
        let has_filters = needs_effects(&spec);
        let state = State::new(Arc::clone(&gpu), spec, outbox, Arc::clone(&counters));
        let thread = std::thread::Builder::new()
            .name("render".into())
            .spawn(move || run(state, &inbox))
            .map_err(|error| MediaError::Platform(format!("the render thread: {error}")))?;
        let renderer = Self {
            gpu,
            commands,
            events,
            counters,
            thread: Some(thread),
            filters_prepared: AtomicBool::new(false),
        };
        renderer.prepare_filters(has_filters);
        Ok(renderer)
    }

    /// Compiles the filter shaders on a thread of its own, the first time a spec has a filter
    /// or an output is scaled (the scale passes are among them): nothing is compiled for a
    /// collection without filters and outputs at the canvas' size, and the render thread finds the
    /// shaders ready (2.6 ms on an M1 Pro after the compositor's own shader; it waits
    /// for what is left of that only if its first filtered frame comes sooner).
    pub(crate) fn prepare_filters(&self, has_filters: bool) {
        if !has_filters || self.filters_prepared.swap(true, Ordering::Relaxed) {
            return;
        }
        // shortcut: once. A device made after a loss compiles them at its first filtered frame,
        // on the render thread; send them to this thread again if that frame is ever missed.
        let gpu = self.gpu();
        let compile = std::thread::Builder::new().name("filter-shaders".into());
        // Without the thread the render thread compiles them at its first filtered frame.
        let _ = compile.spawn(move || gpu.prepare_filters());
    }

    /// The graphics device that is drawn on now.
    pub(crate) fn gpu(&self) -> Arc<Gpu> {
        Arc::clone(&self.gpu.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn send(&self, command: Command) {
        // The thread is gone only after a panic there; every caller then sees nothing happen.
        let _ = self.commands.send(command);
    }

    pub(crate) fn set_spec(&self, spec: FrameSpec) {
        self.prepare_filters(needs_effects(&spec));
        self.send(Command::Spec(Arc::new(spec)));
    }

    /// Draws the preview `kind` into `view` from the next frame on. Main thread only: the view's
    /// surface is made and, when the preview goes, released here.
    pub(crate) fn attach(
        &self,
        kind: PreviewKind,
        view: NativeView,
        size: (u32, u32),
    ) -> Result<(), MediaError> {
        let gpu = self.gpu();
        let preview = Preview::new(&gpu, view, size)?;
        let (replaced, old) = mpsc::channel();
        self.send(Command::Attach {
            kind,
            preview,
            made_on: gpu,
            replaced,
        });
        // Dropped here, on the main thread.
        let _ = old.recv();
        Ok(())
    }

    pub(crate) fn resize(&self, kind: PreviewKind, size: (u32, u32)) {
        self.send(Command::Resize(kind, size));
    }

    /// Stops drawing the preview `kind`. Nothing draws into its view once this returns.
    pub(crate) fn detach(&self, kind: PreviewKind) {
        let (done, preview) = mpsc::channel();
        self.send(Command::Detach(kind, done));
        let _ = preview.recv();
    }

    pub(crate) fn pause(&self, paused: bool) {
        self.send(Command::Pause(paused));
    }

    /// Starts a video encoder for `settings` that sends what it produces to `packets`, and hands
    /// it the programme from the next frame on, as encoder `id`. Returns once the encoder runs.
    ///
    /// The timestamps of every encoder count from the first frame after the first encoder of an
    /// output session was added; `clock` is set to the time of that frame, which is the session's
    /// start for the audio. An encoder added while others run keeps the session's clock (and
    /// `clock` is ignored), so that every output of a session shares one timeline.
    ///
    /// The encoder starts here and not on the render thread: that takes 80 to 100 ms on both
    /// platforms, which would be five frames a preview does not get. It starts on a thread of
    /// its own, because the caller's thread is the app's main thread and belongs to the window
    /// system (a single-threaded COM apartment on Windows).
    pub(crate) fn add_encoder(
        &self,
        id: u64,
        settings: &VideoSettings,
        packets: Sender<Encoded>,
        clock: Arc<OnceLock<Instant>>,
    ) -> Result<Started, MediaError> {
        let gpu = self.gpu();
        let encoder = std::thread::scope(|scope| {
            let (gpu, packets) = (&*gpu, packets.clone());
            let start = move || VideoEncoder::new(gpu, settings, packets);
            scope.spawn(start).join()
        });
        let encoder = encoder
            .unwrap_or_else(|_| Err(MediaError::Encoder("it panicked while starting".into())))?;
        let started = Started {
            encoder: encoder.name().to_owned(),
            hardware: encoder.hardware(),
        };
        self.send(Command::Encode {
            id,
            encoder: Box::new(encoder),
            settings: settings.clone(),
            packets,
            made_on: gpu,
            clock,
        });
        Ok(started)
    }

    /// Ends the encoder `id`: it is flushed, and the channel it sends to is closed once its last
    /// packet was sent. Does not wait for that.
    pub(crate) fn end_encoder(&self, id: u64) {
        self.send(Command::EndEncoder(id));
    }

    /// Asks the encoder `id` for a keyframe, from any thread: an output that joins it, or a stream
    /// that reconnects or dropped frames, starts there.
    pub(crate) fn keyframes(&self, id: u64) -> impl Fn() + Send + Sync + 'static {
        let commands = self.commands.clone();
        move || {
            let _ = commands.send(Command::Keyframe(id));
        }
    }

    /// Has the encoder `id` encode at `kbps` from now on, in the rate control it started with.
    pub(crate) fn set_bitrate(&self, id: u64, kbps: u32) {
        self.send(Command::Bitrate(id, kbps));
    }

    /// The programme and, while it is drawn, the vertical canvas, as their last frames show
    /// them: read back once by the render thread, between two frames. Empty while nothing draws
    /// the programme.
    pub(crate) fn screenshot(&self) -> Receiver<Vec<Shot>> {
        let (reply, shots) = mpsc::channel();
        self.send(Command::Screenshot(reply));
        shots
    }

    /// For tests: the graphics device counts as gone from the next frame on, and no new one
    /// can be made for `outage`, as while a driver is being replaced.
    pub(crate) fn lose_device(&self, outage: Duration) {
        self.send(Command::LoseDevice(outage));
    }

    /// What happened on the render thread since the last call. Never blocks.
    pub(crate) fn events(&self) -> impl Iterator<Item = Event> + '_ {
        self.events.try_iter()
    }

    pub(crate) fn stats(&self) -> RenderStats {
        let read = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        RenderStats {
            frames: read(&self.counters.frames),
            late: read(&self.counters.late),
            busy_nanos: read(&self.counters.busy_nanos),
            worst_nanos: read(&self.counters.worst_nanos),
            encoded: read(&self.counters.encoded),
            skipped: read(&self.counters.skipped),
            held: read(&self.counters.held),
            resets: read(&self.counters.resets),
            // The engine knows the frame rate it set (`Engine::render_stats`).
            fps: 0,
        }
    }

    /// Frames presented to the preview `kind` so far.
    pub(crate) fn presented(&self, kind: PreviewKind) -> u64 {
        self.counters.presented[slot(kind)].load(Ordering::Relaxed)
    }

    /// Stops the thread. Every encoder is flushed first, and every packet it had is sent. Main
    /// thread only: the previews are released here.
    pub(crate) fn shutdown(&mut self) {
        self.send(Command::Shutdown);
        if let Some(thread) = self.thread.take() {
            // The previews the thread still had, dropped here.
            let _ = thread.join();
        }
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// A source while a picture that is drawn shows it.
enum Live {
    Color {
        rgba: [f32; 4],
        size: (u32, u32),
    },
    Capture(Box<Capture>),
    /// The capture did not start; tried again at this time.
    Waiting(Instant),
}

struct LiveSource {
    spec: SourceSpec,
    live: Live,
    /// While the source has video filters.
    chain: Option<Chain>,
    /// The time of the last frame that drew it.
    drawn: Instant,
    /// Whether that frame's programme showed it.
    on_air: bool,
    /// Whether it was in [`FrameSpec::keep_active`] when it was last looked at.
    keep_active: bool,
    /// The picture and default sizes last sent in [`Event::SourceSize`].
    reported: Option<SourceSizes>,
}

/// A source's video filters on the GPU.
#[derive(Default)]
struct Chain {
    /// The two textures the passes take in turn; made by the first pass that needs them.
    targets: [Option<Canvas>; 2],
    /// Which of `targets` holds this frame's filtered picture.
    result: Option<usize>,
    /// What crop filters cut: left, top, right, bottom source pixels.
    crop: [u32; 4],
    /// The picture of a mask is still being read: the source is not drawn until it is there,
    /// so that what a mask hides is never shown.
    masking: bool,
}

/// The pictures the mask and colour table filters read, by path. Each is read once, on a thread
/// of its own (decoding a large one takes longer than a frame), and kept for [`KEPT`] after the
/// last frame that used it, whatever became of the source that did.
#[derive(Default)]
struct Images(HashMap<String, Image>);

struct Image {
    /// While it is being read.
    reading: Option<Receiver<Option<Frame>>>,
    /// `None` until it is read, and for one that cannot be.
    frame: Option<Frame>,
    used: Instant,
}

impl Images {
    /// Notes that a filter of the frame at `now` reads `path`: starts reading it when it is
    /// new, and takes it when it was read. Never waits.
    fn want(&mut self, gpu: &Arc<Gpu>, path: &str, now: Instant) {
        // Looked up by the borrowed path first: every frame but the first finds it.
        if !self.0.contains_key(path) {
            let (read, reading) = mpsc::channel();
            let (gpu, file) = (Arc::clone(gpu), path.to_owned());
            let reader = std::thread::Builder::new().name("filter-image".into());
            // Without the thread the channel is closed, which reads as no picture.
            let _ = reader.spawn(move || {
                let _ = read.send(platform::load_image(&gpu, Path::new(&file)));
            });
            let image = Image {
                reading: Some(reading),
                frame: None,
                used: now,
            };
            self.0.insert(path.to_owned(), image);
        }
        let Some(image) = self.0.get_mut(path) else {
            return;
        };
        image.used = now;
        let Some(reading) = &image.reading else {
            return;
        };
        match reading.try_recv() {
            Ok(frame) => image.frame = frame,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {}
        }
        image.reading = None;
        if image.frame.is_none() {
            log::warn!("the filter image {path} is not a picture that can be read");
        }
    }

    fn get(&self, path: &str) -> Option<&Frame> {
        self.0.get(path)?.frame.as_ref()
    }

    fn reading(&self, path: &str) -> bool {
        self.0
            .get(path)
            .is_some_and(|image| image.reading.is_some())
    }
}

impl LiveSource {
    /// Draws this frame's picture through `filters`, or lets go of the chain without any.
    fn filter(
        &mut self,
        gpu: &Arc<Gpu>,
        filters: Option<&[VideoFilter]>,
        images: &mut Images,
        now: Instant,
    ) {
        let Some(filters) = filters else {
            self.chain = None;
            return;
        };
        let chain = self.chain.get_or_insert_with(Chain::default);
        chain.result = None;
        for path in filters.iter().filter_map(VideoFilter::image) {
            if !path.is_empty() {
                images.want(gpu, path, now);
            }
        }
        let reading =
            |filter: &VideoFilter| filter.image().is_some_and(|path| images.reading(path));
        chain.masking = filters
            .iter()
            .any(|filter| matches!(filter, VideoFilter::Mask(_)) && reading(filter));
        // `size` is what the source says its size is, which its items are placed and cropped
        // by; `pixels` is what its texture has, which is less for a picture stored smaller.
        let (fill, size, pixels) = match &self.live {
            Live::Color { rgba, size } => (Fill::Color(*rgba), *size, *size),
            Live::Capture(capture) => match capture.frame() {
                Some(frame) => (Fill::Texture(frame), frame.size(), frame.texture_size()),
                None => return,
            },
            Live::Waiting(_) => return,
        };
        chain.crop = filters::crop(filters, size);
        let passes: Vec<_> = filters
            .iter()
            .filter_map(|filter| {
                filter.pass(pixels, filter.image().and_then(|path| images.get(path)))
            })
            .collect();
        if passes.is_empty() || chain.masking {
            chain.targets = [None, None];
            return;
        }
        chain.result = gpu.filter(&fill, pixels, &passes, &mut chain.targets);
    }

    /// Whether the source is kept at `now` although nothing draws it: a picture made once,
    /// for [`KEPT`] after the last frame that drew it.
    fn kept(&self, now: Instant) -> bool {
        matches!(self.spec.kind, SourceKind::Image | SourceKind::Text)
            && self.bytes() > 0
            && now.saturating_duration_since(self.drawn) < KEPT
    }

    /// Whether the source is kept while nothing is drawn, now that the model is `spec`: when it
    /// is to stay active, and with `hidden` (see [`State::idle`]) when it is a camera or capture
    /// card. One that was active and is not to be any more stays only if a scene shows it as it
    /// is: turned off, removed or in another collection, its device closes at once.
    fn idles(&self, spec: &FrameSpec, hidden: bool) -> bool {
        let camera = matches!(self.spec.kind, SourceKind::Camera | SourceKind::CaptureCard);
        spec.keep_active.contains(&self.spec.id)
            || (hidden && camera && (!self.keep_active || spec.sources.contains(&self.spec)))
    }

    /// What the source's texture holds.
    fn bytes(&self) -> u64 {
        let Live::Capture(capture) = &self.live else {
            return 0;
        };
        let size = capture.frame().map(Frame::texture_size);
        size.map_or(0, |(width, height)| {
            u64::from(width) * u64::from(height) * 4
        })
    }
}

/// The programme while it fades from one scene to the next.
struct Fading {
    fade: Fade,
    /// The scene it fades from, drawn every frame into `canvas`; `None` while `canvas` holds a
    /// picture still (a change during a fade).
    outgoing: Option<Arc<FrameSpec>>,
    canvas: Option<(CanvasSize, Canvas)>,
}

/// The programme while a stinger's video plays over it.
struct Stinging {
    stinger: StingerSpec,
    /// The scene it leaves, drawn until the video reaches its point; `None` after.
    outgoing: Option<Arc<FrameSpec>>,
}

/// `slot` with a canvas of `size` in it, made when it has none or one of another size.
fn fit<'s>(
    gpu: &Gpu,
    slot: &'s mut Option<(CanvasSize, Canvas)>,
    size: CanvasSize,
) -> Option<&'s Canvas> {
    if !slot.as_ref().is_some_and(|(known, _)| *known == size) {
        *slot = match gpu.canvas(size) {
            Ok(canvas) => Some((size, canvas)),
            Err(error) => {
                log::warn!("no canvas to draw on: {error}");
                None
            }
        };
    }
    slot.as_ref().map(|(_, canvas)| canvas)
}

/// The sources `picture` shows.
fn sources_of(picture: &Picture) -> impl Iterator<Item = SourceId> + '_ {
    picture.layers.iter().map(|layer| layer.source)
}

/// Whether `spec` draws with the filter effects: a source has filters, or the vertical canvas
/// has a blurred copy of the horizontal one behind it.
fn needs_effects(spec: &FrameSpec) -> bool {
    !spec.filters.is_empty()
        || spec
            .vertical
            .as_ref()
            .is_some_and(|picture| picture.blurred)
}

/// Whether `picture` shows the horizontal canvas ([`HORIZONTAL`]).
fn from_horizontal(picture: &Picture) -> bool {
    picture
        .layers
        .iter()
        .any(|layer| layer.source == HORIZONTAL)
}

/// The quads of `picture`: each source's newest picture, filtered, where its layer places it.
/// A layer of [`HORIZONTAL`] shows `horizontal`, the horizontal canvas drawn this frame.
fn quads<'a>(
    sources: &'a HashMap<SourceId, LiveSource>,
    picture: &Picture,
    horizontal: Option<&'a (CanvasSize, Canvas)>,
) -> Vec<Quad<'a>> {
    let quads = picture.layers.iter().filter_map(|layer| {
        if layer.source == HORIZONTAL {
            let (size, canvas) = horizontal?;
            let placed = compose::place(&layer.layout, (size.width, size.height))?;
            return Some(Quad {
                fill: Fill::Canvas(canvas),
                corners: placed.corners,
                uv: placed.uv,
                opacity: 1.0,
                shape: layer.layout.shape,
            });
        }
        let source = sources.get(&layer.source)?;
        let (mut fill, size) = match &source.live {
            Live::Color { rgba, size } => (Fill::Color(*rgba), *size),
            Live::Capture(capture) => {
                let frame = capture.frame()?;
                (Fill::Texture(frame), frame.size())
            }
            Live::Waiting(_) => return None,
        };
        let mut layout = layer.layout;
        if let Some(chain) = &source.chain {
            if chain.masking {
                return None;
            }
            if let Some(index) = chain.result {
                fill = Fill::Canvas(chain.targets[index].as_ref()?);
            }
            for (cut, more) in layout.crop.iter_mut().zip(chain.crop) {
                *cut += more;
            }
        }
        let placed = compose::place(&layout, size)?;
        Some(Quad {
            fill,
            corners: placed.corners,
            uv: placed.uv,
            opacity: 1.0,
            shape: layout.shape,
        })
    });
    quads.collect()
}

/// A blurred copy of `horizontal`, zoomed to cover all of a canvas of `size`: shrunk to an eighth
/// without aliasing and blurred twice there, into `targets`, which it keeps. `None` when the
/// effects cannot be drawn.
fn backdrop<'a>(
    gpu: &Gpu,
    targets: &'a mut [Option<Canvas>; 2],
    (from, horizontal): &(CanvasSize, Canvas),
    size: CanvasSize,
) -> Option<Quad<'a>> {
    let small = (from.width.div_ceil(8), from.height.div_ceil(8));
    let texel = |pixels: f32, side: u32| pixels / side as f32;
    let passes = [
        filters::blur((texel(2.0, from.width), texel(2.0, from.height))),
        filters::blur((texel(1.5, small.0), texel(1.5, small.1))),
        filters::blur((texel(1.5, small.0), texel(1.5, small.1))),
    ];
    let index = gpu.filter(&Fill::Canvas(horizontal), small, &passes, targets)?;
    // The middle of the horizontal picture at the canvas' aspect ratio.
    let aspect = |size: CanvasSize| size.width as f32 / size.height.max(1) as f32;
    let (wide, tall) = (aspect(*from), aspect(size));
    let uv = if wide > tall {
        let half = tall / wide / 2.0;
        [0.5 - half, 0.0, 0.5 + half, 1.0]
    } else {
        let half = wide / tall / 2.0;
        [0.0, 0.5 - half, 1.0, 0.5 + half]
    };
    let (width, height) = (size.width as f32, size.height as f32);
    Some(Quad {
        fill: Fill::Canvas(targets[index].as_ref()?),
        corners: [[0.0, 0.0], [width, 0.0], [width, height], [0.0, height]],
        uv,
        opacity: 1.0,
        shape: crate::Shape::default(),
    })
}

/// Flushes `encoder`: every packet it holds is sent when this returns.
fn finish(encoder: VideoEncoder) {
    if let Err(error) = encoder.finish() {
        log::warn!("the video encoder did not flush: {error}");
    }
}

/// A video encoder of the outputs.
struct Encoding {
    id: u64,
    /// `None` while the graphics device is gone.
    encoder: Option<VideoEncoder>,
    /// What makes it again on a new graphics device: its settings, and a way to the hub it
    /// sends to, which therefore stays open for as long as this is here.
    settings: VideoSettings,
    packets: Sender<Encoded>,
}

impl Encoding {
    /// Makes the encoder again, on `gpu`. Whether it runs.
    fn restart(&mut self, gpu: &Gpu) -> bool {
        // The old one first. Dropping it sends or gives up what it still had: every packet of
        // it is ahead of the new one's first.
        self.encoder = None;
        match VideoEncoder::new(gpu, &self.settings, self.packets.clone()) {
            Ok(mut encoder) => {
                // A new encoder starts with one anyway; the outputs go on from there.
                encoder.request_keyframe();
                self.encoder = Some(encoder);
                true
            }
            Err(error) => {
                log::error!("the video encoder did not start again: {error}");
                false
            }
        }
    }
}

/// The programme scaled to an output size that is not the canvas', with one filter, while an
/// encoder takes it. Only the first target is drawn into: a scale is one pass.
struct Scaled {
    size: CanvasSize,
    filter: ScaleFilter,
    targets: [Option<Canvas>; 2],
}

/// While the graphics device is gone and there is no new one yet.
struct Down {
    since: Instant,
    /// When a new device is tried next, and how long to wait after that try.
    retry: Instant,
    wait: Duration,
}

struct State {
    gpu: Arc<Gpu>,
    /// Where the main thread finds the device, see [`Device`].
    device: Device,
    /// For tests: no device can be made before this time.
    no_device_until: Option<Instant>,
    down: Option<Down>,
    spec: Arc<FrameSpec>,
    sources: HashMap<SourceId, LiveSource>,
    /// The pictures the filters read.
    images: Images,
    previews: HashMap<PreviewKind, Preview>,
    paused: bool,
    /// The programme, studio mode's preview scene, the vertical canvas, and that canvas with the
    /// scene being edited while a vertical stream takes the one on air; while each is drawn.
    canvases: [Option<(CanvasSize, Canvas)>; 4],
    /// What the previews of single sources show, each of the size of its view.
    alone: HashMap<SourceId, Option<(CanvasSize, Canvas)>>,
    /// What the preview of a canvas shows while one of its items is cropped
    /// ([`FrameSpec::uncropped`]). No output reads it.
    uncropped: Option<(CanvasSize, Canvas)>,
    /// While the vertical canvas has a blurred copy of the horizontal one behind it: the two
    /// textures that blur it, an eighth of its size.
    backdrop: [Option<Canvas>; 2],
    /// The video encoders of the outputs, each with the canvas it takes in its settings.
    encoders: Vec<Encoding>,
    /// The programme at the sizes of the encoders that do not encode at the canvas' size.
    scaled: Vec<Scaled>,
    /// While encoders run: the tick their timestamps count from, and the session's clock, set to
    /// that tick's time.
    origin: Option<u64>,
    clock: Option<Arc<OnceLock<Instant>>>,
    /// Encoders being flushed, each on a thread of its own.
    ending: Vec<JoinHandle<()>>,
    events: Sender<Event>,
    counters: Arc<Counters>,
    /// Counts frame times since the thread started, drawn or not.
    tick: u64,
    /// While the programme fades.
    fading: Option<Fading>,
    /// While a stinger plays.
    stinging: Option<Stinging>,
}

/// A colour source's fill and size. The colour is stored as `0xAABBGGRR`.
fn color(spec: &SourceSpec) -> Live {
    let packed = spec.settings.get("color").and_then(Value::as_u64);
    let packed = packed.unwrap_or(DEFAULT_COLOR);
    let channel = |shift: u32| ((packed >> shift) & 0xFF) as f32 / 255.0;
    Live::Color {
        rgba: [channel(0), channel(8), channel(16), channel(24)],
        size: color_size(&spec.settings),
    }
}

impl State {
    fn new(
        device: Device,
        spec: FrameSpec,
        events: Sender<Event>,
        counters: Arc<Counters>,
    ) -> Self {
        let gpu = Arc::clone(&device.lock().unwrap_or_else(PoisonError::into_inner));
        Self {
            gpu,
            device,
            no_device_until: None,
            down: None,
            spec: Arc::new(spec),
            sources: HashMap::new(),
            images: Images::default(),
            previews: HashMap::new(),
            paused: false,
            canvases: [None, None, None, None],
            alone: HashMap::new(),
            uncropped: None,
            backdrop: [None, None],
            encoders: Vec::new(),
            scaled: Vec::new(),
            origin: None,
            clock: None,
            ending: Vec::new(),
            events,
            counters,
            tick: 0,
            fading: None,
            stinging: None,
        }
    }

    /// Whether anything consumes frames.
    fn active(&self) -> bool {
        !self.encoders.is_empty() || (!self.paused && !self.previews.is_empty())
    }

    /// Lets go of everything that only a frame needs. With `hidden` (the previews are only out
    /// of sight: the window minimised or covered) cameras and capture cards keep running, as in
    /// OBS: one takes seconds to start again and its light would go off and on. What is to stay
    /// active keeps running in any case.
    fn idle(&mut self, hidden: bool) {
        self.sources
            .retain(|_, source| source.idles(&self.spec, hidden));
        self.images.0.clear();
        self.canvases = [None, None, None, None];
        self.alone.clear();
        self.uncropped = None;
        self.backdrop = [None, None];
        self.scaled.clear();
        self.fading = None;
        self.stinging = None;
    }

    /// While nothing is drawn: closes what is not to stay open any more, and starts, restarts
    /// or retries what is to stay active.
    fn tend(&mut self, now: Instant, hidden: bool) {
        let spec = Arc::clone(&self.spec);
        self.sources.retain(|_, source| source.idles(&spec, hidden));
        if spec.keep_active.is_empty()
            || ((self.down.is_some() || self.gpu.lost()) && !self.recover(now))
        {
            return;
        }
        let active = |source: &&SourceSpec| spec.keep_active.contains(&source.id);
        for source in spec.sources.iter().filter(active) {
            self.sync_source(source, now, now, false);
        }
    }

    /// The programme goes to a new scene with `fade`, from the scene on air or, with `hold`,
    /// from the picture on screen now. Nothing fades while nothing draws the programme.
    fn fade(&mut self, fade: Fade, hold: bool) {
        let canvas = self.fading.take().and_then(|fading| fading.canvas);
        if self.canvases[0].is_none() {
            return;
        }
        self.fading = Some(if hold {
            // The programme's last frame is what is held; its old canvas is drawn into next.
            let mut held = canvas;
            std::mem::swap(&mut self.canvases[0], &mut held);
            Fading {
                fade,
                outgoing: None,
                canvas: held,
            }
        } else {
            Fading {
                fade,
                outgoing: Some(Arc::clone(&self.spec)),
                canvas,
            }
        });
    }

    /// Returns `true` when the thread is to stop.
    fn handle(&mut self, command: Command) -> bool {
        match command {
            Command::Spec(spec) => {
                match compose::switch(&self.spec, &spec, self.tick, self.fading.is_some()) {
                    Switch::Stay => {}
                    Switch::Cut => {
                        self.fading = None;
                        self.stinging = None;
                    }
                    Switch::Fade { fade, hold } => {
                        self.stinging = None;
                        self.fade(fade, hold);
                    }
                    Switch::Stinger => {
                        self.fading = None;
                        // The scene on screen: one a stinger still leaves, or the programme.
                        let running = self.stinging.take().and_then(|it| it.outgoing);
                        let outgoing = running.unwrap_or_else(|| Arc::clone(&self.spec));
                        // A video that still plays starts over: made again in the next frame.
                        self.sources.remove(&STINGER);
                        self.stinging = spec.stinger.clone().map(|stinger| Stinging {
                            stinger,
                            outgoing: Some(outgoing),
                        });
                    }
                }
                self.spec = spec;
                if !self.active() {
                    // A camera kept while the previews are out of sight (`idle`) goes when
                    // nothing shows it any more.
                    let shown = &self.spec.sources;
                    self.sources
                        .retain(|id, _| shown.iter().any(|source| source.id == *id));
                }
            }
            Command::Attach {
                kind,
                mut preview,
                made_on,
                replaced,
            } => {
                // Made on a device that went meanwhile: bound to the one there is now. While
                // there is none, `recover` binds it with the others.
                if self.down.is_none()
                    && !Arc::ptr_eq(&made_on, &self.gpu)
                    && let Err(error) = preview.rebind(&self.gpu)
                {
                    log::warn!("a preview is not shown: {error}");
                }
                let _ = replaced.send(self.previews.insert(kind, preview));
            }
            Command::Resize(kind, size) => {
                if let Some(preview) = self.previews.get_mut(&kind) {
                    preview.resize(size);
                }
            }
            Command::Detach(kind, done) => {
                let _ = done.send(self.previews.remove(&kind));
                // The last preview went while it was out of sight, with its camera kept.
                if self.previews.is_empty() && !self.active() {
                    self.idle(false);
                }
            }
            Command::Pause(paused) => self.paused = paused,
            Command::Encode {
                id,
                encoder,
                settings,
                packets,
                made_on,
                clock,
            } => {
                if self.encoders.is_empty() {
                    // A new session: its clock is set by the first frame it gets.
                    self.origin = None;
                    self.clock = Some(clock);
                }
                let mut encoding = Encoding {
                    id,
                    encoder: Some(*encoder),
                    settings,
                    packets,
                };
                // Made on a device that went meanwhile: made again on the one there is now.
                // While there is none, `recover` makes it with the others.
                if self.down.is_none()
                    && !Arc::ptr_eq(&made_on, &self.gpu)
                    && !encoding.restart(&self.gpu)
                {
                    let _ = self.events.send(Event::EncoderFailed(id));
                    return false;
                }
                self.encoders.push(encoding);
            }
            Command::EndEncoder(id) => self.end_encoder(id),
            Command::Keyframe(id) => {
                let found = self.encoders.iter_mut().find(|known| known.id == id);
                if let Some(encoder) = found.and_then(|found| found.encoder.as_mut()) {
                    encoder.request_keyframe();
                }
            }
            Command::Bitrate(id, kbps) => {
                if let Some(encoding) = self.encoders.iter_mut().find(|known| known.id == id) {
                    // Kept for an encoder that is made again on a new graphics device.
                    encoding.settings.kbps = kbps;
                    if let Some(encoder) = &mut encoding.encoder {
                        encoder.set_bitrate(kbps);
                    }
                }
            }
            Command::Screenshot(reply) => {
                let canvases = [(0, false), (2, true)].into_iter();
                let canvases = canvases.filter_map(|(index, vertical)| {
                    let (size, canvas) = self.canvases[index].as_ref()?;
                    let read = self.gpu.read(canvas);
                    let read = read.inspect_err(|error| log::warn!("no screenshot: {error}"));
                    Some(Shot {
                        size: *size,
                        bgra: read.ok()?,
                        vertical,
                    })
                });
                let _ = reply.send(canvases.collect());
            }
            Command::LoseDevice(outage) => {
                self.gpu.lose();
                self.no_device_until = Some(Instant::now() + outage);
            }
            Command::Shutdown => {
                for encoder in self.encoders.drain(..).filter_map(|it| it.encoder) {
                    finish(encoder);
                }
                for ending in self.ending.drain(..) {
                    let _ = ending.join();
                }
                return true;
            }
        }
        false
    }

    /// Ends the encoder `id` on a thread of its own: flushing takes a moment, and the previews
    /// keep their frame rate.
    fn end_encoder(&mut self, id: u64) {
        let Some(index) = self.encoders.iter().position(|known| known.id == id) else {
            return;
        };
        // While the graphics device is gone there is nothing to flush.
        let Some(encoder) = self.encoders.remove(index).encoder else {
            return;
        };
        self.ending.retain(|ending| !ending.is_finished());
        let finisher = std::thread::Builder::new().name("encoder-end".into());
        match finisher.spawn(move || finish(encoder)) {
            Ok(ending) => self.ending.push(ending),
            Err(error) => log::warn!("an encoder ends without its last frames: {error}"),
        }
    }

    /// Scales the programme, of `canvas_size`, once to every size and filter an encoder takes
    /// that is not the canvas' own, into a texture kept while such an encoder runs. Nothing is
    /// made or drawn for encoders at the canvas' size. A scale that cannot be drawn leaves its
    /// texture out, and its encoders fail.
    fn scale(&mut self, canvas_size: CanvasSize) {
        let wanted = |encoding: &Encoding| {
            let VideoSettings {
                canvas,
                size,
                scale,
                ..
            } = encoding.settings;
            (canvas == CanvasKind::Horizontal && size != canvas_size).then_some((size, scale))
        };
        let encoders = &self.encoders;
        self.scaled.retain(|scaled| {
            let key = Some((scaled.size, scaled.filter));
            encoders.iter().any(|encoding| wanted(encoding) == key)
        });
        for (size, filter) in self.encoders.iter().filter_map(wanted) {
            if !self
                .scaled
                .iter()
                .any(|it| (it.size, it.filter) == (size, filter))
            {
                self.scaled.push(Scaled {
                    size,
                    filter,
                    targets: [None, None],
                });
            }
        }
        let Some((_, canvas)) = &self.canvases[0] else {
            return;
        };
        for scaled in &mut self.scaled {
            let pass = filters::scale(scaled.filter, canvas_size);
            let size = (scaled.size.width, scaled.size.height);
            let drawn = self
                .gpu
                .filter(&Fill::Canvas(canvas), size, &[pass], &mut scaled.targets);
            if drawn.is_none() {
                scaled.targets = [None, None];
            }
        }
    }

    /// The graphics device is gone: lets go of everything that was made on it and starts over
    /// on a new one; see the top of the file. Called by every frame from the first that finds
    /// the device gone until there is a new one, with the time the frame is due. Returns
    /// whether there is a device to draw on.
    fn recover(&mut self, now: Instant) -> bool {
        if self.down.is_none() {
            log::error!("the graphics device is gone: starting over on a new one");
            // What a frame needs it makes again; the encoders are made again below.
            self.sources.clear();
            self.idle(false);
            for encoding in &mut self.encoders {
                encoding.encoder = None;
            }
        }
        let down = self.down.get_or_insert(Down {
            since: now,
            retry: now,
            wait: RETRY_FIRST,
        });
        if now < down.retry {
            return false;
        }
        // A preview that cannot be bound yet (its old swap chain is still on its way out) is
        // a device that is not there yet: all of it is tried again.
        let made = match self.no_device_until {
            Some(until) if now < until => Err(MediaError::Gpu("made to fail".into())),
            _ => Gpu::new(),
        };
        let made = made.and_then(|gpu| {
            for preview in self.previews.values_mut() {
                preview.rebind(&gpu)?;
            }
            Ok(Arc::new(gpu))
        });
        let gpu = match made {
            Ok(gpu) => gpu,
            Err(error) => {
                let wait = down.wait;
                log::warn!("no new graphics device ({error}): trying again in {wait:?}");
                down.retry = now + wait;
                down.wait = (wait * 2).min(RETRY_LONGEST);
                if now.saturating_duration_since(down.since) >= OUTPUT_PATIENCE {
                    // Their hubs close with them, and the outputs end as after any failure
                    // of their encoder.
                    for encoding in self.encoders.drain(..) {
                        let _ = self.events.send(Event::EncoderFailed(encoding.id));
                    }
                }
                return false;
            }
        };
        let events = &self.events;
        self.encoders.retain_mut(|encoding| {
            let runs = encoding.restart(&gpu);
            if !runs {
                let _ = events.send(Event::EncoderFailed(encoding.id));
            }
            runs
        });
        log::info!("drawing on {} again", gpu.name());
        *self.device.lock().unwrap_or_else(PoisonError::into_inner) = Arc::clone(&gpu);
        self.gpu = gpu;
        self.down = None;
        self.counters.resets.fetch_add(1, Ordering::Relaxed);
        true
    }

    /// Lets go of the kept sources (the ones not in `running`) that hold more than
    /// [`KEPT_BYTES`] together, the ones drawn longest ago first.
    fn trim(&mut self, running: &HashSet<SourceId>) {
        let kept = self.sources.iter();
        let kept = kept.filter(|(id, _)| !running.contains(id));
        let mut kept: Vec<_> = kept
            .map(|(id, source)| (source.drawn, *id, source.bytes()))
            .collect();
        kept.sort_unstable_by_key(|(drawn, ..)| std::cmp::Reverse(*drawn));
        let mut held = 0;
        for (_, id, bytes) in kept {
            held += bytes;
            if held > KEPT_BYTES {
                self.sources.remove(&id);
            }
        }
    }

    /// Starts, restarts or retries the source `spec` describes, and takes its newest picture,
    /// for the frame due at `due`, whose programme shows the source or not (`on_air`).
    fn sync_source(&mut self, spec: &SourceSpec, now: Instant, due: Instant, on_air: bool) {
        let fps = self.spec.fps;
        let gpu = &self.gpu;
        let start = |spec: &SourceSpec| match spec.kind {
            SourceKind::Color => color(spec),
            _ => match Capture::start(gpu, spec, fps) {
                Ok(capture) => Live::Capture(Box::new(capture)),
                Err(error) => {
                    log::warn!("source {} is not captured yet: {error}", spec.id.0);
                    Live::Waiting(now + RETRY)
                }
            },
        };
        let source = self.sources.entry(spec.id).or_insert_with(|| LiveSource {
            spec: spec.clone(),
            live: start(spec),
            chain: None,
            drawn: due,
            on_air,
            keep_active: false,
            reported: None,
        });
        source.drawn = due;
        source.keep_active = self.spec.keep_active.contains(&spec.id);
        let retry = matches!(source.live, Live::Waiting(at) if now >= at);
        if retry || source.spec != *spec {
            // The old capture ends before the new one starts: both may want the same device.
            source.live = Live::Waiting(now);
            source.live = start(spec);
            source.spec = spec.clone();
        }
        // Before its picture is taken: a media file that played in studio mode's preview starts
        // over with the frame that puts it on air. One that is new in this frame starts anyway.
        if on_air && !source.on_air && spec.obs_id == media_source::SOURCE {
            media_source::went_on_air(spec.id);
        }
        source.on_air = on_air;
        if let Live::Capture(capture) = &mut source.live {
            capture.advance(due);
            if capture.ended() {
                source.live = Live::Waiting(now + RETRY);
            }
        }
        let size = match &source.live {
            Live::Color { size, .. } => Some((*size, None)),
            Live::Capture(capture) => capture
                .frame()
                .map(|frame| (frame.size(), capture.default_size())),
            Live::Waiting(_) => None,
        };
        if size.is_some() && size != source.reported {
            source.reported = size;
            if let Some((size, default)) = size {
                let _ = self.events.send(Event::SourceSize(spec.id, size, default));
            }
        }
    }

    /// Plays the stinger's video for the frame due at `due`: the scene changes under it once it
    /// reaches its point, and the transition ends with the video. A video that does not play
    /// (no file, one that does not open) ends it at once: a cut.
    fn sting(&mut self, due: Instant) {
        let Some(stinging) = &self.stinging else {
            return;
        };
        let (source, point) = (
            stinging.stinger.source.clone(),
            stinging.stinger.point_nanos,
        );
        self.sync_source(&source, Instant::now(), due, true);
        match media_source::played(STINGER, due) {
            media_source::Played::Over => {
                self.stinging = None;
                self.sources.remove(&STINGER);
            }
            media_source::Played::At(at) if at >= point => {
                if let Some(stinging) = &mut self.stinging {
                    stinging.outgoing = None;
                }
            }
            _ => {}
        }
    }

    /// One canvas frame, the one due at `due`. Nothing is drawn while there is no graphics
    /// device.
    fn frame(&mut self, due: Instant) {
        if (self.down.is_some() || self.gpu.lost()) && !self.recover(due) {
            return;
        }
        let spec = Arc::clone(&self.spec);
        let shown = |kind: PreviewKind| !self.paused && self.previews.contains_key(&kind);
        // A vertical canvas laid out from the horizontal one needs that drawn: the programme,
        // or studio mode's scene being edited.
        let takes = |canvas| self.encoders.iter().any(|it| it.settings.canvas == canvas);
        let vertical_on_air = takes(CanvasKind::Vertical);
        let vertical = vertical_on_air || shown(PreviewKind::Vertical);
        // A vertical stream takes the scene on air; the preview keeps the one being edited.
        let edited_apart =
            vertical_on_air && spec.vertical_program.is_some() && shown(PreviewKind::Vertical);
        let derived = vertical && spec.vertical.as_ref().is_some_and(from_horizontal);
        let program = takes(CanvasKind::Horizontal)
            || shown(PreviewKind::Program)
            || (derived && vertical_on_air)
            || ((shown(PreviewKind::Horizontal) || derived) && spec.edit.is_none());
        if program {
            self.sting(due);
        } else {
            self.stinging = None;
        }
        let shown = |kind: PreviewKind| !self.paused && self.previews.contains_key(&kind);
        // Outside studio mode the scene being edited is the programme: one picture for both.
        let edit = spec.edit.as_ref();
        // Before its point a stinger still shows the scene it leaves.
        let leaving = self.stinging.as_ref().and_then(|it| it.outgoing.clone());
        let on_air_spec = leaving.as_ref().unwrap_or(&spec);
        let vertical_picture = if vertical_on_air {
            let program = on_air_spec.vertical_program.as_ref();
            program.or(on_air_spec.vertical.as_ref())
        } else {
            spec.vertical.as_ref()
        };
        let pictures = [
            program.then_some(&on_air_spec.program),
            edit.filter(|_| {
                shown(PreviewKind::Horizontal) || (derived && (!vertical_on_air || edited_apart))
            }),
            vertical_picture.filter(|_| vertical),
            spec.vertical.as_ref().filter(|_| edited_apart),
        ];
        let uncropped = spec.uncropped.as_ref().map(|(canvas, picture)| {
            let kind = match canvas {
                CanvasKind::Horizontal => PreviewKind::Horizontal,
                CanvasKind::Vertical => PreviewKind::Vertical,
            };
            (kind, picture)
        });
        let uncropped = uncropped.filter(|(kind, _)| shown(*kind));
        let alone = self.previews.iter().filter_map(|(kind, preview)| {
            let PreviewKind::Source(id) = *kind else {
                return None;
            };
            let (width, height) = preview.size();
            let (width, height) = (width.max(1), height.max(1));
            Some((id, compose::alone(id, CanvasSize { width, height })))
        });
        let alone: Vec<(SourceId, Picture)> = alone.filter(|_| !self.paused).collect();
        // A fade ends after its last blended frame, or when nobody sees the programme.
        let tick = self.tick;
        let over = |fading: &Fading| fading.fade.weight(tick).is_none();
        if !program || self.fading.as_ref().is_some_and(over) {
            self.fading = None;
        }
        let outgoing = self
            .fading
            .as_ref()
            .and_then(|fading| fading.outgoing.clone())
            .or(leaving.clone());

        // On air: in the programme, or in the scene it still fades from.
        let was_on_air = outgoing.as_ref().map(|old| &old.program);
        let on_air = pictures[0]
            .into_iter()
            .chain(was_on_air)
            .chain(pictures[2].filter(|_| vertical_on_air))
            .flat_map(sources_of);
        let on_air: HashSet<SourceId> = on_air.collect();
        let previewed = pictures[1..].iter().flatten().copied();
        let previewed = previewed.chain(uncropped.map(|(_, picture)| picture));
        let previewed = previewed.flat_map(sources_of);
        let stinger = self.stinging.as_ref().map(|_| STINGER);
        // A source that was removed lets go at once, whether or not its preview is still there.
        let known = |id: &SourceId| spec.sources.iter().any(|source| source.id == *id);
        let needed: HashSet<SourceId> = on_air
            .iter()
            .copied()
            .chain(previewed)
            .chain(alone.iter().map(|(id, _)| *id).filter(known))
            .chain(stinger)
            .collect();
        let running: HashSet<SourceId> = needed.iter().chain(&spec.keep_active).copied().collect();
        self.sources
            .retain(|id, source| running.contains(id) || source.kept(due));
        self.trim(&running);
        let now = Instant::now();
        let current = spec.sources.iter();
        // What only the scene being faded from shows, as that scene had it.
        let leaving = outgoing.iter().flat_map(|old| &old.sources);
        let leaving = leaving.filter(|old| !spec.sources.iter().any(|new| new.id == old.id));
        for source in current
            .chain(leaving)
            .filter(|source| running.contains(&source.id))
        {
            self.sync_source(source, now, due, on_air.contains(&source.id));
        }
        for (id, source) in &mut self.sources {
            if !needed.contains(id) {
                // Kept, not drawn: its filters' textures are made again when it is.
                source.chain = None;
                continue;
            }
            let filters = spec.filters.get(id);
            let filters = filters.or_else(|| outgoing.as_ref()?.filters.get(id));
            source.filter(&self.gpu, filters.map(Vec::as_slice), &mut self.images, due);
        }
        let fresh = |image: &Image| due.saturating_duration_since(image.used) < KEPT;
        self.images.0.retain(|_, image| fresh(image));

        // The scene the programme fades from, into the fade's own canvas.
        if let Some(fading) = &mut self.fading
            && let Some(old) = &fading.outgoing
            && let Some(canvas) = fit(&self.gpu, &mut fading.canvas, old.program.size)
        {
            self.gpu
                .compose(canvas, &quads(&self.sources, &old.program, None));
        }
        for (index, picture) in pictures.iter().enumerate() {
            let Some(picture) = picture else {
                self.canvases[index] = None;
                continue;
            };
            // The horizontal canvas drawn before this one, for the vertical canvas.
            let (drawn, slot) = self.canvases.split_at_mut(index);
            let horizontal = drawn
                .get(usize::from(
                    edit.is_some() && (index == 3 || !vertical_on_air),
                ))
                .and_then(Option::as_ref);
            let Some(canvas) = fit(&self.gpu, &mut slot[0], picture.size) else {
                continue;
            };
            let behind = picture.blurred.then(|| {
                let horizontal = horizontal?;
                backdrop(&self.gpu, &mut self.backdrop, horizontal, picture.size)
            });
            let mut quads: Vec<Quad<'_>> = behind.flatten().into_iter().collect();
            quads.extend(self::quads(&self.sources, picture, horizontal));
            if index == 0
                && let Some(fading) = &self.fading
                && let Some(weight) = fading.fade.weight(tick)
                && let Some((_, from)) = &fading.canvas
            {
                // Over the new scene at 1 − w: the old canvas is opaque, so this is
                // old·(1 − w) + new·w.
                let (width, height) = (picture.size.width as f32, picture.size.height as f32);
                quads.push(Quad {
                    fill: Fill::Canvas(from),
                    corners: [[0.0, 0.0], [width, 0.0], [width, height], [0.0, height]],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    opacity: 1.0 - weight,
                    shape: crate::Shape::default(),
                });
            }
            // The stinger's video over all of the programme, stretched to it.
            if index == 0
                && self.stinging.is_some()
                && let Some(LiveSource {
                    live: Live::Capture(capture),
                    ..
                }) = self.sources.get(&STINGER)
                && let Some(frame) = capture.frame()
            {
                let (width, height) = (picture.size.width as f32, picture.size.height as f32);
                quads.push(Quad {
                    fill: Fill::Texture(frame),
                    corners: [[0.0, 0.0], [width, 0.0], [width, height], [0.0, height]],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    opacity: 1.0,
                    shape: crate::Shape::default(),
                });
            }
            self.gpu.compose(canvas, &quads);
        }
        if !pictures[2..]
            .iter()
            .flatten()
            .any(|picture| picture.blurred)
        {
            self.backdrop = [None, None];
        }
        self.alone
            .retain(|id, _| alone.iter().any(|(shown, _)| shown == id));
        for (id, picture) in &alone {
            let slot = self.alone.entry(*id).or_default();
            if let Some(canvas) = fit(&self.gpu, slot, picture.size) {
                let mut quads = quads(&self.sources, picture, None);
                if let Some((_, shape)) = spec.shaped.filter(|(source, _)| source == id) {
                    for quad in &mut quads {
                        let [[left, _], [right, _], ..] = quad.corners;
                        quad.shape = shape.scaled(f64::from(right - left));
                    }
                }
                self.gpu.compose(canvas, &quads);
            }
        }
        match uncropped {
            None => self.uncropped = None,
            Some((_, picture)) => {
                if let Some(canvas) = fit(&self.gpu, &mut self.uncropped, picture.size) {
                    self.gpu
                        .compose(canvas, &quads(&self.sources, picture, None));
                }
            }
        }

        if !self.paused {
            for (kind, preview) in &mut self.previews {
                let drawn = match kind {
                    kind if uncropped.is_some_and(|(shown, _)| shown == *kind) => &self.uncropped,
                    PreviewKind::Horizontal if edit.is_none() => &self.canvases[0],
                    PreviewKind::Vertical if edited_apart => &self.canvases[3],
                    PreviewKind::Source(id) => self.alone.get(id).unwrap_or(&None),
                    kind => &self.canvases[slot(*kind)],
                };
                if let Some((_, canvas)) = drawn {
                    preview.present(&self.gpu, canvas, due);
                    self.counters.presented[slot(*kind)].fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        if self.encoders.is_empty() {
            self.scaled.clear();
            return;
        }
        match self.canvases[0].as_ref().map(|(size, _)| *size) {
            Some(size) => self.scale(size),
            None => self.scaled.clear(),
        }
        if self.canvases[0].is_none() && self.canvases[2].is_none() {
            return;
        }
        let origin = *self.origin.get_or_insert(self.tick);
        if origin == self.tick
            && let Some(clock) = &self.clock
        {
            let _ = clock.set(due);
        }
        let frame = (self.tick - origin) as i64;
        let pts_nanos = frame * 1_000_000_000 / i64::from(spec.fps.max(1));
        let mut failed = Vec::new();
        for encoding in &mut self.encoders {
            let Some(encoder) = &mut encoding.encoder else {
                continue;
            };
            let VideoSettings {
                canvas,
                size,
                scale: filter,
                fps,
                ..
            } = encoding.settings;
            // One of a lower frame rate than the canvases takes the frames that are due for it.
            if frame * i64::from(fps) % i64::from(spec.fps.max(1)) >= i64::from(fps) {
                continue;
            }
            let index = match canvas {
                CanvasKind::Horizontal => 0,
                CanvasKind::Vertical => 2,
            };
            let Some((canvas_size, canvas)) = &self.canvases[index] else {
                continue;
            };
            let picture = if size == *canvas_size {
                Some(canvas)
            } else {
                let scaled = self.scaled.iter();
                let mut found = scaled.filter(|it| (it.size, it.filter) == (size, filter));
                found.next().and_then(|it| it.targets[0].as_ref())
            };
            let Some(picture) = picture else {
                // The device went from under it, or the scale pass cannot be drawn at all.
                if !self.gpu.lost() {
                    log::error!("the programme could not be scaled to {size:?}");
                    failed.push(encoding.id);
                }
                continue;
            };
            match encoder.encode(&self.gpu, picture, pts_nanos) {
                Ok(Taken::Encoded) => self.counters.encoded.fetch_add(1, Ordering::Relaxed),
                Ok(Taken::NoRoom) => self.counters.skipped.fetch_add(1, Ordering::Relaxed),
                Ok(Taken::HeldBack) => self.counters.held.fetch_add(1, Ordering::Relaxed),
                // The device went from under it: the next frame makes both again.
                Err(_) if self.gpu.lost() => 0,
                Err(error) => {
                    log::error!("the video encoder failed: {error}");
                    failed.push(encoding.id);
                    0
                }
            };
        }
        for id in failed {
            let _ = self.events.send(Event::EncoderFailed(id));
            self.end_encoder(id);
        }
    }
}

/// The thread's loop. Returns the previews it still had, for the main thread to release.
fn run(mut state: State, commands: &Receiver<Command>) -> Vec<Preview> {
    platform::render_thread_started();
    let mut next = Instant::now();
    let (mut was_active, mut was_live, mut hidden) = (false, false, false);
    loop {
        let live = !state.encoders.is_empty();
        if live != was_live {
            was_live = live;
            platform::outputs_running(live);
        }
        let active = state.active();
        if active != was_active {
            was_active = active;
            platform::render_thread_active(active);
            if active {
                next = Instant::now();
            } else {
                hidden = state.paused && !state.previews.is_empty();
                state.idle(hidden);
            }
        }
        if !active {
            state.tend(Instant::now(), hidden);
        }
        // Idle: wait for a command, however long, unless a source is to stay active. Active:
        // until the next frame time.
        let command = if active {
            match commands.recv_timeout(next.saturating_duration_since(Instant::now())) {
                Ok(command) => Some(command),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => Some(Command::Shutdown),
            }
        } else if state.spec.keep_active.is_empty() {
            Some(commands.recv().unwrap_or(Command::Shutdown))
        } else {
            match commands.recv_timeout(RETRY) {
                Ok(command) => Some(command),
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => Some(Command::Shutdown),
            }
        };
        if let Some(command) = command {
            let (name, started) = (probe::on().then(|| command.name()), Instant::now());
            if state.handle(command) {
                break;
            }
            if let Some(name) = name {
                probe::command(name, started.elapsed());
            }
            continue;
        }

        let (due, started) = (next, Instant::now());
        state.frame(due);
        let elapsed = started.elapsed();
        let busy = elapsed.as_nanos() as u64;
        let counters = &state.counters;
        counters.frames.fetch_add(1, Ordering::Relaxed);
        counters.busy_nanos.fetch_add(busy, Ordering::Relaxed);
        counters.worst_nanos.fetch_max(busy, Ordering::Relaxed);

        let interval = Duration::from_nanos(1_000_000_000 / u64::from(state.spec.fps.max(1)));
        next += interval;
        state.tick += 1;
        // Behind by whole frames: those frame times pass, so the clock of an output stays true.
        let behind =
            Instant::now().saturating_duration_since(next).as_nanos() / interval.as_nanos();
        if behind > 0 {
            let behind = behind.min(u128::from(u32::MAX)) as u32;
            next += interval * behind;
            state.tick += u64::from(behind);
            counters.late.fetch_add(behind.into(), Ordering::Relaxed);
        }
        if probe::on() {
            probe::frame(
                started.saturating_duration_since(due),
                elapsed,
                behind.min(u128::from(u64::MAX)) as u64,
                counters.encoded.load(Ordering::Relaxed),
                counters.skipped.load(Ordering::Relaxed),
            );
        }
    }
    platform::outputs_running(false);
    platform::render_thread_active(false);
    state.sources.clear();
    state.idle(false);
    state.previews.into_values().collect()
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use serde_json::json;

    use super::super::{Encoded, platform::gpu_tests::pixels};
    use super::*;
    use crate::{
        CanvasKind, EncoderPreset, Engine, FilterKind, NewFilter, NewSource, SceneId, Settings,
        Transition, TransitionKind,
    };

    struct Folder(std::path::PathBuf);

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const SIZE: CanvasSize = CanvasSize {
        width: 320,
        height: 180,
    };

    /// A scene filled with one colour, `0xAABBGGRR`.
    fn colour_scene(engine: &mut Engine, scene: SceneId, color: u32) -> SourceId {
        let settings = json!({ "color": color, "width": SIZE.width, "height": SIZE.height });
        let source = NewSource {
            kind: SourceKind::Color,
            name: format!("Colour {color:x}"),
            settings: settings.as_object().cloned().unwrap_or_else(Settings::new),
            tipgg_widget: None,
        };
        engine.create_source(Some(scene), source).unwrap()
    }

    /// Draws one frame and returns the programme's pixel at `(x, y)` (blue, green, red, alpha).
    fn draw_at(state: &mut State, (x, y): (u32, u32)) -> [u8; 4] {
        state.frame(Instant::now());
        state.tick += 1;
        let (_, canvas) = state.canvases[0].as_ref().expect("the programme is drawn");
        let drawn = pixels(&state.gpu, canvas);
        drawn[(y * SIZE.width + x) as usize]
    }

    /// Draws one frame and returns the middle pixel of the programme.
    fn draw(state: &mut State) -> [u8; 4] {
        draw_at(state, (SIZE.width / 2, SIZE.height / 2))
    }

    /// Draws frames until every source that is drawn has its picture and every picture a
    /// filter reads is read: both are made on threads of their own.
    fn settle(state: &mut State) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            draw(state);
            let reading = |image: &Image| image.reading.is_some();
            let pending = |source: &LiveSource| match &source.live {
                Live::Capture(capture) => capture.frame().is_none(),
                _ => false,
            };
            if !state.images.0.values().any(reading) && !state.sources.values().any(pending) {
                return;
            }
            assert!(Instant::now() < deadline, "a picture was never made");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Writes a BMP of `width` × `height` pixels of one colour: blue, green, red.
    fn bmp(file: &Path, (width, height): (u32, u32), color: [u8; 3]) {
        let row = (width as usize * 3).next_multiple_of(4);
        let pixels = row * height as usize;
        let mut bytes = b"BM".to_vec();
        // The file header: its size, and where the pixels start. Then the 40 bytes that
        // describe them: one plane (the low half), 24 bits a pixel, not compressed.
        let header = [54 + pixels as u32, 0, 54, 40, width, height, 1 | 24 << 16];
        for value in header.into_iter().chain([0, pixels as u32, 0, 0, 0, 0]) {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        for _ in 0..height {
            let before = bytes.len();
            bytes.extend(std::iter::repeat_n(color, width as usize).flatten());
            bytes.resize(before + row, 0);
        }
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, bytes).unwrap();
    }

    /// An image source in `scene` that shows `file`.
    fn image_source(engine: &mut Engine, scene: SceneId, file: &Path) -> SourceId {
        let settings = json!({ "file": file.to_str().unwrap() });
        let source = NewSource {
            kind: SourceKind::Image,
            name: "Image".into(),
            settings: settings.as_object().cloned().unwrap(),
            tipgg_widget: None,
        };
        engine.create_source(Some(scene), source).unwrap()
    }

    /// The render state of `engine`'s model with an encoder that takes the programme, as while
    /// recording; the channel the encoder sends to, and the counters.
    fn recording(engine: &Engine, fps: u32) -> (State, mpsc::Receiver<Encoded>, Arc<Counters>) {
        let (state, encoded, _, counters) = recording_with_events(engine, fps);
        (state, encoded, counters)
    }

    /// As [`recording`], with what the render thread tells the engine.
    fn recording_with_events(
        engine: &Engine,
        fps: u32,
    ) -> (
        State,
        mpsc::Receiver<Encoded>,
        mpsc::Receiver<Event>,
        Arc<Counters>,
    ) {
        recording_as(engine, fps, SIZE, ScaleFilter::Lanczos)
    }

    /// As [`recording_with_events`], with an encoder of `size` that takes the programme scaled
    /// with `scale`.
    fn recording_as(
        engine: &Engine,
        fps: u32,
        size: CanvasSize,
        scale: ScaleFilter,
    ) -> (
        State,
        mpsc::Receiver<Encoded>,
        mpsc::Receiver<Event>,
        Arc<Counters>,
    ) {
        let gpu = Arc::new(Gpu::new().expect("a Metal device"));
        let (packets, encoded) = mpsc::channel();
        let settings = VideoSettings {
            canvas: CanvasKind::Horizontal,
            codec: crate::VideoCodec::H264,
            size,
            fps,
            kbps: 500,
            constant_bitrate: false,
            keyframe_seconds: 1,
            preset: EncoderPreset::Performance,
            hardware: true,
            scale,
        };
        let encoder = VideoEncoder::new(&gpu, &settings, packets.clone()).expect("an encoder");
        let (events, told) = mpsc::channel();
        let counters = Arc::new(Counters::default());
        let spec = compose::frame_spec(&engine.doc, fps, &engine.vertical_layout, &|_| true);
        let device = Arc::new(Mutex::new(Arc::clone(&gpu)));
        let mut state = State::new(device, spec, events, Arc::clone(&counters));
        state.handle(Command::Encode {
            id: 1,
            encoder: Box::new(encoder),
            settings,
            packets,
            made_on: gpu,
            clock: Arc::new(OnceLock::new()),
        });
        (state, encoded, told, counters)
    }

    fn engine(name: &str) -> (Engine, Folder) {
        let folder =
            Folder(std::env::temp_dir().join(format!("streamgg-{name}-{}", std::process::id())));
        let mut engine = Engine::open(folder.0.join("collections"), |_| {}).unwrap();
        engine
            .set_canvas_size(CanvasKind::Horizontal, SIZE)
            .unwrap();
        (engine, folder)
    }

    fn blend(from: [u8; 4], to: [u8; 4], weight: f32) -> [u8; 4] {
        std::array::from_fn(|channel| {
            let mixed = f32::from(from[channel]) * (1.0 - weight) + f32::from(to[channel]) * weight;
            mixed.round() as u8
        })
    }

    fn near(pixel: [u8; 4], expected: [u8; 4]) {
        let all = pixel.iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 1);
        assert!(all, "{pixel:?} is not {expected:?}");
    }

    #[test]
    fn an_encoder_at_the_canvas_size_takes_the_programme_and_nothing_is_scaled() {
        let (mut engine, _folder) = engine("unscaled");
        let scene = engine.program_scene();
        colour_scene(&mut engine, scene, 0xFF20_80C0);
        let (mut state, _encoded, _, counters) =
            recording_as(&engine, 30, SIZE, ScaleFilter::Bilinear);
        for _ in 0..3 {
            draw(&mut state);
        }
        assert!(
            state.scaled.is_empty(),
            "a scale texture at the canvas size"
        );
        assert!(
            counters.encoded.load(Ordering::Relaxed) + counters.skipped.load(Ordering::Relaxed) > 0
        );
    }

    #[test]
    fn a_vertical_stream_takes_the_scene_on_air_at_its_own_frame_rate_and_draws_nothing_else() {
        let (mut engine, _folder) = engine("vertical-stream");
        engine.set_vertical_canvas(true);
        engine.set_canvas_size(CanvasKind::Vertical, SIZE).unwrap();
        let on_air = engine.program_scene();
        colour_scene(&mut engine, on_air, 0xFF00_00FF);
        let edited = engine.create_scene("Edited").unwrap();
        colour_scene(&mut engine, edited, 0xFFFF_0000);
        engine.set_studio_mode(true);
        engine.set_current_scene(edited).unwrap();
        let (mut state, _encoded, counters) = recording(&engine, 30);
        let settings = &mut state.encoders[0].settings;
        (settings.canvas, settings.fps) = (CanvasKind::Vertical, 15);
        for _ in 0..6 {
            state.frame(Instant::now());
            state.tick += 1;
        }
        let (_, canvas) = state.canvases[2].as_ref().expect("the vertical canvas");
        let middle = (SIZE.height / 2 * SIZE.width + SIZE.width / 2) as usize;
        near(pixels(&state.gpu, canvas)[middle], [0, 0, 255, 255]);
        assert!(state.canvases[0].is_none(), "nobody takes the programme");
        assert!(state.canvases[1].is_none(), "nor the scene being edited");
        let count = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        let taken = count(&counters.encoded) + count(&counters.skipped) + count(&counters.held);
        assert_eq!(taken, 3, "every second frame");
        assert!(state.canvases[3].is_none(), "no preview shows it");

        // The preview shows the scene being edited, and the stream still gets the one on air. A
        // layout made from the horizontal canvas is made from the same scene.
        attach(&mut state, PreviewKind::Vertical, (32, 18));
        for layout in [
            crate::VerticalLayout::Scenes,
            crate::VerticalLayout::Blurred,
        ] {
            let spec = compose::frame_spec(&engine.doc, 30, &layout, &|_| true);
            state.handle(Command::Spec(Arc::new(spec)));
            state.frame(Instant::now());
            state.tick += 1;
            for (index, colour) in [(2, [0, 0, 255, 255]), (3, [255, 0, 0, 255])] {
                let (_, canvas) = state.canvases[index].as_ref().expect("it is drawn");
                near(pixels(&state.gpu, canvas)[middle], colour);
            }
        }
        assert!(state.handle(Command::Shutdown));
    }

    #[test]
    fn an_encoder_at_a_smaller_output_size_takes_the_programme_scaled_with_its_filter() {
        let half = CanvasSize {
            width: SIZE.width / 2,
            height: SIZE.height / 2,
        };
        for filter in [
            ScaleFilter::Bilinear,
            ScaleFilter::Bicubic,
            ScaleFilter::Lanczos,
        ] {
            let (mut engine, _folder) = engine(&format!("scaled-{filter:?}"));
            let scene = engine.program_scene();
            colour_scene(&mut engine, scene, 0xFF20_80C0);
            let (mut state, _encoded, told, counters) = recording_as(&engine, 30, half, filter);
            let programme = draw(&mut state);
            let [scaled] = state.scaled.as_slice() else {
                panic!("one scaled programme, not {}", state.scaled.len());
            };
            assert_eq!((scaled.size, scaled.filter), (half, filter));
            assert!(scaled.targets[1].is_none(), "a scale is one pass");
            let target = scaled.targets[0].as_ref().expect("the scaled programme");
            let drawn = pixels(&state.gpu, target);
            // The size the encoder takes, and a flat colour the kernels keep as it is.
            assert_eq!(drawn.len(), (half.width * half.height) as usize);
            for pixel in [drawn[0], drawn[drawn.len() / 2], drawn[drawn.len() - 1]] {
                near(pixel, programme);
            }
            let taken = || {
                counters.encoded.load(Ordering::Relaxed) + counters.skipped.load(Ordering::Relaxed)
            };
            draw(&mut state);
            assert!(taken() > 0, "{filter:?}: the encoder took no frame");
            let failed = told
                .try_iter()
                .any(|event| event == Event::EncoderFailed(1));
            assert!(!failed, "{filter:?}: the encoder failed");
            // The encoder gone, its scaled programme goes with it.
            state.handle(Command::EndEncoder(1));
            state.frame(Instant::now());
            assert!(state.scaled.is_empty());
        }
    }

    /// Through the engine's scene switch, the spec and the render thread's frames, with an
    /// encoder taking every frame: the recording gets the fade's frames, blended.
    #[test]
    fn a_recording_fades_between_two_colour_scenes_frame_by_frame() {
        let (mut engine, _folder) = engine("fade");
        let red_scene = engine.program_scene();
        let blue_scene = engine.create_scene("Blue").unwrap();
        colour_scene(&mut engine, red_scene, 0xFF00_00FF);
        colour_scene(&mut engine, blue_scene, 0xFFFF_0000);

        engine.set_transition(Transition {
            kind: TransitionKind::Fade,
            duration_ms: 500,
            settings: Settings::new(),
        });
        let fps = 30;
        let spec = |engine: &Engine| {
            Arc::new(compose::frame_spec(
                &engine.doc,
                fps,
                &engine.vertical_layout,
                &|_| true,
            ))
        };

        let (mut state, encoded, counters) = recording(&engine, fps);

        let (red, blue) = ([0, 0, 255, 255], [255, 0, 0, 255]);
        for _ in 0..3 {
            near(draw(&mut state), red);
        }
        engine.set_current_scene(blue_scene).unwrap();
        state.handle(Command::Spec(spec(&engine)));
        // 500 ms at 30 frames a second: 15 frames of blend, the middle one half and half.
        let fade = Fade::new(state.tick, 500, fps).unwrap();
        assert_eq!(fade.frames, 15);
        for step in 0..15 {
            let weight = fade.weight(fade.start + step).unwrap();
            let drawn = draw(&mut state);
            near(drawn, blend(red, blue, weight));
            if step == 7 {
                near(drawn, [128, 0, 128, 255]);
            }
        }
        near(draw(&mut state), blue);
        assert!(state.fading.is_none(), "the fade is over");
        assert_eq!(state.sources.len(), 1, "the red scene's source was let go");

        // A change in the middle of a fade starts from the picture held at that moment.
        engine.set_current_scene(red_scene).unwrap();
        state.handle(Command::Spec(spec(&engine)));
        let first = Fade::new(state.tick, 500, fps).unwrap();
        for step in 0..5 {
            draw(&mut state);
            assert!(first.weight(first.start + step).is_some());
        }
        let held = draw(&mut state);
        engine.set_current_scene(blue_scene).unwrap();
        state.handle(Command::Spec(spec(&engine)));
        let second = Fade::new(state.tick, 500, fps).unwrap();
        let weight = second.weight(second.start).unwrap();
        near(draw(&mut state), blend(held, blue, weight));
        // A cut ends the fade at once.
        engine.set_transition(Transition {
            kind: TransitionKind::Cut,
            duration_ms: 0,
            settings: Settings::new(),
        });
        engine.set_current_scene(red_scene).unwrap();
        state.handle(Command::Spec(spec(&engine)));
        near(draw(&mut state), red);
        assert!(state.fading.is_none());

        // Each frame went to the encoder, which took it or had no room yet (frames here come
        // faster than real time); each one it took is in the recording.
        let taken = counters.encoded.load(Ordering::Relaxed);
        let skipped = counters.skipped.load(Ordering::Relaxed);
        assert_eq!(taken + skipped, state.tick);
        assert!(state.handle(Command::Shutdown));
        let packets = encoded
            .try_iter()
            .filter(|packet| matches!(packet, Encoded::Packet(_)))
            .count();
        assert_eq!(packets as u64, taken, "every frame taken was encoded");
        assert!(taken > 0);
    }

    /// A GIF of two pixels side by side, `frames` pictures of 50 ms: the left one white, the
    /// right one transparent.
    fn half_white_gif(name: &str, frames: usize) -> std::path::PathBuf {
        let mut gif = [
            &b"GIF89a"[..],
            &[2, 0, 1, 0, 0x80, 0, 0, 0xff, 0xff, 0xff, 0, 0, 0],
        ]
        .concat();
        for _ in 0..frames {
            // 5 hundredths of a second, colour 1 transparent.
            gif.extend_from_slice(&[0x21, 0xf9, 4, 1, 5, 0, 1, 0]);
            // Two pixels: colours 0 and 1 (LZW codes clear, 0, 1, end of 3 bits each).
            gif.extend_from_slice(&[0x2c, 0, 0, 0, 0, 2, 0, 1, 0, 0, 2, 2, 0x44, 0x0a, 0]);
        }
        gif.push(0x3b);
        let path = std::env::temp_dir().join(format!("streamgg-{}-{name}.gif", std::process::id()));
        std::fs::write(&path, gif).unwrap();
        path
    }

    /// Through the engine's scene switch and the render thread's frames: the stinger's video is
    /// drawn over the programme, which changes scene at the stinger's point, and the transition
    /// ends with the video.
    #[test]
    fn a_stinger_plays_its_video_over_the_programme_and_changes_scene_at_its_point() {
        let (mut engine, _folder) = engine("stinger");
        let red_scene = engine.program_scene();
        let blue_scene = engine.create_scene("Blue").unwrap();
        colour_scene(&mut engine, red_scene, 0xFF00_00FF);
        colour_scene(&mut engine, blue_scene, 0xFFFF_0000);
        let gif = half_white_gif("stinger", 12);
        engine.set_transition(Transition {
            kind: TransitionKind::Stinger,
            duration_ms: 300,
            settings: Settings::new(),
        });
        engine.set_stinger(gif.to_str(), 250);
        let fps = 30;
        let spec = |engine: &Engine| {
            Arc::new(compose::frame_spec(
                &engine.doc,
                fps,
                &engine.vertical_layout,
                &|_| true,
            ))
        };
        let (mut state, _encoded, _counters) = recording(&engine, fps);

        let (red, blue) = ([0, 0, 255, 255], [255, 0, 0, 255]);
        // The texture's two pixels are sampled bilinearly: nearly white.
        let white = |pixel: [u8; 4]| pixel.iter().all(|channel| *channel >= 250);
        let left = (SIZE.width / 4, SIZE.height / 2);
        let right = (SIZE.width * 3 / 4, SIZE.height / 2);
        near(draw_at(&mut state, right), red);
        engine.set_current_scene(blue_scene).unwrap();
        state.handle(Command::Spec(spec(&engine)));

        // Frames in real time: the video's clock is the wall's.
        let frame = Duration::from_nanos(1_000_000_000 / u64::from(fps));
        let mut seen = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while state.stinging.is_some() {
            assert!(Instant::now() < deadline, "the stinger never ended");
            let under = draw_at(&mut state, right);
            let over = draw_at(&mut state, left);
            if seen.last() != Some(&(under, white(over))) {
                seen.push((under, white(over)));
            }
            std::thread::sleep(frame);
        }
        // Red under the stinger, then blue under it, then blue alone.
        let covered: Vec<_> = seen.iter().filter(|(_, white)| *white).collect();
        assert!(covered.iter().any(|(under, _)| *under == red), "{seen:?}");
        assert!(covered.iter().any(|(under, _)| *under == blue), "{seen:?}");
        let first_blue = covered
            .iter()
            .position(|(under, _)| *under == blue)
            .unwrap();
        assert!(
            covered[first_blue..]
                .iter()
                .all(|(under, _)| *under == blue),
            "{seen:?}"
        );
        near(draw_at(&mut state, left), blue);
        near(draw_at(&mut state, right), blue);
        assert!(
            !state.sources.contains_key(&STINGER),
            "the video was let go"
        );

        // Without a file it fades.
        engine.set_stinger(None, 0);
        engine.set_current_scene(red_scene).unwrap();
        state.handle(Command::Spec(spec(&engine)));
        assert!(state.stinging.is_none() && state.fading.is_some());
        let _ = std::fs::remove_file(gif);
    }

    /// The seam of the device loss with the real Metal path: everything of the old device is
    /// let go of, a new one draws the same pictures, and the encoder is made again on it and
    /// goes on in the same channel, on the same clock.
    #[test]
    fn a_graphics_device_that_is_gone_is_replaced_and_the_recording_goes_on() {
        let (mut engine, folder) = engine("device-lost");
        let scene = engine.program_scene();
        let backdrop = colour_scene(&mut engine, scene, 0xFF00_00FF);
        // A filter chain, whose shaders and textures are the device's: one that leaves a
        // plain colour as it is.
        let sharpen = NewFilter {
            kind: FilterKind::Sharpen,
            name: "Sharpen".into(),
            settings: json!({ "sharpness": 0.3 }).as_object().cloned().unwrap(),
        };
        engine.add_filter(backdrop, sharpen).unwrap();
        // A capture, which holds a texture of the device: a green picture half as wide as the
        // canvas, which its item centres.
        let file = folder.0.join("green.bmp");
        bmp(&file, (SIZE.width / 2, SIZE.height), [0, 255, 0]);
        image_source(&mut engine, scene, &file);
        let (mut state, encoded, told, counters) = recording_with_events(&engine, 30);
        let (green, red) = ([0, 255, 0, 255], [0, 0, 255, 255]);
        let (middle, edge) = ((SIZE.width / 2, SIZE.height / 2), (10, 10));
        let filtered = |state: &State| {
            let chain = state.sources[&backdrop].chain.as_ref();
            chain.is_some_and(|chain| chain.targets[0].is_some())
        };
        settle(&mut state);
        for _ in 0..10 {
            near(draw_at(&mut state, middle), green);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(filtered(&state));

        let old = Arc::clone(&state.gpu);
        old.lose();
        // The frame that finds the device gone starts over and is drawn on the new one,
        // through filters made on it.
        near(draw_at(&mut state, edge), red);
        assert!(!Arc::ptr_eq(&old, &state.gpu) && !state.gpu.lost());
        assert!(state.down.is_none() && filtered(&state));
        assert_eq!(counters.resets.load(Ordering::Relaxed), 1);
        let shared = Arc::clone(&state.device.lock().unwrap());
        assert!(Arc::ptr_eq(&shared, &state.gpu), "the main thread finds it");
        drop(shared);
        assert_eq!(Arc::strong_count(&old), 1, "nothing has the old device");
        // The image is read again, into a texture of the new device.
        settle(&mut state);
        for _ in 0..10 {
            near(draw_at(&mut state, middle), green);
            near(draw_at(&mut state, edge), red);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(state.handle(Command::Shutdown));
        assert!(
            !told
                .try_iter()
                .any(|event| matches!(event, Event::EncoderFailed(_))),
            "no encoder was reported as failed"
        );

        // Two encoders sent to the one channel, each its header first and then a keyframe,
        // and the second after everything of the first, on the same clock.
        let sent: Vec<Encoded> = encoded.try_iter().collect();
        let header = |encoded: &Encoded| matches!(encoded, Encoded::Header { .. });
        let headers: Vec<usize> = (0..sent.len()).filter(|at| header(&sent[*at])).collect();
        assert_eq!(headers.len(), 2, "the encoder was made again once");
        assert_eq!(headers[0], 0);
        let packets = |sent: &[Encoded]| -> Vec<(i64, bool)> {
            let packets = sent.iter().filter_map(|encoded| match encoded {
                Encoded::Packet(packet) => Some((packet.pts_nanos, packet.keyframe)),
                _ => None,
            });
            packets.collect()
        };
        let (before, after) = sent.split_at(headers[1]);
        let (before, after) = (packets(before), packets(after));
        println!(
            "device loss: {} packets before, {} after",
            before.len(),
            after.len()
        );
        assert!(before.len() >= 3 && after.len() >= 3);
        assert!(
            before[0].1 && after[0].1,
            "each encoder starts with a keyframe"
        );
        let times: Vec<i64> = before.iter().chain(&after).map(|packet| packet.0).collect();
        assert!(times.is_sorted_by(|a, b| a < b), "one clock: {times:?}");
    }

    /// No adapter: the thread tries again after longer and longer, draws nothing, and gives the
    /// outputs up after a while; when a device can be made again it draws again.
    #[test]
    fn without_a_new_graphics_device_the_tries_back_off_and_the_outputs_end_after_a_while() {
        let (mut engine, _folder) = engine("no-device");
        let scene = engine.program_scene();
        colour_scene(&mut engine, scene, 0xFF00_00FF);
        let (mut state, encoded, told, counters) = recording_with_events(&engine, 30);
        draw(&mut state);

        let start = Instant::now();
        state.no_device_until = Some(start + Duration::from_secs(12));
        let ms = Duration::from_millis;
        // When the next try is due, counted from the loss, and the wait after it.
        let next = |state: &State| {
            let down = state.down.as_ref().expect("no device");
            (down.retry - start, down.wait)
        };
        state.gpu.lose();
        state.frame(start);
        assert_eq!(next(&state), (ms(250), ms(500)));
        assert!(state.canvases.iter().all(Option::is_none) && state.sources.is_empty());
        assert!(state.encoders[0].encoder.is_none(), "the encoder went");
        // A frame before the try is due makes none.
        state.frame(start + ms(100));
        assert_eq!(next(&state), (ms(250), ms(500)));
        for (due, then) in [(250, 750), (750, 1750), (1750, 3750), (3750, 7750)] {
            state.frame(start + ms(due));
            assert_eq!(next(&state).0, ms(then));
        }
        assert_eq!(next(&state).1, RETRY_LONGEST, "and no longer than this");
        state.frame(start + ms(7750));
        assert_eq!(next(&state), (ms(11_750), RETRY_LONGEST));
        assert_eq!(state.encoders.len(), 1, "the outputs still wait");
        assert!(
            !told
                .try_iter()
                .any(|event| matches!(event, Event::EncoderFailed(_)))
        );

        // Past the outputs' patience: the encoder is reported, and its channel closes.
        state.frame(start + ms(11_750));
        // Source sizes may come first; the failure is what matters here.
        let failed = told
            .try_iter()
            .find(|event| matches!(event, Event::EncoderFailed(_)));
        assert_eq!(failed, Some(Event::EncoderFailed(1)));
        assert!(state.encoders.is_empty());
        assert!(
            encoded.iter().count() > 0,
            "the hub is told that it is over"
        );
        assert_eq!(counters.resets.load(Ordering::Relaxed), 0);

        // An adapter is back.
        state.frame(start + ms(15_750));
        assert!(state.down.is_none() && !state.gpu.lost());
        assert_eq!(counters.resets.load(Ordering::Relaxed), 1);
    }

    /// A PNG of two by two pixels: opaque red, opaque green in the first row; opaque blue and
    /// white of which half shows through (alpha 128) in the second.
    const PNG: [u8; 76] = [
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x02, 0x08, 0x06, 0x00, 0x00, 0x00, 0x72,
        0xB6, 0x0D, 0x24, 0x00, 0x00, 0x00, 0x13, 0x49, 0x44, 0x41, 0x54, 0x78, 0xDA, 0x63, 0xF8,
        0xCF, 0xC0, 0xF0, 0x1F, 0x0C, 0x81, 0x34, 0x08, 0x34, 0x00, 0x00, 0x49, 0x49, 0x09, 0x78,
        0x9C, 0x51, 0x17, 0x92, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60,
        0x82,
    ];

    /// Through the engine's filter operations: a mask read from a file and a crop, then the
    /// filters switched off again.
    #[test]
    fn a_source_is_drawn_through_its_filters_and_lets_them_go() {
        let (mut engine, folder) = engine("filters");
        std::fs::create_dir_all(&folder.0).unwrap();
        let mask = folder.0.join("mask.png");
        std::fs::write(&mask, PNG).unwrap();
        let scene = engine.program_scene();
        let white = colour_scene(&mut engine, scene, 0xFFFF_FFFF);
        let new = |kind, settings: serde_json::Value| NewFilter {
            kind,
            name: format!("{kind:?}"),
            settings: settings.as_object().cloned().unwrap(),
        };
        let path = mask.to_str().unwrap();
        let masked = engine
            .add_filter(white, new(FilterKind::Mask, json!({ "image_path": path })))
            .unwrap();
        let (mut state, _encoded, _) = recording(&engine, 30);
        // The source is not drawn before its mask is read.
        assert_eq!(draw(&mut state), [0, 0, 0, 255]);
        assert!(state.images.reading(path));
        settle(&mut state);
        let (left, right) = (SIZE.width / 4, SIZE.width * 3 / 4);
        let (top, bottom) = (SIZE.height / 4, SIZE.height * 3 / 4);
        // The mask's alpha: opaque but for the bottom right quarter, half there.
        near(draw_at(&mut state, (left, top)), [255, 255, 255, 255]);
        near(draw_at(&mut state, (right, top)), [255, 255, 255, 255]);
        near(draw_at(&mut state, (right, bottom)), [128, 128, 128, 255]);

        // Cropped to its right half, the source is half as wide: its item's box (the whole
        // canvas, contain) centres it, from x 80 to 240, and it shows the mask's right half.
        let half = json!({ "left": SIZE.width / 2 });
        engine
            .add_filter(white, new(FilterKind::Crop, half))
            .unwrap();
        state.handle(Command::Spec(Arc::new(compose::frame_spec(
            &engine.doc,
            30,
            &engine.vertical_layout,
            &|_| true,
        ))));
        let (black, opaque) = ([0, 0, 0, 255], [255, 255, 255, 255]);
        near(draw_at(&mut state, (79, top)), black);
        near(draw_at(&mut state, (81, top)), opaque);
        near(draw_at(&mut state, (238, top)), opaque);
        near(draw_at(&mut state, (241, top)), black);
        near(draw_at(&mut state, (230, bottom)), [128, 128, 128, 255]);
        let chain = state.sources[&white].chain.as_ref().expect("a chain");
        assert!(chain.targets[0].is_some() && chain.targets[1].is_none());

        // Without its mask the source has no texture of its own: the crop alone is no pass.
        engine.set_filter_enabled(white, masked, false).unwrap();
        state.handle(Command::Spec(Arc::new(compose::frame_spec(
            &engine.doc,
            30,
            &engine.vertical_layout,
            &|_| true,
        ))));
        near(draw_at(&mut state, (230, bottom)), opaque);
        near(draw_at(&mut state, (241, top)), black);
        let chain = state.sources[&white].chain.as_ref().expect("a chain");
        assert!(chain.targets.iter().all(Option::is_none));
        // The mask's picture outlives its filter for a while: switched on again within that
        // time, it is there in the first frame.
        assert!(state.images.get(path).is_some());
        engine.set_filter_enabled(white, masked, true).unwrap();
        state.handle(Command::Spec(Arc::new(compose::frame_spec(
            &engine.doc,
            30,
            &engine.vertical_layout,
            &|_| true,
        ))));
        near(draw_at(&mut state, (230, bottom)), [128, 128, 128, 255]);
        engine.set_filter_enabled(white, masked, false).unwrap();
        state.handle(Command::Spec(Arc::new(compose::frame_spec(
            &engine.doc,
            30,
            &engine.vertical_layout,
            &|_| true,
        ))));
        // Unused for longer, it is let go.
        state.frame(Instant::now() + KEPT);
        assert!(state.images.0.is_empty());
        engine
            .remove_filter(white, engine.doc.sources[0].filters[1].id)
            .unwrap();
        state.handle(Command::Spec(Arc::new(compose::frame_spec(
            &engine.doc,
            30,
            &engine.vertical_layout,
            &|_| true,
        ))));
        near(draw_at(&mut state, (300, top)), opaque);
        assert!(
            state.sources[&white].chain.is_none(),
            "no filters, no chain"
        );
        assert!(state.handle(Command::Shutdown));
    }

    fn cut_to(engine: &mut Engine, state: &mut State, scene: SceneId) {
        engine.set_current_scene(scene).unwrap();
        let spec = compose::frame_spec(&engine.doc, 30, &engine.vertical_layout, &|_| true);
        state.handle(Command::Spec(Arc::new(spec)));
    }

    /// A cut away from an image and back: it is in the first frame, not a few frames later.
    #[test]
    fn an_image_is_kept_for_a_while_after_its_scene_left_and_shown_at_once_when_it_is_back() {
        let (mut engine, folder) = engine("kept");
        let file = folder.0.join("green.bmp");
        bmp(&file, (16, 16), [0, 255, 0]);
        let green_scene = engine.program_scene();
        let blue_scene = engine.create_scene("Blue").unwrap();
        let image = image_source(&mut engine, green_scene, &file);
        colour_scene(&mut engine, blue_scene, 0xFFFF_0000);
        engine.set_transition(Transition {
            kind: TransitionKind::Cut,
            duration_ms: 0,
            settings: Settings::new(),
        });
        let (green, blue) = ([0, 255, 0, 255], [255, 0, 0, 255]);

        let (mut state, _encoded, _) = recording(&engine, 30);
        settle(&mut state);
        near(draw(&mut state), green);
        cut_to(&mut engine, &mut state, blue_scene);
        near(draw(&mut state), blue);
        assert!(state.sources.contains_key(&image), "the image is kept");
        cut_to(&mut engine, &mut state, green_scene);
        near(draw(&mut state), green);
        assert_eq!(state.sources.len(), 1, "the colour is let go at once");

        // Not drawn for longer than it is kept: let go, and made again when it is back.
        cut_to(&mut engine, &mut state, blue_scene);
        state.frame(Instant::now() + KEPT);
        assert!(!state.sources.contains_key(&image));
        cut_to(&mut engine, &mut state, green_scene);
        settle(&mut state);
        near(draw(&mut state), green);
        assert!(state.handle(Command::Shutdown));
    }

    /// A camera set to stay active is open whatever is shown, also while nothing is drawn, and
    /// closes when that is turned off and when it is removed. No camera is opened here: the device does not exist, so the capture is one that keeps being retried.
    #[test]
    fn a_camera_that_stays_active_is_open_until_it_is_turned_off_or_removed() {
        let (mut engine, _folder) = engine("keep-active");
        let shown = engine.program_scene();
        let camera_scene = engine.create_scene("With camera").unwrap();
        colour_scene(&mut engine, shown, 0xFFFF_0000);
        let camera = |engine: &mut Engine, keep_active: bool| {
            let settings = json!({
                "device": "no such device",
                "video_device_id": "no such device",
                "keep_active": keep_active,
            });
            let source = NewSource {
                kind: SourceKind::Camera,
                name: format!("Camera, active: {keep_active}"),
                settings: settings.as_object().cloned().unwrap(),
                tipgg_widget: None,
            };
            engine.create_source(Some(camera_scene), source).unwrap()
        };
        let set = |engine: &mut Engine, state: &mut State, id: SourceId, on: bool| {
            let patch = json!({ "keep_active": on }).as_object().cloned().unwrap();
            engine.update_source_settings(id, patch).unwrap();
            follow(engine, state);
        };
        fn follow(engine: &Engine, state: &mut State) {
            let spec = compose::frame_spec(&engine.doc, 30, &engine.vertical_layout, &|_| true);
            state.handle(Command::Spec(Arc::new(spec)));
        }
        let plain = camera(&mut engine, false);
        let (mut state, _encoded, _) = recording(&engine, 30);
        let now = Instant::now();

        // Drawing, in a scene that does not show it.
        draw(&mut state);
        assert!(!state.sources.contains_key(&plain), "off is as before");
        set(&mut engine, &mut state, plain, true);
        draw(&mut state);
        assert!(state.sources.contains_key(&plain));
        set(&mut engine, &mut state, plain, false);
        draw(&mut state);
        assert!(!state.sources.contains_key(&plain));

        // Nothing is drawn, whether the previews are gone or only out of sight.
        for hidden in [false, true] {
            state.idle(hidden);
            state.tend(now, hidden);
            assert!(state.sources.is_empty(), "nothing to keep");
            set(&mut engine, &mut state, plain, true);
            state.tend(now, hidden);
            assert!(state.sources.contains_key(&plain), "started while idle");
            state.idle(hidden);
            assert!(state.sources.contains_key(&plain), "kept by going idle");
            set(&mut engine, &mut state, plain, false);
            state.tend(now, hidden);
            assert!(state.sources.is_empty(), "turned off");
        }

        // Removed, as also by another collection, which does not have it.
        let kept = camera(&mut engine, true);
        follow(&engine, &mut state);
        state.tend(now, true);
        assert!(state.sources.contains_key(&kept));
        engine.remove_source(kept).unwrap();
        follow(&engine, &mut state);
        state.tend(now, true);
        assert!(state.sources.is_empty());

        // A camera on screen when the window is hidden stays, as before; turning the setting on
        // and off again does not close it, nor start it again while it is drawn.
        engine.set_current_scene(camera_scene).unwrap();
        follow(&engine, &mut state);
        draw(&mut state);
        let capture = |state: &State| state.sources[&plain].spec.clone();
        let before = capture(&state);
        set(&mut engine, &mut state, plain, true);
        state.idle(true);
        state.tend(now, true);
        set(&mut engine, &mut state, plain, false);
        state.tend(now, true);
        assert_eq!(capture(&state), before);
        assert!(state.handle(Command::Shutdown));
    }

    /// An image larger than its texture is filtered at the size of the texture.
    #[test]
    fn the_filters_of_a_large_image_are_drawn_at_the_size_of_its_texture() {
        let (mut engine, folder) = engine("large-filtered");
        let file = folder.0.join("wide.bmp");
        bmp(&file, (8192, 256), [255, 255, 255]);
        let scene = engine.program_scene();
        let image = image_source(&mut engine, scene, &file);
        let sharpen = NewFilter {
            kind: FilterKind::Sharpen,
            name: "Sharpen".into(),
            settings: json!({ "sharpness": 0.5 }).as_object().cloned().unwrap(),
        };
        engine.add_filter(image, sharpen).unwrap();
        let (mut state, _encoded, _) = recording(&engine, 30);
        settle(&mut state);
        near(draw(&mut state), [255, 255, 255, 255]);
        let source = &state.sources[&image];
        let Live::Capture(capture) = &source.live else {
            panic!("the image is not shown");
        };
        let frame = capture.frame().expect("its picture");
        assert_eq!(frame.size(), (8192, 256));
        assert_eq!(frame.texture_size(), (4096, 128));
        let chain = source.chain.as_ref().expect("a chain");
        let target = chain.targets[0].as_ref().expect("a filtered picture");
        assert_eq!(pixels(&state.gpu, target).len(), 4096 * 128);
        assert!(state.handle(Command::Shutdown));
    }

    /// The first item of `scene`.
    fn first_item(engine: &Engine, scene: SceneId) -> crate::ItemId {
        let scenes = engine.snapshot().scenes;
        scenes.iter().find(|each| each.id == scene).unwrap().items[0].id
    }

    #[test]
    fn an_items_rounded_corners_and_border_are_drawn_on_the_programme() {
        let (mut engine, _folder) = engine("shape");
        let scene = engine.program_scene();
        colour_scene(&mut engine, scene, 0xFF00_00FF);
        let shape = crate::Shape {
            corner_radius: 40.0,
            border_width: 8.0,
            border_color: 0xFF00_FF00,
            ..crate::Shape::default()
        };
        engine
            .set_item_shape(scene, first_item(&engine, scene), shape)
            .unwrap();
        let (mut state, _encoded, _counters) = recording(&engine, 30);
        let (black, red, green) = ([0, 0, 0, 255], [0, 0, 255, 255], [0, 255, 0, 255]);
        // Outside the rounded corner the canvas shows through.
        near(draw_at(&mut state, (1, 1)), black);
        near(draw_at(&mut state, (318, 178)), black);
        near(draw(&mut state), red);
        near(draw_at(&mut state, (2, 90)), green);
        near(draw_at(&mut state, (160, 177)), green);
        assert!(state.handle(Command::Shutdown));
    }

    #[test]
    fn a_vertical_flip_and_a_crop_are_drawn_on_the_programme() {
        let (mut engine, folder) = engine("flip-crop");
        std::fs::create_dir_all(&folder.0).unwrap();
        let file = folder.0.join("quarters.png");
        std::fs::write(&file, PNG).unwrap();
        let scene = engine.program_scene();
        image_source(&mut engine, scene, &file);
        let item = first_item(&engine, scene);
        let (mut state, _encoded, _) = recording(&engine, 30);
        let update = |engine: &Engine, state: &mut State| {
            let spec = compose::frame_spec(&engine.doc, 30, &engine.vertical_layout, &|_| true);
            state.handle(Command::Spec(Arc::new(spec)));
        };
        settle(&mut state);
        // Two by two pixels, 180 × 180 in the middle: x 70 to 250. Far from the inner edges,
        // where they blend.
        let (left, right, top, bottom) = (75, 245, 5, 175);
        let (red, green, blue) = ([0, 0, 255, 255], [0, 255, 0, 255], [255, 0, 0, 255]);
        near(draw_at(&mut state, (left, top)), red);
        near(draw_at(&mut state, (right, top)), green);
        near(draw_at(&mut state, (left, bottom)), blue);

        let mut transform = engine.snapshot().scenes[0].items[0].horizontal.transform;
        transform.flip_vertical = true;
        engine
            .set_item_transform(scene, item, CanvasKind::Horizontal, transform)
            .unwrap();
        update(&engine, &mut state);
        near(draw_at(&mut state, (left, top)), blue);
        near(draw_at(&mut state, (left, bottom)), red);
        near(draw_at(&mut state, (right, bottom)), green);

        // The source's bottom row is cut: the top half on the canvas now, and the row that is
        // left stays in the bottom half. The app hears the size from the render thread.
        let source = engine.doc.sources[0].id;
        engine.source_sizes.insert(source, (2, 2));
        let crop = crate::Crop {
            bottom: 1,
            ..Default::default()
        };
        engine.set_item_crop(scene, item, crop).unwrap();
        update(&engine, &mut state);
        let black = [0, 0, 0, 255];
        near(draw_at(&mut state, (left, top)), black);
        near(draw_at(&mut state, (left, 85)), black);
        near(draw_at(&mut state, (left, bottom)), red);
        near(draw_at(&mut state, (right, bottom)), green);
        assert!(state.handle(Command::Shutdown));
    }

    /// A preview of `kind` in `state`, `size` pixels, on a layer no view shows.
    fn attach(state: &mut State, kind: PreviewKind, size: (u32, u32)) {
        let gpu = Arc::clone(&state.gpu);
        let (replaced, _old) = mpsc::channel();
        state.handle(Command::Attach {
            kind,
            preview: Preview::on_layer(&gpu, size),
            made_on: gpu,
            replaced,
        });
    }

    fn detach(state: &mut State, kind: PreviewKind) {
        let (done, preview) = mpsc::channel();
        state.handle(Command::Detach(kind, done));
        assert!(preview.recv().unwrap().is_some(), "it was attached");
    }

    #[test]
    fn cropping_shows_all_of_the_source_on_the_preview_and_never_on_an_output() {
        let (mut engine, folder) = engine("uncropped");
        std::fs::create_dir_all(&folder.0).unwrap();
        let file = folder.0.join("quarters.png");
        std::fs::write(&file, PNG).unwrap();
        engine.set_vertical_canvas(true);
        let tall = CanvasSize {
            width: 90,
            height: 160,
        };
        engine.set_canvas_size(CanvasKind::Vertical, tall).unwrap();
        let scene = engine.program_scene();
        let source = image_source(&mut engine, scene, &file);
        let item = first_item(&engine, scene);
        engine.source_sizes.insert(source, (2, 2));
        // The bottom row is cut; corners do not hide any of it while it is cropped.
        let crop = crate::Crop {
            bottom: 1,
            ..Default::default()
        };
        engine.set_item_crop(scene, item, crop).unwrap();
        let circle = crate::Shape {
            circle: true,
            ..Default::default()
        };
        engine.set_item_shape(scene, item, circle).unwrap();

        let (mut state, _encoded, _) = recording(&engine, 30);
        attach(&mut state, PreviewKind::Horizontal, (32, 18));
        attach(&mut state, PreviewKind::Vertical, (18, 32));
        let update = |engine: &Engine, state: &mut State| {
            state.handle(Command::Spec(Arc::new(super::super::spec(engine, 30))));
            settle(state);
        };
        let at = |state: &State, canvas: &Option<(CanvasSize, Canvas)>, x: u32, y: u32| {
            let (size, canvas) = canvas.as_ref().expect("it is drawn");
            pixels(&state.gpu, canvas)[(y * size.width + x) as usize]
        };
        let (black, red, blue) = ([0, 0, 0, 255], [0, 0, 255, 255], [255, 0, 0, 255]);
        update(&engine, &mut state);
        assert!(state.uncropped.is_none(), "drawn only while cropping");
        let programme = pixels(&state.gpu, &state.canvases[0].as_ref().unwrap().1);
        let vertical = pixels(&state.gpu, &state.canvases[2].as_ref().unwrap().1);

        // 180 × 180 in the middle: x 70 to 250.
        engine.show_uncropped(Some((scene, item, CanvasKind::Horizontal)));
        update(&engine, &mut state);
        near(at(&state, &state.uncropped, 72, 2), red);
        near(at(&state, &state.uncropped, 72, 177), blue);
        near(at(&state, &state.canvases[0], 72, 177), black);
        // The outputs, the screenshots and the other canvas get what they got before.
        let same = |state: &State| {
            assert!(programme == pixels(&state.gpu, &state.canvases[0].as_ref().unwrap().1));
            assert!(vertical == pixels(&state.gpu, &state.canvases[2].as_ref().unwrap().1));
        };
        same(&state);

        // On the vertical canvas, where the source's bottom row is there.
        let place = engine.source_place(scene, item, CanvasKind::Vertical);
        let place = place.expect("its size is known");
        let below = place.origin.1 + 1.9 * place.down.1;
        engine.show_uncropped(Some((scene, item, CanvasKind::Vertical)));
        update(&engine, &mut state);
        assert_eq!(state.uncropped.as_ref().unwrap().0, tall);
        let left = place.origin.0 + 0.1 * place.across.0;
        near(
            at(&state, &state.uncropped, left as u32, below as u32),
            blue,
        );
        same(&state);

        // A scene that is not the one being edited shows nothing of it, nor does the end of it.
        let other = engine.create_scene("Other").unwrap();
        engine.show_uncropped(Some((other, item, CanvasKind::Horizontal)));
        update(&engine, &mut state);
        assert!(state.uncropped.is_none());
        engine.show_uncropped(None);
        update(&engine, &mut state);
        assert!(state.uncropped.is_none());
        same(&state);
        assert!(state.handle(Command::Shutdown));
    }

    #[test]
    fn a_preview_of_one_source_runs_it_filtered_while_attached_and_lets_it_go() {
        let (mut engine, _folder) = engine("alone");
        let on_air = engine.program_scene();
        let other = engine.create_scene("Other").unwrap();
        let red = colour_scene(&mut engine, on_air, 0xFF00_00FF);
        let blue = colour_scene(&mut engine, other, 0xFFFF_0000);
        // Its left half is cut: 160 × 180 is left.
        let half = NewFilter {
            kind: FilterKind::Crop,
            name: "Half".into(),
            settings: json!({ "left": 160 }).as_object().cloned().unwrap(),
        };
        engine.add_filter(blue, half).unwrap();
        // As `media::spec` makes it, with and without the previewed source.
        let spec = |engine: &Engine, alone: Option<SourceId>| {
            let doc = &engine.doc;
            let mut spec = compose::frame_spec(doc, 30, &engine.vertical_layout, &|_| true);
            let alone = doc.sources.iter().filter(|source| Some(source.id) == alone);
            alone.for_each(|source| spec.add(source));
            Arc::new(spec)
        };

        let gpu = Arc::new(Gpu::new().expect("a Metal device"));
        let device = Arc::new(Mutex::new(Arc::clone(&gpu)));
        let (events, told) = mpsc::channel();
        let counters = Arc::new(Counters::default());
        let first = compose::frame_spec(&engine.doc, 30, &engine.vertical_layout, &|_| true);
        let mut state = State::new(device, first, events, Arc::clone(&counters));
        assert!(!state.active());

        let kind = PreviewKind::Source(blue);
        attach(&mut state, kind, (90, 90));
        state.handle(Command::Spec(spec(&engine, Some(blue))));
        assert!(state.active());
        state.frame(Instant::now());
        // Only that source runs, and no scene is drawn for it.
        assert_eq!(state.sources.keys().collect::<Vec<_>>(), [&blue]);
        assert!(state.canvases.iter().all(Option::is_none));
        assert!(
            told.try_iter()
                .any(|event| event == Event::SourceSize(blue, (320, 180), None))
        );
        let pixel = |state: &State, (x, y): (u32, u32)| {
            let (size, canvas) = state.alone[&blue].as_ref().expect("it is drawn");
            pixels(&state.gpu, canvas)[(y * size.width + x) as usize]
        };
        let (black, shown) = ([0, 0, 0, 255], [255, 0, 0, 255]);
        // 80 × 90 in the middle of the view.
        near(pixel(&state, (45, 2)), shown);
        near(pixel(&state, (7, 45)), shown);
        near(pixel(&state, (2, 45)), black);
        near(pixel(&state, (87, 45)), black);
        assert_eq!(counters.presented[3].load(Ordering::Relaxed), 1);

        // With the shape of the item the user sets: a radius of half its width at one corner.
        let mut shaped = compose::FrameSpec::clone(&spec(&engine, Some(blue)));
        let round = crate::Shape {
            corners: Some([0.5, 0.0, 0.0, 0.0]),
            ..crate::Shape::default()
        };
        shaped.shaped = Some((blue, round));
        state.handle(Command::Spec(Arc::new(shaped)));
        state.frame(Instant::now());
        near(pixel(&state, (7, 2)), black);
        near(pixel(&state, (82, 2)), shown);
        state.handle(Command::Spec(spec(&engine, Some(blue))));

        // The view's new size is the picture's.
        state.handle(Command::Resize(kind, (200, 90)));
        state.frame(Instant::now());
        near(pixel(&state, (100, 45)), shown);
        near(pixel(&state, (50, 45)), black);

        // Beside a preview of the programme both run, and with it alone the source is let go.
        attach(&mut state, PreviewKind::Program, (32, 18));
        state.frame(Instant::now());
        assert_eq!(state.sources.len(), 2);
        detach(&mut state, kind);
        state.handle(Command::Spec(spec(&engine, None)));
        state.frame(Instant::now());
        assert_eq!(state.sources.keys().collect::<Vec<_>>(), [&red]);
        assert!(state.alone.is_empty());

        // One that is removed meanwhile lets go at once and leaves black.
        attach(&mut state, kind, (90, 90));
        state.handle(Command::Spec(spec(&engine, Some(blue))));
        state.frame(Instant::now());
        assert!(state.sources.contains_key(&blue));
        engine.remove_source(blue).unwrap();
        state.handle(Command::Spec(spec(&engine, Some(blue))));
        state.frame(Instant::now());
        assert!(!state.sources.contains_key(&blue));
        near(pixel(&state, (45, 45)), black);
        detach(&mut state, kind);

        // The last preview goes: nothing is drawn and nothing is held.
        detach(&mut state, PreviewKind::Program);
        assert!(!state.active() && state.sources.is_empty());
        assert!(state.handle(Command::Shutdown));
    }

    /// Cameras keep running while the previews are only out of sight, but not one whose own
    /// preview was closed meanwhile. The camera here is made up: nothing opens a real one.
    #[test]
    fn a_camera_previewed_by_itself_is_let_go_while_the_window_is_out_of_sight() {
        let (mut engine, _folder) = engine("hidden-camera");
        let on_air = engine.program_scene();
        colour_scene(&mut engine, on_air, 0xFF00_00FF);
        let gpu = Arc::new(Gpu::new().expect("a Metal device"));
        let device = Arc::new(Mutex::new(gpu));
        let spec = compose::frame_spec(&engine.doc, 30, &engine.vertical_layout, &|_| true);
        let (events, _told) = mpsc::channel();
        let mut state = State::new(device, spec.clone(), events, Arc::default());
        let id = SourceId(77);
        let camera = |state: &mut State| {
            let camera = LiveSource {
                spec: SourceSpec {
                    id,
                    kind: SourceKind::Camera,
                    obs_id: "camera".into(),
                    settings: Settings::new(),
                },
                live: Live::Waiting(Instant::now()),
                chain: None,
                drawn: Instant::now(),
                on_air: false,
                keep_active: false,
                reported: None,
            };
            state.sources.insert(id, camera);
        };
        attach(&mut state, PreviewKind::Program, (32, 18));
        attach(&mut state, PreviewKind::Source(id), (32, 18));
        state.handle(Command::Pause(true));
        camera(&mut state);
        state.idle(true);
        assert!(state.sources.contains_key(&id), "kept while out of sight");
        detach(&mut state, PreviewKind::Source(id));
        state.handle(Command::Spec(Arc::new(spec)));
        assert!(state.sources.is_empty());

        // The last preview goes while it is out of sight.
        camera(&mut state);
        detach(&mut state, PreviewKind::Program);
        assert!(state.sources.is_empty());
        assert!(state.handle(Command::Shutdown));
    }

    #[test]
    fn the_blurred_vertical_layout_fits_the_programme_to_the_width_over_a_blurred_copy() {
        let (mut engine, _folder) = engine("blurred");
        let scene = engine.program_scene();
        colour_scene(&mut engine, scene, 0xFF00_00FF);
        engine.set_vertical_canvas(true);
        let vertical = CanvasSize {
            width: 90,
            height: 160,
        };
        engine
            .set_canvas_size(CanvasKind::Vertical, vertical)
            .unwrap();
        engine.set_vertical_layout(crate::VerticalLayout::Blurred);
        let (mut state, _encoded, _counters) = recording(&engine, 30);
        draw(&mut state);
        let spec = Arc::clone(&state.spec);
        let picture = spec.vertical.as_ref().expect("the vertical canvas");
        assert!(picture.blurred && needs_effects(&spec));
        let horizontal = state.canvases[0].as_ref().expect("the programme is drawn");
        // What the frame draws for the vertical canvas, into a canvas of its own.
        let canvas = state.gpu.canvas(vertical).unwrap();
        let fitted = quads(&state.sources, picture, Some(horizontal));
        let mut targets = [None, None];
        let behind = backdrop(&state.gpu, &mut targets, horizontal, vertical).expect("blurred");
        let at = |quads: &[Quad<'_>], (x, y): (u32, u32)| {
            state.gpu.compose(&canvas, quads);
            pixels(&state.gpu, &canvas)[(y * vertical.width + x) as usize]
        };
        let (black, red) = ([0, 0, 0, 255], [0, 0, 255, 255]);
        // The programme alone: 90 × 50.6 across the middle, black above and below.
        near(at(&fitted, (45, 80)), red);
        near(at(&fitted, (45, 10)), black);
        near(at(&fitted, (45, 150)), black);
        // Over its blurred copy, which fills the rest; a picture of one colour blurs to itself.
        let all: Vec<Quad<'_>> = std::iter::once(behind).chain(fitted).collect();
        near(at(&all, (45, 10)), red);
        near(at(&all, (45, 150)), red);
        assert!(targets.iter().all(Option::is_some), "blurred at an eighth");
        let small = pixels(&state.gpu, targets[0].as_ref().unwrap());
        assert_eq!(small.len(), 40 * 23);
        assert!(state.handle(Command::Shutdown));
    }

    #[test]
    fn a_screenshot_reads_the_programme_back_and_its_png_shows_it() {
        let (mut engine, folder) = engine("screenshot");
        let scene = engine.program_scene();
        colour_scene(&mut engine, scene, 0xFFFF_8000);
        let (mut state, _encoded, _counters) = recording(&engine, 30);
        let blue = draw(&mut state);
        let (reply, shots) = mpsc::channel();
        state.handle(Command::Screenshot(reply));
        let shots = shots.recv().unwrap();
        assert_eq!(shots.len(), 1, "no vertical canvas, one picture");
        let shot = &shots[0];
        assert_eq!((shot.size, shot.vertical), (SIZE, false));
        near(shot.bgra[..4].try_into().unwrap(), blue);

        let file = folder.0.join("shot.png");
        let png = super::super::screenshot::png(shot.size.width, shot.size.height, &shot.bgra);
        std::fs::write(&file, png).unwrap();
        let frame = platform::load_image(&state.gpu, &file).expect("the system reads the PNG");
        assert_eq!(frame.size(), (SIZE.width, SIZE.height));
        let canvas = state.gpu.canvas(SIZE).unwrap();
        let (width, height) = (SIZE.width as f32, SIZE.height as f32);
        let quad = Quad {
            fill: Fill::Texture(&frame),
            corners: [[0.0, 0.0], [width, 0.0], [width, height], [0.0, height]],
            uv: [0.0, 0.0, 1.0, 1.0],
            opacity: 1.0,
            shape: crate::Shape::default(),
        };
        state.gpu.compose(&canvas, std::slice::from_ref(&quad));
        near(pixels(&state.gpu, &canvas)[0], blue);
        assert!(state.handle(Command::Shutdown));
    }
}
