//! When this session saw the stream and the recording start and stop. The engine
//! reports an output's state but not its start time, so the time is measured from the moment the
//! UI first saw the output running; nothing here is engine state.

use std::time::{Duration, Instant};

use gpui::{App, AppContext, Context, Entity, Global, Subscription};
use streamgg_engine::OutputState;

use crate::state::EngineState;

/// An output counts as running from "starting" until it is back to "idle".
pub fn is_running(state: OutputState) -> bool {
    state != OutputState::Idle
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Span {
    pub started_at: Option<Instant>,
    pub ended_at: Option<Instant>,
    /// The same moments on the clock (Unix milliseconds), to compare with the time of a tip.
    pub started_ms: Option<i64>,
    pub ended_ms: Option<i64>,
    /// A recording that is paused: since when. The clock stands still meanwhile.
    pub paused_at: Option<Instant>,
    /// How long the pauses before took.
    pub paused: Duration,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}

impl Span {
    fn advance(self, was: bool, now: bool) -> Self {
        match (was, now) {
            (false, true) => Self {
                started_at: Some(Instant::now()),
                started_ms: Some(now_ms()),
                ..Self::default()
            },
            (true, false) => Self {
                ended_at: Some(Instant::now()),
                ended_ms: Some(now_ms()),
                ..self
            },
            _ => self,
        }
    }

    /// The span with its clock stopped while `paused`, and going on after.
    fn pause(self, paused: bool) -> Self {
        match (self.paused_at, paused) {
            (None, true) => Self {
                paused_at: Some(Instant::now()),
                ..self
            },
            (Some(at), false) => Self {
                paused_at: None,
                paused: self.paused + at.elapsed(),
                ..self
            },
            _ => self,
        }
    }

    /// Whole seconds from the start to now while `running`, to the end after, without the time
    /// it was paused; `None` before a start.
    pub fn elapsed(&self, running: bool) -> Option<u64> {
        let start = self.started_at?;
        let end = match (self.paused_at, running) {
            (Some(paused), _) => paused,
            (None, true) => Instant::now(),
            (None, false) => self.ended_at.unwrap_or_else(Instant::now),
        };
        let time = end
            .saturating_duration_since(start)
            .saturating_sub(self.paused);
        Some(time.as_secs())
    }

    /// A span that began `seconds` ago, for tests.
    #[cfg(test)]
    pub fn began_ago(seconds: u64, ended: bool) -> Self {
        let started_at = Instant::now() - Duration::from_secs(seconds);
        Self {
            started_at: Some(started_at),
            ended_at: ended.then(Instant::now),
            started_ms: Some(now_ms() - seconds as i64 * 1000),
            ended_ms: ended.then(now_ms),
            ..Self::default()
        }
    }
}

pub struct Session {
    pub stream: Span,
    pub recording: Span,
    was: (bool, bool),
    clips: u32,
    _outputs: Subscription,
}

struct Shared(Entity<Session>);
impl Global for Shared {}

impl Session {
    /// The one session; it starts watching the outputs when first asked for.
    pub fn global(cx: &mut App) -> Entity<Self> {
        if let Some(shared) = cx.try_global::<Shared>() {
            return shared.0.clone();
        }
        let session = cx.new(Self::new);
        cx.set_global(Shared(session.clone()));
        session
    }

    fn new(cx: &mut Context<Self>) -> Self {
        let outputs = EngineState::global(cx).outputs.clone();
        let mut session = Self {
            stream: Span::default(),
            recording: Span::default(),
            was: (false, false),
            clips: outputs.read(cx).report.clips_saved,
            _outputs: cx.observe(&outputs, |this, outputs, cx| {
                let clips = outputs.read(cx).report.clips_saved;
                super::outputs::index_new_clips(this.clips, clips, cx);
                this.clips = clips;
                let current = outputs.read(cx).outputs;
                this.observe(is_running(current.stream), is_running(current.recording));
                this.recording = this.recording.pause(current.recording_paused);
                cx.notify();
            }),
        };
        let current = outputs.read(cx).outputs;
        session.observe(is_running(current.stream), is_running(current.recording));
        session
    }

    fn observe(&mut self, stream: bool, recording: bool) {
        self.stream = self.stream.advance(self.was.0, stream);
        self.recording = self.recording.advance(self.was.1, recording);
        self.was = (stream, recording);
    }
}

/// The header's clock ticks at this rate while an output runs.
pub const TICK: Duration = Duration::from_secs(1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_span_runs_from_the_start_and_stops_at_the_end() {
        let span = Span::default().advance(false, true);
        assert!(span.started_at.is_some() && span.ended_at.is_none());
        let ended = span.advance(true, false);
        assert!(ended.ended_at.is_some());
        assert_eq!(ended.elapsed(false), Some(0));
        assert_eq!(Span::default().elapsed(false), None);
        assert_eq!(Span::began_ago(65, false).elapsed(true), Some(65));
        // Idle to idle and running to running change nothing.
        assert_eq!(span.advance(true, true), span);
    }

    #[test]
    fn a_paused_span_stands_still_and_goes_on_without_the_pause() {
        let span = Span::began_ago(65, false).pause(true);
        assert_eq!(span.elapsed(true), Some(65));
        let paused_long = Span {
            paused_at: span.paused_at.map(|at| at - Duration::from_secs(30)),
            ..span
        };
        assert_eq!(
            paused_long.elapsed(true),
            Some(35),
            "stood still since 30 s ago"
        );
        let resumed = paused_long.pause(false);
        assert_eq!(resumed.paused_at, None);
        assert_eq!(resumed.elapsed(true), Some(35));
        // A span that starts again forgets the pauses of the one before.
        assert_eq!(resumed.advance(false, true).paused, Duration::ZERO);
    }
}
