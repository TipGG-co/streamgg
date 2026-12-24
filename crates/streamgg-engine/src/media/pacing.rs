//! When a camera's frame is shown: at its own pace, by the time it was captured, not by when it
//! arrived.
//!
//! A camera's frames are captured at an even pace but arrive unevenly: on a built-in camera of
//! macOS 105 to 150 ms after their capture, so 21 to 42 ms apart at 30 fps; on Windows (an EMEET
//! SmartCam S600 through Media Foundation) mostly 34 ms after, but now and then a sensor frame
//! earlier or two frames at once. Taking the newest that had arrived showed many of them for one
//! or three frames of a 60 fps canvas instead of two. So each frame keeps its capture time, and a
//! canvas frame due at `t` shows the newest one captured by `t − delay`, where the delay is how
//! late the frames have arrived lately ([`Latency`]): the frames are then shown at their own
//! pace, a little later than the earliest of them could be.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Frames that arrived and wait for their time; more and the oldest go. On macOS they are
/// buffers of the capture's pool, which drops frames when too many are held; on Windows each is
/// a texture of the camera's own. A few tens of milliseconds of them wait here (the spread of
/// their arrival), one or two at 30 fps.
pub(crate) const WAITING: usize = 4;

/// How long after their capture the frames are shown: as late as they have arrived lately, and
/// [`Latency::MARGIN`] more. It goes up with the first frame that comes later, and down only
/// once a whole [`Latency::WINDOW`] of frames came clearly earlier: each change moves the frames
/// against the canvas' frame times, which shows a frame once or three times instead of twice.
#[derive(Debug, Default)]
pub(crate) struct Latency {
    delay: Duration,
    /// The latest frame of the window that runs, and when that window started.
    latest: Duration,
    since: Option<Instant>,
}

impl Latency {
    const MARGIN: Duration = Duration::from_millis(2);
    const WINDOW: Duration = Duration::from_secs(5);
    /// How much earlier a window's frames must all have come for the delay to go down.
    const SLACK: Duration = Duration::from_millis(8);
    /// A frame later than this is a hiccup to show at once, not a delay to keep.
    const MOST: Duration = Duration::from_millis(300);

    /// A frame arrived at `now`, captured `ago`.
    fn arrived(&mut self, ago: Duration, now: Instant) {
        let ago = ago.min(Self::MOST);
        self.delay = self.delay.max(ago + Self::MARGIN);
        self.latest = self.latest.max(ago);
        let since = *self.since.get_or_insert(now);
        if now.saturating_duration_since(since) >= Self::WINDOW {
            if self.latest + Self::MARGIN + Self::SLACK < self.delay {
                self.delay = self.latest + Self::MARGIN;
            }
            self.latest = Duration::ZERO;
            self.since = Some(now);
        }
    }
}

/// A running camera that delivered no frame for this long is treated as ended, so the render
/// thread starts it again; a camera sends frames all the time, and this is longer than a slow
/// one takes to start.
pub(crate) const STALL: Duration = Duration::from_secs(6);

/// Notices a camera that runs and delivers nothing (its driver hangs, another app took it and
/// the system did not say so). The render thread shows it how many frames the camera has
/// delivered so far, with every frame it draws.
pub(crate) struct Stall {
    /// The count seen last, and when it last changed.
    seen: (u64, Instant),
}

impl Stall {
    /// For a camera that starts at `now`.
    pub(crate) fn new(now: Instant) -> Self {
        Self { seen: (0, now) }
    }

    /// The camera has delivered `delivered` frames by `now`.
    pub(crate) fn saw(&mut self, delivered: u64, now: Instant) {
        if delivered != self.seen.0 {
            self.seen = (delivered, now);
        }
    }

    /// Whether no frame came for [`STALL`].
    pub(crate) fn stalled(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.seen.1) > STALL
    }
}

/// What arrived and was not shown yet.
pub(crate) struct Waiting<T> {
    /// Oldest first, each with when it was captured.
    frames: VecDeque<(Instant, T)>,
    latency: Latency,
}

impl<T> Default for Waiting<T> {
    fn default() -> Self {
        Self {
            frames: VecDeque::with_capacity(WAITING + 1),
            latency: Latency::default(),
        }
    }
}

impl<T> Waiting<T> {
    /// `frame` arrived at `now`, captured `ago`.
    pub(crate) fn arrived(&mut self, frame: T, ago: Duration, now: Instant) {
        self.latency.arrived(ago, now);
        let captured = now.checked_sub(ago).unwrap_or(now);
        self.frames.push_back((captured, frame));
        if self.frames.len() > WAITING {
            self.frames.pop_front();
            // More wait than the pool can spare: the delay is longer than the frames need (it
            // went up for one that came very late). The oldest that waits is due now, or the
            // picture would stand still until the delay comes down by itself.
            if let Some((oldest, _)) = self.frames.front() {
                let waited = now.saturating_duration_since(*oldest);
                self.latency.delay = self.latency.delay.min(waited);
            }
        }
    }

    /// Takes the frames captured by `due` less the delay and returns the newest of them: the
    /// one to show in the canvas frame due then. The others came too late for their own time
    /// and are let go.
    pub(crate) fn due(&mut self, due: Instant) -> Option<T> {
        let by = due.checked_sub(self.latency.delay)?;
        let mut newest = None;
        while self
            .frames
            .front()
            .is_some_and(|(captured, _)| *captured <= by)
        {
            newest = self.frames.pop_front().map(|(_, frame)| frame);
        }
        newest
    }

    /// The frames that wait, oldest first.
    #[cfg(windows)]
    pub(crate) fn frames(&self) -> impl Iterator<Item = &T> {
        self.frames.iter().map(|(_, frame)| frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_camera_has_stalled_when_no_frame_came_for_six_seconds() {
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        // It may take its time to start, but not for ever.
        let mut stall = Stall::new(start);
        assert!(!stall.stalled(at(6)));
        assert!(stall.stalled(at(7)));
        // Frames come: the time counts from the last one that was new.
        stall.saw(1, at(5));
        assert!(!stall.stalled(at(11)));
        stall.saw(1, at(11));
        assert!(stall.stalled(at(12)));
        stall.saw(2, at(12));
        assert!(!stall.stalled(at(12)));
        // The render thread drew nothing for a while (the window was hidden): the camera went
        // on meanwhile, which the count says before anyone asks.
        stall.saw(900, at(60));
        assert!(!stall.stalled(at(60)));
    }

    #[test]
    fn a_frame_is_shown_once_its_capture_is_the_delay_ago_and_older_ones_go() {
        let start = Instant::now() + Duration::from_secs(1);
        let ms = |ms: u64| start + Duration::from_millis(ms);
        let mut waiting = Waiting::default();
        // Captured at 0, 33 and 67 ms, each arriving 100 ms later: the delay is 102 ms.
        for (index, captured) in [0, 33, 67].into_iter().enumerate() {
            waiting.arrived(index, Duration::from_millis(100), ms(captured + 100));
        }
        assert_eq!(waiting.due(ms(120)), Some(0));
        assert_eq!(waiting.due(ms(130)), None, "the next one is not due yet");
        // A canvas frame came late: the frame due before it is let go for the newer one.
        assert_eq!(waiting.due(ms(170)), Some(2));
        assert!(waiting.frames.is_empty());
    }

    #[test]
    fn after_one_very_late_frame_the_picture_goes_on_instead_of_standing_still() {
        let start = Instant::now() + Duration::from_secs(1);
        let mut waiting = Waiting::default();
        let frame = Duration::from_nanos(33_333_333);
        let tick = Duration::from_nanos(16_666_667);
        // Frame 10 arrives 270 ms after its capture, the others 100 ms after theirs.
        for index in 0..60_u32 {
            let ago = Duration::from_millis(if index == 10 { 270 } else { 100 });
            waiting.arrived(index, ago, start + frame * index + ago);
        }
        let mut shown = Vec::new();
        let mut tick_at = start + frame * 60 + Duration::from_millis(100);
        for _ in 0..40 {
            for index in 60..200_u32 {
                let arrives = start + frame * index + Duration::from_millis(100);
                if arrives <= tick_at && arrives > tick_at - tick {
                    waiting.arrived(index, Duration::from_millis(100), arrives);
                }
            }
            if let Some(index) = waiting.due(tick_at) {
                shown.push(index);
            }
            tick_at += tick;
        }
        // About one new frame every two canvas frames, in order.
        assert!(shown.len() >= 18, "{shown:?}");
        assert!(
            shown.windows(2).all(|pair| pair[1] == pair[0] + 1),
            "{shown:?}"
        );
    }

    #[test]
    fn the_delay_follows_the_latest_arrival_at_once_and_goes_down_only_after_a_quiet_window() {
        let start = Instant::now();
        let mut latency = Latency::default();
        let ms = Duration::from_millis;
        latency.arrived(ms(120), start);
        assert_eq!(latency.delay, ms(122));
        latency.arrived(ms(150), start + ms(33));
        assert_eq!(latency.delay, ms(152), "a later frame raises it at once");
        // A whole window of frames that came 30 ms earlier (the first window still had the late
        // one): it goes down when that window ends.
        for frame in 2..400 {
            latency.arrived(ms(120), start + ms(33) * frame);
        }
        assert_eq!(latency.delay, ms(122));
        // Frames within the slack of it leave it where it is.
        for frame in 400..700 {
            latency.arrived(ms(115), start + ms(33) * frame);
        }
        assert_eq!(latency.delay, ms(122));
        // A stall is not kept as a delay.
        latency.arrived(Duration::from_secs(2), start + ms(33) * 700);
        assert_eq!(latency.delay, Latency::MOST + Latency::MARGIN);
    }

    #[test]
    fn a_frame_that_arrives_a_sensor_frame_early_or_late_keeps_its_place() {
        // What a Windows camera did at 30 fps: most frames 34 ms after their capture, some 18 ms
        // after, some held back and delivered with the next.
        let start = Instant::now() + Duration::from_secs(1);
        let frame = Duration::from_nanos(33_333_333);
        let tick = Duration::from_nanos(16_666_667);
        let ago = |index: u32| {
            Duration::from_millis(match index % 7 {
                3 => 18,
                5 => 34 + 33,
                _ => 34,
            })
        };
        let mut waiting = Waiting::default();
        let mut shown = Vec::new();
        let mut next = 0_u32;
        for step in 0..600_u32 {
            // The render thread reaches the camera up to 9 ms after the frame's time.
            let due = start + tick * step;
            let reached = due + Duration::from_millis(u64::from(step * 7 % 10));
            while start + frame * next + ago(next) <= reached {
                waiting.arrived(next, ago(next), start + frame * next + ago(next));
                next += 1;
            }
            if let Some(index) = waiting.due(due) {
                shown.push((step, index));
            }
        }
        // After the first window, each frame is held for exactly two canvas frames.
        let settled: Vec<_> = shown.iter().filter(|(step, _)| *step > 360).collect();
        assert!(settled.len() > 100, "{shown:?}");
        let held: Vec<u32> = settled
            .windows(2)
            .map(|pair| pair[1].0 - pair[0].0)
            .collect();
        assert!(held.iter().all(|ticks| *ticks == 2), "{held:?}");
        assert!(settled.windows(2).all(|pair| pair[1].1 == pair[0].1 + 1));
    }
}
