//! The queue between the encoders and the thread of one output: a recording's file writer or a
//! stream destination's network thread.
//!
//! The encoders' threads push and never wait; the output's thread pops and waits. A destination
//! keeps at most [`super::stream::QUEUE_LIMIT`] of video: when its connection falls behind it
//! sheds what no other frame refers to first, then whole groups of pictures from the oldest, and
//! counts the video frames it dropped. A file has no frame to spare: a recording whose disk is
//! [`Limit::Fail`] behind is ended ([`Queue::overflowed`]) instead of filling the memory.
//!
//! # Stream delay
//!
//! A queue made [`Queue::delayed`] holds every frame back by the delay: the first frame is due
//! that long after it came, and each later one by its time after the first, so the frames leave
//! as they were encoded, only later. The frames are the encoded ones, shared with the other
//! outputs: holding them costs the stream's bitrate times the delay once, however many
//! destinations there are (6000 + 160 kbps for 30 s is 23 MB), on top of the limit above, which
//! then counts what waits beyond the delay.
//! - A stop ([`Sink::close`] by the last encoder) takes nothing more in but sends what is held, each
//!   frame when it is due, so the viewers see the last seconds before the stop at their pace;
//!   [`Queue::left`] says for how long. [`Queue::abandon`] drops them instead: "Stop now".
//! - A reconnect ([`Queue::restart`]) goes on at the first keyframe that is not due yet: what was
//!   due while the connection was gone is dropped, what is held keeps its time.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::order::{Frame, Order};
use super::{Headers, Item, Sink};

/// How often a waiting thread looks at its cancel flag.
const POLL: Duration = Duration::from_millis(100);

/// What a queue does when its output's thread falls behind, by the video it holds in
/// nanoseconds.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Limit {
    /// Everything is kept: what goes in is all there is (a clip).
    None,
    /// Over this much, frames are shed: a stream.
    Shed(i64),
    /// Over this much the output is given up, see [`Queue::overflowed`]: a file.
    Fail(i64),
}

pub(crate) struct Queue {
    inner: Mutex<Inner>,
    ready: Condvar,
    limit: Limit,
    /// Asks the video encoder for a keyframe, after everything was shed or on a restart.
    keyframe: Box<dyn Fn() + Send + Sync>,
    /// How long every frame is held back: the stream delay.
    delay: Duration,
}

struct Inner {
    order: Order,
    headers: Headers,
    out: VecDeque<Frame>,
    /// Encoders that still send here.
    open: usize,
    /// The output's thread gave up: what comes is dropped.
    abandoned: bool,
    /// More than [`Limit::Fail`] waited.
    overflowed: bool,
    /// Everything was shed: video waits for the next keyframe.
    skip_to_keyframe: bool,
    dropped: u64,
    /// A delayed queue, once it has a frame: when a frame of time 0 is due.
    due: Option<Instant>,
}

impl Inner {
    /// How long `frame` is still held back by the delay.
    fn held(&self, frame: &Frame) -> Duration {
        self.due.map_or(Duration::ZERO, |due| {
            let at = due + Duration::from_nanos(frame.pts.max(0) as u64);
            at.saturating_duration_since(Instant::now())
        })
    }
}

impl Queue {
    /// A queue for an output that listens to `encoders` encoders: the video encoder and an audio
    /// encoder for each of the audio `tracks` (bit 0 is track 1).
    pub(crate) fn new(
        tracks: u8,
        encoders: usize,
        limit: Limit,
        keyframe: Box<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            inner: Mutex::new(Inner {
                order: Order::new(tracks),
                headers: Headers::default(),
                out: VecDeque::new(),
                open: encoders,
                abandoned: false,
                overflowed: false,
                skip_to_keyframe: false,
                dropped: 0,
                due: None,
            }),
            ready: Condvar::new(),
            limit,
            keyframe,
            delay: Duration::ZERO,
        }
    }

    /// The same queue, holding every frame back by `delay` (see the module comment).
    pub(crate) fn delayed(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    /// A queue that already holds all it will: a clip of the replay buffer.
    pub(crate) fn filled(headers: Headers, frames: Vec<Frame>) -> Self {
        let queue = Self::new(headers.tracks(), 0, Limit::None, Box::new(|| {}));
        let mut inner = queue.lock();
        inner.headers = headers;
        inner.out = frames.into();
        drop(inner);
        queue
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The next frame, waiting for it and until it is due. `None` once every encoder is done and
    /// everything was taken, or when `cancel` is set.
    pub(crate) fn pop(&self, cancel: &AtomicBool) -> Option<Frame> {
        let mut inner = self.lock();
        loop {
            let wait = match inner.out.front().map(|front| inner.held(front)) {
                Some(Duration::ZERO) => return inner.out.pop_front(),
                Some(held) => held.min(POLL),
                None => POLL,
            };
            if self.done(&inner) || cancel.load(Ordering::Relaxed) {
                return None;
            }
            inner = self
                .ready
                .wait_timeout(inner, wait)
                .map_or_else(|poisoned| poisoned.into_inner().0, |(inner, _)| inner);
        }
    }

    /// Waits for `time`, and returns early with `true` when the encoders are done and nothing is
    /// held for later, or `cancel` is set: the output is to stop.
    pub(crate) fn wait(&self, time: Duration, cancel: &AtomicBool) -> bool {
        let until = Instant::now() + time;
        let mut inner = self.lock();
        loop {
            if self.done(&inner) || cancel.load(Ordering::Relaxed) {
                return true;
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            inner = self
                .ready
                .wait_timeout(inner, left.min(POLL))
                .map_or_else(|poisoned| poisoned.into_inner().0, |(inner, _)| inner);
        }
    }

    /// Whether the output's thread has nothing more to send: abandoned, or the encoders are done
    /// and, with a delay, what was held is all taken. Without a delay what is not due yet at the
    /// end is dropped, as it always was.
    fn done(&self, inner: &Inner) -> bool {
        inner.abandoned || (inner.open == 0 && (self.delay.is_zero() || inner.out.is_empty()))
    }

    /// How long until the last frame the queue holds is due: after a stop, how much of the
    /// stream delay is still to be sent.
    pub(crate) fn left(&self) -> Duration {
        let inner = self.lock();
        inner
            .out
            .back()
            .map_or(Duration::ZERO, |last| inner.held(last))
    }

    /// The encoders' configuration records, as far as they have sent them.
    pub(crate) fn headers(&self) -> Headers {
        self.lock().headers.clone()
    }

    /// Forgets what is queued and starts again at the next keyframe: a stream that reconnects.
    /// A delayed queue keeps what is not due yet, from the first keyframe there.
    pub(crate) fn restart(&self) {
        let mut inner = self.lock();
        let held = |frame: &Frame| frame.video && frame.keyframe && !inner.held(frame).is_zero();
        if let Some(keyframe) = inner.out.iter().position(held) {
            inner.out.drain(..keyframe);
            return;
        }
        inner.due = None;
        inner.out.clear();
        inner.order.restart();
        inner.skip_to_keyframe = false;
        drop(inner);
        (self.keyframe)();
    }

    /// Leaves out what comes from `at` on the session's clock on: a recording that pauses.
    pub(crate) fn pause(&self, at: i64) {
        self.lock().order.pause(at);
    }

    /// Goes on at the next keyframe from `at` on, which it asks the encoder for, counting on
    /// from where the pause began.
    pub(crate) fn resume(&self, at: i64) {
        self.lock().order.resume(at);
        (self.keyframe)();
    }

    /// The output's thread stops taking frames, and what is queued or held is dropped.
    pub(crate) fn abandon(&self) {
        let mut inner = self.lock();
        inner.abandoned = true;
        inner.out.clear();
        drop(inner);
        self.ready.notify_all();
    }

    /// How much video waits for the output's thread, from the oldest frame to the newest, beyond
    /// what the delay holds back.
    pub(crate) fn waiting(&self) -> Duration {
        Duration::from_nanos(span(&self.lock().out).max(0) as u64).saturating_sub(self.delay)
    }

    /// Video frames dropped because the output fell behind.
    pub(crate) fn dropped(&self) -> u64 {
        self.lock().dropped
    }

    /// Whether the queue gave its output up because more than [`Limit::Fail`] waited: it hands
    /// out nothing more.
    pub(crate) fn overflowed(&self) -> bool {
        self.lock().overflowed
    }

    /// Moves what `order` can hand out to `out`, and sheds when over the limit.
    fn release(&self, inner: &mut Inner) {
        let mut released = false;
        while let Some(frame) = inner.order.pop() {
            if inner.skip_to_keyframe && frame.video {
                if !frame.keyframe {
                    inner.dropped += 1;
                    continue;
                }
                inner.skip_to_keyframe = false;
            }
            if inner.due.is_none() && !self.delay.is_zero() {
                // The first frame: its time is 0.
                inner.due = Some(Instant::now() + self.delay);
            }
            inner.out.push_back(frame);
            released = true;
        }
        match self.limit {
            Limit::None => {}
            Limit::Shed(limit) => {
                let limit = limit + self.delay.as_nanos() as i64;
                let (dropped, everything) = shed(&mut inner.out, limit);
                inner.dropped += dropped;
                if everything {
                    inner.skip_to_keyframe = true;
                    (self.keyframe)();
                }
            }
            Limit::Fail(limit) => {
                if span(&inner.out) > limit {
                    inner.overflowed = true;
                    inner.abandoned = true;
                    inner.out.clear();
                    released = true;
                }
            }
        }
        if released {
            self.ready.notify_all();
        }
    }
}

impl Sink for Queue {
    fn push(&self, item: Item) {
        let mut inner = self.lock();
        // After the stop nothing more goes out, even what an encoder still had on its way.
        if inner.abandoned || inner.open == 0 {
            return;
        }
        match item {
            Item::VideoHeader(codec, config) => inner.headers.video = Some((codec, config)),
            Item::AudioHeader(track, config, delay) => {
                inner.headers.add_audio(track, config, delay);
            }
            Item::Frame(frame) => {
                inner.order.push(frame);
                self.release(&mut inner);
            }
        }
    }

    fn close(&self) {
        let mut inner = self.lock();
        inner.open = inner.open.saturating_sub(1);
        if inner.open == 0 {
            inner.order.finish();
            self.release(&mut inner);
        }
        drop(inner);
        self.ready.notify_all();
    }
}

/// Whether other frames refer to this access unit (AVCC): the `nal_ref_idc` of its first slice. A
/// unit without a slice counts as referenced.
fn referenced(mut unit: &[u8]) -> bool {
    while let [a, b, c, d, rest @ ..] = unit {
        let length = u32::from_be_bytes([*a, *b, *c, *d]) as usize;
        let Some(nal) = rest.get(..length.min(rest.len())) else {
            break;
        };
        if let Some(header) = nal.first()
            && matches!(header & 0x1F, 1 | 5)
        {
            return header & 0x60 != 0;
        }
        unit = &rest[nal.len()..];
    }
    true
}

/// The video `out` holds, from its first frame to its last, in nanoseconds.
fn span(out: &VecDeque<Frame>) -> i64 {
    let mut video = out.iter().filter(|frame| frame.video);
    let first = video.next().map(|frame| frame.pts);
    let last = video.next_back().map(|frame| frame.pts);
    first.zip(last).map_or(0, |(first, last)| last - first)
}

/// Makes `out` hold at most `limit` nanoseconds of video: drops the frames no other frame refers
/// to, then whole groups of pictures from the oldest, with the audio between them. Returns the video
/// frames dropped, and whether everything had to go (the next video is then a keyframe).
pub(crate) fn shed(out: &mut VecDeque<Frame>, limit: i64) -> (u64, bool) {
    if span(out) <= limit {
        return (0, false);
    }
    let before = out.len();
    out.retain(|frame| !frame.video || frame.keyframe || referenced(&frame.data));
    let mut dropped = (before - out.len()) as u64;
    while span(out) > limit {
        let videos = |frames: std::collections::vec_deque::Drain<'_, Frame>| {
            frames.filter(|frame| frame.video).count() as u64
        };
        // The next keyframe after the first frame.
        let next = out
            .iter()
            .skip(1)
            .position(|frame| frame.video && frame.keyframe);
        match next {
            Some(index) => dropped += videos(out.drain(..=index)),
            None => {
                dropped += videos(out.drain(..));
                return (dropped, true);
            }
        }
    }
    (dropped, false)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::order::tests::{MS, audio, video};
    use super::*;

    fn frames(out: &VecDeque<Frame>) -> Vec<(bool, i64)> {
        out.iter()
            .map(|frame| (frame.video, frame.pts / MS))
            .collect()
    }

    /// A P-frame that nothing refers to: `nal_ref_idc` 0, behind an SEI.
    fn disposable(ms: i64) -> Frame {
        Frame {
            data: Arc::from(&[0, 0, 0, 2, 0x06, 0x05, 0, 0, 0, 1, 0x01][..]),
            ..video(ms, false)
        }
    }

    #[test]
    fn a_queue_under_its_limit_keeps_everything() {
        let mut out: VecDeque<_> = [video(0, true), audio(10), video(100, false)].into();
        assert_eq!(shed(&mut out, 100 * MS), (0, false));
        assert_eq!(out.len(), 3);
    }

    #[test]
    fn non_reference_frames_go_first() {
        let mut out: VecDeque<_> = [
            video(0, true),
            disposable(100),
            video(200, false),
            disposable(300),
        ]
        .into();
        assert_eq!(shed(&mut out, 250 * MS), (2, false));
        assert_eq!(frames(&out), [(true, 0), (true, 200)]);
    }

    #[test]
    fn then_whole_groups_of_pictures_from_the_oldest_with_their_audio() {
        let mut out: VecDeque<_> = [
            video(0, true),
            audio(10),
            video(500, false),
            video(1000, true),
            audio(1010),
            video(1500, false),
            video(2000, true),
            audio(2010),
        ]
        .into();
        // 2 s of video in a queue that may hold 1.5 s: the oldest group goes.
        assert_eq!(shed(&mut out, 1500 * MS), (2, false));
        assert_eq!(
            frames(&out),
            [
                (true, 1000),
                (false, 1010),
                (true, 1500),
                (true, 2000),
                (false, 2010)
            ]
        );
        // Without a later keyframe to start from, everything goes.
        let mut out: VecDeque<_> = [video(0, true), video(500, false), audio(600)].into();
        assert_eq!(shed(&mut out, 100 * MS), (2, true));
        assert!(out.is_empty());
    }

    #[test]
    fn after_everything_was_shed_video_waits_for_a_keyframe() {
        let asked = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let counted = Arc::clone(&asked);
        let keyframe = Box::new(move || {
            counted.fetch_add(1, Ordering::Relaxed);
        });
        let queue = Queue::new(0, 1, Limit::Shed(100 * MS), keyframe);
        queue.push(Item::Frame(video(0, true)));
        queue.push(Item::Frame(video(50, false)));
        // The connection is stuck: nothing is taken, and 200 ms is over the limit.
        queue.push(Item::Frame(video(200, false)));
        assert_eq!(asked.load(Ordering::Relaxed), 1, "a keyframe was asked for");
        queue.push(Item::Frame(video(233, false)));
        queue.push(Item::Frame(video(266, true)));
        queue.close();
        let never = AtomicBool::new(false);
        let left: Vec<_> = std::iter::from_fn(|| queue.pop(&never))
            .map(|frame| (frame.pts / MS, frame.keyframe))
            .collect();
        assert_eq!(left, [(266, true)]);
        assert_eq!(queue.dropped(), 4);
    }

    fn delayed(delay_ms: u64, limit_ms: i64) -> Queue {
        Queue::new(0, 1, Limit::Shed(limit_ms * MS), Box::new(|| {}))
            .delayed(Duration::from_millis(delay_ms))
    }

    #[test]
    fn a_delayed_queue_hands_each_frame_out_the_delay_after_it_came_in_order_and_unchanged() {
        let queue = delayed(150, 2000);
        let sent = [video(0, true), video(40, false), video(80, false)];
        let pushed = Instant::now();
        for frame in &sent {
            queue.push(Item::Frame(frame.clone()));
        }
        assert_eq!(queue.waiting(), Duration::ZERO, "held, not behind");
        let never = AtomicBool::new(false);
        for frame in &sent {
            assert_eq!(queue.pop(&never).as_ref(), Some(frame));
            let after = pushed.elapsed().as_millis() as i64;
            assert!(after >= 150 + frame.pts / MS, "{after} ms");
        }
    }

    #[test]
    fn a_stop_sends_what_a_delayed_queue_holds_in_order_at_its_pace_and_nothing_after_it() {
        let queue = delayed(150, 2000);
        let sent = [video(0, true), video(40, false), video(80, false)];
        let pushed = Instant::now();
        for frame in &sent {
            queue.push(Item::Frame(frame.clone()));
        }
        queue.close();
        // Captured after the stop: never sent.
        queue.push(Item::Frame(video(120, false)));
        assert!(
            queue.left() > Duration::from_millis(150),
            "{:?}",
            queue.left()
        );
        let never = AtomicBool::new(false);
        assert!(!queue.wait(Duration::ZERO, &never), "a reconnect goes on");
        for frame in &sent {
            assert_eq!(queue.pop(&never).as_ref(), Some(frame));
            let after = pushed.elapsed().as_millis() as i64;
            assert!(after >= 150 + frame.pts / MS, "{after} ms");
        }
        assert_eq!(queue.pop(&never), None);
        assert_eq!(queue.left(), Duration::ZERO);
        assert!(
            queue.wait(Duration::from_secs(60), &never),
            "then the stream ends"
        );
    }

    #[test]
    fn stop_now_drops_what_a_stopped_delayed_queue_holds() {
        let queue = Arc::new(delayed(60_000, 2000));
        queue.push(Item::Frame(video(0, true)));
        queue.close();
        assert!(queue.left() > Duration::from_secs(59));
        let popping = Arc::clone(&queue);
        let started = Instant::now();
        let pop = std::thread::spawn(move || popping.pop(&AtomicBool::new(false)));
        std::thread::sleep(Duration::from_millis(50));
        queue.abandon();
        assert_eq!(pop.join().unwrap(), None);
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(queue.left(), Duration::ZERO);
    }

    #[test]
    fn without_a_delay_a_stop_ends_a_reconnect_at_once() {
        let queue = Queue::new(0, 1, Limit::Shed(2000 * MS), Box::new(|| {}));
        queue.push(Item::Frame(video(0, true)));
        queue.close();
        assert!(queue.wait(Duration::from_secs(60), &AtomicBool::new(false)));
    }

    #[test]
    fn a_delayed_queue_is_cancelled_while_it_holds_its_frames() {
        let queue = delayed(60_000, 2000);
        queue.push(Item::Frame(video(0, true)));
        assert_eq!(queue.pop(&AtomicBool::new(true)), None);
    }

    #[test]
    fn a_delayed_queue_sheds_only_beyond_the_delay_and_its_limit() {
        let queue = delayed(1000, 500);
        for ms in (0..=1500).step_by(500) {
            queue.push(Item::Frame(video(ms, true)));
        }
        assert_eq!(queue.dropped(), 0, "the delay and half a second may wait");
        assert_eq!(queue.waiting(), Duration::from_millis(500));
        queue.push(Item::Frame(video(2000, true)));
        assert_eq!(queue.dropped(), 1);
    }

    #[test]
    fn a_reconnect_keeps_what_a_delayed_queue_holds_from_the_first_keyframe_not_due() {
        let queue = delayed(100, 2000);
        for (ms, keyframe) in [(0, true), (50, false), (60_000, true), (60_050, false)] {
            queue.push(Item::Frame(video(ms, keyframe)));
        }
        // The connection is gone for longer than the first two frames are held.
        std::thread::sleep(Duration::from_millis(200));
        queue.restart();
        queue.close();
        let inner = queue.lock();
        assert_eq!(frames(&inner.out), [(true, 60_000), (true, 60_050)]);
    }

    #[test]
    fn a_file_whose_disk_does_not_keep_up_is_given_up_instead_of_filling_the_memory() {
        let queue = Queue::new(0, 1, Limit::Fail(1000 * MS), Box::new(|| {}));
        for ms in (0..=1000).step_by(250) {
            queue.push(Item::Frame(video(ms, ms == 0)));
        }
        assert!(!queue.overflowed(), "one second may wait");
        queue.push(Item::Frame(video(1250, false)));
        assert!(queue.overflowed());
        // The writer gets nothing more and does not wait for it, and nothing more is kept.
        queue.push(Item::Frame(video(1500, false)));
        assert_eq!(queue.pop(&AtomicBool::new(false)), None);
    }

    #[test]
    fn the_first_slice_says_whether_a_frame_is_referenced() {
        assert!(referenced(&video(0, false).data));
        assert!(!referenced(&disposable(0).data));
        assert!(referenced(&[]));
    }
}
