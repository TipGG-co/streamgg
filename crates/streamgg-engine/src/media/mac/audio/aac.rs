//! AAC-LC with AudioToolbox: an `AudioConverter` from the mix (48 kHz `f32`, interleaved) to MPEG-4
//! AAC, the codec the system picks for that conversion.
//!
//! It encodes mono, stereo, 4.0, 5.1 and 7.1 here. AAC-LC has no channel configuration for 2.1 or
//! 4.1, and the encoder refuses them (`ChannelLayout::encoded`). AAC has its channels in another
//! order than the mix, so a surround converter is told both layouts and sorts them itself.
//!
//! The converter pulls its input through a callback. `encode` hands it the one block it has and
//! takes packets out until the callback is asked again and has nothing left: from then on the
//! converter holds no pointer into the block, which the next `encode` overwrites.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;

use objc2_audio_toolbox::{
    AudioConverterDispose, AudioConverterFillComplexBuffer, AudioConverterGetProperty,
    AudioConverterGetPropertyInfo, AudioConverterNew, AudioConverterPrimeInfo,
    AudioConverterPropertyID, AudioConverterRef, AudioConverterSetProperty,
    kAudioConverterApplicableEncodeBitRates, kAudioConverterCompressionMagicCookie,
    kAudioConverterEncodeBitRate, kAudioConverterInputChannelLayout,
    kAudioConverterOutputChannelLayout, kAudioConverterPrimeInfo,
    kAudioConverterPropertyMaximumOutputPacketSize,
};
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, AudioChannelBitmap, AudioChannelDescription, AudioChannelFlags,
    AudioChannelLayout, AudioChannelLayoutTag, AudioStreamBasicDescription,
    AudioStreamPacketDescription, AudioValueRange, kAudioChannelLayoutTag_AAC_4_0,
    kAudioChannelLayoutTag_AAC_5_1, kAudioChannelLayoutTag_AAC_7_1_B,
    kAudioChannelLayoutTag_MPEG_4_0_A, kAudioChannelLayoutTag_MPEG_5_1_A,
    kAudioChannelLayoutTag_WAVE_7_1, kAudioFormatFlagIsFloat, kAudioFormatFlagIsPacked,
    kAudioFormatLinearPCM, kAudioFormatMPEG4AAC,
};

use super::super::super::audio::{BLOCK_FRAMES, RATE};
use super::super::super::{Encoded, MediaError};
use crate::ChannelLayout;

/// `kMPEG4Object_AAC_LC`: the format flags of an AAC-LC description.
const AAC_LC: u32 = 2;

/// What the input callback returns when it has no more of the block: not an Apple status, so the
/// converter hands it back as it is.
const NO_INPUT: i32 = i32::from_be_bytes(*b"none");

/// The PCM the mix is: 48 kHz, `f32`, interleaved.
pub(super) fn pcm_format(channels: u32) -> AudioStreamBasicDescription {
    AudioStreamBasicDescription {
        mSampleRate: f64::from(RATE),
        mFormatID: kAudioFormatLinearPCM,
        mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
        mBytesPerPacket: 4 * channels,
        mFramesPerPacket: 1,
        mBytesPerFrame: 4 * channels,
        mChannelsPerFrame: channels,
        mBitsPerChannel: 32,
        mReserved: 0,
    }
}

/// AAC-LC at the mix's rate.
pub(super) fn aac_format(channels: u32) -> AudioStreamBasicDescription {
    AudioStreamBasicDescription {
        mSampleRate: f64::from(RATE),
        mFormatID: kAudioFormatMPEG4AAC,
        mFormatFlags: AAC_LC,
        mBytesPerPacket: 0,
        mFramesPerPacket: BLOCK_FRAMES as u32,
        mBytesPerFrame: 0,
        mChannelsPerFrame: channels,
        mBitsPerChannel: 0,
        mReserved: 0,
    }
}

/// The order of the channels in the mix (`audio/layout.rs`) and in AAC. `None` for mono and stereo,
/// where there is one order.
fn channel_orders(layout: ChannelLayout) -> Option<[AudioChannelLayoutTag; 2]> {
    match layout {
        // Left, right, centre, back; centre, left, right, back.
        ChannelLayout::Four => Some([
            kAudioChannelLayoutTag_MPEG_4_0_A,
            kAudioChannelLayoutTag_AAC_4_0,
        ]),
        ChannelLayout::FivePointOne => Some([
            kAudioChannelLayoutTag_MPEG_5_1_A,
            kAudioChannelLayoutTag_AAC_5_1,
        ]),
        // The mix has the back pair before the sides, like a WAVE file. The other AAC layout with
        // eight channels has its extra pair in front.
        ChannelLayout::SevenPointOne => Some([
            kAudioChannelLayoutTag_WAVE_7_1,
            kAudioChannelLayoutTag_AAC_7_1_B,
        ]),
        _ => None,
    }
}

/// Tells `converter` the order of its input or output channels.
///
/// # Safety
/// `converter` is a converter that is alive.
unsafe fn set_order(
    converter: AudioConverterRef,
    id: AudioConverterPropertyID,
    order: AudioChannelLayoutTag,
) -> i32 {
    let layout = AudioChannelLayout {
        mChannelLayoutTag: order,
        mChannelBitmap: AudioChannelBitmap(0),
        mNumberChannelDescriptions: 0,
        mChannelDescriptions: [AudioChannelDescription {
            mChannelLabel: 0,
            mChannelFlags: AudioChannelFlags(0),
            mCoordinates: [0.0; 3],
        }],
    };
    // SAFETY: the caller's promise; the property is an `AudioChannelLayout`, which is read for the
    // call only.
    unsafe {
        AudioConverterSetProperty(
            converter,
            id,
            size_of::<AudioChannelLayout>() as u32,
            NonNull::from(&layout).cast(),
        )
    }
}

fn check(what: &str, status: i32) -> Result<(), MediaError> {
    match status {
        0 => Ok(()),
        status => Err(MediaError::Platform(format!(
            "the AAC encoder: {what} failed ({status})"
        ))),
    }
}

/// Reads a property of a fixed size.
///
/// # Safety
/// `converter` is a converter that is alive, and `T` is the type of the property `id`.
unsafe fn property<T>(
    converter: AudioConverterRef,
    id: AudioConverterPropertyID,
    value: &mut T,
) -> i32 {
    let mut size = size_of::<T>() as u32;
    // SAFETY: the caller's promise; `value` has room for the `size` bytes asked for.
    unsafe {
        AudioConverterGetProperty(
            converter,
            id,
            NonNull::from(&mut size),
            NonNull::from(value).cast(),
        )
    }
}

/// The bit rate in `ranges` (single rates, or from one to another) that is nearest to `wanted`;
/// `wanted` itself when there are none.
fn nearest_bit_rate(wanted: u32, ranges: &[AudioValueRange]) -> u32 {
    let wanted = f64::from(wanted);
    let rates = ranges
        .iter()
        .filter(|range| range.mMinimum <= range.mMaximum)
        .map(|range| wanted.clamp(range.mMinimum, range.mMaximum));
    let nearest = rates.min_by(|a, b| (a - wanted).abs().total_cmp(&(b - wanted).abs()));
    nearest.unwrap_or(wanted) as u32
}

/// The bit rates `converter` encodes its formats at; none when it does not say.
fn applicable_bit_rates(converter: AudioConverterRef) -> Vec<AudioValueRange> {
    let id = kAudioConverterApplicableEncodeBitRates;
    let mut size = 0u32;
    // SAFETY: the converter is alive; only the size is asked for.
    let status =
        unsafe { AudioConverterGetPropertyInfo(converter, id, &mut size, ptr::null_mut()) };
    let count = size as usize / size_of::<AudioValueRange>();
    if status != 0 || count == 0 {
        return Vec::new();
    }
    let none = AudioValueRange {
        mMinimum: 0.0,
        mMaximum: 0.0,
    };
    let mut ranges = vec![none; count];
    let mut size = size_of_val(ranges.as_slice()) as u32;
    // SAFETY: the converter is alive, and `ranges` has room for the `size` bytes asked for,
    // which are `AudioValueRange`s.
    let status = unsafe {
        AudioConverterGetProperty(
            converter,
            id,
            NonNull::from(&mut size),
            NonNull::from(ranges.as_mut_slice()).cast(),
        )
    };
    ranges.truncate(if status == 0 {
        size as usize / size_of::<AudioValueRange>()
    } else {
        0
    });
    ranges
}

/// Reads one descriptor of an MPEG-4 ES descriptor (ISO/IEC 14496-1 §8.3.3): its tag, its body
/// and what follows it.
fn descriptor(bytes: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, mut rest) = bytes.split_first()?;
    let mut length = 0;
    // The size is up to four bytes of seven bits each; the high bit says that one follows.
    for _ in 0..4 {
        let (&byte, after) = rest.split_first()?;
        rest = after;
        length = length << 7 | usize::from(byte & 0x7f);
        if byte & 0x80 == 0 {
            break;
        }
    }
    (rest.len() >= length).then(|| (tag, &rest[..length], &rest[length..]))
}

/// The `AudioSpecificConfig` in the magic cookie of an AAC encoder: the body of the
/// `DecoderSpecificInfo` in the `DecoderConfigDescriptor` in the `ES_Descriptor`.
pub(super) fn audio_specific_config(cookie: &[u8]) -> Option<Vec<u8>> {
    const ES: u8 = 0x03;
    const DECODER_CONFIG: u8 = 0x04;
    const DECODER_SPECIFIC: u8 = 0x05;
    let (tag, body, _) = descriptor(cookie)?;
    if tag != ES {
        return None;
    }
    // The ES_ID, then flags that say which optional fields follow.
    let flags = *body.get(2)?;
    let mut skip = 3;
    if flags & 0x80 != 0 {
        skip += 2;
    }
    if flags & 0x40 != 0 {
        skip += 1 + usize::from(*body.get(skip)?);
    }
    if flags & 0x20 != 0 {
        skip += 2;
    }
    let (tag, config, _) = descriptor(body.get(skip..)?)?;
    if tag != DECODER_CONFIG {
        return None;
    }
    // Object type, stream type, buffer size, maximum and average bit rate: 13 bytes.
    let (tag, info, _) = descriptor(config.get(13..)?)?;
    (tag == DECODER_SPECIFIC).then(|| info.to_vec())
}

/// What the input callback hands the converter.
struct Input {
    block: Vec<f32>,
    channels: u32,
    /// The block was not handed over yet.
    pending: bool,
    /// No block follows: an empty callback is the end of the stream.
    finishing: bool,
}

/// The converter's input callback.
///
/// # Safety
/// `input` is the encoder's `Input`, which nothing else uses while the converter runs.
unsafe extern "C-unwind" fn supply(
    _: AudioConverterRef,
    packets: NonNull<u32>,
    data: NonNull<AudioBufferList>,
    _: *mut *mut AudioStreamPacketDescription,
    input: *mut c_void,
) -> i32 {
    // SAFETY: the caller's promise, and `packets` and `data` are the converter's to fill.
    unsafe {
        let input = &mut *input.cast::<Input>();
        if !input.pending {
            *packets.as_ptr() = 0;
            return if input.finishing { 0 } else { NO_INPUT };
        }
        input.pending = false;
        *packets.as_ptr() = BLOCK_FRAMES as u32;
        let data = data.as_ptr();
        (*data).mNumberBuffers = 1;
        (*data).mBuffers[0] = AudioBuffer {
            mNumberChannels: input.channels,
            mDataByteSize: size_of_val(input.block.as_slice()) as u32,
            mData: input.block.as_mut_ptr().cast(),
        };
        0
    }
}

/// The AAC encoder of an output.
pub(crate) struct AacEncoder {
    converter: AudioConverterRef,
    /// Boxed: its address is handed to the converter.
    input: Box<Input>,
    /// One packet; as large as the converter's largest.
    output: Vec<u8>,
    packets: Sender<Encoded>,
    /// The times of the blocks whose packets have not come out yet, oldest first.
    times: VecDeque<i64>,
    /// The time of the last block, and how many packets came out after its own: the tail of
    /// `finish`, which is stamped as the blocks that would have followed.
    last: Option<(i64, i64)>,
}

// SAFETY: an AudioConverter may be used on any thread, one call at a time; the encoder owns its
// converter and `&mut self` makes the calls one at a time.
unsafe impl Send for AacEncoder {}

impl AacEncoder {
    /// Starts an encoder of `kbps` kilobits per second for a mix in `layout`, one that
    /// `ChannelLayout::encoded` gives, that sends what it produces to `packets`: the header first,
    /// here. A rate the encoder does not have for the layout at 48 kHz (it says which; where the
    /// test ran 64 to 320 kbit/s for stereo, 160 to 768 for 5.1) becomes the nearest it has: an
    /// output without sound is worse than one at another rate.
    pub(crate) fn new(
        kbps: u32,
        layout: ChannelLayout,
        packets: Sender<Encoded>,
    ) -> Result<Self, MediaError> {
        let channels = layout.channels() as u32;
        let (pcm, aac) = (pcm_format(channels), aac_format(channels));
        let mut converter = ptr::null_mut();
        // SAFETY: both descriptions are valid for the call, and the converter is written to.
        let status = unsafe {
            AudioConverterNew(
                NonNull::from(&pcm),
                NonNull::from(&aac),
                NonNull::from(&mut converter),
            )
        };
        check("AudioConverterNew", status)?;
        // From here on `Drop` disposes of the converter.
        let mut encoder = Self {
            converter,
            input: Box::new(Input {
                block: vec![0.0; BLOCK_FRAMES * layout.channels()],
                channels,
                pending: false,
                finishing: false,
            }),
            output: Vec::new(),
            packets,
            times: VecDeque::with_capacity(16),
            last: None,
        };

        if let Some([mix, encoded]) = channel_orders(layout) {
            // SAFETY: the converter is alive.
            let status = unsafe { set_order(converter, kAudioConverterInputChannelLayout, mix) };
            check("setting the mix's channels", status)?;
            // SAFETY: as above.
            let status =
                unsafe { set_order(converter, kAudioConverterOutputChannelLayout, encoded) };
            check("setting the file's channels", status)?;
        }

        let wanted = kbps.saturating_mul(1000);
        let mut bits = nearest_bit_rate(wanted, &applicable_bit_rates(converter));
        static SAID: AtomicBool = AtomicBool::new(false);
        if bits != wanted && !SAID.swap(true, Ordering::Relaxed) {
            log::warn!(
                "the AAC encoder has no {kbps} kbit/s: {} kbit/s is used",
                bits / 1000
            );
        }
        // SAFETY: the converter is alive; the bit rate property is a `u32`.
        let status = unsafe {
            AudioConverterSetProperty(
                converter,
                kAudioConverterEncodeBitRate,
                size_of::<u32>() as u32,
                NonNull::from(&mut bits).cast(),
            )
        };
        check("setting the bit rate", status)?;

        let mut largest = 0u32;
        // SAFETY: the converter is alive; the property is a `u32`.
        let status = unsafe {
            property(
                converter,
                kAudioConverterPropertyMaximumOutputPacketSize,
                &mut largest,
            )
        };
        check("reading the largest packet", status)?;
        encoder.output = vec![0; (largest as usize).max(1)];

        let mut prime = AudioConverterPrimeInfo {
            leadingFrames: 0,
            trailingFrames: 0,
        };
        // SAFETY: the converter is alive; the property is an `AudioConverterPrimeInfo`.
        let status = unsafe { property(converter, kAudioConverterPrimeInfo, &mut prime) };
        check("reading the priming", status)?;

        let mut size = 0u32;
        // SAFETY: the converter is alive; only the size is asked for.
        let status = unsafe {
            AudioConverterGetPropertyInfo(
                converter,
                kAudioConverterCompressionMagicCookie,
                &mut size,
                ptr::null_mut(),
            )
        };
        check("reading the magic cookie's size", status)?;
        let mut cookie = vec![0u8; size as usize];
        // SAFETY: the converter is alive and `cookie` has the room it said it needs.
        let status = unsafe {
            AudioConverterGetProperty(
                converter,
                kAudioConverterCompressionMagicCookie,
                NonNull::from(&mut size),
                NonNull::new(cookie.as_mut_ptr())
                    .unwrap_or(NonNull::dangling())
                    .cast(),
            )
        };
        check("reading the magic cookie", status)?;
        cookie.truncate(size as usize);
        let config = audio_specific_config(&cookie).ok_or_else(|| {
            MediaError::Platform("the AAC encoder's magic cookie has no AudioSpecificConfig".into())
        })?;

        let _ = encoder.packets.send(Encoded::AudioHeader {
            config,
            delay_frames: prime.leadingFrames,
        });
        Ok(encoder)
    }

    // Stage 2b calls it; until then only the tests do.
    #[allow(dead_code)]
    /// Encodes one block of the mix, [`BLOCK_FRAMES`] interleaved frames; `pts_nanos` is the time of
    /// its first frame.
    pub(crate) fn encode(&mut self, block: &[f32], pts_nanos: i64) -> Result<(), MediaError> {
        if block.len() != self.input.block.len() {
            return Err(MediaError::Platform(format!(
                "the AAC encoder takes blocks of {} samples, not {}",
                self.input.block.len(),
                block.len()
            )));
        }
        self.input.block.copy_from_slice(block);
        self.input.pending = true;
        if self.times.len() == self.times.capacity() {
            // The converter keeps a few blocks; this many is a converter that stopped putting
            // packets out, and their times cannot be told apart any more.
            return Err(MediaError::Platform(
                "the AAC encoder puts out no packets".into(),
            ));
        }
        self.times.push_back(pts_nanos);
        self.last = Some((pts_nanos, 0));
        self.drain()
    }

    /// Takes the packets the converter has for what it was given until it asks for more, or
    /// until the end of the stream once `finishing`.
    fn drain(&mut self) -> Result<(), MediaError> {
        loop {
            let mut count = 1u32;
            let mut list = AudioBufferList {
                mNumberBuffers: 1,
                mBuffers: [AudioBuffer {
                    mNumberChannels: self.input.channels,
                    mDataByteSize: self.output.len() as u32,
                    mData: self.output.as_mut_ptr().cast(),
                }],
            };
            let mut description = AudioStreamPacketDescription {
                mStartOffset: 0,
                mVariableFramesInPacket: 0,
                mDataByteSize: 0,
            };
            let input: *mut Input = &mut *self.input;
            // SAFETY: the converter is alive; `supply` gets the boxed input, which nothing else
            // touches during the call; the list points at `output`, of the size it says, and
            // there is room for the one packet description asked for.
            let status = unsafe {
                AudioConverterFillComplexBuffer(
                    self.converter,
                    Some(supply),
                    input.cast(),
                    NonNull::from(&mut count),
                    NonNull::from(&mut list),
                    &mut description,
                )
            };
            if count > 0 {
                let size = (list.mBuffers[0].mDataByteSize as usize).min(self.output.len());
                let pts_nanos = self.times.pop_front().or_else(|| {
                    // The tail: packets past the last block, one block's time apart.
                    let (last, after) = self.last.as_mut()?;
                    *after += 1;
                    let nanos = *after * BLOCK_FRAMES as i64 * 1_000_000_000 / i64::from(RATE);
                    Some(*last + nanos)
                });
                let _ = self.packets.send(Encoded::Audio {
                    data: self.output[..size].to_vec(),
                    pts_nanos: pts_nanos.unwrap_or(0),
                });
            }
            match status {
                0 if count > 0 => {}
                // The end of the stream, or all of the block was taken.
                0 | NO_INPUT => return Ok(()),
                status => return check("encoding", status),
            }
        }
    }

    // Stage 2b calls it; until then only the tests do.
    #[allow(dead_code)]
    /// Sends what the encoder still holds: the packets of the last blocks and the tail that the
    /// decoder needs to put out all of their sound.
    pub(crate) fn finish(mut self) -> Result<(), MediaError> {
        self.input.finishing = true;
        self.drain()
    }
}

impl Drop for AacEncoder {
    fn drop(&mut self) {
        // SAFETY: the converter was made in `new` and is disposed of once, here.
        unsafe { AudioConverterDispose(self.converter) };
    }
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;
    use std::sync::mpsc;

    use objc2_audio_toolbox::AudioConverterReset;

    use super::super::super::super::audio::BLOCK_SAMPLES;
    use super::*;

    #[test]
    fn the_audio_specific_config_is_found_in_an_es_descriptor() {
        // ES_Descriptor (ES_ID 0, no flags) > DecoderConfigDescriptor (AAC, audio) >
        // DecoderSpecificInfo `11 90`, then an SLConfigDescriptor. The sizes are written the
        // long way (`80 80 80 n`) in the first and the short way in the second.
        let cookie = [
            0x03, 0x80, 0x80, 0x80, 0x19, 0x00, 0x00, 0x00, //
            0x04, 0x11, 0x40, 0x15, 0x00, 0x00, 0x00, 0x00, 0x01, 0xf4, 0x00, 0x00, 0x01, 0xf4,
            0x00, //
            0x05, 0x02, 0x11, 0x90, //
            0x06, 0x01, 0x02,
        ];
        assert_eq!(audio_specific_config(&cookie), Some(vec![0x11, 0x90]));
        assert_eq!(audio_specific_config(&cookie[..20]), None);
        assert_eq!(audio_specific_config(&[0x11, 0x90]), None);
    }

    /// AAC packets back to interleaved stereo `f32` with AudioToolbox's decoder.
    fn decode(packets: &[Vec<u8>]) -> Vec<f32> {
        struct Packets<'a> {
            packets: &'a [Vec<u8>],
            next: usize,
            description: AudioStreamPacketDescription,
        }

        unsafe extern "C-unwind" fn next(
            _: AudioConverterRef,
            count: NonNull<u32>,
            data: NonNull<AudioBufferList>,
            descriptions: *mut *mut AudioStreamPacketDescription,
            state: *mut c_void,
        ) -> i32 {
            // SAFETY: `state` is the test's `Packets`; the rest is the converter's to fill.
            unsafe {
                let state = &mut *state.cast::<Packets>();
                let Some(packet) = state.packets.get(state.next) else {
                    *count.as_ptr() = 0;
                    return 0;
                };
                state.next += 1;
                state.description = AudioStreamPacketDescription {
                    mStartOffset: 0,
                    mVariableFramesInPacket: 0,
                    mDataByteSize: packet.len() as u32,
                };
                if !descriptions.is_null() {
                    *descriptions = &mut state.description;
                }
                *count.as_ptr() = 1;
                let data = data.as_ptr();
                (*data).mNumberBuffers = 1;
                (*data).mBuffers[0] = AudioBuffer {
                    mNumberChannels: 2,
                    mDataByteSize: packet.len() as u32,
                    mData: packet.as_ptr().cast_mut().cast(),
                };
                0
            }
        }

        let (aac, pcm) = (aac_format(2), pcm_format(2));
        let mut converter = ptr::null_mut();
        // SAFETY: as in `AacEncoder::new`.
        let status = unsafe {
            AudioConverterNew(
                NonNull::from(&aac),
                NonNull::from(&pcm),
                NonNull::from(&mut converter),
            )
        };
        assert_eq!(status, 0, "the AAC decoder");
        let mut state = Packets {
            packets,
            next: 0,
            description: AudioStreamPacketDescription {
                mStartOffset: 0,
                mVariableFramesInPacket: 0,
                mDataByteSize: 0,
            },
        };
        let mut decoded = Vec::new();
        let mut chunk = vec![0.0f32; BLOCK_SAMPLES];
        loop {
            let mut frames = BLOCK_FRAMES as u32;
            let mut list = AudioBufferList {
                mNumberBuffers: 1,
                mBuffers: [AudioBuffer {
                    mNumberChannels: 2,
                    mDataByteSize: size_of_val(chunk.as_slice()) as u32,
                    mData: chunk.as_mut_ptr().cast(),
                }],
            };
            // SAFETY: the converter is alive, the list points at `chunk`, PCM has no packet
            // descriptions.
            let status = unsafe {
                AudioConverterFillComplexBuffer(
                    converter,
                    Some(next),
                    (&raw mut state).cast(),
                    NonNull::from(&mut frames),
                    NonNull::from(&mut list),
                    ptr::null_mut(),
                )
            };
            assert_eq!(status, 0, "decoding");
            if frames == 0 {
                break;
            }
            decoded.extend_from_slice(&chunk[..frames as usize * 2]);
        }
        // SAFETY: the converter is alive and disposed of once.
        unsafe {
            AudioConverterReset(converter);
            AudioConverterDispose(converter);
        }
        decoded
    }

    #[test]
    fn a_bit_rate_the_encoder_does_not_have_becomes_the_nearest_it_has() {
        let range = |least: f64, most: f64| AudioValueRange {
            mMinimum: least,
            mMaximum: most,
        };
        let ranges = [range(64_000.0, 64_000.0), range(96_000.0, 320_000.0)];
        assert_eq!(nearest_bit_rate(8_000, &ranges), 64_000);
        assert_eq!(nearest_bit_rate(70_000, &ranges), 64_000);
        assert_eq!(nearest_bit_rate(90_000, &ranges), 96_000);
        assert_eq!(nearest_bit_rate(160_000, &ranges), 160_000);
        assert_eq!(nearest_bit_rate(u32::MAX, &ranges), 320_000);
        assert_eq!(nearest_bit_rate(128_000, &[]), 128_000);

        let (sender, _packets) = mpsc::channel();
        let stereo = ChannelLayout::Stereo;
        let encoder = AacEncoder::new(160, stereo, sender).expect("an AAC encoder");
        let ranges = applicable_bit_rates(encoder.converter);
        let least = ranges
            .iter()
            .map(|range| range.mMinimum)
            .fold(f64::MAX, f64::min);
        let most = ranges
            .iter()
            .map(|range| range.mMaximum)
            .fold(0.0, f64::max);
        eprintln!("the encoder has {least} to {most} bit/s for 48 kHz stereo");
        assert!(!ranges.is_empty());

        for kbps in [1, 8, 160, 1000, u32::MAX] {
            let (sender, packets) = mpsc::channel();
            let encoder = AacEncoder::new(kbps, stereo, sender);
            assert!(encoder.is_ok(), "{kbps} kbit/s: {:?}", encoder.err());
            assert!(matches!(
                packets.try_recv(),
                Ok(Encoded::AudioHeader { .. })
            ));
        }
    }

    /// Which channel is heard where is in `tests/native_channels.rs`, with FFmpeg's decoder.
    #[test]
    fn every_encoded_layout_has_an_encoder_and_a_header_that_says_it() {
        for (layout, said) in [
            (ChannelLayout::Mono, [0x11, 0x88]),
            (ChannelLayout::Stereo, [0x11, 0x90]),
            (ChannelLayout::Four, [0x11, 0xa0]),
            (ChannelLayout::FivePointOne, [0x11, 0xb0]),
            (ChannelLayout::SevenPointOne, [0x11, 0xe0]),
        ] {
            assert_eq!(layout.encoded(), layout);
            for kbps in [128, 320] {
                let (sender, received) = mpsc::channel();
                let encoder = AacEncoder::new(kbps, layout, sender);
                let mut encoder = encoder.unwrap_or_else(|error| panic!("{layout:?}: {error}"));
                let Ok(Encoded::AudioHeader { config, .. }) = received.try_recv() else {
                    panic!("{layout:?}: the header comes first");
                };
                assert_eq!(config, said, "{layout:?}");
                let block = vec![0.0; BLOCK_FRAMES * layout.channels()];
                encoder.encode(&block, 0).expect("a block");
                assert!(encoder.encode(&block[1..], 0).is_err(), "not a block");
                encoder.finish().expect("finishing");
                assert!(received.try_iter().count() > 0, "{layout:?}: its packets");
            }
        }
        // The others go out as one of these.
        for layout in ChannelLayout::ALL {
            assert_eq!(layout.encoded().encoded(), layout.encoded());
        }
    }

    #[test]
    fn a_sine_comes_back_from_the_encoder_at_its_frequency_and_level() {
        let (sender, received) = mpsc::channel();
        let stereo = ChannelLayout::Stereo;
        let mut encoder = AacEncoder::new(160, stereo, sender).expect("an AAC encoder");
        // One second and a bit of a 1 kHz sine at -6 dBFS on both sides.
        let amplitude = 0.5f32;
        let blocks = 50;
        let start = 1_000_000_000i64;
        for index in 0..blocks {
            let block: Vec<f32> = (0..BLOCK_FRAMES)
                .flat_map(|frame| {
                    let n = (index * BLOCK_FRAMES + frame) as f32;
                    let sample = amplitude * (TAU * 1000.0 * n / RATE as f32).sin();
                    [sample, sample]
                })
                .collect();
            let pts = start + index as i64 * BLOCK_FRAMES as i64 * 1_000_000_000 / i64::from(RATE);
            encoder.encode(&block, pts).expect("encoding a block");
        }
        let before = received.try_iter().collect::<Vec<_>>();
        encoder.finish().expect("finishing");
        let tail = received.try_iter().collect::<Vec<_>>();
        assert!(!tail.is_empty(), "finish sends the last packets");

        let mut all = before.into_iter().chain(tail);
        let Some(Encoded::AudioHeader {
            config,
            delay_frames,
        }) = all.next()
        else {
            panic!("the header comes first");
        };
        // AAC-LC (2), 48 kHz (index 3), two channels.
        assert_eq!(config, [0x11, 0x90]);
        assert!(delay_frames > 0 && delay_frames < 4096, "{delay_frames}");

        let mut packets = Vec::new();
        let mut times = Vec::new();
        for encoded in all {
            let Encoded::Audio { data, pts_nanos } = encoded else {
                panic!("only audio packets follow the header");
            };
            assert!(!data.is_empty());
            packets.push(data);
            times.push(pts_nanos);
        }
        assert!(packets.len() >= blocks, "{} packets", packets.len());
        eprintln!(
            "header: config {config:02x?}, delay {delay_frames} frames; {blocks} blocks in, {} packets out",
            packets.len()
        );
        assert_eq!(times[0], start);
        for (index, pair) in times.windows(2).enumerate() {
            let step = pair[1] - pair[0];
            // 1024 / 48000 s, rounded either way.
            assert!((21_333_333..=21_333_334).contains(&step), "{index}: {step}");
        }

        let decoded = decode(&packets);
        // The priming comes out first; the sound starts after it.
        let sound = &decoded[delay_frames as usize * 2..];
        assert!(
            sound.len() >= blocks * BLOCK_SAMPLES,
            "{} samples",
            sound.len()
        );
        // Half a second from the middle, away from the start and the end.
        let left: Vec<f32> = sound
            .iter()
            .step_by(2)
            .skip(12_000)
            .take(24_000)
            .copied()
            .collect();
        let crossings = left
            .windows(2)
            .filter(|pair| pair[0] < 0.0 && pair[1] >= 0.0)
            .count();
        // 1 kHz is 500 upward crossings in half a second.
        assert!((499..=501).contains(&crossings), "{crossings} crossings");
        let rms =
            (left.iter().map(|sample| sample * sample).sum::<f32>() / left.len() as f32).sqrt();
        let level = 20.0 * (rms * std::f32::consts::SQRT_2).log10();
        let expected = 20.0 * amplitude.log10();
        eprintln!(
            "decoded: {crossings} crossings in 0.5 s, peak level {level:.2} dBFS (wanted {expected:.2})"
        );
        assert!((level - expected).abs() < 1.0, "{level} dBFS");
        // The priming was right: the decoded sine lines up with the one that went in.
        let first = sound[2 * 1000];
        let wanted = amplitude * (TAU * 1000.0 * 1000.0 / RATE as f32).sin();
        assert!((first - wanted).abs() < 0.05, "{first} against {wanted}");
    }
}
