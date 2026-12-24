//! The hardware encoder of the graphics adapter for H.264, HEVC or AV1, as a Media Foundation
//! transform: one code path for the three, which differ in the subtype asked for.
//!
//! The canvas becomes NV12 on the GPU in a texture from a pool, and the encoder reads that
//! texture: no frame touches system memory. A hardware transform is asynchronous: it says with
//! events when it takes a frame and when it has a packet. Its events are read on a thread of
//! their own, which also takes the packets out. The render thread converts a frame and leaves
//! it for the transform; whichever thread sees that the transform wants it hands it in. A frame
//! never waits for the encoder on the render thread.

use std::collections::VecDeque;
use std::sync::atomic::AtomicU64;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D11::{D3D11_BIND_RENDER_TARGET, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAttributes, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaEventGenerator,
    IMFSample, IMFTransform, IMFVideoSampleAllocatorEx, MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS,
    MEError, METransformDrainComplete, METransformHaveOutput, METransformNeedInput,
    MF_E_NOTACCEPTING, MF_E_SAMPLEALLOCATOR_EMPTY, MF_SA_D3D11_BINDFLAGS,
    MF_TRANSFORM_ASYNC_UNLOCK, MFCreateAttributes, MFCreateDXGIDeviceManager,
    MFCreateVideoSampleAllocatorEx, MFMediaType_Video, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_ADAPTER_LUID, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_REGISTER_TYPE_INFO, MFT_TRANSFORM_CLSID_Attribute, MFTEnum2,
    MFVideoFormat_NV12,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::Interface;

use super::MediaFoundation;
use super::convert::{Converter, Space};
use super::encoder::{
    PATIENCE, Packets, Plan, change_bitrate, codec_name, configure, exact_pts, failed,
    force_keyframe, set_types, streams, subtype,
};
use super::gpu::{Canvas, Gpu};
use crate::media::{Encoded, MediaError, VideoSettings};
use crate::{Encoder, EncoderPreset, VideoCodec};

/// The NV12 textures that may be out at once, waiting for the encoder or inside it. Without
/// frame reordering it keeps one or two; the rest is slack for a moment in which it is busy,
/// and when all are out the next frame is skipped.
const POOL: u32 = 8;

/// The hardware encoders of `codec` of the adapter `gpu` draws on, best first.
fn encoders(gpu: &Gpu, codec: VideoCodec) -> Vec<IMFActivate> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype(codec),
    };
    let mut found = std::ptr::null_mut();
    let mut count = 0;
    // SAFETY: the adapter's id is read as the bytes of a plain structure. `MFTEnum2` fills
    // `found` with `count` owned references in memory the caller frees; each reference is
    // moved out exactly once before the array is freed.
    unsafe {
        let mut attributes: Option<IMFAttributes> = None;
        if MFCreateAttributes(&mut attributes, 1).is_err() {
            return Vec::new();
        }
        let Some(attributes) = attributes else {
            return Vec::new();
        };
        let adapter = std::slice::from_raw_parts((&raw const gpu.adapter).cast::<u8>(), 8);
        // An encoder of another adapter (a laptop's second GPU) cannot read our textures.
        if attributes.SetBlob(&MFT_ENUM_ADAPTER_LUID, adapter).is_err() {
            return Vec::new();
        }
        let listed = MFTEnum2(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &attributes,
            &mut found,
            &mut count,
        );
        if listed.is_err() || found.is_null() {
            return Vec::new();
        }
        let encoders = (0..count as usize)
            .filter_map(|index| found.add(index).read())
            .collect();
        CoTaskMemFree(Some(found.cast()));
        encoders
    }
}

/// The display name of an encoder of `codec`: "NVIDIA H.264 Encoder MFT".
fn friendly_name(activate: &IMFActivate, codec: VideoCodec) -> String {
    let mut name = [0_u16; 128];
    let mut length = 0;
    // SAFETY: the buffer and the length are locals; the name is cut to the buffer's size.
    let named =
        unsafe { activate.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut name, Some(&mut length)) };
    match named {
        Ok(()) => String::from_utf16_lossy(&name[..(length as usize).min(name.len())]),
        Err(_) => format!("Hardware {} encoder", codec_name(codec)),
    }
}

/// The hardware encoders of `codec` as the engine lists them. Media Foundation has to be
/// started.
pub(super) fn listed(gpu: &Gpu, codec: VideoCodec) -> Vec<Encoder> {
    let encoder = |activate: IMFActivate| {
        // SAFETY: reads an attribute of a live object.
        let class = unsafe { activate.GetGUID(&MFT_TRANSFORM_CLSID_Attribute) };
        Encoder {
            id: format!("mft:{:?}", class.unwrap_or_default()),
            name: friendly_name(&activate, codec),
            hardware: true,
        }
    };
    encoders(gpu, codec).into_iter().map(encoder).collect()
}

/// What the render thread and the encoder's thread share.
struct Shared {
    transform: IMFTransform,
    /// Its input stream.
    stream: u32,
    feed: Mutex<Feed>,
}

/// The frames on their way into the transform.
#[derive(Default)]
struct Feed {
    /// Frames the transform asked for and has not been given.
    wanted: u32,
    /// Converted frames the transform has not asked for yet, oldest first, each with the
    /// timestamp `encode` got. The slack for a moment in which the encoder is busy; the pool of
    /// textures bounds it.
    waiting: VecDeque<(IMFSample, i64)>,
    /// The timestamps of the frames inside the encoder, oldest first, exactly as `encode` got
    /// them.
    inside: VecDeque<i64>,
    /// Why the encoder's thread gave up. Nothing is encoded any more once this is set.
    failure: Option<String>,
    /// The encoder is being dropped: its thread ending is no failure to report.
    closing: bool,
}

// SAFETY: transforms and samples of Media Foundation are free-threaded, and an asynchronous
// transform is made to be called from several threads at once; `feed` is behind its lock.
unsafe impl Send for Shared {}
// SAFETY: as above.
unsafe impl Sync for Shared {}

impl Shared {
    fn feed(&self) -> MutexGuard<'_, Feed> {
        self.feed.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Hands the transform the frames it asked for, oldest first. Either thread calls it, when
    /// a frame starts waiting and when a frame is asked for; `feed`'s lock keeps the order.
    fn supply(&self, feed: &mut Feed) -> windows::core::Result<()> {
        while feed.wanted > 0
            && let Some((sample, pts_nanos)) = feed.waiting.pop_front()
        {
            // Before the frame goes in: its packet can be out before `ProcessInput` returns.
            feed.inside.push_back(pts_nanos);
            // SAFETY: a sample of the type the running transform was set up for.
            let taken = unsafe { self.transform.ProcessInput(self.stream, &sample, 0) };
            match taken {
                Ok(()) => feed.wanted -= 1,
                Err(error) => {
                    feed.inside.pop_back();
                    if error.code() != MF_E_NOTACCEPTING {
                        return Err(error);
                    }
                    // Offered again with the next frame that is queued or asked for.
                    feed.waiting.push_front((sample, pts_nanos));
                    break;
                }
            }
        }
        Ok(())
    }
}

/// The encoder's side of the transform, on its own thread.
struct Output {
    events: IMFMediaEventGenerator,
    packets: Packets,
    shared: Arc<Shared>,
    /// Dropped when the thread ends: tells `finish` that every packet was sent.
    _done: Sender<()>,
    _media_foundation: MediaFoundation,
}

// SAFETY: Media Foundation objects are free-threaded; see `Shared`.
unsafe impl Send for Output {}

impl Output {
    /// Serves the transform until it has drained. When it ends in any other way the encoder
    /// has failed: `encode` and `finish` say so from then on.
    fn run(mut self) {
        let Err(reason) = self.serve() else {
            return;
        };
        let mut feed = self.shared.feed();
        if !feed.closing {
            log::error!("the video encoder stopped: {reason}");
        }
        // What waited goes back to the pool: nothing takes it any more.
        feed.waiting.clear();
        feed.failure = Some(reason);
    }

    /// Reads the transform's events: hands in a frame when one is asked for, takes a packet
    /// out when one is announced. `Ok` when the transform has drained; the reason when it
    /// reports an error, or when a call into it fails.
    fn serve(&mut self) -> Result<(), String> {
        let failed =
            |call: &'static str| move |error: windows::core::Error| format!("{call}: {error}");
        let shared = Arc::clone(&self.shared);
        loop {
            // SAFETY: waits for the next event of a live transform (shutting it down ends the
            // wait with an error), then reads the event just received.
            let (kind, status) = unsafe {
                let event = self
                    .events
                    .GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))
                    .map_err(failed("GetEvent"))?;
                let kind = event.GetType().map_err(failed("GetType"))? as i32;
                (kind, event.GetStatus().map_err(failed("GetStatus"))?)
            };
            // An event that carries a failure, `MEError` above all: the encoder lost its
            // device, its session or its mind, and no later event will come.
            if kind == MEError.0 || status.is_err() {
                return Err(format!("event {kind}: {}", status.message()));
            }
            if kind == METransformNeedInput.0 {
                let mut feed = shared.feed();
                feed.wanted += 1;
                shared.supply(&mut feed).map_err(failed("ProcessInput"))?;
            } else if kind == METransformHaveOutput.0 {
                // A packet that is lost breaks every picture up to the next keyframe.
                let mut exact = |time| exact_pts(&mut shared.feed().inside, time);
                self.packets
                    .take(&mut exact)
                    .map_err(failed("ProcessOutput"))?;
            } else if kind == METransformDrainComplete.0 {
                return Ok(());
            }
        }
    }
}

/// A running hardware encoder. `Send`.
pub(crate) struct Hardware {
    name: String,
    /// Constant bitrate, which a new bitrate keeps.
    constant: bool,
    activate: IMFActivate,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    /// Disconnects when the encoder's thread has ended.
    done: Receiver<()>,
    /// The pool of NV12 textures, as samples: one comes back when the encoder lets go of it.
    allocator: IMFVideoSampleAllocatorEx,
    /// The canvas to NV12 (BT.709, limited range); scales when the canvas is resized.
    converter: Converter,
    /// The canvas the converter has a view of, by address.
    canvas: usize,
    /// The length of a frame in 100 ns.
    duration: i64,
    /// Since when every frame was skipped because the pool was empty.
    starved: Option<Instant>,
    // Last: Media Foundation ends after everything above is released.
    _media_foundation: MediaFoundation,
}

// SAFETY: Direct3D 11 and Media Foundation objects are free-threaded, the device context is
// protected, and the encoder is used by one thread at a time (it is moved, never shared).
unsafe impl Send for Hardware {}

impl Hardware {
    /// Starts the adapter's encoder of the settings' codec. The system's order is its
    /// preference; the first that starts is the one.
    pub(super) fn new(
        gpu: &Gpu,
        settings: &VideoSettings,
        packets: Sender<Encoded>,
        spent: Arc<AtomicU64>,
    ) -> Result<Self, MediaError> {
        let _media_foundation = MediaFoundation::start()?;
        let codec = settings.codec;
        let none = format!("this graphics adapter has no {} encoder", codec_name(codec));
        let mut failure = MediaError::Encoder(none);
        for activate in encoders(gpu, codec) {
            let name = friendly_name(&activate, codec);
            match Self::open(gpu, settings, activate, packets.clone(), Arc::clone(&spent)) {
                Ok(mut encoder) => {
                    encoder.name = name;
                    return Ok(encoder);
                }
                Err(error) => {
                    log::error!("{name} did not start: {error}");
                    failure = error;
                }
            }
        }
        Err(failure)
    }

    fn open(
        gpu: &Gpu,
        settings: &VideoSettings,
        activate: IMFActivate,
        packets: Sender<Encoded>,
        spent: Arc<AtomicU64>,
    ) -> Result<Self, MediaError> {
        let media_foundation = MediaFoundation::start()?;
        let plan = Plan::of(settings);
        let missing = |what: &'static str| MediaError::Encoder(format!("no {what}"));
        // SAFETY: Media Foundation is started and stays so (`media_foundation`). Every pointer
        // handed over is a live local or interface, and every out value is checked.
        unsafe {
            let transform: IMFTransform = activate
                .ActivateObject()
                .map_err(failed("ActivateObject"))?;
            // Shuts the transform down again if anything below fails.
            let started = Activated(&activate);
            let attributes = transform.GetAttributes().map_err(failed("GetAttributes"))?;
            attributes
                .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                .map_err(failed("MF_TRANSFORM_ASYNC_UNLOCK"))?;

            // The encoder reads our textures: it gets our device.
            let mut token = 0;
            let mut manager: Option<IMFDXGIDeviceManager> = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)
                .map_err(failed("MFCreateDXGIDeviceManager"))?;
            let manager = manager.ok_or_else(|| missing("device manager"))?;
            manager
                .ResetDevice(&gpu.device, token)
                .map_err(failed("ResetDevice"))?;
            transform
                .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                .map_err(failed("MFT_MESSAGE_SET_D3D_MANAGER"))?;

            let (input_stream, output_stream) = streams(&transform);
            // 0 is the fastest, 100 the slowest. Measured on NVIDIA's encoder (RTX 5060 Ti, 1080p60
            // CBR 6000): 50 costs about what NVENC preset P5 does in OBS (19% of NVENC), 33 about
            // 13%, 0 about 11%. 67 and above cost 30% (picture quality not compared).
            let quality = match settings.preset {
                EncoderPreset::Quality => 50,
                EncoderPreset::Balanced => 33,
                EncoderPreset::Performance => 0,
            };
            configure(&transform, settings, &plan, quality);
            let input = set_types(
                &transform,
                (input_stream, output_stream),
                &plan,
                settings.codec,
            )?;

            // The pool the frames are converted into. It makes a texture when one is first
            // needed and takes it back when the encoder releases its sample.
            let mut allocator: Option<IMFVideoSampleAllocatorEx> = None;
            MFCreateVideoSampleAllocatorEx(
                &IMFVideoSampleAllocatorEx::IID,
                (&raw mut allocator).cast(),
            )
            .map_err(failed("MFCreateVideoSampleAllocatorEx"))?;
            let allocator = allocator.ok_or_else(|| missing("sample allocator"))?;
            let mut textures: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut textures, 1).map_err(failed("MFCreateAttributes"))?;
            let textures = textures.ok_or_else(|| missing("attributes"))?;
            // The video processor writes into them.
            textures
                .SetUINT32(&MF_SA_D3D11_BINDFLAGS, D3D11_BIND_RENDER_TARGET.0 as u32)
                .map_err(failed("MF_SA_D3D11_BINDFLAGS"))?;
            allocator
                .SetDirectXManager(&manager)
                .map_err(failed("SetDirectXManager"))?;
            allocator
                .InitializeSampleAllocatorEx(1, POOL, &textures, &input)
                .map_err(failed("InitializeSampleAllocatorEx"))?;

            let converter = Converter::new(
                &gpu.device,
                &gpu.context,
                (plan.size, Space::RGB),
                (plan.size, Space::BT709),
                plan.fps,
            )
            .map_err(failed("the conversion to NV12"))?;

            let events: IMFMediaEventGenerator =
                transform.cast().map_err(failed("IMFMediaEventGenerator"))?;
            let shared = Arc::new(Shared {
                transform: transform.clone(),
                stream: input_stream,
                feed: Mutex::default(),
            });
            let (finished, done) = mpsc::channel();
            let output = Output {
                events,
                packets: Packets::new(transform, output_stream, packets, settings.codec, spent),
                shared: Arc::clone(&shared),
                _done: finished,
                _media_foundation: MediaFoundation::start()?,
            };
            let thread = std::thread::Builder::new()
                .name("video-encoder".into())
                .spawn(move || output.run())
                .map_err(|error| MediaError::Encoder(format!("the encoder's thread: {error}")))?;
            let encoder = Self {
                name: String::new(),
                constant: settings.constant_bitrate,
                activate: activate.clone(),
                shared,
                thread: Some(thread),
                done,
                allocator,
                converter,
                canvas: 0,
                duration: plan.duration,
                starved: None,
                _media_foundation: media_foundation,
            };
            // From here `encoder` shuts the transform down when it is dropped.
            std::mem::forget(started);
            let begin = |message, call| {
                let sent = encoder.shared.transform.ProcessMessage(message, 0);
                sent.map_err(failed(call))
            };
            begin(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, "BEGIN_STREAMING")?;
            begin(MFT_MESSAGE_NOTIFY_START_OF_STREAM, "START_OF_STREAM")?;
            Ok(encoder)
        }
    }

    pub(super) fn name(&self) -> &str {
        &self.name
    }

    /// Why no frame can be encoded any more; `None` while the encoder works.
    fn failure(&self) -> Option<MediaError> {
        let stopped = |reason: &str| MediaError::Encoder(format!("the encoder stopped: {reason}"));
        if let Some(reason) = &self.shared.feed().failure {
            return Some(stopped(reason));
        }
        // Without a reason: it panicked.
        let gone = self.thread.as_ref().is_none_or(JoinHandle::is_finished);
        gone.then(|| stopped("its thread ended"))
    }

    pub(super) fn encode(&mut self, canvas: &Canvas, pts_nanos: i64) -> Result<bool, MediaError> {
        if let Some(failure) = self.failure() {
            return Err(failure);
        }
        // SAFETY: everything is a live object of our device or of the running transform.
        unsafe {
            let sample = match self.allocator.AllocateSample() {
                Ok(sample) => sample,
                // Every texture of the pool is waiting for the encoder or inside it: it is
                // behind for a moment, or it hangs without saying so.
                Err(error) if error.code() == MF_E_SAMPLEALLOCATOR_EMPTY => {
                    let since = *self.starved.get_or_insert_with(Instant::now);
                    if since.elapsed() > PATIENCE {
                        let message = "the encoder takes no frames any more".to_owned();
                        return Err(MediaError::Encoder(message));
                    }
                    return Ok(false);
                }
                Err(error) => return Err(failed("AllocateSample")(error)),
            };
            self.starved = None;
            let buffer = sample
                .GetBufferByIndex(0)
                .map_err(failed("GetBufferByIndex"))?;
            let surface: IMFDXGIBuffer = buffer.cast().map_err(failed("IMFDXGIBuffer"))?;
            let mut texture: Option<ID3D11Texture2D> = None;
            surface
                .GetResource(&ID3D11Texture2D::IID, (&raw mut texture).cast())
                .map_err(failed("GetResource"))?;
            let texture = texture.ok_or_else(|| MediaError::Encoder("no texture".into()))?;
            // A canvas of another size is another texture: the view of the old one would keep
            // it alive.
            let address = canvas.texture.as_raw() as usize;
            if std::mem::replace(&mut self.canvas, address) != address {
                self.converter.forget_sources();
            }
            self.converter
                .convert(&canvas.texture, 0, &texture)
                .map_err(failed("the conversion to NV12"))?;

            // An encoder may read the length of what it is given: the whole picture.
            let _ = buffer.SetCurrentLength(buffer.GetMaxLength().unwrap_or(0));
            sample
                .SetSampleTime(pts_nanos / 100)
                .map_err(failed("SetSampleTime"))?;
            sample
                .SetSampleDuration(self.duration)
                .map_err(failed("SetSampleDuration"))?;
            let mut feed = self.shared.feed();
            feed.waiting.push_back((sample, pts_nanos));
            self.shared
                .supply(&mut feed)
                .map_err(failed("ProcessInput"))?;
            Ok(true)
        }
    }

    pub(super) fn request_keyframe(&mut self) {
        // Under the lock that hands frames in: the request is for the next one that goes.
        let _feed = self.shared.feed();
        // SAFETY: a live transform, and no frame is handed in while the lock is held.
        unsafe { force_keyframe(&self.shared.transform) };
    }

    pub(super) fn set_bitrate(&mut self, kbps: u32) {
        // Under the lock that hands frames in, like a keyframe.
        let _feed = self.shared.feed();
        // SAFETY: a live transform, and no frame is handed in while the lock is held.
        unsafe { change_bitrate(&self.shared.transform, self.constant, kbps) };
    }

    /// Encodes what is queued. Every packet has been sent when it returns.
    pub(super) fn finish(self) -> Result<(), MediaError> {
        // The frames still waiting go in first: a transform that drains asks for no more.
        let asked = Instant::now();
        while self.failure().is_none()
            && !self.shared.feed().waiting.is_empty()
            && asked.elapsed() < PATIENCE
        {
            std::thread::sleep(Duration::from_millis(1));
        }
        // An encoder that failed has nothing to hand out, and its thread is gone.
        if let Some(failure) = self.failure() {
            return Err(failure);
        }
        let (transform, stream) = (&self.shared.transform, self.shared.stream);
        // SAFETY: messages to the running transform.
        unsafe {
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, stream as usize)
                .map_err(failed("END_OF_STREAM"))?;
            transform
                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
                .map_err(failed("DRAIN"))?;
        }
        // The encoder's thread ends when the transform says it has drained, or when it fails:
        // either way this wait is over at once.
        if let Err(RecvTimeoutError::Timeout) = self.done.recv_timeout(PATIENCE) {
            let message = "the encoder did not hand out its last frames".to_owned();
            return Err(MediaError::Encoder(message));
        }
        match &self.shared.feed().failure {
            Some(reason) => Err(MediaError::Encoder(format!(
                "the encoder stopped: {reason}"
            ))),
            None => Ok(()),
        }
    }
}

impl Drop for Hardware {
    fn drop(&mut self) {
        {
            let mut feed = self.shared.feed();
            feed.closing = true;
            // What still waited goes back to the pool before the pool goes.
            feed.waiting.clear();
        }
        // SAFETY: shuts down the transform this encoder activated; the wait for its events
        // ends with that.
        unsafe {
            let _ = self.allocator.UninitializeSampleAllocator();
            let _ = self.activate.ShutdownObject();
        }
        let ended = !matches!(
            self.done.recv_timeout(PATIENCE),
            Err(RecvTimeoutError::Timeout)
        );
        match self.thread.take() {
            Some(thread) if ended => {
                let _ = thread.join();
            }
            // Left behind rather than waited for without end.
            _ => log::warn!("the video encoder's thread did not end"),
        }
    }
}

/// Shuts an activated transform down unless it is forgotten: for the ways out of
/// `Hardware::open` before the encoder owns it.
struct Activated<'a>(&'a IMFActivate);

impl Drop for Activated<'_> {
    fn drop(&mut self) {
        // SAFETY: shuts down the object this activation made.
        unsafe {
            let _ = self.0.ShutdownObject();
        }
    }
}
