//! The replay buffer: the last seconds of the encoded programme, video and audio, in memory.
//!
//! It is a sink like any other output, with no thread of its own: what the encoders push is put in
//! order and kept, from a keyframe on, and the oldest group of pictures goes as soon as the buffer
//! holds what it is to keep without it: never less than asked, at most one group more. A save
//! takes a copy of the frames (the data is shared, so that is cheap) and writes it on a thread of
//! its own, through the file writer of the recordings.

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard, PoisonError};

use super::order::{Frame, Order};
use super::queue::Queue;
use super::{Headers, Item, Sink};

pub(crate) struct Ring {
    inner: Mutex<Inner>,
    /// Nanoseconds to keep.
    keep: i64,
}

struct Inner {
    order: Order,
    headers: Headers,
    frames: VecDeque<Frame>,
}

impl Ring {
    /// A buffer of the audio `tracks` (bit 0 is track 1) and the video.
    pub(crate) fn new(tracks: u8, seconds: u32) -> Self {
        Self {
            inner: Mutex::new(Inner {
                order: Order::new(tracks),
                headers: Headers::default(),
                frames: VecDeque::new(),
            }),
            keep: i64::from(seconds.max(1)) * 1_000_000_000,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What the buffer holds now, as a queue for the file writer, timed from its first frame.
    pub(crate) fn clip(&self) -> Queue {
        let inner = self.lock();
        let start = inner.frames.front().map_or(0, |frame| frame.pts);
        let frames = inner.frames.iter().map(|frame| Frame {
            pts: frame.pts - start,
            ..frame.clone()
        });
        Queue::filled(inner.headers.clone(), frames.collect())
    }
}

impl Sink for Ring {
    fn push(&self, item: Item) {
        let mut inner = self.lock();
        match item {
            Item::VideoHeader(codec, config) => inner.headers.video = Some((codec, config)),
            Item::AudioHeader(track, config, delay) => {
                inner.headers.add_audio(track, config, delay);
            }
            Item::Frame(frame) => {
                inner.order.push(frame);
                while let Some(frame) = inner.order.pop() {
                    inner.frames.push_back(frame);
                }
                trim(&mut inner.frames, self.keep);
            }
        }
    }

    fn close(&self) {}
}

/// Drops the oldest groups of pictures while what stays still spans `keep`: the buffer holds
/// between `keep` and one group more. `frames` starts at a keyframe and stays so.
pub(crate) fn trim(frames: &mut VecDeque<Frame>, keep: i64) {
    while let Some(last) = frames.back().map(|frame| frame.pts) {
        // The next keyframe after the first frame, and whether it is early enough to start at.
        let mut later = frames.iter().enumerate().skip(1);
        let next = later.find(|(_, frame)| frame.video && frame.keyframe);
        match next {
            Some((index, start)) if last - start.pts >= keep => drop(frames.drain(..index)),
            _ => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::super::order::tests::{MS, audio, video};
    use super::*;

    #[test]
    fn the_buffer_keeps_whole_groups_of_pictures_and_never_less_than_asked() {
        // One keyframe a second, 4 frames each, and audio between them, for five seconds.
        let ring = Ring::new(1, 3);
        ring.push(Item::VideoHeader(crate::VideoCodec::H264, [1].into()));
        ring.push(Item::AudioHeader(0, [2].into(), 1024));
        for ms in (0..5000).step_by(250) {
            ring.push(Item::Frame(video(ms, ms % 1000 == 0)));
            ring.push(Item::Frame(audio(ms + 10)));
        }
        let clip = ring.clip();
        assert!(clip.headers().video.is_some() && clip.headers().tracks() == 1);
        let never = AtomicBool::new(false);
        let frames: Vec<_> = std::iter::from_fn(|| clip.pop(&never)).collect();
        let first = frames.first().unwrap();
        assert!(first.video && first.keyframe && first.pts == 0);
        // The last audio frame (4760) waits for video after it, which has not come. From the
        // keyframe at 1000 to the frame at 4750: the one at 2000 would leave 2.75 s.
        let span = frames.last().unwrap().pts - first.pts;
        assert!((3000 * MS..=4000 * MS).contains(&span), "{} ms", span / MS);
        assert_eq!(frames.iter().filter(|frame| frame.video).count(), 16);
    }

    #[test]
    fn a_group_of_pictures_longer_than_the_buffer_is_kept_whole() {
        // A keyframe every 5 s for a buffer of 3 s: the old code emptied it at every keyframe.
        let mut frames = VecDeque::new();
        for ms in (0..=7750).step_by(250) {
            frames.push_back(video(ms, ms % 5000 == 0));
            trim(&mut frames, 3000 * MS);
            let span = frames.back().unwrap().pts - frames.front().unwrap().pts;
            assert!(span >= (ms.min(3000)) * MS, "{} ms at {ms}", span / MS);
        }
        // At 8000 the group from 5000 on holds 3 s: the one before it goes.
        frames.push_back(video(8000, false));
        trim(&mut frames, 3000 * MS);
        assert_eq!(frames.front().unwrap().pts, 5000 * MS);
    }

    #[test]
    fn trimming_stops_without_a_later_keyframe() {
        let mut frames: VecDeque<_> = [video(0, true), video(5000, false)].into();
        trim(&mut frames, 1000 * MS);
        assert_eq!(frames.len(), 2);
    }
}
