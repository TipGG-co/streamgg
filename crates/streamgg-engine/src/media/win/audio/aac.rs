//! AAC-LC with Media Foundation: Microsoft's AAC encoder (`mfaacenc.dll`), from the mix (48 kHz
//! `f32`, interleaved) to raw AAC frames. It takes one, two or six channels, six since Windows 10;
//! `ChannelLayout::encoded` gives it no other layout.
//!
//! The transform is synchronous: it encodes on the thread that calls it and has no thread of
//! its own. What it takes and gives is in "AAC Encoder" on Microsoft Learn: 16-bit PCM in,
//! with a time and a duration on every sample; one frame of 1024 samples without a header in
//! every output sample; the bit rates of [`KBPS`](super::format::KBPS); and its decoder
//! configuration in the output type's `MF_MT_USER_DATA`.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;

use windows::Win32::Media::MediaFoundation::{
    AACMFTEncoder, IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform, MF_E_NOTACCEPTING,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION,
    MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_MT_USER_DATA, MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Audio, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::GUID;

use super::super::MediaFoundation;
use super::super::gpu::Apartment;
use super::format::{audio_specific_config, nearest_kbps, write_pcm16};
use crate::ChannelLayout;
use crate::media::audio::{BLOCK_FRAMES, RATE};
use crate::media::{Encoded, MediaError};

/// The frames a decoder puts out before the first frame that went in: the encoder's priming.
///
/// Microsoft documents no number. Measured by the test below on Windows 11 (build 26200), which
/// decodes what the encoder made with Microsoft's decoder: the sound comes out where it went in.
/// The encoder starts on the sound itself and keeps two frames back instead (they come with
/// `finish`), so a decoder has nothing to drop.
const DELAY_FRAMES: u32 = 0;

/// The transform's one input and one output stream.
const STREAM: u32 = 0;
/// `MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION` of the AAC profile, level 2: AAC-LC, stereo, up to
/// 48 kHz.
const AAC_LC: u32 = 0x29;
/// And of level 4: up to five channels and an LFE.
const AAC_LC_SURROUND: u32 = 0x2A;
/// The most a raw AAC frame holds for each channel: 6144 bits.
const LARGEST_CHANNEL: u32 = 6144 / 8;

fn failed(call: &'static str) -> impl FnOnce(windows::core::Error) -> MediaError {
    move |error| MediaError::Platform(format!("the AAC encoder: {call}: {error}"))
}

/// `frames` frames of the mix in the 100 ns Media Foundation counts time in.
fn ticks(frames: i64) -> i64 {
    frames * 10_000_000 / i64::from(RATE)
}

/// A media type of the mix's rate and `channels` in the format `subtype`, 16 bits a sample.
///
/// # Safety
/// Media Foundation has been started.
unsafe fn audio_type(subtype: &GUID, channels: u32) -> windows::core::Result<IMFMediaType> {
    // SAFETY: attribute writes on a new object, with keys and values that are constants.
    unsafe {
        let media = MFCreateMediaType()?;
        media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        media.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        media.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        media.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)?;
        media.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
        Ok(media)
    }
}

/// A sample of `length` bytes that `fill` writes, for the `frames` frames from `at` on.
///
/// # Safety
/// Media Foundation has been started.
unsafe fn sample(
    length: usize,
    (at, frames): (i64, i64),
    fill: impl FnOnce(&mut [u8]),
) -> windows::core::Result<IMFSample> {
    // SAFETY: the buffer is `length` bytes long and locked while they are written.
    unsafe {
        let buffer = MFCreateMemoryBuffer(length as u32)?;
        let mut bytes = std::ptr::null_mut();
        buffer.Lock(&mut bytes, None, None)?;
        fill(std::slice::from_raw_parts_mut(bytes, length));
        buffer.Unlock()?;
        buffer.SetCurrentLength(length as u32)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        // The encoder refuses a sample without a time, and divides by its duration.
        sample.SetSampleTime(ticks(at))?;
        sample.SetSampleDuration(ticks(at + frames) - ticks(at))?;
        Ok(sample)
    }
}

/// Has `transform` write what it has made into `sample`, whose buffer is `buffer`, and returns
/// a copy of it.
///
/// # Safety
/// `transform` is a live transform whose types are set, and `buffer` is the one buffer of
/// `sample`, large enough for what the transform puts out at once.
unsafe fn read_output(
    transform: &IMFTransform,
    sample: &IMFSample,
    buffer: &IMFMediaBuffer,
) -> windows::core::Result<Vec<u8>> {
    // SAFETY: `ProcessOutput` gets one buffer description, which it fills; the sample and the
    // events it may hold are taken out of it exactly once. The buffer is locked while it is
    // read, for the length it says it holds.
    unsafe {
        buffer.SetCurrentLength(0)?;
        let mut output = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: STREAM,
            pSample: ManuallyDrop::new(Some(sample.clone())),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status = 0;
        let produced = transform.ProcessOutput(0, &mut output, &mut status);
        drop(ManuallyDrop::take(&mut output[0].pSample));
        drop(ManuallyDrop::take(&mut output[0].pEvents));
        produced?;
        let mut bytes = std::ptr::null_mut();
        let mut length = 0;
        buffer.Lock(&mut bytes, None, Some(&mut length))?;
        let data = std::slice::from_raw_parts(bytes, length as usize).to_vec();
        let _ = buffer.Unlock();
        Ok(data)
    }
}

/// The AAC encoder of an output.
pub(crate) struct AacEncoder {
    transform: IMFTransform,
    /// What the transform writes a packet into, again and again.
    output: (IMFSample, IMFMediaBuffer),
    packets: Sender<Encoded>,
    /// Samples in a block.
    samples: usize,
    /// Frames given to the transform so far: the time it knows the next block by.
    frames: i64,
    /// The times of the blocks whose packets have not come out yet, oldest first.
    times: VecDeque<i64>,
    /// The time of the last block, and how many packets came out after its own: the tail of
    /// `finish`, which is stamped as the blocks that would have followed.
    last: Option<(i64, i64)>,
    // Last: ended after everything above is released.
    _media_foundation: MediaFoundation,
    _apartment: Apartment,
}

// SAFETY: Media Foundation's objects are free-threaded, and so is the transform (its threading
// model is "both"); the encoder owns them and `&mut self` makes the calls one at a time.
unsafe impl Send for AacEncoder {}

impl AacEncoder {
    /// Starts an encoder of `kbps` kilobits per second for a mix in `layout`, one that
    /// `ChannelLayout::encoded` gives, that sends what it produces to `packets`: the header first,
    /// here. A rate the encoder does not have becomes the nearest it has (96, 128, 160 or 192
    /// kbit/s; 576 to 1152 for 5.1): an output without sound is worse than one at another rate.
    ///
    /// The thread that calls this, and the ones that call the rest, may be in any COM apartment
    /// or in none. The encoder only keeps the multithreaded apartment alive, for a thread that
    /// is in none; it joins no apartment and leaves none.
    pub(crate) fn new(
        kbps: u32,
        layout: ChannelLayout,
        packets: Sender<Encoded>,
    ) -> Result<Self, MediaError> {
        let channels = layout.channels() as u32;
        let level = if channels > 2 {
            AAC_LC_SURROUND
        } else {
            AAC_LC
        };
        let apartment = Apartment::enter().map_err(failed("CoIncrementMTAUsage"))?;
        let media_foundation = MediaFoundation::start()?;
        let rate = nearest_kbps(kbps, layout.channels());
        static SAID: AtomicBool = AtomicBool::new(false);
        if rate != kbps && !SAID.swap(true, Ordering::Relaxed) {
            log::warn!("the AAC encoder has no {kbps} kbit/s: {rate} kbit/s is used");
        }
        // SAFETY: Media Foundation is started and stays so for as long as the encoder lives.
        // Every pointer handed over is a live local, constant or interface.
        unsafe {
            let transform: IMFTransform =
                CoCreateInstance(&AACMFTEncoder, None, CLSCTX_INPROC_SERVER)
                    .map_err(failed("this Windows has no AAC encoder"))?;
            audio_type(&MFAudioFormat_AAC, channels)
                .and_then(|media| {
                    media.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, rate * 1000 / 8)?;
                    // Raw frames, no ADTS header.
                    media.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
                    media.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, level)?;
                    transform.SetOutputType(STREAM, &media, 0)
                })
                .map_err(failed("SetOutputType"))?;
            audio_type(&MFAudioFormat_PCM, channels)
                .and_then(|media| transform.SetInputType(STREAM, &media, 0))
                .map_err(failed("SetInputType"))?;

            // The encoder adds it to the type it was given.
            let user_data = transform
                .GetOutputCurrentType(STREAM)
                .and_then(|media| {
                    let size = media.GetBlobSize(&MF_MT_USER_DATA)?;
                    let mut data = vec![0; size as usize];
                    media.GetBlob(&MF_MT_USER_DATA, &mut data, None)?;
                    Ok(data)
                })
                .map_err(failed("MF_MT_USER_DATA"))?;
            let config = audio_specific_config(&user_data).ok_or_else(|| {
                MediaError::Platform(format!(
                    "the AAC encoder's user data has no AudioSpecificConfig: {user_data:02x?}"
                ))
            })?;

            let output = transform
                .GetOutputStreamInfo(STREAM)
                .and_then(|info| {
                    let largest = LARGEST_CHANNEL * channels;
                    let buffer = MFCreateMemoryBuffer(info.cbSize.max(largest))?;
                    let sample = MFCreateSample()?;
                    sample.AddBuffer(&buffer)?;
                    Ok((sample, buffer))
                })
                .map_err(failed("the sample for its packets"))?;
            // Told, not asked: a transform need not know these messages.
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);

            let _ = packets.send(Encoded::AudioHeader {
                config: config.to_vec(),
                delay_frames: DELAY_FRAMES,
            });
            Ok(Self {
                transform,
                output,
                packets,
                samples: BLOCK_FRAMES * layout.channels(),
                frames: 0,
                times: VecDeque::with_capacity(16),
                last: None,
                _media_foundation: media_foundation,
                _apartment: apartment,
            })
        }
    }

    /// Encodes one block of the mix, [`BLOCK_FRAMES`] interleaved frames; `pts_nanos` is the time of
    /// its first frame. The packets the encoder has by then are sent before this
    /// returns; the block's own comes a block or two later, as the encoder holds that much.
    pub(crate) fn encode(&mut self, block: &[f32], pts_nanos: i64) -> Result<(), MediaError> {
        if block.len() != self.samples {
            return Err(MediaError::Platform(format!(
                "the AAC encoder takes blocks of {} samples, not {}",
                self.samples,
                block.len()
            )));
        }
        if self.times.len() == self.times.capacity() {
            // The encoder keeps a few blocks; this many is an encoder that stopped putting
            // packets out, and their times cannot be told apart any more.
            return Err(MediaError::Platform(
                "the AAC encoder puts out no packets".into(),
            ));
        }
        let span = (self.frames, BLOCK_FRAMES as i64);
        // A new sample for every block, written in place: a transform may keep the sample it
        // was given, so its memory cannot be the next block's. The encoder's thread is not
        // the audio thread and may allocate.
        // SAFETY: Media Foundation is started while the encoder lives.
        let input = unsafe { sample(self.samples * 2, span, |bytes| write_pcm16(block, bytes)) };
        let input = input.map_err(failed("a sample for a block"))?;
        self.frames += BLOCK_FRAMES as i64;
        self.times.push_back(pts_nanos);
        self.last = Some((pts_nanos, 0));
        loop {
            // SAFETY: a sample of the type the transform was set up for.
            match unsafe { self.transform.ProcessInput(STREAM, &input, 0) } {
                Ok(()) => break,
                // It wants its packets taken out first.
                Err(error) if error.code() == MF_E_NOTACCEPTING => {
                    if !self.take()? {
                        return Err(MediaError::Platform(
                            "the AAC encoder neither takes a block nor has a packet".into(),
                        ));
                    }
                }
                Err(error) => return Err(failed("ProcessInput")(error)),
            }
        }
        while self.take()? {}
        Ok(())
    }

    /// Takes one packet out of the transform and sends it on, stamped with the time of the
    /// oldest block that has none yet; `false` when the transform has no packet until it is
    /// given more.
    fn take(&mut self) -> Result<bool, MediaError> {
        let (sample, buffer) = &self.output;
        // SAFETY: the transform is set up, and the buffer is the sample's and as large as the
        // transform asked for.
        let data = match unsafe { read_output(&self.transform, sample, buffer) } {
            Ok(data) if data.is_empty() => return Ok(false),
            Ok(data) => data,
            Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
            Err(error) => return Err(failed("ProcessOutput")(error)),
        };
        let pts_nanos = self.times.pop_front().or_else(|| {
            // The tail: packets past the last block, one block's time apart.
            let (last, after) = self.last.as_mut()?;
            *after += 1;
            let nanos = *after * BLOCK_FRAMES as i64 * 1_000_000_000 / i64::from(RATE);
            Some(*last + nanos)
        });
        // The receiver is gone when the output ended; the encoder is dropped then.
        let _ = self.packets.send(Encoded::Audio {
            data,
            pts_nanos: pts_nanos.unwrap_or(0),
        });
        Ok(true)
    }

    /// Sends what the encoder still holds: the packets of the last blocks, and whatever it
    /// makes beyond them.
    pub(crate) fn finish(mut self) -> Result<(), MediaError> {
        // SAFETY: messages to the live transform.
        let asked = unsafe {
            let transform = &self.transform;
            let ended = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, STREAM as usize);
            ended.and_then(|()| transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0))
        };
        asked.map_err(failed("DRAIN"))?;
        while self.take()? {}
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;
    use std::sync::mpsc;

    use windows::Win32::Media::MediaFoundation::{CLSID_MSAACDecMFT, MF_E_TRANSFORM_STREAM_CHANGE};

    use super::*;

    /// Sets what the decoder puts out to 16-bit PCM, which is one of the types it offers.
    fn decode_to_pcm(decoder: &IMFTransform) {
        // SAFETY: calls on a live transform whose input type is set.
        unsafe {
            let mut offered =
                (0..).map_while(|index| decoder.GetOutputAvailableType(STREAM, index).ok());
            let pcm = offered
                .find(|media| {
                    media.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFAudioFormat_PCM)
                        && media.GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE).ok() == Some(16)
                })
                .expect("the AAC decoder offers 16-bit PCM");
            assert_eq!(pcm.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).ok(), Some(2));
            decoder
                .SetOutputType(STREAM, &pcm, 0)
                .expect("SetOutputType of the decoder");
        }
    }

    /// AAC packets back to interleaved stereo `f32` with Microsoft's AAC decoder, which is
    /// given the type the encoder says it produces (`produced`). Everything the decoder puts
    /// out is returned: it trims no priming.
    fn decode(produced: &IMFMediaType, packets: &[Vec<u8>]) -> Vec<f32> {
        let _apartment = Apartment::enter().expect("COM");
        let _media_foundation = MediaFoundation::start().expect("Media Foundation");
        let mut decoded = Vec::new();
        // SAFETY: Media Foundation is started; the decoder is set up before it is used, and its
        // output goes into a buffer of a second of sound, more than it makes of one packet.
        unsafe {
            let decoder: IMFTransform =
                CoCreateInstance(&CLSID_MSAACDecMFT, None, CLSCTX_INPROC_SERVER)
                    .expect("this Windows has an AAC decoder");
            decoder
                .SetInputType(STREAM, produced, 0)
                .expect("the decoder takes what the encoder says it produces");
            decode_to_pcm(&decoder);
            let buffer = MFCreateMemoryBuffer(RATE * 4).expect("a buffer");
            let pcm = MFCreateSample().expect("a sample");
            pcm.AddBuffer(&buffer).expect("AddBuffer");
            let drain = |decoded: &mut Vec<f32>| {
                loop {
                    match read_output(&decoder, &pcm, &buffer) {
                        Ok(bytes) => {
                            let samples = bytes.as_chunks::<2>().0.iter();
                            let samples = samples.map(|pair| i16::from_le_bytes(*pair));
                            decoded.extend(samples.map(|sample| f32::from(sample) / 32768.0));
                        }
                        Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                            decode_to_pcm(&decoder);
                        }
                        Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                        Err(error) => panic!("the decoder's ProcessOutput: {error}"),
                    }
                }
            };
            for (index, packet) in packets.iter().enumerate() {
                let span = ((index * BLOCK_FRAMES) as i64, BLOCK_FRAMES as i64);
                let input = sample(packet.len(), span, |bytes| bytes.copy_from_slice(packet));
                decoder
                    .ProcessInput(STREAM, &input.expect("a sample"), 0)
                    .expect("the decoder's ProcessInput");
                drain(&mut decoded);
            }
            decoder
                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
                .expect("draining the decoder");
            drain(&mut decoded);
        }
        decoded
    }

    #[test]
    fn every_bit_rate_starts_an_encoder_that_sends_its_header_first() {
        for kbps in [1, 8, 96, 128, 160, 192, 1000, u32::MAX] {
            let (sender, packets) = mpsc::channel();
            let encoder = AacEncoder::new(kbps, ChannelLayout::Stereo, sender);
            assert!(encoder.is_ok(), "{kbps} kbit/s: {:?}", encoder.err());
            let Ok(Encoded::AudioHeader { config, .. }) = packets.try_recv() else {
                panic!("{kbps} kbit/s: the header comes first");
            };
            // AAC-LC (2), 48 kHz (index 3), two channels.
            assert_eq!(config, [0x11, 0x90], "{kbps} kbit/s");
        }
    }

    /// Which channel is heard where is in `tests/native_channels.rs`, with FFmpeg's decoder.
    #[test]
    fn mono_and_5_1_have_an_encoder_and_a_header_that_says_it() {
        let encoded = [
            (ChannelLayout::Mono, [0x11, 0x88]),
            (ChannelLayout::FivePointOne, [0x11, 0xb0]),
        ];
        for (layout, said) in encoded {
            assert_eq!(layout.encoded(), layout);
            let (sender, packets) = mpsc::channel();
            let encoder = AacEncoder::new(160, layout, sender);
            let mut encoder = encoder.unwrap_or_else(|error| panic!("{layout:?}: {error}"));
            let Ok(Encoded::AudioHeader { config, .. }) = packets.try_recv() else {
                panic!("{layout:?}: the header comes first");
            };
            assert_eq!(config, said, "{layout:?}");
            let block = vec![0.0; BLOCK_FRAMES * layout.channels()];
            encoder.encode(&block, 0).expect("a block");
            assert!(encoder.encode(&block[1..], 0).is_err(), "not a block");
            encoder.finish().expect("finishing");
            assert!(packets.try_iter().count() > 0, "{layout:?}: its packets");
        }
    }

    /// Encodes a little silence and then a second of a 1 kHz sine, decodes the packets with
    /// Microsoft's decoder and checks the frequency and the level of what comes back, the
    /// packets' times, and the priming the header claims ([`DELAY_FRAMES`]): how much later
    /// than it went in the sine starts. The test says what it measured.
    #[test]
    fn a_sine_comes_back_from_the_encoder_at_its_frequency_and_level() {
        let (sender, received) = mpsc::channel();
        let stereo = ChannelLayout::Stereo;
        let mut encoder = AacEncoder::new(160, stereo, sender).expect("an AAC encoder");
        // SAFETY: a live transform whose types are set.
        let produced = unsafe { encoder.transform.GetOutputCurrentType(STREAM) };
        let produced = produced.expect("the encoder's output type");
        // Four blocks of silence, so that the sine does not start where the stream does, then
        // one second and a bit of a 1 kHz sine at -6 dBFS on both sides.
        let amplitude = 0.5f32;
        let quiet = 4 * BLOCK_FRAMES;
        let blocks = 54;
        let start = 1_000_000_000i64;
        for index in 0..blocks {
            let block: Vec<f32> = (0..BLOCK_FRAMES)
                .flat_map(|frame| {
                    let n = (index * BLOCK_FRAMES + frame).checked_sub(quiet);
                    let sine = |n| amplitude * (TAU * 1000.0 * n as f32 / RATE as f32).sin();
                    let sample = n.map_or(0.0, sine);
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
        eprintln!(
            "{} packets came while encoding, {} from finish",
            before.len().saturating_sub(1),
            tail.len()
        );

        let mut all = before.into_iter().chain(tail);
        let Some(Encoded::AudioHeader {
            config,
            delay_frames,
        }) = all.next()
        else {
            panic!("the header comes first");
        };
        assert_eq!(config, [0x11, 0x90]);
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
        // One packet for every block, stamped with its block's time.
        assert!(packets.len() >= blocks, "{} packets", packets.len());
        assert_eq!(times[0], start);
        for (index, pair) in times.windows(2).enumerate() {
            let step = pair[1] - pair[0];
            // 1024 / 48000 s, rounded either way.
            assert!((21_333_333..=21_333_334).contains(&step), "{index}: {step}");
        }

        let decoded = decode(&produced, &packets);
        let left: Vec<f32> = decoded.iter().step_by(2).copied().collect();
        // The sine is above half its amplitude four frames after it starts: how much later
        // than that the decoded sound gets there is the priming.
        let loud = left
            .iter()
            .position(|sample| sample.abs() > amplitude / 2.0);
        let loud = loud.expect("the decoded sound is not silence") as i64;
        let primed = loud - (quiet + 4) as i64;
        eprintln!(
            "{blocks} blocks in, {} packets out, {} frames decoded; the sine comes out {primed} frames late, the header says {delay_frames}",
            packets.len(),
            left.len()
        );
        assert!(
            (primed - i64::from(delay_frames)).abs() <= 64,
            "the encoder's priming is {primed} frames, not {delay_frames}: correct DELAY_FRAMES"
        );

        // Half a second from the middle of the sine, away from its start and its end.
        let sound = &left[quiet + delay_frames as usize..];
        assert!(sound.len() >= 36_000, "{} frames of sound", sound.len());
        let middle = &sound[12_000..36_000];
        let crossings = middle
            .windows(2)
            .filter(|pair| pair[0] < 0.0 && pair[1] >= 0.0)
            .count();
        // 1 kHz is 500 upward crossings in half a second.
        assert!((499..=501).contains(&crossings), "{crossings} crossings");
        let rms =
            (middle.iter().map(|sample| sample * sample).sum::<f32>() / middle.len() as f32).sqrt();
        let level = 20.0 * (rms * std::f32::consts::SQRT_2).log10();
        let expected = 20.0 * amplitude.log10();
        eprintln!(
            "decoded: {crossings} crossings in 0.5 s, peak level {level:.2} dBFS (wanted {expected:.2})"
        );
        assert!((level - expected).abs() < 1.0, "{level} dBFS");
    }
}
