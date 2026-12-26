//! H.264, HEVC and AV1 through Media Foundation: the hardware encoder of the graphics adapter
//! (`hardware`: one code path for NVENC, AMF and Quick Sync, and for the three codecs), and for
//! H.264 Microsoft's software encoder for a machine without one or a user who asks for it
//! (`software`). HEVC and AV1 have no software encoder here: Windows has none for AV1, and its
//! HEVC encoder is an extension from the Store that a machine may not have.
//!
//! Here is what the two share: how an encoder is told its picture, bitrate and keyframes, and
//! how what it produces becomes the packets the engine writes.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::time::Duration;

use windows::Win32::Foundation::{VARIANT_FALSE, VARIANT_TRUE};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonMaxBitRate,
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonQualityVsSpeed,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount,
    CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode,
    ICodecAPI, IMFMediaType, IMFTransform, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_MPEG2_PROFILE,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_MT_TRANSFER_FUNCTION, MF_MT_VIDEO_NOMINAL_RANGE,
    MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFNominalRange_16_235, MFSampleExtension_CleanPoint,
    MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFVideoFormat_AV1, MFVideoFormat_H264, MFVideoFormat_HEVC,
    MFVideoFormat_NV12, MFVideoInterlace_Progressive, MFVideoPrimaries_BT709, MFVideoTransFunc_709,
    MFVideoTransferMatrix_BT709, eAVEncAV1VProfile_Main_420_8, eAVEncCommonRateControlMode_CBR,
    eAVEncCommonRateControlMode_PeakConstrainedVBR, eAVEncH264VProfile_High,
    eAVEncH265VProfile_Main_420_8,
};
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_UI4};
use windows::core::{GUID, Interface};

use super::MediaFoundation;
use super::gpu::{Canvas, Gpu};
use super::hardware::{self, Hardware};
use super::software::{self, Software};
use crate::media::{Encoded, MediaError, Packet, Taken, VideoSettings, bitstream};
use crate::{Encoder, VideoCodec};

/// How long an encoder gets to hand out its last packets, and to answer at all.
pub(super) const PATIENCE: Duration = Duration::from_secs(5);

/// The codecs the engine encodes, H.264 first.
const CODECS: [VideoCodec; 3] = [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1];

/// What a codec is called in a name or a message.
pub(super) fn codec_name(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::H264 => "H.264",
        VideoCodec::Hevc => "HEVC",
        VideoCodec::Av1 => "AV1",
    }
}

/// What an encoder of `codec` produces, as Media Foundation names it.
pub(super) fn subtype(codec: VideoCodec) -> GUID {
    match codec {
        VideoCodec::H264 => MFVideoFormat_H264,
        VideoCodec::Hevc => MFVideoFormat_HEVC,
        VideoCodec::Av1 => MFVideoFormat_AV1,
    }
}

pub(super) fn failed(call: &'static str) -> impl FnOnce(windows::core::Error) -> MediaError {
    move |error| MediaError::Encoder(format!("{call}: {error}"))
}

/// What an encoder is set up for.
#[derive(Clone, Copy)]
pub(super) struct Plan {
    /// The picture in pixels. Even: 4:2:0 has whole chroma samples only for even sizes.
    pub size: (u32, u32),
    pub fps: u32,
    /// Bits a second.
    pub bits: u32,
    /// The length of a frame in 100 ns.
    pub duration: i64,
}

impl Plan {
    pub(super) fn of(settings: &VideoSettings) -> Self {
        let fps = settings.fps.max(1);
        Self {
            size: (
                (settings.size.width & !1).max(2),
                (settings.size.height & !1).max(2),
            ),
            fps,
            bits: settings.kbps.saturating_mul(1000),
            duration: 10_000_000 / i64::from(fps),
        }
    }
}

/// Two 32-bit numbers in one attribute: a size, or a ratio.
fn pair(high: u32, low: u32) -> u64 {
    u64::from(high) << 32 | u64::from(low)
}

/// A media type of the plan's size and frame rate, progressive, with square pixels.
///
/// # Safety
/// Media Foundation has been started.
unsafe fn video_type(subtype: &GUID, plan: &Plan) -> windows::core::Result<IMFMediaType> {
    // SAFETY: attribute writes on a new object, with keys and values that are live locals or
    // constants.
    unsafe {
        let media = MFCreateMediaType()?;
        media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        media.SetUINT64(&MF_MT_FRAME_SIZE, pair(plan.size.0, plan.size.1))?;
        media.SetUINT64(&MF_MT_FRAME_RATE, pair(plan.fps, 1))?;
        media.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
        media.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        Ok(media)
    }
}

/// A `VARIANT` holding an unsigned number.
fn number(value: u32) -> VARIANT {
    let mut variant = VARIANT::default();
    // SAFETY: a zeroed `VARIANT` is `VT_EMPTY`; the type and the field of the union that goes
    // with it make it a number, which owns nothing.
    unsafe {
        let inner = &mut *variant.Anonymous.Anonymous;
        inner.vt = VT_UI4;
        inner.Anonymous.ulVal = value;
    }
    variant
}

/// A `VARIANT` holding a boolean.
fn boolean(value: bool) -> VARIANT {
    let mut variant = VARIANT::default();
    // SAFETY: as in `number`.
    unsafe {
        let inner = &mut *variant.Anonymous.Anonymous;
        inner.vt = VT_BOOL;
        inner.Anonymous.boolVal = if value { VARIANT_TRUE } else { VARIANT_FALSE };
    }
    variant
}

/// Tells `transform` the rate control, the keyframe interval and how much time it may spend
/// (`quality`: 0 is the fastest, 100 the best picture), and that packets leave in the order the
/// frames went in. Before the media types: an encoder reads these when its types are set.
/// NVIDIA's accepts them afterwards too, and then ignores them.
///
/// # Safety
/// `transform` is a live encoder.
pub(super) unsafe fn configure(
    transform: &IMFTransform,
    settings: &VideoSettings,
    plan: &Plan,
    quality: u32,
) {
    let Ok(codec) = transform.cast::<ICodecAPI>() else {
        return;
    };
    let set = |name: &str, key: &GUID, value: VARIANT| {
        // SAFETY: the key and the value are live for the calls. An encoder without a setting
        // has no say in it at all.
        let kept = unsafe {
            match codec.IsSupported(key) {
                Ok(()) => codec.SetValue(key, &value),
                Err(_) => Ok(()),
            }
        };
        if let Err(error) = kept {
            log::warn!("the video encoder keeps its own {name}: {error}");
        }
    };
    let mode = match settings.constant_bitrate {
        true => eAVEncCommonRateControlMode_CBR,
        false => eAVEncCommonRateControlMode_PeakConstrainedVBR,
    };
    let mode = number(mode.0 as u32);
    set("rate control", &CODECAPI_AVEncCommonRateControlMode, mode);
    bitrates(&set, settings.constant_bitrate, plan.bits);
    if settings.keyframe_seconds > 0 {
        let frames = number(settings.keyframe_seconds.saturating_mul(plan.fps));
        set("keyframe interval", &CODECAPI_AVEncMPVGOPSize, frames);
    }
    // No B-frames, and no frames held back to look ahead.
    let none = number(0);
    set(
        "B-frame count",
        &CODECAPI_AVEncMPVDefaultBPictureCount,
        none,
    );
    // Kept for recordings too: without it NVENC cost a fifth more for the same bitrate.
    set("latency mode", &CODECAPI_AVLowLatencyMode, boolean(true));
    let quality = number(quality);
    set("quality", &CODECAPI_AVEncCommonQualityVsSpeed, quality);
}

/// The bitrate, the peak and the buffer of an encoder whose rate control is constant or not,
/// told with `set`: at its start, and again while it runs.
fn bitrates(set: &impl Fn(&str, &GUID, VARIANT), constant: bool, bits: u32) {
    let peak = peak(constant, bits);
    set("bitrate", &CODECAPI_AVEncCommonMeanBitRate, number(bits));
    set(
        "peak bitrate",
        &CODECAPI_AVEncCommonMaxBitRate,
        number(peak),
    );
    // Half a second's worth, in bytes for H.264 and HEVC (see [`buffer`]).
    set(
        "buffer size",
        &CODECAPI_AVEncCommonBufferSize,
        number(buffer(bits)),
    );
}

/// The encoder's buffer for `bits` a second, in bytes: what it may send above the bitrate for a
/// while, to make up below it later. Without one NVIDIA's encoder picks its own, and at its
/// slower settings that one held CBR 6000 to 2800-4200 kbps on a moving desktop. A second's
/// worth let a group of pictures of two seconds alternate a second above the bitrate and one
/// below (measured on noise at CBR 6000: 5200-6700 kbps a second); half a second's held it to
/// 5700-6700 and changed nothing on ordinary content. The encoder writes no filler: a still
/// picture still comes out below the bitrate.
fn buffer(bits: u32) -> u32 {
    bits / 16
}

/// The most bits a second an encoder sends: variable is around the bitrate asked for, up to
/// half as much again.
fn peak(constant: bool, bits: u32) -> u32 {
    match constant {
        true => bits,
        false => bits.saturating_add(bits / 2),
    }
}

/// Holds an encoder to its peak bitrate where its own rate control cannot: on a picture that
/// costs more than the peak even at the coarsest quantizer the codec has (QP 51 for H.264:
/// full-frame noise at 1080p60 came out of NVIDIA's encoder at 55 Mbps for CBR 6000), the
/// frames that would overfill the encoder's [`buffer`] are not encoded. A buffer of that size
/// that drains at the peak rate, filled with what the encoder sent: an encoder that keeps to
/// its bitrate never fills it, so it costs no frame of ordinary content.
#[derive(Debug)]
pub(super) struct Budget {
    /// The peak, in bytes a second.
    rate: u64,
    /// The buffer's size, in bytes.
    size: u64,
    /// What is in the buffer, in bytes.
    level: u64,
    /// The bytes sent so far, as `spent` said last.
    counted: u64,
    /// The timestamp of the frame looked at last.
    last: Option<i64>,
}

impl Budget {
    pub(super) fn new(constant: bool, bits: u32) -> Self {
        let peak = peak(constant, bits);
        Self {
            rate: u64::from(peak / 8),
            size: u64::from(buffer(peak)),
            level: 0,
            counted: 0,
            last: None,
        }
    }

    /// From the next frame on, the encoder's bitrate is `bits`.
    pub(super) fn set_bitrate(&mut self, constant: bool, bits: u32) {
        let peak = peak(constant, bits);
        (self.rate, self.size) = (u64::from(peak / 8), u64::from(buffer(peak)));
    }

    /// Whether the frame shown at `pts_nanos` may be encoded, when the encoder has sent `spent`
    /// bytes in all. Packets come out a few frames after theirs went in: the buffer can run
    /// over by that much.
    pub(super) fn allows(&mut self, spent: u64, pts_nanos: i64) -> bool {
        self.level += spent.saturating_sub(self.counted);
        self.counted = spent;
        let since = self
            .last
            .map_or(0, |last| pts_nanos.saturating_sub(last).max(0));
        self.last = Some(pts_nanos);
        let drained = u128::from(self.rate) * since as u128 / 1_000_000_000;
        self.level = self
            .level
            .saturating_sub(drained.try_into().unwrap_or(u64::MAX));
        self.level <= self.size
    }
}

/// Makes a running `transform` encode at `kbps` from about its next frame on, in the rate
/// control it has: a stream that is congested. NVIDIA's encoder takes it (measured: asked down
/// from CBR 6000 to 3000 kbps, it sent 3060).
///
/// # Safety
/// As for [`force_keyframe`].
pub(super) unsafe fn change_bitrate(transform: &IMFTransform, constant: bool, kbps: u32) {
    let Ok(codec) = transform.cast::<ICodecAPI>() else {
        return;
    };
    let set = |name: &str, key: &GUID, value: VARIANT| {
        // SAFETY: a setting of a live encoder, with a value that lives for the call.
        if let Err(error) = unsafe { codec.SetValue(key, &value) } {
            log::warn!("the video encoder keeps its {name} while it runs: {error}");
        }
    };
    bitrates(&set, constant, kbps.saturating_mul(1000));
}

/// Sets what `transform` produces (`codec`: H.264 in the High profile, HEVC or AV1 in their Main
/// profile, 4:2:0 at 8 bits) and what it is given (NV12 in BT.709, limited range: what the
/// conversion from the canvas writes), and returns the latter. The output type first: an
/// encoder offers its input types only after it.
///
/// # Safety
/// `transform` is a live encoder and Media Foundation has been started.
pub(super) unsafe fn set_types(
    transform: &IMFTransform,
    (input, output): (u32, u32),
    plan: &Plan,
    codec: VideoCodec,
) -> Result<IMFMediaType, MediaError> {
    // The attribute is the profile of every codec, whatever its name says.
    let profile = match codec {
        VideoCodec::H264 => eAVEncH264VProfile_High.0,
        VideoCodec::Hevc => eAVEncH265VProfile_Main_420_8.0,
        VideoCodec::Av1 => eAVEncAV1VProfile_Main_420_8.0,
    };
    // SAFETY: attribute writes and calls on live objects.
    unsafe {
        video_type(&subtype(codec), plan)
            .and_then(|media| {
                media.SetUINT32(&MF_MT_AVG_BITRATE, plan.bits)?;
                media.SetUINT32(&MF_MT_MPEG2_PROFILE, profile as u32)?;
                transform.SetOutputType(output, &media, 0)
            })
            .map_err(failed("SetOutputType"))?;
        video_type(&MFVideoFormat_NV12, plan)
            .and_then(|media| {
                media.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
                media.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
                media.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
                media.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
                transform.SetInputType(input, &media, 0)?;
                Ok(media)
            })
            .map_err(failed("SetInputType"))
    }
}

/// The numbers of a transform's input and output stream.
///
/// # Safety
/// `transform` is a live transform.
pub(super) unsafe fn streams(transform: &IMFTransform) -> (u32, u32) {
    let (mut input, mut output) = ([0_u32], [0_u32]);
    // SAFETY: both arrays have the one element asked for. Not implemented means the streams
    // are numbered from 0.
    let _ = unsafe { transform.GetStreamIDs(&mut input, &mut output) };
    (input[0], output[0])
}

/// Makes the next frame `transform` is given a keyframe.
///
/// # Safety
/// `transform` is a live encoder, and no other thread is handing it a frame meanwhile unless
/// it is made for that.
pub(super) unsafe fn force_keyframe(transform: &IMFTransform) {
    // SAFETY: a setting of a live encoder, with a value that lives for the call.
    let forced = unsafe {
        transform
            .cast::<ICodecAPI>()
            .and_then(|codec| codec.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &number(1)))
    };
    if let Err(error) = forced {
        log::warn!("the video encoder makes no keyframe on request: {error}");
    }
}

/// The timestamp `encode` got for the frame whose packet says `time` (100 ns). `inside` holds
/// the timestamps of the frames in the encoder, oldest first: Media Foundation counts in
/// 100 ns and would round them.
pub(super) fn exact_pts(inside: &mut VecDeque<i64>, time: i64) -> i64 {
    // A frame the encoder dropped has no packet.
    while inside.front().is_some_and(|pts| pts / 100 < time) {
        inside.pop_front();
    }
    match inside.front() {
        Some(pts) if pts / 100 == time => inside.pop_front().unwrap_or(time * 100),
        _ => time * 100,
    }
}

/// The way out of an encoder: takes what the transform has encoded and sends it on as the
/// engine's packets.
pub(super) struct Packets {
    transform: IMFTransform,
    /// The transform's output stream.
    stream: u32,
    packets: Sender<Encoded>,
    /// What the transform encodes.
    codec: VideoCodec,
    header_sent: bool,
    /// The timestamp of the last packet, in 100 ns, to notice an encoder that reorders.
    last: i64,
    /// The bytes of every packet sent, for the [`Budget`].
    spent: Arc<AtomicU64>,
}

impl Packets {
    pub(super) fn new(
        transform: IMFTransform,
        stream: u32,
        packets: Sender<Encoded>,
        codec: VideoCodec,
        spent: Arc<AtomicU64>,
    ) -> Self {
        Self {
            transform,
            stream,
            packets,
            codec,
            header_sent: false,
            last: i64::MIN,
            spent,
        }
    }

    /// Takes one packet out of the transform and sends it on; `exact` gives the timestamp
    /// `encode` got for a packet's time in 100 ns. `Ok(false)` when the transform has nothing
    /// until it gets another frame.
    pub(super) fn take(
        &mut self,
        exact: &mut dyn FnMut(i64) -> i64,
    ) -> windows::core::Result<bool> {
        // SAFETY: `ProcessOutput` gets one buffer description, which it fills; the sample and
        // the events it may hold are taken out of it exactly once. A locked buffer is read for
        // its current length and unlocked before it is released.
        unsafe {
            let info = self.transform.GetOutputStreamInfo(self.stream)?;
            let provides = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
            // Hardware encoders bring their own samples; one that does not gets memory.
            let ours = if info.dwFlags & provides == 0 {
                let sample = MFCreateSample()?;
                sample.AddBuffer(&MFCreateMemoryBuffer(info.cbSize)?)?;
                Some(sample)
            } else {
                None
            };
            let mut output = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: self.stream,
                pSample: ManuallyDrop::new(ours),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0;
            let produced = self.transform.ProcessOutput(0, &mut output, &mut status);
            let sample = ManuallyDrop::take(&mut output[0].pSample);
            drop(ManuallyDrop::take(&mut output[0].pEvents));
            match produced {
                Ok(()) => {}
                Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    // The encoder settled its output format: take what it offers.
                    let media = self.transform.GetOutputAvailableType(self.stream, 0)?;
                    self.transform.SetOutputType(self.stream, &media, 0)?;
                    return Ok(true);
                }
                Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
                Err(error) => return Err(error),
            }
            let Some(sample) = sample else {
                return Ok(true);
            };
            let time = sample.GetSampleTime()?;
            // What the encoder says of the sample: decoding can start at it.
            let clean = sample.GetUINT32(&MFSampleExtension_CleanPoint) == Ok(1);
            let buffer = sample.ConvertToContiguousBuffer()?;
            let mut bytes = std::ptr::null_mut();
            let mut length = 0;
            buffer.Lock(&mut bytes, None, Some(&mut length))?;
            let stream = std::slice::from_raw_parts(bytes, length as usize);
            let mut data = Vec::with_capacity(stream.len());
            let sets = bitstream::packet(self.codec, stream, &mut data);
            let _ = buffer.Unlock();
            self.send(time, exact(time), data, sets, clean);
            Ok(true)
        }
    }

    /// Sends the packet of the frame shown at `time` (100 ns), after the header when it is the
    /// first. `sets` are the parameter sets that came with it, and `clean` is whether the
    /// encoder marked the sample as a place to start decoding.
    fn send(
        &mut self,
        time: i64,
        pts_nanos: i64,
        data: Vec<u8>,
        sets: bitstream::ParameterSets,
        clean: bool,
    ) {
        if time < self.last {
            log::warn!("the video encoder reorders frames: its packets are out of order");
        }
        self.last = time;
        let codec = self.codec;
        if !self.header_sent {
            // The sets of the stream, or of an encoder that keeps them out of it.
            let config = bitstream::config(codec, &sets)
                .or_else(|| bitstream::config(codec, &self.sequence_header()));
            let Some(config) = config else {
                log::warn!("the video encoder sent a frame before its parameter sets");
                return;
            };
            self.header_sent = true;
            let _ = self.packets.send(Encoded::Header { codec, config });
        }
        if data.is_empty() {
            return;
        }
        // H.264 and HEVC say it in their slices. An AV1 key frame comes with a sequence header,
        // unless the encoder keeps that out of its stream: then its mark is all there is.
        let keyframe = bitstream::is_keyframe(codec, &data) || (codec == VideoCodec::Av1 && clean);
        self.spent.fetch_add(data.len() as u64, Ordering::Relaxed);
        // The receiver is gone when the file could not be written; the encoder is stopped then.
        let _ = self.packets.send(Encoded::Packet(Packet {
            data,
            pts_nanos,
            keyframe,
        }));
    }

    /// The parameter sets of an encoder that keeps them out of its stream: Annex B for H.264
    /// and HEVC, the sequence header OBU for AV1.
    fn sequence_header(&self) -> bitstream::ParameterSets {
        // SAFETY: reads a blob attribute into a buffer of the size the attribute has.
        let header = unsafe {
            self.transform
                .GetOutputCurrentType(self.stream)
                .and_then(|media| {
                    let size = media.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER)?;
                    let mut header = vec![0; size as usize];
                    media.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut header, None)?;
                    Ok(header)
                })
        };
        bitstream::packet(self.codec, &header.unwrap_or_default(), &mut Vec::new())
    }
}

/// A running encoder. `Send`.
pub(crate) struct VideoEncoder {
    kind: Kind,
    budget: Budget,
    /// The bytes it has sent, counted where the packets leave.
    spent: Arc<AtomicU64>,
    constant: bool,
}

enum Kind {
    Hardware(Box<Hardware>),
    Software(Box<Software>),
}

impl VideoEncoder {
    /// Starts an encoder that sends what it produces to `packets`: one `Encoded::Header`, then
    /// the packets in presentation order. The kind `settings` ask for, or the other one when
    /// that does not start; [`VideoEncoder::hardware`] says which it became. That is H.264:
    /// HEVC and AV1 are the graphics adapter's encoder or [`MediaError::Unsupported`], which
    /// the outputs answer with H.264.
    pub(crate) fn new(
        gpu: &Gpu,
        settings: &VideoSettings,
        packets: Sender<Encoded>,
    ) -> Result<Self, MediaError> {
        let spent = Arc::new(AtomicU64::new(0));
        let encoder = |kind| Self {
            kind,
            budget: Budget::new(
                settings.constant_bitrate,
                settings.kbps.saturating_mul(1000),
            ),
            spent: Arc::clone(&spent),
            constant: settings.constant_bitrate,
        };
        let hardware = |packets| {
            let hardware = Hardware::new(gpu, settings, packets, Arc::clone(&spent));
            hardware.map(|hardware| encoder(Kind::Hardware(Box::new(hardware))))
        };
        if settings.codec != VideoCodec::H264 {
            return hardware(packets).map_err(|error| {
                log::warn!("{error}");
                MediaError::Unsupported(match settings.codec {
                    VideoCodec::Hevc => "a hardware HEVC encoder that starts on this adapter",
                    _ => "a hardware AV1 encoder that starts on this adapter",
                })
            });
        }
        let software = |packets| {
            let software = Software::new(gpu, settings, packets, Arc::clone(&spent));
            software.map(|software| encoder(Kind::Software(Box::new(software))))
        };
        let start = |hardware_first: bool, packets: Sender<Encoded>| match hardware_first {
            true => hardware(packets),
            false => software(packets),
        };
        start(settings.hardware, packets.clone()).or_else(|wanted| {
            let other = if settings.hardware {
                "software"
            } else {
                "hardware"
            };
            log::warn!("{wanted}; trying the {other} encoder");
            // Both failed: the one that was asked for is the one to report.
            start(!settings.hardware, packets).map_err(|error| {
                log::warn!("the {other} encoder: {error}");
                wanted
            })
        })
    }

    /// The encoder's display name.
    pub(crate) fn name(&self) -> &str {
        match &self.kind {
            Kind::Hardware(encoder) => encoder.name(),
            Kind::Software(encoder) => encoder.name(),
        }
    }

    pub(crate) fn hardware(&self) -> bool {
        matches!(self.kind, Kind::Hardware(_))
    }

    /// Queues `canvas` as the frame shown at `pts_nanos`. [`Taken::NoRoom`] when the encoder has
    /// no room for it right now, [`Taken::HeldBack`] when the frame would take it over its
    /// bitrate ([`Budget`]): the frame is skipped, never waited for. An error when the encoder
    /// or the graphics device has failed: no later frame will be encoded.
    pub(crate) fn encode(
        &mut self,
        gpu: &Gpu,
        canvas: &Canvas,
        pts_nanos: i64,
    ) -> Result<Taken, MediaError> {
        if let Some(reason) = gpu.removed() {
            let message = format!("the graphics device is gone ({reason:?})");
            return Err(MediaError::Encoder(message));
        }
        if !self
            .budget
            .allows(self.spent.load(Ordering::Relaxed), pts_nanos)
        {
            return Ok(Taken::HeldBack);
        }
        let taken = match &mut self.kind {
            Kind::Hardware(encoder) => encoder.encode(canvas, pts_nanos),
            Kind::Software(encoder) => encoder.encode(canvas, pts_nanos),
        };
        taken.map(|taken| if taken { Taken::Encoded } else { Taken::NoRoom })
    }

    /// Makes the next frame that is encoded a keyframe: for an output that joins while the
    /// encoder runs and cannot start in the middle of a group of pictures. A frame that is
    /// already waiting for the encoder may be the one.
    // The outputs that share an encoder are its first caller.
    #[allow(dead_code)]
    pub(crate) fn request_keyframe(&mut self) {
        match &mut self.kind {
            Kind::Hardware(encoder) => encoder.request_keyframe(),
            Kind::Software(encoder) => encoder.request_keyframe(),
        }
    }

    /// Encodes at `kbps` from about the next frame on: a stream that is congested.
    pub(crate) fn set_bitrate(&mut self, kbps: u32) {
        self.budget
            .set_bitrate(self.constant, kbps.saturating_mul(1000));
        match &mut self.kind {
            Kind::Hardware(encoder) => encoder.set_bitrate(kbps),
            Kind::Software(encoder) => encoder.set_bitrate(kbps),
        }
    }

    /// Encodes what is queued. Every packet has been sent when it returns.
    pub(crate) fn finish(self) -> Result<(), MediaError> {
        match self.kind {
            Kind::Hardware(encoder) => encoder.finish(),
            Kind::Software(encoder) => encoder.finish(),
        }
    }
}

/// The encoders of this machine, hardware first (H.264, then HEVC, then AV1), then the software
/// H.264 encoder.
///
/// shortcut: as the system lists them; none is started to see that it works.
pub(crate) fn video_encoders(gpu: &Gpu) -> Vec<Encoder> {
    let Ok(_media_foundation) = MediaFoundation::start() else {
        return Vec::new();
    };
    let hardware = CODECS.into_iter();
    let mut encoders: Vec<Encoder> = hardware
        .flat_map(|codec| hardware::listed(gpu, codec))
        .collect();
    encoders.extend(software::listed());
    encoders
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CanvasKind;

    #[test]
    fn a_packet_gets_the_timestamp_its_frame_came_with() {
        // Three frames of a 60 fps recording went in; Media Foundation cut their times to
        // 100 ns.
        let frames = [0, 16_666_666, 33_333_333];
        let mut inside = VecDeque::from(frames);
        assert_eq!(exact_pts(&mut inside, 0), 0);
        // The encoder dropped the second: its packet never comes.
        assert_eq!(exact_pts(&mut inside, 333_333), 33_333_333);
        assert!(inside.is_empty());
        // A packet nobody remembers: the time it says.
        assert_eq!(exact_pts(&mut inside, 500_000), 50_000_000);
    }

    #[test]
    fn an_encoder_is_planned_for_even_sizes() {
        use crate::{CanvasSize, EncoderPreset};
        let settings = VideoSettings {
            canvas: CanvasKind::Horizontal,
            codec: VideoCodec::H264,
            size: CanvasSize {
                width: 1921,
                height: 1081,
            },
            fps: 60,
            kbps: 6000,
            constant_bitrate: true,
            keyframe_seconds: 2,
            preset: EncoderPreset::Quality,
            hardware: true,
            scale: crate::media::ScaleFilter::Lanczos,
        };
        let plan = Plan::of(&settings);
        assert_eq!((plan.size, plan.fps), ((1920, 1080), 60));
        assert_eq!((plan.bits, plan.duration), (6_000_000, 166_666));
    }

    /// Runs `frames` frames of 60 fps through a budget of CBR `kbps`, with an encoder whose
    /// packet for a frame costs `cost(frame)` bytes and comes out two frames later. Returns
    /// the bytes sent in each second and the frames encoded.
    fn run(kbps: u32, frames: u32, cost: impl Fn(u32) -> u64) -> (Vec<u64>, u32) {
        let mut budget = Budget::new(true, kbps * 1000);
        let (mut spent, mut seconds, mut encoded) = (0, vec![0; frames as usize / 60], 0);
        let mut inside = VecDeque::new();
        for frame in 0..frames {
            let pts = i64::from(frame) * 1_000_000_000 / 60;
            if inside.len() == 2 {
                let (at, bytes): (u32, u64) = inside.pop_front().unwrap();
                spent += bytes;
                seconds[at as usize / 60] += bytes;
            }
            if budget.allows(spent, pts) {
                inside.push_back((frame, cost(frame)));
                encoded += 1;
            }
        }
        (seconds, encoded)
    }

    #[test]
    fn an_encoder_that_keeps_to_its_bitrate_loses_no_frame() {
        // CBR 6000 at 60 fps, a keyframe of eight frames' worth every two seconds and frames a
        // little smaller to make up for it.
        let cost = |frame: u32| {
            if frame.is_multiple_of(120) {
                100_000
            } else {
                11_800
            }
        };
        let (_, encoded) = run(6000, 1200, cost);
        assert_eq!(encoded, 1200);
    }

    #[test]
    fn frames_an_encoder_cannot_make_small_enough_are_not_encoded() {
        // Noise at the coarsest quantizer: 116 kB a frame, 55 Mbps.
        let (seconds, encoded) = run(6000, 1200, |_| 116_000);
        // After the first second, which fills the buffer, each second is the bitrate (one
        // frame is 15% of it).
        for bytes in &seconds[1..19] {
            let kbps = bytes * 8 / 1000;
            assert!((5000..=7000).contains(&kbps), "{seconds:?}");
        }
        let total: u64 = seconds[1..19].iter().sum();
        let kbps = total * 8 / 1000 / 18;
        assert!((5700..=6300).contains(&kbps), "{kbps} kbps: {seconds:?}");
        assert!((100..140).contains(&encoded), "{encoded}");
    }

    #[test]
    fn a_new_bitrate_drains_the_buffer_at_its_own_rate() {
        let second = 1_000_000_000;
        let frame = second / 60;
        // A second's worth of 6 Mbps sent at once: the buffer holds half of it.
        let mut budget = Budget::new(true, 6_000_000);
        assert!(budget.allows(0, 0));
        assert!(!budget.allows(750_000, frame));
        assert!(budget.allows(750_000, second / 2 + frame));
        // The same at 3 Mbps takes three times as long to drain.
        let mut lowered = Budget::new(true, 6_000_000);
        lowered.set_bitrate(true, 3_000_000);
        assert!(lowered.allows(0, 0));
        assert!(!lowered.allows(750_000, second));
        assert!(lowered.allows(750_000, 3 * second / 2 + frame));
        // Variable bitrate may go up to its peak, half as much again.
        let mut variable = Budget::new(false, 6_000_000);
        assert!(variable.allows(0, 0));
        assert!(variable.allows(550_000, frame));
    }
}
