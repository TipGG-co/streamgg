//! "Lower bitrate when congested" (Settings › Stream): a stream destination whose connection
//! does not keep up gets a lower video bitrate, step by step, and its bitrate back once the
//! connection has kept up for a while.
//!
//! Each destination has a [`Congestion`] that the main thread updates whenever it pumps the
//! engine, from what waits in the destination's queue and what the queue dropped. While the
//! destination is not up (it starts or reconnects) it is not updated: its queue then fills for a
//! reason a lower bitrate does not help with.
//!
//! The bitrate is the encoder's, and outputs that want the same settings share one encoder. So:
//! - the stream's destinations share one encoder, which encodes at the lowest bitrate any of
//!   them asks for: the connection that keeps up least sets it for all;
//! - while this is on, the stream does not share its encoder with a recording or the replay
//!   buffer of the same settings (`Outputs::attach`): they get one of their own, a second encode
//!   session, and keep the bitrate of the settings. Off, they share one as before;
//! - an encoder that a recording or the replay buffer uses too keeps the bitrate of the settings:
//!   a recording is never made worse because a connection was slow. That is the case when a
//!   second encoder does not start (NVENC limits the sessions on consumer cards) and the stream
//!   shares theirs after all.

use std::time::{Duration, Instant};

/// More video than this waiting for the connection: congested.
const BEHIND: Duration = Duration::from_millis(500);
/// No more video than this waiting, and nothing dropped: the connection keeps up.
const CALM: Duration = Duration::from_millis(100);
/// Between two steps down: what waits was encoded at the bitrate before, and needs that long
/// to go out.
const SETTLE: Duration = Duration::from_secs(2);
/// How long the connection keeps up before a step up, and between two steps up.
const STABLE: Duration = Duration::from_secs(20);

/// The bitrate one destination asks for.
#[derive(Debug)]
pub(crate) struct Congestion {
    /// The bitrate of the settings: the most this asks for.
    configured: u32,
    current: u32,
    /// When `current` last changed, or this started.
    changed: Instant,
    /// Since when the connection has kept up.
    calm_since: Option<Instant>,
    /// The queue's count of dropped frames at the last update.
    dropped: u64,
}

impl Congestion {
    pub(crate) fn new(configured: u32, now: Instant) -> Self {
        Self {
            configured,
            current: configured,
            changed: now,
            calm_since: None,
            dropped: 0,
        }
    }

    /// The bitrate asked for now, in kbps.
    pub(crate) fn kbps(&self) -> u32 {
        self.current
    }

    /// The least it asks for: 40% of the settings' bitrate.
    fn floor(&self) -> u32 {
        self.configured * 2 / 5
    }

    /// Takes what the destination's queue says at `now`: how much video waits in it, and how
    /// many frames it has dropped since the stream started. Returns the new bitrate when it
    /// changes: 20% less while congested (no lower than [`Congestion::floor`]), a tenth of the
    /// settings' more once the connection has kept up for [`STABLE`].
    pub(crate) fn update(&mut self, now: Instant, waiting: Duration, dropped: u64) -> Option<u32> {
        let dropping = dropped > self.dropped;
        self.dropped = dropped;
        let since_change = now.saturating_duration_since(self.changed);
        if waiting > BEHIND || dropping {
            self.calm_since = None;
            if since_change < SETTLE || self.current <= self.floor() {
                return None;
            }
            self.current = (self.current * 4 / 5).max(self.floor());
            self.changed = now;
            return Some(self.current);
        }
        if waiting > CALM {
            self.calm_since = None;
            return None;
        }
        let calm = now.saturating_duration_since(*self.calm_since.get_or_insert(now));
        if self.current >= self.configured || calm < STABLE || since_change < STABLE {
            return None;
        }
        self.current = (self.current + self.configured / 10).min(self.configured);
        self.changed = now;
        Some(self.current)
    }
}

/// The bitrate an encoder of `configured` kbps runs at, by the rule above: the lowest its
/// destinations ask for (`asked`), or `configured` while a recording or the replay buffer uses it
/// too (`recorded`).
pub(crate) fn encoder_kbps(
    configured: u32,
    recorded: bool,
    asked: impl IntoIterator<Item = u32>,
) -> u32 {
    match recorded {
        true => configured,
        false => asked.into_iter().min().unwrap_or(configured),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shared_encoder_follows_its_slowest_destination_and_a_recording_keeps_the_settings() {
        assert_eq!(encoder_kbps(6000, false, []), 6000);
        assert_eq!(encoder_kbps(6000, false, [6000, 3840]), 3840);
        assert_eq!(encoder_kbps(6000, true, [3840]), 6000);
        assert_eq!(encoder_kbps(6000, true, []), 6000);
    }

    const MS: Duration = Duration::from_millis(1);

    /// Updates `congestion` every 100 ms from `from` for `seconds`, with `waiting` queued and
    /// `dropped` dropped, and returns the bitrates it changed to.
    fn run(
        congestion: &mut Congestion,
        from: Instant,
        seconds: u64,
        waiting: Duration,
        dropped: u64,
    ) -> Vec<u32> {
        (0..seconds * 10)
            .filter_map(|tick| congestion.update(from + 100 * MS * tick as u32, waiting, dropped))
            .collect()
    }

    #[test]
    fn a_connection_that_keeps_up_keeps_the_bitrate_of_the_settings() {
        let start = Instant::now();
        let mut congestion = Congestion::new(6000, start);
        assert!(run(&mut congestion, start, 120, 40 * MS, 0).is_empty());
        assert_eq!(congestion.kbps(), 6000);
    }

    #[test]
    fn congestion_steps_the_bitrate_down_a_fifth_every_two_seconds_to_two_fifths() {
        let start = Instant::now();
        let mut congestion = Congestion::new(6000, start);
        // A second of video waits: one step every two seconds, down to 2400 kbps and no lower.
        let steps = run(&mut congestion, start, 20, 1000 * MS, 0);
        assert_eq!(steps, [4800, 3840, 3072, 2457, 2400]);
        assert_eq!(congestion.kbps(), 2400);
    }

    #[test]
    fn frames_dropped_count_as_congestion_even_when_little_waits() {
        let start = Instant::now();
        let mut congestion = Congestion::new(6000, start);
        let later = start + SETTLE;
        assert_eq!(congestion.update(later, 50 * MS, 0), None);
        assert_eq!(congestion.update(later + MS, 50 * MS, 12), Some(4800));
        // The same count again is no new drop.
        assert_eq!(congestion.update(later + SETTLE * 2, 50 * MS, 12), None);
    }

    #[test]
    fn the_bitrate_comes_back_a_tenth_at_a_time_after_twenty_calm_seconds_each() {
        let start = Instant::now();
        let mut congestion = Congestion::new(6000, start);
        run(&mut congestion, start, 7, 1000 * MS, 0);
        assert_eq!(congestion.kbps(), 3072);
        let calm = start + Duration::from_secs(7);
        // A little waits (a congested second, between the limits): no step either way.
        assert!(run(&mut congestion, calm, 60, 300 * MS, 0).is_empty());
        let calm = calm + Duration::from_secs(60);
        let steps = run(&mut congestion, calm, 120, 20 * MS, 0);
        assert_eq!(steps, [3672, 4272, 4872, 5472, 6000]);
        // The first step came after twenty calm seconds.
        let mut again = Congestion::new(6000, start);
        run(&mut again, start, 3, 1000 * MS, 0);
        let calm = start + Duration::from_secs(3);
        assert!(run(&mut again, calm, 19, 20 * MS, 0).is_empty());
        assert_eq!(
            again.update(calm + Duration::from_secs(20), 20 * MS, 0),
            Some(5400)
        );
    }

    #[test]
    fn congestion_while_coming_back_steps_down_again_at_once() {
        let start = Instant::now();
        let mut congestion = Congestion::new(5000, start);
        run(&mut congestion, start, 3, 1000 * MS, 0);
        let calm = start + Duration::from_secs(3);
        run(&mut congestion, calm, 25, 20 * MS, 0);
        assert_eq!(congestion.kbps(), 4500);
        let behind = calm + Duration::from_secs(25);
        assert_eq!(congestion.update(behind, 900 * MS, 0), Some(3600));
    }
}
