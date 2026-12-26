//! The AAC encoder of the outputs, on a thread of its own.
//!
//! The mixer hands every block of a track's mix to a tap on the audio thread, which only copies
//! it into a channel; this thread puts each block on the output session's clock and encodes it.
//! It is not the audio thread because an encoder may take its time, and because on Windows that
//! thread is a single-threaded COM apartment (see "Audio" in `media.rs`).
//!
//! The channel ([`channel`]) holds at most [`PENDING`] blocks and its buffers go round: the tap
//! allocates only until as many buffers exist as are ever in use at once. When the encoder is
//! that far behind, the tap drops the block and the log says so; the hole is filled with silence
//! like any other.
//!
//! **One clock.** The video's timestamps count from the session's first frame, and the render
//! thread sets the session's clock to the time that frame was due. A block's timestamp is the
//! time the mixer gave it minus that: both tracks are on the same clock. A block that starts
//! before the first frame is dropped, consecutive blocks are stamped exactly 1024 frames apart
//! (the mixer's own clock jitters by a few nanoseconds), and blocks the mixer skipped (the machine
//! was busy or asleep) are filled with silence, so the track has no hole an AAC decoder would
//! play as a jump.

use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use super::super::MediaError;
use super::super::audio::{BLOCK_FRAMES, RATE};

/// A block of the mix and the time it starts.
pub(crate) type Block = (Box<[f32]>, Instant);

/// The blocks kept while the session's clock is not set yet (its first frame is being drawn).
const EARLY: usize = 50;
/// The blocks that may wait for the encoder: one second. More, and its thread is stuck.
const PENDING: usize = 47;
/// The longest gap that is filled with silence: ten seconds. After a longer one (the machine
/// slept) the track jumps instead.
const MAX_FILL: i64 = 10 * RATE as i64 / BLOCK_FRAMES as i64;

/// What the outputs need of an AAC encoder: the contract of `platform::AacEncoder`.
pub(crate) trait Encode {
    fn encode(&mut self, block: &[f32], pts_nanos: i64) -> Result<(), MediaError>;
    fn finish(self) -> Result<(), MediaError>;
}

impl Encode for super::super::platform::AacEncoder {
    fn encode(&mut self, block: &[f32], pts_nanos: i64) -> Result<(), MediaError> {
        self.encode(block, pts_nanos)
    }

    fn finish(self) -> Result<(), MediaError> {
        self.finish()
    }
}

/// Where consecutive blocks go on the session's timeline, in frames at 48 kHz.
#[derive(Default)]
pub(crate) struct Placer {
    /// The frame the next block is expected at.
    next: Option<i64>,
}

impl Placer {
    /// For a block that starts `offset` nanoseconds after the session's start: the frame it is
    /// stamped with, and how many silent blocks go before it. `None` for a block that starts
    /// before the session.
    pub(crate) fn place(&mut self, offset: i64) -> Option<(i64, i64)> {
        let scaled = i128::from(offset) * i128::from(RATE) + 500_000_000;
        let frame = scaled.div_euclid(1_000_000_000) as i64;
        if frame < 0 {
            return None;
        }
        let block = BLOCK_FRAMES as i64;
        let (missing, at) = match self.next {
            None => (0, frame),
            Some(next) => {
                // Rounded to whole blocks: the clock's jitter is not a gap.
                let missing = (frame - next + block / 2).div_euclid(block).max(0);
                match missing {
                    missing if missing > MAX_FILL => (0, frame),
                    missing => (missing, next + missing * block),
                }
            }
        };
        self.next = Some(at + block);
        Some((missing, at))
    }
}

/// Nanoseconds of `frame` frames at 48 kHz.
pub(crate) fn nanos(frame: i64) -> i64 {
    (i128::from(frame) * 1_000_000_000 / i128::from(RATE)) as i64
}

/// The encoder thread's end of [`channel`].
pub(crate) struct Blocks {
    incoming: Receiver<Block>,
    /// Buffers the encoder is done with, on their way back to the tap.
    spare: SyncSender<Box<[f32]>>,
}

/// The way of the blocks from the mixer to the encoder's thread: the tap to attach to the mixer,
/// which never waits and allocates only while too few buffers go round, and what [`run`] reads.
/// Dropping the tap ends `run`. The blocks that arrive have `channels` channels, those of the
/// encoder: a mono mix comes from the mixer in stereo, both sides the same.
pub(crate) fn channel(channels: usize) -> (impl FnMut(&[f32], Instant) + Send + 'static, Blocks) {
    let (blocks, incoming) = mpsc::sync_channel::<Block>(PENDING);
    // Room for every buffer that comes back: the pending ones and one in each hand.
    let (spare, spares) = mpsc::sync_channel::<Box<[f32]>>(PENDING + 2);
    let mut kept: Option<Box<[f32]>> = None;
    let mut dropped = 0u64;
    let tap = move |block: &[f32], at: Instant| {
        let spare = kept.take().or_else(|| spares.try_recv().ok());
        let length = if channels == 1 {
            block.len() / 2
        } else {
            block.len()
        };
        let mut buffer = spare
            .filter(|buffer| buffer.len() == length)
            .unwrap_or_else(|| block[..length].into());
        if channels == 1 {
            let pairs = block.as_chunks::<2>().0;
            buffer
                .iter_mut()
                .zip(pairs)
                .for_each(|(sample, pair)| *sample = pair[0]);
        } else {
            buffer.copy_from_slice(block);
        }
        if let Err(TrySendError::Full((buffer, _))) = blocks.try_send((buffer, at)) {
            kept = Some(buffer);
            dropped += 1;
            // Once a second while it lasts.
            if dropped % PENDING as u64 == 1 {
                log::warn!("the AAC encoder is behind: {dropped} audio blocks dropped");
            }
        }
    };
    (tap, Blocks { incoming, spare })
}

/// Encodes the blocks that arrive until the channel closes, then flushes the encoder. An error
/// is the encoder's: it took no more blocks, or did not flush.
pub(crate) fn run<E: Encode>(
    mut encoder: E,
    blocks: Blocks,
    clock: Arc<OnceLock<Instant>>,
) -> Result<(), MediaError> {
    let Blocks { incoming, spare } = blocks;
    let mut placer = Placer::default();
    let mut early = VecDeque::new();
    let mut silence = Vec::new();
    let mut encode = |encoder: &mut E, (samples, at): Block, start: Instant| {
        let offset = match at.checked_duration_since(start) {
            Some(after) => after.as_nanos() as i64,
            None => -(start.duration_since(at).as_nanos() as i64),
        };
        let Some((missing, frame)) = placer.place(offset) else {
            return Ok(());
        };
        if missing > 0 {
            silence.resize(samples.len(), 0.0);
        }
        for gap in (1..=missing).rev() {
            let at = frame - gap * BLOCK_FRAMES as i64;
            encoder.encode(&silence, nanos(at))?;
        }
        let encoded = encoder.encode(&samples, nanos(frame));
        // Back to the tap. Full only if buffers of another size came by: freed here then.
        let _ = spare.try_send(samples);
        encoded
    };
    for block in incoming {
        let Some(start) = clock.get().copied() else {
            early.push_back(block);
            if early.len() > EARLY
                && let Some((samples, _)) = early.pop_front()
            {
                let _ = spare.try_send(samples);
            }
            continue;
        };
        let mut pending = early.drain(..).chain(std::iter::once(block));
        pending.try_for_each(|block| encode(&mut encoder, block, start))?;
    }
    encoder.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOCK: i64 = 21_333_333;

    #[test]
    fn blocks_before_the_first_frame_are_dropped_and_the_rest_follow_on() {
        let mut placer = Placer::default();
        assert_eq!(placer.place(-BLOCK / 2), None, "starts before the session");
        assert_eq!(placer.place(BLOCK / 2), Some((0, 512)));
        // A few nanoseconds off the grid are no gap.
        assert_eq!(placer.place(BLOCK / 2 + BLOCK + 3), Some((0, 1536)));
        assert_eq!(placer.place(BLOCK / 2 + 2 * BLOCK - 5), Some((0, 2560)));
    }

    #[test]
    fn a_mono_encoder_gets_one_side_of_the_mix_and_any_other_gets_all_of_it() {
        let now = Instant::now();
        let received = |channels: usize, block: &[f32]| {
            let (mut tap, blocks) = channel(channels);
            tap(block, now);
            blocks.incoming.recv().unwrap().0
        };
        assert_eq!(*received(1, &[0.1, 0.1, 0.2, 0.2]), [0.1, 0.2]);
        assert_eq!(*received(2, &[0.1, 0.2, 0.3, 0.4]), [0.1, 0.2, 0.3, 0.4]);
        let surround = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6];
        assert_eq!(*received(6, &surround), surround);
    }

    #[test]
    fn missing_blocks_are_filled_with_silence_and_a_long_sleep_jumps() {
        let mut placer = Placer::default();
        assert_eq!(placer.place(0), Some((0, 0)));
        // Blocks 1 and 2 never came.
        assert_eq!(placer.place(3 * BLOCK + 1), Some((2, 3072)));
        assert_eq!(placer.place(4 * BLOCK + 1), Some((0, 4096)));
        // An hour later.
        let hour = 3_600_000_000_000;
        assert_eq!(placer.place(hour), Some((0, 172_800_000)));
        assert_eq!(nanos(172_800_000), hour);
    }
}
