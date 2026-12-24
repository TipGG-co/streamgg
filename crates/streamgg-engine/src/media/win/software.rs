//! Microsoft's software H.264 encoder, for a machine whose graphics adapter has none and for a
//! user who asks for it.
//!
//! It wants its frames in system memory: the one place in the engine where a frame leaves the
//! GPU. The render thread still only converts the canvas to NV12 on the GPU and asks for a
//! copy into a texture the CPU can read. The encoder's thread waits for that copy, reads it
//! and encodes; the transform is synchronous, so it does all of it in turn.

use std::collections::VecDeque;
use std::sync::atomic::AtomicU64;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_MAP_FLAG_DO_NOT_WAIT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAS_STILL_DRAWING;
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264EncoderMFT, IMFSample, IMFTransform, MF_E_NOTACCEPTING, MFCreateMemoryBuffer,
    MFCreateSample, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFTGetInfo,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::Interface;

use super::MediaFoundation;
use super::convert::{Converter, Space};
use super::encoder::{
    PATIENCE, Packets, Plan, change_bitrate, configure, exact_pts, failed, force_keyframe,
    set_types, streams,
};
use super::gpu::{Canvas, Gpu};
use crate::media::{Encoded, MediaError, VideoSettings};
use crate::{Encoder, EncoderPreset, VideoCodec};

const NAME: &str = "Microsoft H.264 Encoder (software)";

/// The frames that may be on their way from the GPU to the encoder at once. The encoder takes
/// them one by one; when all are out it is behind, and the next frame is skipped.
const WAITING: usize = 4;

/// The software encoder as the engine lists it, when this Windows has it (an N edition without
/// the Media Feature Pack does not). Media Foundation has to be started.
pub(super) fn listed() -> Option<Encoder> {
    // SAFETY: asks whether the transform is registered; nothing is returned.
    let registered =
        unsafe { MFTGetInfo(CLSID_MSH264EncoderMFT, None, None, None, None, None, None) };
    registered.ok().map(|()| Encoder {
        id: format!("mft:{CLSID_MSH264EncoderMFT:?}"),
        name: NAME.to_owned(),
        hardware: false,
    })
}

/// An NV12 texture of one level on our device.
fn texture(
    device: &ID3D11Device,
    size: (u32, u32),
    usage: D3D11_USAGE,
    bind: u32,
    access: u32,
) -> windows::core::Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: size.0,
        Height: size.1,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: usage,
        BindFlags: bind,
        CPUAccessFlags: access,
        MiscFlags: 0,
    };
    let mut texture = None;
    // SAFETY: the description and the out value are locals.
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }?;
    texture.ok_or_else(|| super::gpu::failed("no texture for the encoder"))
}

/// What the render thread tells the encoder's thread.
enum Job {
    /// The copy `index` holds the frame shown at `pts_nanos`.
    Frame { index: usize, pts_nanos: i64 },
    /// The next frame is to be a keyframe.
    Keyframe,
    /// The frames from the next one on are encoded at `kbps`, constant or not.
    Bitrate { kbps: u32, constant: bool },
    /// Encode what is left, hand out the last packets, and end.
    Finish,
}

#[derive(Default)]
struct Shared {
    /// The copies no frame is in.
    free: Mutex<Vec<usize>>,
    /// Why the encoder's thread gave up.
    failure: Mutex<Option<String>>,
}

impl Shared {
    fn free(&self) -> MutexGuard<'_, Vec<usize>> {
        self.free.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn failure(&self) -> MutexGuard<'_, Option<String>> {
        self.failure.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The encoder's thread: reads the copies and runs the transform.
struct Worker {
    transform: IMFTransform,
    /// Its input stream.
    stream: u32,
    packets: Packets,
    context: ID3D11DeviceContext,
    /// The textures the CPU reads the frames from.
    copies: Vec<ID3D11Texture2D>,
    plan: Plan,
    /// The timestamps of the frames inside the encoder, oldest first.
    inside: VecDeque<i64>,
    jobs: Receiver<Job>,
    shared: Arc<Shared>,
    /// Dropped when the thread ends: tells `finish` that every packet was sent.
    _done: Sender<()>,
    _media_foundation: MediaFoundation,
}

// SAFETY: Direct3D 11 and Media Foundation objects are free-threaded and the device context is
// protected; the transform is used by this one thread only once it is here.
unsafe impl Send for Worker {}

impl Worker {
    fn run(mut self) {
        if let Err(reason) = self.work() {
            log::error!("the video encoder stopped: {reason}");
            *self.shared.failure() = Some(reason);
        }
    }

    /// Encodes the frames as they come. `Ok` when it was told to finish and has, or when the
    /// encoder was dropped.
    fn work(&mut self) -> Result<(), String> {
        loop {
            match self.jobs.recv() {
                Ok(Job::Frame { index, pts_nanos }) => {
                    let sample = self.read(index, pts_nanos);
                    // Read or not, the copy is free for the next frame.
                    self.shared.free().push(index);
                    self.encode(&sample?, pts_nanos)?;
                }
                // SAFETY: the transform is live, and this is the thread that feeds it.
                Ok(Job::Keyframe) => unsafe { force_keyframe(&self.transform) },
                // SAFETY: as above.
                Ok(Job::Bitrate { kbps, constant }) => unsafe {
                    change_bitrate(&self.transform, constant, kbps)
                },
                Ok(Job::Finish) => return self.drain(),
                // Dropped without being finished: nobody wants what is left.
                Err(_) => return Ok(()),
            }
        }
    }

    /// Reads the copy `index` into a sample for the transform.
    fn read(&self, index: usize, pts_nanos: i64) -> Result<IMFSample, String> {
        let failed =
            |call: &'static str| move |error: windows::core::Error| format!("{call}: {error}");
        let copy = &self.copies[index];
        let (width, height) = (self.plan.size.0 as usize, self.plan.size.1 as usize);
        // Luma, and chroma at half the height.
        let length = width * height * 3 / 2;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        let asked = Instant::now();
        // SAFETY: the texture is mapped while its memory is read: `height` rows of luma and,
        // right behind them, half as many of chroma, each `RowPitch` apart and at least
        // `width` bytes long. The sample's buffer is `length` bytes and locked while written.
        unsafe {
            // The GPU may not have made the copy yet. Asking without waiting keeps the
            // device context free for the render thread; this thread has the time.
            loop {
                let ready = D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32;
                match self
                    .context
                    .Map(copy, 0, D3D11_MAP_READ, ready, Some(&mut mapped))
                {
                    Ok(()) => break,
                    Err(error)
                        if error.code() == DXGI_ERROR_WAS_STILL_DRAWING
                            && asked.elapsed() < PATIENCE =>
                    {
                        std::thread::sleep(Duration::from_micros(500));
                    }
                    Err(error) => return Err(failed("reading a frame back")(error)),
                }
            }
            let filled = (|| {
                let buffer = MFCreateMemoryBuffer(length as u32)?;
                let mut bytes = std::ptr::null_mut();
                buffer.Lock(&mut bytes, None, None)?;
                let pitch = mapped.RowPitch as usize;
                let source = mapped.pData.cast::<u8>();
                for row in 0..height * 3 / 2 {
                    let from = source.add(row * pitch);
                    std::ptr::copy_nonoverlapping(from, bytes.add(row * width), width);
                }
                buffer.Unlock()?;
                buffer.SetCurrentLength(length as u32)?;
                let sample = MFCreateSample()?;
                sample.AddBuffer(&buffer)?;
                sample.SetSampleTime(pts_nanos / 100)?;
                sample.SetSampleDuration(self.plan.duration)?;
                Ok(sample)
            })();
            self.context.Unmap(copy, 0);
            filled.map_err(failed("a frame for the encoder"))
        }
    }

    /// Takes one packet out of the transform; `false` when it has none.
    fn take(&mut self) -> Result<bool, String> {
        let inside = &mut self.inside;
        let taken = self.packets.take(&mut |time| exact_pts(inside, time));
        taken.map_err(|error| format!("ProcessOutput: {error}"))
    }

    /// Hands the transform a frame and takes out what it has encoded.
    fn encode(&mut self, sample: &IMFSample, pts_nanos: i64) -> Result<(), String> {
        self.inside.push_back(pts_nanos);
        loop {
            // SAFETY: a sample of the type the transform was set up for.
            match unsafe { self.transform.ProcessInput(self.stream, sample, 0) } {
                Ok(()) => break,
                // It wants its packets taken out first.
                Err(error) if error.code() == MF_E_NOTACCEPTING => {
                    if !self.take()? {
                        return Err("the encoder neither takes a frame nor has a packet".into());
                    }
                }
                Err(error) => return Err(format!("ProcessInput: {error}")),
            }
        }
        while self.take()? {}
        Ok(())
    }

    /// Has the transform encode what it holds, and takes it out.
    fn drain(&mut self) -> Result<(), String> {
        // SAFETY: messages to the live transform.
        let asked = unsafe {
            let transform = &self.transform;
            let ended =
                transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, self.stream as usize);
            ended.and_then(|()| transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0))
        };
        asked.map_err(|error| format!("DRAIN: {error}"))?;
        while self.take()? {}
        Ok(())
    }
}

/// A running software encoder. `Send`.
pub(crate) struct Software {
    context: ID3D11DeviceContext,
    /// The canvas to NV12 (BT.709, limited range); scales when the canvas is resized.
    converter: Converter,
    /// The canvas the converter has a view of, by address.
    canvas: usize,
    /// What the converter writes.
    converted: ID3D11Texture2D,
    /// The textures the CPU reads the frames from, by the index a [`Job::Frame`] names.
    copies: Vec<ID3D11Texture2D>,
    shared: Arc<Shared>,
    /// `None` once the encoder's thread was told to end.
    jobs: Option<Sender<Job>>,
    thread: Option<JoinHandle<()>>,
    /// Disconnects when the encoder's thread has ended.
    done: Receiver<()>,
    /// Since when every frame was skipped because every copy was out.
    starved: Option<Instant>,
    /// Constant bitrate, which a new bitrate keeps.
    constant: bool,
}

// SAFETY: Direct3D 11 objects are free-threaded and the device context is protected; the
// encoder is used by one thread at a time (it is moved, never shared).
unsafe impl Send for Software {}

impl Software {
    pub(super) fn new(
        gpu: &Gpu,
        settings: &VideoSettings,
        packets: Sender<Encoded>,
        spent: Arc<AtomicU64>,
    ) -> Result<Self, MediaError> {
        let media_foundation = MediaFoundation::start()?;
        let plan = Plan::of(settings);
        // SAFETY: Media Foundation is started and stays so. Every pointer handed over is a
        // live local or interface.
        unsafe {
            let transform: IMFTransform =
                CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER)
                    .map_err(failed("this Windows has no software H.264 encoder"))?;
            let (input_stream, output_stream) = streams(&transform);
            // 0 is the fastest, 100 the best picture. The CPU has a frame's time and no more:
            // "quality" is the most that still keeps up with a 1080p60 canvas on a desktop
            // processor (measured; see the report of ADR 0007's Windows layer).
            let quality = match settings.preset {
                EncoderPreset::Quality => 67,
                EncoderPreset::Balanced => 34,
                EncoderPreset::Performance => 0,
            };
            configure(&transform, settings, &plan, quality);
            set_types(
                &transform,
                (input_stream, output_stream),
                &plan,
                VideoCodec::H264,
            )?;

            let converter = Converter::new(
                &gpu.device,
                &gpu.context,
                (plan.size, Space::RGB),
                (plan.size, Space::BT709),
                plan.fps,
            )
            .map_err(failed("the conversion to NV12"))?;
            let target = D3D11_BIND_RENDER_TARGET.0 as u32;
            let converted = texture(&gpu.device, plan.size, D3D11_USAGE_DEFAULT, target, 0)
                .map_err(failed("the NV12 picture"))?;
            let read = D3D11_CPU_ACCESS_READ.0 as u32;
            let copies = (0..WAITING)
                .map(|_| texture(&gpu.device, plan.size, D3D11_USAGE_STAGING, 0, read))
                .collect::<windows::core::Result<Vec<_>>>()
                .map_err(failed("the copies of the frames"))?;

            let begin = |message, call| {
                let sent = transform.ProcessMessage(message, 0);
                sent.map_err(failed(call))
            };
            begin(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, "BEGIN_STREAMING")?;
            begin(MFT_MESSAGE_NOTIFY_START_OF_STREAM, "START_OF_STREAM")?;

            let shared = Arc::new(Shared::default());
            shared.free().extend(0..WAITING);
            let (jobs, queued) = mpsc::channel();
            let (finished, done) = mpsc::channel();
            let worker = Worker {
                packets: Packets::new(
                    transform.clone(),
                    output_stream,
                    packets,
                    VideoCodec::H264,
                    spent,
                ),
                transform,
                stream: input_stream,
                context: gpu.context.clone(),
                copies: copies.clone(),
                plan,
                inside: VecDeque::with_capacity(WAITING * 2),
                jobs: queued,
                shared: Arc::clone(&shared),
                _done: finished,
                _media_foundation: media_foundation,
            };
            let thread = std::thread::Builder::new()
                .name("video-encoder".into())
                .spawn(move || worker.run())
                .map_err(|error| MediaError::Encoder(format!("the encoder's thread: {error}")))?;
            Ok(Self {
                context: gpu.context.clone(),
                converter,
                canvas: 0,
                converted,
                copies,
                shared,
                jobs: Some(jobs),
                thread: Some(thread),
                done,
                starved: None,
                constant: settings.constant_bitrate,
            })
        }
    }

    pub(super) fn name(&self) -> &str {
        NAME
    }

    /// Why no frame can be encoded any more; `None` while the encoder works.
    fn failure(&self) -> Option<MediaError> {
        let stopped = |reason: &str| MediaError::Encoder(format!("the encoder stopped: {reason}"));
        if let Some(reason) = &*self.shared.failure() {
            return Some(stopped(reason));
        }
        let gone = self.thread.as_ref().is_none_or(JoinHandle::is_finished);
        gone.then(|| stopped("its thread ended"))
    }

    pub(super) fn encode(&mut self, canvas: &Canvas, pts_nanos: i64) -> Result<bool, MediaError> {
        if let Some(failure) = self.failure() {
            return Err(failure);
        }
        let Some(index) = self.shared.free().pop() else {
            // The encoder is behind for a moment, or it hangs without saying so.
            let since = *self.starved.get_or_insert_with(Instant::now);
            if since.elapsed() > PATIENCE {
                let message = "the encoder takes no frames any more".to_owned();
                return Err(MediaError::Encoder(message));
            }
            return Ok(false);
        };
        self.starved = None;
        // A canvas of another size is another texture: the view of the old one would keep it
        // alive.
        let address = canvas.texture.as_raw() as usize;
        if std::mem::replace(&mut self.canvas, address) != address {
            self.converter.forget_sources();
        }
        let converted = self.converter.convert(&canvas.texture, 0, &self.converted);
        if let Err(error) = converted {
            self.shared.free().push(index);
            return Err(failed("the conversion to NV12")(error));
        }
        // SAFETY: two textures of our device, of one size and format. The GPU copies when it
        // gets there; `Flush` hands it the work now, so that the copy is not waited for
        // longer than it takes.
        unsafe {
            self.context
                .CopyResource(&self.copies[index], &self.converted);
            self.context.Flush();
        }
        let job = Job::Frame { index, pts_nanos };
        match self.jobs.as_ref().map(|jobs| jobs.send(job)) {
            Some(Ok(())) => Ok(true),
            _ => Err(MediaError::Encoder("the encoder's thread ended".into())),
        }
    }

    pub(super) fn request_keyframe(&mut self) {
        // In line with the frames: it is for the next one that is queued.
        if let Some(jobs) = &self.jobs {
            let _ = jobs.send(Job::Keyframe);
        }
    }

    pub(super) fn set_bitrate(&mut self, kbps: u32) {
        // In line with the frames, like a keyframe.
        if let Some(jobs) = &self.jobs {
            let constant = self.constant;
            let _ = jobs.send(Job::Bitrate { kbps, constant });
        }
    }

    /// Encodes what is queued. Every packet has been sent when it returns.
    pub(super) fn finish(mut self) -> Result<(), MediaError> {
        if let Some(jobs) = self.jobs.take() {
            let _ = jobs.send(Job::Finish);
        }
        // The encoder's thread ends when it has taken the last packet out, or when it fails.
        if let Err(RecvTimeoutError::Timeout) = self.done.recv_timeout(PATIENCE) {
            let message = "the encoder did not hand out its last frames".to_owned();
            return Err(MediaError::Encoder(message));
        }
        match &*self.shared.failure() {
            Some(reason) => Err(MediaError::Encoder(format!(
                "the encoder stopped: {reason}"
            ))),
            None => Ok(()),
        }
    }
}

impl Drop for Software {
    fn drop(&mut self) {
        // The thread ends when nobody can send it a frame any more, after the one it is at.
        self.jobs = None;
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
