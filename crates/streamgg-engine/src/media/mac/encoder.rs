//! H.264, HEVC and (on a Mac that has an encoder for it) AV1 with VideoToolbox.
//!
//! A frame never leaves the GPU: the canvas is copied into a pixel buffer of the session's pool,
//! which is an IOSurface, and the encoder takes that surface once the copy is done. The copy is
//! what lets the render thread draw the next frame into the canvas right away.
//!
//! Three threads meet here. The render thread asks the GPU for the copy and queues the frame.
//! Metal says on its completion queue that a copy is done, and only passes that on: a software
//! encoder works inside the call that takes a frame, and Metal's queue serves the previews too.
//! The encoder's own serial queue is where the session is used, for every frame and for the end.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
use objc2::rc::autoreleasepool;
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::{
    CFArray, CFBoolean, CFData, CFDictionary, CFMutableDictionary, CFNumber, CFRetained, CFString,
    CFType,
};
use objc2_core_media::{
    CMFormatDescription, CMSampleBuffer, CMTime, CMVideoCodecType,
    CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
    kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms, kCMSampleAttachmentKey_NotSync,
    kCMTimeInvalid, kCMVideoCodecType_AV1, kCMVideoCodecType_H264, kCMVideoCodecType_HEVC,
};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetIOSurface, CVPixelBufferPool,
    kCVImageBufferColorPrimaries_ITU_R_709_2, kCVImageBufferTransferFunction_ITU_R_709_2,
    kCVImageBufferYCbCrMatrix_ITU_R_709_2, kCVPixelBufferHeightKey,
    kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferMetalCompatibilityKey,
    kCVPixelBufferPixelFormatTypeKey, kCVPixelBufferPoolAllocationThresholdKey,
    kCVPixelBufferWidthKey, kCVPixelFormatType_32BGRA, kCVReturnWouldExceedAllocationThreshold,
};
use objc2_metal::{
    MTLBlitCommandEncoder, MTLCommandBuffer, MTLCommandBufferStatus, MTLCommandEncoder,
    MTLCommandQueue,
};
use objc2_video_toolbox::{
    VTCompressionSession, VTCopyVideoEncoderList, VTEncodeInfoFlags, VTSessionCopyProperty,
    VTSessionSetProperty, kVTCompressionPropertyKey_AllowFrameReordering,
    kVTCompressionPropertyKey_AverageBitRate, kVTCompressionPropertyKey_ColorPrimaries,
    kVTCompressionPropertyKey_ConstantBitRate, kVTCompressionPropertyKey_DataRateLimits,
    kVTCompressionPropertyKey_ExpectedFrameRate, kVTCompressionPropertyKey_MaxKeyFrameInterval,
    kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration,
    kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
    kVTCompressionPropertyKey_ProfileLevel, kVTCompressionPropertyKey_RealTime,
    kVTCompressionPropertyKey_TransferFunction,
    kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder,
    kVTCompressionPropertyKey_YCbCrMatrix, kVTEncodeFrameOptionKey_ForceKeyFrame,
    kVTProfileLevel_H264_High_AutoLevel, kVTProfileLevel_HEVC_Main_AutoLevel,
    kVTVideoEncoderList_CodecType, kVTVideoEncoderList_DisplayName, kVTVideoEncoderList_EncoderID,
    kVTVideoEncoderList_IsHardwareAccelerated,
    kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder,
};

use super::super::{Encoded, MediaError, Packet, Taken, VideoSettings, bitstream};
use super::gpu::{Canvas, Completed, Gpu, SurfaceTextures};
use crate::{CanvasSize, Encoder, EncoderPreset, VideoCodec};

/// Surfaces that may be underway at once, between the GPU copy and the encoder letting go of
/// them. A hardware encoder holds two or three, a software encoder copies a frame and holds
/// none. When all are taken the encoder has fallen behind, and a frame is skipped instead of
/// queued; each one is a canvas-sized surface of memory.
const IN_FLIGHT: i32 = 6;

/// The timescale of the timestamps given to VideoToolbox: nanoseconds, so that a packet comes
/// back with exactly the timestamp its frame went in with.
const NANOS: i32 = 1_000_000_000;

/// How long `finish` waits for the GPU to hand over its last copies.
const GPU_DRAIN: Duration = Duration::from_secs(2);

/// What a dictionary of VideoToolbox or CoreVideo options holds.
type Options = CFMutableDictionary<CFString, CFType>;

fn encoder_error(what: &str, status: i32) -> MediaError {
    MediaError::Encoder(format!("{what} failed with {status}"))
}

/// A frame whose copy the GPU was asked for.
struct Copied {
    buffer: CFRetained<CVPixelBuffer>,
    time: CMTime,
    /// The frame is to be a keyframe whatever the encoder would make of it.
    keyframe: bool,
}

/// The way of a frame from the GPU to the session, shared by the three threads.
struct Line {
    session: CFRetained<VTCompressionSession>,
    /// Where the session takes its frames and is completed: one thread at a time.
    queue: DispatchRetained<DispatchQueue>,
    /// The frames the GPU copies or has copied, oldest first.
    copied: Mutex<VecDeque<Copied>>,
    /// How many of them the session has not been given yet.
    underway: AtomicU32,
    /// The encoder is finishing: a frame that arrives now is let go, not encoded.
    closing: AtomicBool,
    frame_time: CMTime,
    /// The frame properties that ask for a keyframe.
    keyframe: CFRetained<Options>,
    sink: Arc<Sink>,
}

// SAFETY: once `VideoEncoder::new` has set the session up it is used on `queue` alone, which is
// serial: `encode_copied` for a frame, `VideoEncoder::end` to complete and invalidate. The pixel
// buffers pass through the mutex from the thread that queued them to that queue, and Core
// Foundation objects may be released on any thread.
unsafe impl Send for Line {}
// SAFETY: as above.
unsafe impl Sync for Line {}

impl Line {
    /// Runs on the encoder's queue once per frame: gives the session the oldest copied frame.
    /// The copies complete in the order they were asked for, so that is the one that is done.
    fn encode_copied(&self) {
        let mut copied = self.copied.lock().unwrap_or_else(PoisonError::into_inner);
        let oldest = copied.pop_front();
        drop(copied);
        let Some(Copied {
            buffer,
            time,
            keyframe,
        }) = oldest
        else {
            return;
        };
        let properties: Option<&CFDictionary> = match keyframe {
            true => Some(self.keyframe.as_opaque()),
            false => None,
        };
        let wanted =
            !self.closing.load(Ordering::Acquire) && !self.sink.failed.load(Ordering::Acquire);
        // SAFETY: the session and the pixel buffer are alive, the optional out pointers are
        // null, and this queue is the only user of the session.
        let status = wanted.then(|| unsafe {
            self.session.encode_frame(
                &buffer,
                time,
                self.frame_time,
                properties,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        });
        if status.is_some_and(|status| status != 0) {
            self.sink.failed.store(true, Ordering::Release);
        }
        self.underway.fetch_sub(1, Ordering::Release);
    }
}

/// What the encoder's queue runs for a copied frame.
extern "C" fn encode_copied(line: *mut c_void) {
    // SAFETY: the reference the completion handler gave away for this call.
    let line = unsafe { Arc::from_raw(line.cast_const().cast::<Line>()) };
    autoreleasepool(|_| line.encode_copied());
}

/// Where the packets go.
struct Output {
    /// `None` once the encoder has finished: the channel's end, which ends the file.
    packets: Option<Sender<Encoded>>,
    header_sent: bool,
    codec: VideoCodec,
    /// The constant bitrate this fills the packets up to, where the encoder has no such mode.
    filling: Option<Filling>,
}

/// A constant bitrate held by filler data behind what the encoder sent.
struct Filling {
    /// The bytes a frame has at the bitrate.
    frame_bytes: i64,
    fps: i64,
    /// What the packets so far are short of the bitrate, or (negative) over it: a keyframe is
    /// made up for by less filling behind the frames after it.
    short: i64,
}

impl Filling {
    fn new(kbps: u32, fps: i64) -> Self {
        Self {
            frame_bytes: i64::from(kbps) * 125 / fps,
            fps,
            short: 0,
        }
    }

    /// Fills the packet `data` of one frame up to the bitrate.
    fn fill(&mut self, codec: VideoCodec, data: &mut Vec<u8>) {
        // No more than a second over is remembered: a busy stretch is not paid back for long.
        let over = -self.frame_bytes * self.fps;
        self.short = (self.short + self.frame_bytes - data.len() as i64).max(over);
        let before = data.len();
        bitstream::fill(codec, usize::try_from(self.short).unwrap_or(0), data);
        self.short -= (data.len() - before) as i64;
    }
}

/// The configuration record VideoToolbox made for an HEVC or AV1 stream: the `hvcC` or `av1C`
/// atom among the sample description extension atoms of the format description.
fn record_atom(format: &CMFormatDescription, codec: VideoCodec) -> Option<Vec<u8>> {
    let name = match codec {
        VideoCodec::Hevc => "hvcC",
        _ => "av1C",
    };
    // SAFETY: a constant of CoreMedia, and a valid format description. The extension is a
    // dictionary of the atoms by their names, which is checked, with strings as its keys.
    let atoms: CFRetained<CFDictionary<CFString, CFType>> = unsafe {
        let atoms =
            format.extension(kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms)?;
        CFRetained::cast_unchecked(atoms.downcast::<CFDictionary>().ok()?)
    };
    let record = atoms.get(&CFString::from_str(name))?;
    let record = record.downcast_ref::<CFData>()?.to_vec();
    // The packets go out with four-byte NAL lengths, so the record must say so.
    (codec != VideoCodec::Hevc || record.get(21)? & 3 == 3).then_some(record)
}

/// What the encoder shares with the threads VideoToolbox and Metal call back on.
struct Sink {
    output: Mutex<Output>,
    failed: AtomicBool,
}

impl Sink {
    /// Sends the packet in `sample`, behind the header when it is the first. `None` when the
    /// sample is not what an encoder of the codec produces.
    fn deliver(&self, sample: &CMSampleBuffer) -> Option<()> {
        let mut output = self.output.lock().unwrap_or_else(PoisonError::into_inner);
        let Output {
            packets: Some(packets),
            header_sent,
            codec,
            filling,
        } = &mut *output
        else {
            return Some(());
        };
        let codec = *codec;
        if !*header_sent && codec != VideoCodec::H264 {
            // SAFETY: a valid sample buffer.
            let format = unsafe { sample.format_description() }?;
            let config = record_atom(&format, codec)?;
            let _ = packets.send(Encoded::Header { codec, config });
            *header_sent = true;
        }
        if !*header_sent {
            // SAFETY: a valid sample buffer.
            let format = unsafe { sample.format_description() }?;
            let set = |index: usize| {
                let (mut bytes, mut length, mut nal_length) = (ptr::null(), 0_usize, 0);
                // SAFETY: the out pointers are valid, and the one for the count may be null.
                // The bytes that come back belong to `format`, which outlives the slice.
                unsafe {
                    let status = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                        &format,
                        index,
                        &mut bytes,
                        &mut length,
                        ptr::null_mut(),
                        &mut nal_length,
                    );
                    // The file says four-byte NAL lengths, so the samples must have them.
                    (status == 0 && !bytes.is_null() && nal_length == 4)
                        .then(|| std::slice::from_raw_parts(bytes, length))
                }
            };
            let config = bitstream::avc_config(set(0)?, set(1)?)?;
            let _ = packets.send(Encoded::Header { codec, config });
            *header_sent = true;
        }

        // SAFETY: a valid sample buffer; the block buffer is alive while it is read, and the
        // vector has room for the `length` bytes that are copied into it.
        let mut data = unsafe {
            let block = sample.data_buffer()?;
            let length = block.data_length();
            let mut data = Vec::<u8>::with_capacity(length);
            let status = block.copy_data_bytes(0, length, NonNull::new(data.as_mut_ptr())?.cast());
            if status != 0 {
                return None;
            }
            data.set_len(length);
            data
        };
        if let Some(filling) = filling {
            filling.fill(codec, &mut data);
        }
        // SAFETY: a valid sample buffer.
        let time = unsafe { sample.presentation_time_stamp() };
        let (value, timescale) = (time.value, time.timescale);
        let pts_nanos = if timescale == NANOS {
            value
        } else {
            (i128::from(value) * i128::from(NANOS) / i128::from(timescale.max(1))) as i64
        };
        let _ = packets.send(Encoded::Packet(Packet {
            data,
            pts_nanos,
            keyframe: sync_sample(sample),
        }));
        Some(())
    }
}

/// Whether decoding can start at `sample`: it is unless its attachments say otherwise.
fn sync_sample(sample: &CMSampleBuffer) -> bool {
    // SAFETY: a valid sample buffer; `false` asks for no array to be made.
    let Some(attachments) = (unsafe { sample.sample_attachments_array(false) }) else {
        return true;
    };
    // SAFETY: the attachments of a sample are an array of dictionaries with string keys, and
    // the one value read here, `NotSync`, is a boolean.
    let attachments: CFRetained<CFArray<CFDictionary<CFString, CFBoolean>>> =
        unsafe { CFRetained::cast_unchecked(attachments) };
    // SAFETY: a constant of CoreMedia.
    let not_sync = attachments
        .get(0)
        .and_then(|sample| sample.get(unsafe { kCMSampleAttachmentKey_NotSync }));
    !not_sync.is_some_and(|not_sync| not_sync.as_bool())
}

/// VideoToolbox calls this with every packet, in the order the frames went in.
///
/// # Safety
/// `sink` is the [`Sink`] of the session that calls, alive until that session is invalid, and
/// `sample` is a valid sample buffer or null.
unsafe extern "C-unwind" fn encoded(
    sink: *mut c_void,
    _frame: *mut c_void,
    status: i32,
    flags: VTEncodeInfoFlags,
    sample: *mut CMSampleBuffer,
) {
    // SAFETY: what the caller promises: the encoder keeps its `Sink` until its session is
    // invalid, after which nothing calls here.
    let (sink, sample) = unsafe { (&*sink.cast::<Sink>(), sample.as_ref()) };
    let delivered = match sample {
        Some(sample) if status == 0 => sink.deliver(sample).is_some(),
        // The encoder let the frame go to keep up: the file misses it, nothing else.
        None if status == 0 && flags.contains(VTEncodeInfoFlags::FrameDropped) => true,
        _ => false,
    };
    if !delivered {
        sink.failed.store(true, Ordering::Release);
    }
}

/// A running encoder. `Send`.
pub(crate) struct VideoEncoder {
    line: Arc<Line>,
    /// Passes a finished copy on to the encoder's queue. One block for every frame.
    completed: Completed,
    /// The session's own pool of BGRA surfaces.
    pool: CFRetained<CVPixelBufferPool>,
    /// What the pool is asked with: no more than [`IN_FLIGHT`] surfaces at once.
    room: CFRetained<Options>,
    textures: SurfaceTextures,
    size: CanvasSize,
    name: String,
    hardware: bool,
    /// The next frame that is taken is to be a keyframe.
    keyframe: bool,
    ended: bool,
    /// How the session holds its bitrate.
    rate: Rate,
}

/// How a session holds its bitrate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rate {
    /// `ConstantBitRate`, where the encoder has it.
    Constant,
    /// `AverageBitRate` and a hard limit on every second: constant asked of an encoder without
    /// that mode.
    Limited,
    /// `AverageBitRate`: variable.
    Average,
}

/// Sets the bitrate of `session` the way `rate` says, at its start or while it runs. Returns
/// `Rate::Constant` when that mode took, and otherwise the mode it fell back to: `Average` (the
/// caller adds the limit).
///
/// # Safety
/// `session` is a compression session that is not being used on another thread right now.
unsafe fn set_rate(session: &VTCompressionSession, rate: Rate, kbps: u32) -> Rate {
    let bits = i64::from(kbps) * 1000;
    let number = CFNumber::new_i64(bits);
    // SAFETY: the keys are constants of VideoToolbox and the values are alive for the calls;
    // what the caller promises of the session.
    unsafe {
        let set = |key: &CFString, value: &CFType| VTSessionSetProperty(session, key, Some(value));
        if rate == Rate::Constant && set(kVTCompressionPropertyKey_ConstantBitRate, &number) == 0 {
            return Rate::Constant;
        }
        set(kVTCompressionPropertyKey_AverageBitRate, &number);
        if rate == Rate::Limited {
            let second: [&CFNumber; 2] = [&CFNumber::new_i64(bits / 8), &CFNumber::new_f64(1.0)];
            let limit = CFArray::from_objects(&second);
            set(kVTCompressionPropertyKey_DataRateLimits, limit.as_ref());
            return Rate::Limited;
        }
        Rate::Average
    }
}

// SAFETY: the pool, its options and the block are reference-counted objects that only the one
// thread that owns the encoder uses, and that any thread may release; Metal calls its own copy
// of the block, whose captures are `Send + Sync`.
unsafe impl Send for VideoEncoder {}

impl VideoEncoder {
    /// Starts an encoder that sends what it produces to `packets`: one `Encoded::Header`, then
    /// the packets in presentation order. [`MediaError::Unsupported`] when this Mac has no
    /// encoder of the settings' codec.
    pub(crate) fn new(
        _gpu: &Gpu,
        settings: &VideoSettings,
        packets: Sender<Encoded>,
    ) -> Result<Self, MediaError> {
        // Whichever thread starts the encoder: it need not have a pool.
        autoreleasepool(|_| Self::start(settings, packets))
    }

    fn start(settings: &VideoSettings, packets: Sender<Encoded>) -> Result<Self, MediaError> {
        let side = |pixels: u32| {
            let side = i32::try_from(pixels).ok().filter(|side| *side > 0);
            side.ok_or_else(|| MediaError::Encoder("the canvas has no size".into()))
        };
        let (width, height) = (side(settings.size.width)?, side(settings.size.height)?);
        let fps = settings.fps.max(1) as i32;
        let number = |value: i32| CFNumber::new_i32(value);
        let codec = settings.codec;
        // What exists is what the system lists. H.264 and HEVC have a hardware and a software
        // encoder; AV1 has neither on most Macs, and never a software one.
        let listed = listed_encoders().into_iter();
        let listed: Vec<Encoder> = listed
            .filter_map(|(listed, encoder)| (listed == codec).then_some(encoder))
            .collect();
        if listed.is_empty() && codec != VideoCodec::H264 {
            return Err(MediaError::Unsupported(match codec {
                VideoCodec::Hevc => "an HEVC encoder on this Mac",
                _ => "an AV1 encoder on this Mac",
            }));
        }

        // SAFETY: the keys and values are constants of VideoToolbox, CoreVideo and CoreMedia,
        // or objects made here that are alive for the calls they are passed to.
        unsafe {
            let specification = Options::empty();
            specification.set(
                kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder,
                CFBoolean::new(settings.hardware),
            );
            // What the frames arrive as: BGRA surfaces that Metal can draw into.
            let source = Options::empty();
            source.set(
                kCVPixelBufferPixelFormatTypeKey,
                &number(kCVPixelFormatType_32BGRA as i32),
            );
            source.set(kCVPixelBufferWidthKey, &number(width));
            source.set(kCVPixelBufferHeightKey, &number(height));
            source.set(kCVPixelBufferIOSurfacePropertiesKey, &Options::empty());
            source.set(kCVPixelBufferMetalCompatibilityKey, CFBoolean::new(true));

            let sink = Arc::new(Sink {
                output: Mutex::new(Output {
                    packets: Some(packets),
                    header_sent: false,
                    codec,
                    filling: None,
                }),
                failed: AtomicBool::new(false),
            });
            let mut session = ptr::null_mut();
            let status = VTCompressionSession::create(
                None,
                width,
                height,
                codec_type(codec),
                Some(specification.as_opaque()),
                Some(source.as_opaque()),
                None,
                Some(encoded),
                Arc::as_ptr(&sink).cast_mut().cast(),
                NonNull::from(&mut session),
            );
            let session = NonNull::new(session).filter(|_| status == 0);
            let session =
                session.ok_or_else(|| encoder_error("VTCompressionSessionCreate", status))?;
            let session = CFRetained::from_raw(session);

            let set =
                |key: &CFString, value: &CFType| VTSessionSetProperty(&session, key, Some(value));
            let on = |on: bool| -> &CFType { CFBoolean::new(on) };
            // A live picture: frames come out as they go in, in their order.
            set(kVTCompressionPropertyKey_RealTime, on(true));
            set(kVTCompressionPropertyKey_AllowFrameReordering, on(false));
            // High for H.264, Main (8 bits, 4:2:0) for HEVC, and AV1 has its Main by itself.
            match codec {
                VideoCodec::H264 => set(
                    kVTCompressionPropertyKey_ProfileLevel,
                    kVTProfileLevel_H264_High_AutoLevel,
                ),
                VideoCodec::Hevc => set(
                    kVTCompressionPropertyKey_ProfileLevel,
                    kVTProfileLevel_HEVC_Main_AutoLevel,
                ),
                VideoCodec::Av1 => 0,
            };
            set(kVTCompressionPropertyKey_ExpectedFrameRate, &number(fps));

            // Not every encoder has a constant bitrate mode; a hard limit on every second is
            // the closest the others get.
            let rate = match settings.constant_bitrate {
                true => match set_rate(&session, Rate::Constant, settings.kbps) {
                    Rate::Constant => Rate::Constant,
                    _ => set_rate(&session, Rate::Limited, settings.kbps),
                },
                false => set_rate(&session, Rate::Average, settings.kbps),
            };
            // The limit only holds the bitrate down: a picture that needs less (a still screen
            // from the software encoder) is filled up to it.
            if rate == Rate::Limited {
                let mut output = sink.output.lock().unwrap_or_else(PoisonError::into_inner);
                output.filling = Some(Filling::new(settings.kbps, i64::from(fps)));
            }

            if settings.keyframe_seconds > 0 {
                let seconds = settings.keyframe_seconds.min(3600) as i32;
                set(
                    kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration,
                    &number(seconds),
                );
                set(
                    kVTCompressionPropertyKey_MaxKeyFrameInterval,
                    &number(seconds.saturating_mul(fps)),
                );
            }
            // The one choice VideoToolbox has between speed and quality; balanced is whatever
            // the encoder does by itself.
            let speed = kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality;
            match settings.preset {
                EncoderPreset::Quality => set(speed, on(false)),
                EncoderPreset::Balanced => 0,
                EncoderPreset::Performance => set(speed, on(true)),
            };
            // The canvas is sRGB: its primaries and, near enough, its transfer function are
            // those of Rec. 709, which is what players assume of HD video.
            set(
                kVTCompressionPropertyKey_ColorPrimaries,
                kCVImageBufferColorPrimaries_ITU_R_709_2,
            );
            set(
                kVTCompressionPropertyKey_TransferFunction,
                kCVImageBufferTransferFunction_ITU_R_709_2,
            );
            set(
                kVTCompressionPropertyKey_YCbCrMatrix,
                kCVImageBufferYCbCrMatrix_ITU_R_709_2,
            );

            let mut using: *const CFBoolean = ptr::null();
            VTSessionCopyProperty(
                &session,
                kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder,
                None,
                (&raw mut using).cast(),
            );
            // The property is copied: this owns the value. No value is no hardware.
            let using = NonNull::new(using.cast_mut()).map(|using| CFRetained::from_raw(using));
            let hardware = using.is_some_and(|using| using.as_bool());

            let pool = session.pixel_buffer_pool();
            let pool =
                pool.ok_or_else(|| MediaError::Encoder("the session has no buffer pool".into()));
            let pool = match (pool, session.prepare_to_encode_frames()) {
                (Ok(pool), 0) => pool,
                (pool, status) => {
                    session.invalidate();
                    return Err(pool.err().unwrap_or_else(|| {
                        encoder_error("VTCompressionSessionPrepareToEncodeFrames", status)
                    }));
                }
            };

            let listed = listed
                .into_iter()
                .find(|encoder| encoder.hardware == hardware);
            let unnamed = || match codec {
                VideoCodec::H264 => "VideoToolbox H.264".to_owned(),
                VideoCodec::Hevc => "VideoToolbox HEVC".to_owned(),
                VideoCodec::Av1 => "VideoToolbox AV1".to_owned(),
            };
            let name = listed.map_or_else(unnamed, |encoder| encoder.name);
            let room = Options::empty();
            room.set(kCVPixelBufferPoolAllocationThresholdKey, &number(IN_FLIGHT));

            let keyframe = Options::empty();
            keyframe.set(kVTEncodeFrameOptionKey_ForceKeyFrame, CFBoolean::new(true));
            let line = Arc::new(Line {
                session,
                queue: DispatchQueue::new("gg.stream.encoder", DispatchQueueAttr::SERIAL),
                copied: Mutex::new(VecDeque::with_capacity(IN_FLIGHT as usize)),
                underway: AtomicU32::new(0),
                closing: AtomicBool::new(false),
                frame_time: CMTime::new(1, fps),
                keyframe,
                sink,
            });
            let copied = Arc::clone(&line);
            // Runs on Metal's completion queue, in the order of the copies, and must not keep
            // it: it only tells the encoder's queue that the oldest frame can go in.
            let completed = RcBlock::new(
                move |commands: NonNull<ProtocolObject<dyn MTLCommandBuffer>>| {
                    // SAFETY: Metal passes the command buffer that completed.
                    let status = commands.as_ref().status();
                    if status != MTLCommandBufferStatus::Completed {
                        // The surface does not hold the frame: nothing more is encoded.
                        copied.sink.failed.store(true, Ordering::Release);
                    }
                    let line = Arc::into_raw(Arc::clone(&copied)).cast_mut().cast();
                    // SAFETY: `encode_copied` takes back the reference `into_raw` gave away.
                    copied.queue.exec_async_f(line, encode_copied);
                },
            );
            Ok(Self {
                line,
                completed,
                pool,
                room,
                textures: SurfaceTextures::new(IN_FLIGHT as usize),
                size: settings.size,
                name,
                hardware,
                keyframe: false,
                ended: false,
                rate,
            })
        }
    }

    /// The encoder's display name.
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn hardware(&self) -> bool {
        self.hardware
    }

    /// Makes the next frame that [`VideoEncoder::encode`] takes a keyframe: an output that joins
    /// a running encoder can start there. A frame the encoder has no room for does not use
    /// the request up.
    // Until the outputs that join a running encoder call it.
    #[allow(dead_code)]
    pub(crate) fn request_keyframe(&mut self) {
        self.keyframe = true;
    }

    /// Encodes at `kbps` from about the next frame on, in the rate control it started with: a
    /// stream that is congested. Never waits.
    pub(crate) fn set_bitrate(&mut self, kbps: u32) {
        let (line, rate) = (Arc::clone(&self.line), self.rate);
        // On the session's queue, between two frames.
        self.line.queue.exec_async(move || {
            // SAFETY: the session is alive while the line is, and this queue is its only user.
            autoreleasepool(|_| unsafe { set_rate(&line.session, rate, kbps) });
            let mut output = line
                .sink
                .output
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(filling) = &mut output.filling {
                *filling = Filling::new(kbps, filling.fps);
            }
        });
    }

    /// Queues `canvas` as the frame shown at `pts_nanos`. [`Taken::NoRoom`] when the encoder has
    /// no room for it right now: the frame is skipped, never waited for. Never
    /// [`Taken::HeldBack`]: VideoToolbox holds its bitrate itself, and a frame it drops
    /// (`FrameDropped`) does not say whether that was for the bitrate or to keep up.
    pub(crate) fn encode(
        &mut self,
        gpu: &Gpu,
        canvas: &Canvas,
        pts_nanos: i64,
    ) -> Result<Taken, MediaError> {
        // The render thread has no pool of its own.
        let taken = autoreleasepool(|_| self.copy(gpu, canvas, pts_nanos));
        taken.map(|taken| if taken { Taken::Encoded } else { Taken::NoRoom })
    }

    fn copy(&mut self, gpu: &Gpu, canvas: &Canvas, pts_nanos: i64) -> Result<bool, MediaError> {
        if self.line.sink.failed.load(Ordering::Acquire) {
            return Err(MediaError::Encoder("VideoToolbox stopped encoding".into()));
        }
        if canvas.size != self.size {
            return Err(MediaError::Encoder("the canvas changed its size".into()));
        }

        let mut buffer = ptr::null_mut();
        // SAFETY: the pool and the options are alive and the out pointer valid; a buffer that
        // comes back is owned by the caller.
        let buffer = unsafe {
            let status = CVPixelBufferPool::create_pixel_buffer_with_aux_attributes(
                None,
                &self.pool,
                Some(self.room.as_opaque()),
                NonNull::from(&mut buffer),
            );
            // Every surface is still with the GPU or the encoder: no room for this frame.
            if status == kCVReturnWouldExceedAllocationThreshold {
                return Ok(false);
            }
            let buffer = NonNull::new(buffer).filter(|_| status == 0);
            let buffer = buffer
                .ok_or_else(|| encoder_error("CVPixelBufferPoolCreatePixelBuffer", status))?;
            CFRetained::<CVPixelBuffer>::from_raw(buffer)
        };
        let target = CVPixelBufferGetIOSurface(Some(&buffer))
            .and_then(|surface| self.textures.get(&gpu.device, &surface))
            .ok_or_else(|| MediaError::Encoder("the encoder's buffer is no surface".into()))?;

        let commands = gpu.queue.commandBuffer();
        let Some((commands, blit)) = commands.and_then(|commands| {
            let blit = commands.blitCommandEncoder()?;
            Some((commands, blit))
        }) else {
            return Ok(false);
        };
        // SAFETY: both textures are BGRA and of the size checked above.
        unsafe { blit.copyFromTexture_toTexture(&canvas.texture.0, &target.texture.0) };
        blit.endEncoding();

        // SAFETY: `CMTimeMake` takes any value.
        let time = unsafe { CMTime::new(pts_nanos, NANOS) };
        // Queued before the GPU can be done with it: one completion per queued frame, in order.
        let copied = self.line.copied.lock();
        let mut copied = copied.unwrap_or_else(PoisonError::into_inner);
        let keyframe = std::mem::take(&mut self.keyframe);
        copied.push_back(Copied {
            buffer,
            time,
            keyframe,
        });
        drop(copied);
        self.line.underway.fetch_add(1, Ordering::Release);
        // SAFETY: the block is alive; Metal copies it, which for a block on the heap is a
        // reference more, and calls it once for this command buffer.
        unsafe { commands.addCompletedHandler(RcBlock::as_ptr(&self.completed)) };
        commands.commit();
        Ok(true)
    }

    /// Encodes what is queued. Every packet has been sent when it returns.
    pub(crate) fn finish(mut self) -> Result<(), MediaError> {
        self.end()
    }

    fn end(&mut self) -> Result<(), MediaError> {
        if self.ended {
            return Ok(());
        }
        self.ended = true;
        let line = &*self.line;
        // The copies still on the GPU reach the session first: a few milliseconds.
        let deadline = Instant::now() + GPU_DRAIN;
        while line.underway.load(Ordering::Acquire) > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        // A copy that is still not done is given up: its frame finds the session closing.
        line.closing.store(true, Ordering::Release);
        let mut status = 0;
        // On the queue, so behind every frame that is going in and never beside one.
        line.queue.exec_sync(|| {
            // SAFETY: the session is alive and this queue its only user. Completing returns
            // after the last packet was handed to `encoded`, and nothing calls that once the
            // session is invalid.
            autoreleasepool(|_| unsafe {
                status = line.session.complete_frames(kCMTimeInvalid);
                line.session.invalidate();
            });
        });
        let output = line.sink.output.lock();
        output.unwrap_or_else(PoisonError::into_inner).packets = None;
        match status {
            0 => Ok(()),
            status => Err(encoder_error("VTCompressionSessionCompleteFrames", status)),
        }
    }
}

impl Drop for VideoEncoder {
    fn drop(&mut self) {
        let _ = self.end();
    }
}

/// The codecs the engine encodes, as VideoToolbox names them.
const CODECS: [(VideoCodec, CMVideoCodecType); 3] = [
    (VideoCodec::H264, kCMVideoCodecType_H264),
    (VideoCodec::Hevc, kCMVideoCodecType_HEVC),
    (VideoCodec::Av1, kCMVideoCodecType_AV1),
];

fn codec_type(codec: VideoCodec) -> CMVideoCodecType {
    let found = CODECS.iter().find(|(known, _)| *known == codec);
    found.map_or(kCMVideoCodecType_H264, |(_, kind)| *kind)
}

/// The H.264, HEVC and AV1 encoders of this machine, hardware first, H.264 first among each.
pub(crate) fn video_encoders(_gpu: &Gpu) -> Vec<Encoder> {
    let listed = autoreleasepool(|_| listed_encoders());
    listed.into_iter().map(|(_, encoder)| encoder).collect()
}

/// What VideoToolbox lists for the engine's codecs, in the order of [`video_encoders`].
fn listed_encoders() -> Vec<(VideoCodec, Encoder)> {
    let mut list = ptr::null();
    // SAFETY: the out pointer is valid; the list that comes back is owned by the caller, and
    // it is an array of dictionaries with string keys.
    let list: CFRetained<CFArray<CFDictionary<CFString, CFType>>> = unsafe {
        let status = VTCopyVideoEncoderList(None, NonNull::from(&mut list));
        match NonNull::new(list.cast_mut()).filter(|_| status == 0) {
            Some(list) => CFRetained::cast_unchecked(CFRetained::from_raw(list)),
            None => return Vec::new(),
        }
    };
    // SAFETY: constants of VideoToolbox.
    let (codec, id, name, hardware) = unsafe {
        (
            kVTVideoEncoderList_CodecType,
            kVTVideoEncoderList_EncoderID,
            kVTVideoEncoderList_DisplayName,
            kVTVideoEncoderList_IsHardwareAccelerated,
        )
    };
    let text = |value: CFRetained<CFType>| Some(value.downcast_ref::<CFString>()?.to_string());
    let mut encoders: Vec<(usize, VideoCodec, Encoder)> = list
        .iter()
        .filter_map(|encoder| {
            let codec = encoder.get(codec)?.downcast_ref::<CFNumber>()?.as_i64()?;
            let known = |(_, kind): &(VideoCodec, CMVideoCodecType)| i64::from(*kind) == codec;
            let rank = CODECS.iter().position(known)?;
            let hardware = encoder.get(hardware);
            let hardware =
                hardware.and_then(|value| Some(value.downcast_ref::<CFBoolean>()?.as_bool()));
            let encoder = Encoder {
                id: text(encoder.get(id)?)?,
                name: text(encoder.get(name)?)?,
                hardware: hardware.unwrap_or(false),
            };
            Some((rank, CODECS[rank].0, encoder))
        })
        .collect();
    // Stable: within each kind and codec the system's order stays.
    encoders.sort_by_key(|(rank, _, encoder)| (!encoder.hardware, *rank));
    let encoders = encoders.into_iter();
    encoders
        .map(|(_, codec, encoder)| (codec, encoder))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::super::super::{Fill, Quad};
    use super::*;
    use crate::CanvasKind;

    /// Encodes `frames` frames of one colour, and returns whether the encoder was a hardware
    /// one and what it sent.
    fn encode(settings: &VideoSettings, frames: i64) -> (bool, Vec<Encoded>) {
        encode_with_keyframes_at(settings, frames, &[])
    }

    /// As [`encode`], and asks for a keyframe before each of the frames `requested`.
    fn encode_with_keyframes_at(
        settings: &VideoSettings,
        frames: i64,
        requested: &[i64],
    ) -> (bool, Vec<Encoded>) {
        let gpu = Gpu::new().expect("a Metal device");
        let canvas = gpu.canvas(settings.size).expect("a canvas");
        let (width, height) = (settings.size.width as f32, settings.size.height as f32);
        let quad = Quad {
            fill: Fill::Color([0.2, 0.4, 0.6, 1.0]),
            corners: [[0.0, 0.0], [width, 0.0], [width, height], [0.0, height]],
            uv: [0.0, 0.0, 1.0, 1.0],
            opacity: 1.0,
            shape: crate::Shape::default(),
        };
        let (packets, sent) = mpsc::channel();
        let mut encoder = VideoEncoder::new(&gpu, settings, packets).expect("an encoder");
        let hardware = encoder.hardware();
        let frame_nanos = 1_000_000_000 / i64::from(settings.fps);
        for frame in 0..frames {
            gpu.compose(&canvas, std::slice::from_ref(&quad));
            if requested.contains(&frame) {
                encoder.request_keyframe();
            }
            // The render thread would skip the frame; here every frame is wanted.
            let asked = Instant::now();
            while encoder
                .encode(&gpu, &canvas, frame * frame_nanos)
                .expect("the frame is taken")
                != Taken::Encoded
            {
                assert!(
                    asked.elapsed() < Duration::from_secs(5),
                    "the encoder never has room"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        encoder.finish().expect("the encoder finishes");
        // `finish` closed the channel, so this ends.
        (hardware, sent.iter().collect())
    }

    /// Checks that `sent` is one header and then `frames` packets in order, each at its own
    /// time and with every NAL unit behind its length, and returns the indices of the keyframes.
    fn keyframes(sent: Vec<Encoded>, frames: i64, frame_nanos: i64) -> Vec<usize> {
        let mut sent = sent.into_iter();
        let Some(Encoded::Header { codec, config }) = sent.next() else {
            panic!("the header comes first");
        };
        match codec {
            // Version 1, High profile, four-byte NAL lengths.
            VideoCodec::H264 => assert_eq!((config[0], config[1], config[4]), (1, 100, 0xFF)),
            // Version 1, Main profile (in the high tier from the software encoder), four-byte
            // NAL lengths.
            _ => assert_eq!((config[0], config[1] & 0x1F, config[21] & 3), (1, 1, 3)),
        }

        let packets: Vec<Packet> = sent
            .map(|encoded| match encoded {
                Encoded::Packet(packet) => packet,
                _ => panic!("one header only, and nothing but video"),
            })
            .collect();
        let times: Vec<i64> = packets.iter().map(|packet| packet.pts_nanos).collect();
        let expected: Vec<i64> = (0..frames).map(|frame| frame * frame_nanos).collect();
        assert_eq!(times, expected, "every frame, in order, at its own time");
        for packet in &packets {
            // The lengths of the NAL units add up to the packet.
            let mut rest = &packet.data[..];
            while let Some((length, units)) = rest.split_first_chunk::<4>() {
                rest = &units[u32::from_be_bytes(*length) as usize..];
            }
            assert!(rest.is_empty() && !packet.data.is_empty());
            // What VideoToolbox calls a sync sample is what the bitstream says is a keyframe:
            // an IDR slice in H.264, an IRAP slice in HEVC.
            let keyframe = bitstream::is_keyframe(codec, &packet.data);
            assert_eq!(packet.keyframe, keyframe, "{codec:?}");
        }
        let keyframes = (0..packets.len()).filter(|index| packets[*index].keyframe);
        keyframes.collect()
    }

    #[test]
    fn a_bitrate_set_while_encoding_holds_from_then_on() {
        let settings = VideoSettings {
            canvas: CanvasKind::Horizontal,
            codec: VideoCodec::H264,
            size: CanvasSize {
                width: 1280,
                height: 720,
            },
            fps: 30,
            kbps: 4000,
            constant_bitrate: true,
            keyframe_seconds: 1,
            preset: EncoderPreset::Quality,
            hardware: true,
            scale: crate::media::ScaleFilter::Lanczos,
        };
        let gpu = Gpu::new().expect("a Metal device");
        let canvas = gpu.canvas(settings.size).expect("a canvas");
        let (packets, sent) = mpsc::channel();
        let mut encoder = VideoEncoder::new(&gpu, &settings, packets).expect("an encoder");
        let frame_nanos = 1_000_000_000 / 30;
        for frame in 0..180_i64 {
            if frame == 90 {
                encoder.set_bitrate(1000);
            }
            let quad = Quad {
                fill: Fill::Color([(frame % 7) as f32 / 7.0, 0.4, 0.6, 1.0]),
                corners: [[0.0, 0.0], [1280.0, 0.0], [1280.0, 720.0], [0.0, 720.0]],
                uv: [0.0, 0.0, 1.0, 1.0],
                opacity: 1.0,
                shape: crate::Shape::default(),
            };
            gpu.compose(&canvas, std::slice::from_ref(&quad));
            while encoder.encode(&gpu, &canvas, frame * frame_nanos).unwrap() != Taken::Encoded {
                std::thread::sleep(Duration::from_millis(1));
            }
            // In real time, as the render thread hands frames over.
            std::thread::sleep(Duration::from_millis(5));
        }
        encoder.finish().unwrap();
        // The kilobits of the second from frame `from` on.
        let packets: Vec<Packet> = sent
            .iter()
            .filter_map(|encoded| match encoded {
                Encoded::Packet(packet) => Some(packet),
                _ => None,
            })
            .collect();
        let kbits = |from: i64| {
            let second = from * frame_nanos..(from + 30) * frame_nanos;
            let bytes = packets
                .iter()
                .filter(|packet| second.contains(&packet.pts_nanos));
            bytes.map(|packet| packet.data.len()).sum::<usize>() * 8 / 1000
        };
        let (before, after) = (kbits(45), kbits(140));
        assert!(before > 2500, "{before} kbit in a second at 4000 kbps");
        assert!(after < 1600, "{after} kbit in a second at 1000 kbps");
    }

    #[test]
    fn the_software_encoder_sends_a_header_and_then_every_frame_in_order() {
        let settings = VideoSettings {
            canvas: CanvasKind::Horizontal,
            codec: VideoCodec::H264,
            size: CanvasSize {
                width: 640,
                height: 360,
            },
            fps: 30,
            kbps: 1000,
            constant_bitrate: false,
            keyframe_seconds: 1,
            preset: EncoderPreset::Performance,
            hardware: false,
            scale: crate::media::ScaleFilter::Lanczos,
        };
        let (hardware, sent) = encode(&settings, 45);
        assert!(!hardware, "a software encoder was asked for");
        assert_eq!(keyframes(sent, 45, 33_333_333), [0, 30], "one every second");
    }

    #[test]
    fn the_software_encoder_holds_a_constant_bitrate_on_a_picture_that_needs_none() {
        let settings = VideoSettings {
            canvas: CanvasKind::Horizontal,
            codec: VideoCodec::H264,
            size: CanvasSize {
                width: 1280,
                height: 720,
            },
            fps: 30,
            kbps: 4000,
            constant_bitrate: true,
            keyframe_seconds: 1,
            preset: EncoderPreset::Balanced,
            hardware: false,
            scale: crate::media::ScaleFilter::Lanczos,
        };
        // One colour: the encoder alone would send next to nothing.
        let (hardware, sent) = encode(&settings, 90);
        assert!(!hardware, "a software encoder was asked for");
        let bytes = sent.iter().map(|encoded| match encoded {
            Encoded::Packet(packet) => packet.data.len(),
            _ => 0,
        });
        let kbits = bytes.sum::<usize>() * 8 / 1000 / 3;
        assert!(
            (3600..=4100).contains(&kbits),
            "{kbits} kbit a second at 4000 kbps"
        );
        // The filling is NAL units like the rest, and no frame became a keyframe by it.
        assert_eq!(keyframes(sent, 90, 33_333_333), [0, 30, 60]);
    }

    #[test]
    fn the_default_encoder_takes_a_constant_bitrate_and_leaves_the_keyframes_to_itself() {
        let settings = VideoSettings {
            canvas: CanvasKind::Horizontal,
            codec: VideoCodec::H264,
            size: CanvasSize {
                width: 1280,
                height: 720,
            },
            fps: 60,
            kbps: 4000,
            constant_bitrate: true,
            keyframe_seconds: 0,
            preset: EncoderPreset::Quality,
            hardware: true,
            scale: crate::media::ScaleFilter::Lanczos,
        };
        // Hardware where the machine has it; either way the stream is the same.
        let (_, sent) = encode(&settings, 90);
        assert_eq!(keyframes(sent, 90, 16_666_666).first(), Some(&0));
    }

    #[test]
    fn hevc_comes_with_its_record_and_the_record_built_from_its_sets_says_the_same() {
        let mut settings = VideoSettings {
            canvas: CanvasKind::Horizontal,
            codec: VideoCodec::Hevc,
            size: CanvasSize {
                width: 1280,
                height: 720,
            },
            fps: 30,
            kbps: 2000,
            constant_bitrate: true,
            keyframe_seconds: 1,
            preset: EncoderPreset::Balanced,
            hardware: true,
            scale: crate::media::ScaleFilter::Lanczos,
        };
        for hardware in [true, false] {
            settings.hardware = hardware;
            let (used, sent) = encode(&settings, 45);
            let Some(Encoded::Header { codec, config }) = sent.first() else {
                panic!("the header comes first");
            };
            assert_eq!(*codec, VideoCodec::Hevc);
            let record = config.clone();
            assert_eq!(keyframes(sent, 45, 33_333_333), [0, 30], "{hardware}");

            // VideoToolbox's `hvcC` holds one VPS, one SPS and one PPS, and the record this
            // engine builds from them (as the Windows encoders need it) is VideoToolbox's.
            let sets = bitstream::in_band(VideoCodec::Hevc, &record).expect("parameter sets");
            let mut units = Vec::new();
            let mut rest = &sets[..];
            while let Some((length, after)) = rest.split_first_chunk::<4>() {
                let (unit, after) = after.split_at(u32::from_be_bytes(*length) as usize);
                units.push(unit);
                rest = after;
            }
            let kinds: Vec<u8> = units.iter().map(|unit| (unit[0] >> 1) & 0x3F).collect();
            assert_eq!(kinds, [32, 33, 34], "a VPS, an SPS and a PPS");
            let built = bitstream::hevc_config(units[0], units[1], units[2]).expect("a record");
            println!(
                "hevc, hardware {used}: VideoToolbox's record {record:02X?}\nbuilt from its \
                 sets {built:02X?}"
            );
            // But for one bit: VideoToolbox leaves temporalIdNested 0 ("may or may not")
            // where its SPS says that the layers nest.
            assert_eq!(built[21] & 4, 4);
            let mut nested = record.clone();
            nested[21] |= 4;
            assert_eq!(built, nested);
        }
    }

    #[test]
    fn av1_is_encoded_where_the_system_lists_an_encoder_and_unsupported_where_not() {
        let listed = listed_encoders();
        let has = listed.iter().any(|(codec, _)| *codec == VideoCodec::Av1);
        let names: Vec<_> = listed.iter().map(|(_, encoder)| &encoder.name).collect();
        println!("VideoToolbox lists {names:?}; an AV1 encoder: {has}");
        assert!(
            listed.iter().any(|(codec, _)| *codec == VideoCodec::Hevc),
            "every Mac the engine runs on encodes HEVC"
        );
        let settings = VideoSettings {
            canvas: CanvasKind::Horizontal,
            codec: VideoCodec::Av1,
            size: CanvasSize {
                width: 640,
                height: 360,
            },
            fps: 30,
            kbps: 1000,
            constant_bitrate: false,
            keyframe_seconds: 1,
            preset: EncoderPreset::Balanced,
            hardware: true,
            scale: crate::media::ScaleFilter::Lanczos,
        };
        let gpu = Gpu::new().expect("a Metal device");
        let (packets, _sent) = mpsc::channel();
        let started = VideoEncoder::new(&gpu, &settings, packets);
        match started {
            Ok(_) => assert!(has),
            Err(MediaError::Unsupported(_)) => assert!(!has),
            Err(error) => panic!("{error}"),
        }
    }

    #[test]
    fn a_requested_keyframe_is_the_next_frame() {
        // Ten seconds between keyframes: within this second only the first frame is one by
        // itself.
        let mut settings = VideoSettings {
            canvas: CanvasKind::Horizontal,
            codec: VideoCodec::H264,
            size: CanvasSize {
                width: 640,
                height: 360,
            },
            fps: 30,
            kbps: 1000,
            constant_bitrate: false,
            keyframe_seconds: 10,
            preset: EncoderPreset::Balanced,
            hardware: true,
            scale: crate::media::ScaleFilter::Lanczos,
        };
        for (codec, hardware) in [
            (VideoCodec::H264, true),
            (VideoCodec::H264, false),
            (VideoCodec::Hevc, true),
            (VideoCodec::Hevc, false),
        ] {
            (settings.codec, settings.hardware) = (codec, hardware);
            let (_, sent) = encode_with_keyframes_at(&settings, 30, &[]);
            let found = keyframes(sent, 30, 33_333_333);
            assert_eq!(found, [0], "{codec:?}, hardware: {hardware}");
            let (_, sent) = encode_with_keyframes_at(&settings, 30, &[7, 19, 20]);
            let found = keyframes(sent, 30, 33_333_333);
            assert_eq!(found, [0, 7, 19, 20], "{codec:?}, hardware: {hardware}");
        }
    }
}
