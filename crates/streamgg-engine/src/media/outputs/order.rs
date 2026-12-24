//! What every output does with the packets it gets: start at a keyframe, count time from there,
//! and hand out every track in the order of their times.
//!
//! The video and the audio encoder of an output deliver on threads of their own, each track in
//! order but the two a little apart. [`Order`] holds the track that is ahead until the other has
//! caught up, so that a file gets its blocks and a stream its packets in time order.
//!
//! A recording can pause ([`Order::pause`]): what comes from then on is left out, until a video
//! keyframe at or after the time it resumes ([`Order::resume`]). The frames after that keyframe
//! count on from where the pause began, so the file has no gap in its time.

use std::collections::VecDeque;
use std::sync::Arc;

use super::super::audio::TRACKS;

/// How far one track may run ahead while the other has nothing to give: further, the other is
/// late (its encoder stalled or failed) and the first goes on without it.
const WAIT: i64 = 1_000_000_000;
/// The audio frames kept while the first keyframe has not come yet: two seconds.
const EARLY_AUDIO: usize = 94;

/// One encoded frame as the outputs pass it around: shared between them, never copied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Frame {
    pub video: bool,
    /// Audio only: the track, 0 for track 1.
    pub track: u8,
    pub data: Arc<[u8]>,
    /// Nanoseconds on the output session's clock. For audio, when its first sample is heard: the
    /// encoder's priming is already taken off.
    pub pts: i64,
    /// Video only: a place to start decoding. Every audio frame is one.
    pub keyframe: bool,
}

/// The frames of one output, put in order.
pub(crate) struct Order {
    /// The audio tracks that come, as a mask: bit 0 is track 1.
    tracks: u8,
    /// The time of the output's first keyframe: what it counts from.
    origin: Option<i64>,
    /// The inputs have ended: nothing waits any more.
    ended: bool,
    /// The video, then each audio track.
    queues: [VecDeque<Frame>; 1 + TRACKS],
    /// While paused: from when on the session's clock, and when it resumes once asked to.
    pause: Option<(i64, Option<i64>)>,
    /// Audio that came after the resume was asked for, before the keyframe it resumes at.
    resuming: Vec<Frame>,
    /// How long the pauses took, taken off every frame after them.
    shift: i64,
    /// Where the last pause began and the shift before it: a frame that comes late from before
    /// the pause keeps that shift.
    last_pause: (i64, i64),
}

impl Order {
    pub(crate) fn new(tracks: u8) -> Self {
        Self {
            tracks,
            origin: None,
            ended: false,
            queues: Default::default(),
            pause: None,
            resuming: Vec::new(),
            shift: 0,
            last_pause: (i64::MIN, 0),
        }
    }

    /// Leaves out every frame from `at` (on the session's clock) on, until [`Order::resume`].
    pub(crate) fn pause(&mut self, at: i64) {
        if self.pause.is_none() {
            self.pause = Some((at, None));
        }
    }

    /// Goes on at the first video keyframe at or after `at`; the frames before it are left out.
    pub(crate) fn resume(&mut self, at: i64) {
        if let Some((from, _)) = self.pause {
            self.pause = Some((from, Some(at)));
        }
    }

    /// Whether the output is paused, also while it waits for the keyframe it resumes at.
    #[cfg(test)]
    fn paused(&self) -> bool {
        self.pause.is_some()
    }

    /// Takes a frame on the session's clock to the output's: without the pauses before it, or
    /// `None` when a pause leaves it out.
    fn unpaused(&mut self, mut frame: Frame) -> Option<Frame> {
        if let Some((from, until)) = self.pause
            && frame.pts >= from
        {
            let until = until?;
            if frame.pts < until {
                return None;
            }
            if !frame.video {
                self.resuming.push(frame);
                // The keyframe was asked for; audio waits for it a few seconds at most.
                if self.resuming.len() > EARLY_AUDIO {
                    self.resuming.remove(0);
                }
                return None;
            }
            if !frame.keyframe {
                return None;
            }
            // Resumes here: from now on this keyframe's time is where the pause began.
            let keyframe = frame.pts;
            self.last_pause = (from, self.shift);
            self.shift += keyframe - from;
            self.pause = None;
            self.push(frame);
            for sound in std::mem::take(&mut self.resuming) {
                if sound.pts >= keyframe {
                    self.push(sound);
                }
            }
            return None;
        }
        let (before, shift) = self.last_pause;
        frame.pts -= if frame.pts < before {
            shift
        } else {
            self.shift
        };
        Some(frame)
    }

    /// Whether the queue `index` (0 for the video, then the audio tracks) gets frames.
    fn comes(&self, index: usize) -> bool {
        index == 0 || self.tracks & 1 << (index - 1) != 0
    }

    /// Takes the next frame of any track. Video before the first keyframe is dropped, and so is
    /// audio from before it.
    pub(crate) fn push(&mut self, frame: Frame) {
        if let Some(frame) = self.unpaused(frame) {
            self.push_unpaused(frame);
        }
    }

    fn push_unpaused(&mut self, frame: Frame) {
        if frame.video {
            if self.origin.is_none() {
                if !frame.keyframe {
                    return;
                }
                self.origin = Some(frame.pts);
                for sound in &mut self.queues[1..] {
                    sound.retain(|sound| sound.pts >= frame.pts);
                }
            }
            self.queues[0].push_back(frame);
            return;
        }
        let index = 1 + usize::from(frame.track);
        if !self.comes(index) || self.origin.is_some_and(|origin| frame.pts < origin) {
            return;
        }
        let sound = &mut self.queues[index];
        sound.push_back(frame);
        if self.origin.is_none() && sound.len() > EARLY_AUDIO {
            sound.pop_front();
        }
    }

    /// The next frame in time order, its time counted from the first keyframe; `None` while the
    /// next one is not known yet. A track that has nothing holds the others back until the one
    /// that would go has waited [`WAIT`].
    pub(crate) fn pop(&mut self) -> Option<Frame> {
        let origin = self.origin?;
        let (mut next, mut missing) = (None::<usize>, false);
        for index in (0..self.queues.len()).filter(|index| self.comes(*index)) {
            let earliest = |other: usize| self.queues[other].front().map(|frame| frame.pts);
            match earliest(index) {
                None => missing = true,
                // On a tie the video goes first.
                Some(pts) if next.is_none_or(|next| Some(pts) < earliest(next)) => {
                    next = Some(index);
                }
                Some(_) => {}
            }
        }
        let next = next?;
        let queue = &self.queues[next];
        let span = |front: &Frame| queue.back().map_or(0, |back| back.pts - front.pts);
        let waits = !self.ended && queue.front().is_some_and(|front| span(front) < WAIT);
        if missing && waits {
            return None;
        }
        let mut frame = self.queues[next].pop_front()?;
        frame.pts -= origin;
        Some(frame)
    }

    /// The inputs have ended: [`Order::pop`] hands out everything that is left.
    pub(crate) fn finish(&mut self) {
        self.ended = true;
    }

    /// Forgets everything and starts again at the next keyframe, counting from there.
    pub(crate) fn restart(&mut self) {
        self.origin = None;
        self.pause = None;
        self.resuming.clear();
        self.queues.iter_mut().for_each(VecDeque::clear);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const MS: i64 = 1_000_000;

    pub(crate) fn video(ms: i64, keyframe: bool) -> Frame {
        Frame {
            video: true,
            track: 0,
            data: Arc::from(&[0, 0, 0, 1, if keyframe { 0x65 } else { 0x41 }][..]),
            pts: ms * MS,
            keyframe,
        }
    }

    pub(crate) fn audio(ms: i64) -> Frame {
        Frame {
            video: false,
            track: 0,
            data: Arc::from(&[0x21][..]),
            pts: ms * MS,
            keyframe: true,
        }
    }

    fn drain(order: &mut Order) -> Vec<(bool, i64)> {
        std::iter::from_fn(|| order.pop())
            .map(|frame| (frame.video, frame.pts / MS))
            .collect()
    }

    #[test]
    fn an_output_starts_at_a_keyframe_and_counts_from_it() {
        let mut order = Order::new(1);
        // Audio that came before the keyframe; only what is not older than it stays.
        order.push(audio(990));
        order.push(audio(1010));
        order.push(video(1000, false));
        assert_eq!(drain(&mut order), [], "nothing before the first keyframe");
        order.push(video(1033, true));
        order.push(audio(1031));
        order.push(audio(1052));
        order.push(video(1066, false));
        order.push(audio(1074));
        assert_eq!(
            drain(&mut order),
            [(true, 0), (false, 19), (true, 33)],
            "the track that is ahead waits for the other"
        );
        order.finish();
        assert_eq!(drain(&mut order), [(false, 41)]);
    }

    #[test]
    fn a_track_that_stalls_holds_the_other_back_for_a_second_at_most() {
        let mut order = Order::new(1);
        for frame in 0..30 {
            order.push(video(frame * 33, frame == 0));
        }
        assert_eq!(drain(&mut order), [], "under a second: waiting for audio");
        for frame in 30..35 {
            order.push(video(frame * 33, false));
        }
        let released = drain(&mut order);
        assert_eq!(released.first(), Some(&(true, 0)));
        assert!(released.iter().all(|(video, _)| *video));
        // A video-only output never waits.
        let mut order = Order::new(0);
        order.push(video(0, true));
        order.push(audio(5));
        assert_eq!(drain(&mut order), [(true, 0)]);
    }

    #[test]
    fn a_restart_waits_for_the_next_keyframe_and_counts_from_it() {
        let mut order = Order::new(0);
        order.push(video(0, true));
        assert_eq!(drain(&mut order), [(true, 0)]);
        order.restart();
        order.push(video(33, false));
        order.push(video(66, true));
        assert_eq!(drain(&mut order), [(true, 0)]);
    }

    #[test]
    fn a_pause_leaves_a_gap_out_and_resumes_at_a_keyframe_where_it_paused() {
        let mut order = Order::new(1);
        order.push(video(0, true));
        order.push(audio(0));
        order.push(video(33, false));
        order.push(audio(21));
        order.pause(50 * MS);
        // Late audio from before the pause still goes in; nothing from after it does.
        order.push(audio(42));
        order.push(video(66, false));
        order.push(audio(64));
        order.push(video(2000, true));
        order.resume(3000 * MS);
        // Before the resume time, and after it until a keyframe: left out.
        order.push(video(2990, true));
        order.push(audio(3001));
        order.push(audio(3010));
        order.push(video(3033, false));
        assert!(order.paused(), "waits for a keyframe");
        order.push(video(3066, true));
        assert!(!order.paused());
        order.push(audio(3070));
        order.push(video(3100, false));
        order.finish();
        // The keyframe at 3066 comes right where the pause began (50); the audio after it with
        // the same shift (3070 - 3016 = 54), what came between the resume and it is gone.
        assert_eq!(
            drain(&mut order),
            [
                (true, 0),
                (false, 0),
                (false, 21),
                (true, 33),
                (false, 42),
                (true, 50),
                (false, 54),
                (true, 84),
            ]
        );
    }

    #[test]
    fn audio_tracks_come_in_time_order_and_one_that_stalls_holds_the_rest_back_a_second_at_most() {
        let on = |track, ms| Frame { track, ..audio(ms) };
        let drain = |order: &mut Order| -> Vec<(bool, u8, i64)> {
            let frames = std::iter::from_fn(|| order.pop());
            let frames = frames.map(|frame| (frame.video, frame.track, frame.pts / MS));
            frames.collect()
        };
        // Tracks 1 and 3.
        let mut order = Order::new(0b101);
        order.push(video(0, true));
        order.push(on(0, 5));
        order.push(on(1, 1));
        assert_eq!(drain(&mut order), [], "track 3 has nothing yet");
        order.push(on(2, 3));
        order.push(video(33, false));
        // In time order, and track 2, which is not the output's, left out. Track 1's frame at 5
        // waits for track 3 again.
        assert_eq!(drain(&mut order), [(true, 0, 0), (false, 2, 3)]);

        // Track 3 stalls: track 1 goes on once it has a second queued.
        for ms in (26..1000).step_by(21) {
            order.push(on(0, ms));
        }
        assert_eq!(drain(&mut order), []);
        for ms in (1001..1100).step_by(21) {
            order.push(on(0, ms));
        }
        assert_eq!(drain(&mut order), [(false, 0, 5), (false, 0, 26)]);
    }
}
