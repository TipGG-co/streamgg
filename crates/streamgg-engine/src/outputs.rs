//! The state machine every output (stream, recording, replay buffer) follows.
//!
//! ```text
//!            request_start        Started
//!   Idle ───────────────▶ Starting ─────▶ Active ◀──────────┐
//!    ▲                       │              │  Reconnecting  │ Reconnected
//!    │ Stopped               │ request_stop │──────────▶ Reconnecting
//!    │                       ▼              ▼                │
//!    └────────────────── Stopping ◀─────────┴────────────────┘
//! ```
//!
//! `Stopped` from any state returns to `Idle`: an output that fails to start or loses its
//! connection for good reports it the same way as one that was asked to stop. When it was not
//! asked to, the reason is an [`OutputFailure`] in the snapshot's `OutputReport`.

use serde::Serialize;
use specta::Type;

use crate::Error;
#[cfg(media)]
use crate::{Change, Engine, OutputNotice, OutputReport, Outputs};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub enum OutputState {
    #[default]
    Idle,
    Starting,
    Active,
    /// The connection dropped and the output is retrying. Still counts as running.
    Reconnecting,
    Stopping,
}

/// What the media backend reports about an output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputSignal {
    Started,
    Stopped,
    Reconnecting,
    Reconnected,
}

/// Why an output went back to idle by itself. The UI words each reason; the backend's own message
/// goes to the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub enum OutputFailure {
    /// The server did not answer in time.
    TimedOut,
    /// Nothing at the server's address took the connection: a wrong port, a server that is down,
    /// or a firewall.
    ConnectionRefused,
    /// The server's name does not resolve.
    HostNotFound,
    /// No route to the server: the network is down.
    Unreachable,
    /// The secure (TLS) connection was not set up.
    TlsFailed,
    /// The server reset the connection while the stream was set up.
    ConnectionReset,
    /// The server refused the stream: a wrong key or path.
    InvalidStream,
    /// The connection dropped and was not, or could not be, re-established.
    Disconnected,
    /// The file or address could not be opened.
    BadPath,
    /// The disk is full.
    NoSpace,
    /// The disk could not write as fast as the recording came: the file holds what was written.
    DiskTooSlow,
    /// The encoder failed.
    Encoder,
    /// The output cannot send this (a protocol, a codec or a canvas it does not support).
    Unsupported,
    /// Anything else.
    Failed,
}

impl OutputState {
    /// The state after the user asks the output to start. Only an idle output can start.
    pub fn request_start(self) -> Result<Self, Error> {
        match self {
            Self::Idle => Ok(Self::Starting),
            _ => Err(Error::OutputBusy),
        }
    }

    /// The state after the user asks the output to stop. Only a running output can stop.
    pub fn request_stop(self) -> Result<Self, Error> {
        match self {
            Self::Starting | Self::Active | Self::Reconnecting => Ok(Self::Stopping),
            Self::Idle | Self::Stopping => Err(Error::OutputNotRunning),
        }
    }

    /// The state after the media backend reports `signal`. A signal that does not fit the current
    /// state (a late `Started` after a stop, for example) changes nothing.
    pub fn after(self, signal: OutputSignal) -> Self {
        match (self, signal) {
            (_, OutputSignal::Stopped) => Self::Idle,
            (Self::Starting, OutputSignal::Started) => Self::Active,
            (Self::Active, OutputSignal::Reconnecting) => Self::Reconnecting,
            (Self::Reconnecting, OutputSignal::Reconnected) => Self::Active,
            (state, _) => state,
        }
    }
}

/// Adds `notice` unless the report already has it.
#[cfg(media)]
pub(crate) fn add(notices: &mut Vec<OutputNotice>, notice: OutputNotice) {
    if !notices.contains(&notice) {
        notices.push(notice);
    }
}

/// What the UI knows about the outputs, to compare against after an operation.
#[cfg(media)]
pub(crate) fn reported(engine: &Engine) -> (Outputs, OutputReport) {
    (engine.outputs(), engine.report.clone())
}

/// Reports what changed since `before` as one change set.
#[cfg(media)]
pub(crate) fn emit_outputs(engine: &mut Engine, before: (Outputs, OutputReport)) {
    let mut changes = Vec::new();
    if engine.outputs() != before.0 {
        changes.push(Change::Outputs(engine.outputs()));
    }
    if engine.report != before.1 {
        changes.push(Change::OutputReport(engine.report.clone()));
    }
    if !changes.is_empty() {
        engine.emit(changes);
    }
}

/// The notices that stay when an output starts again: not its `own`, and no encoder fallback
/// from a session that is over.
#[cfg(media)]
pub(crate) fn kept_notices(engine: &Engine, own: fn(&OutputNotice) -> bool) -> Vec<OutputNotice> {
    let states = [engine.stream, engine.recording, engine.replay_buffer];
    let idle = states.iter().all(|state| *state == OutputState::Idle);
    let stale =
        |notice: &OutputNotice| idle && matches!(notice, OutputNotice::EncoderFallback { .. });
    let notices = engine.report.notices.iter();
    notices
        .filter(|notice| !own(notice) && !stale(notice))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use OutputSignal::{Reconnected, Reconnecting, Started, Stopped};
    use OutputState::{Active, Idle, Starting, Stopping};

    #[test]
    fn an_output_starts_runs_and_stops() {
        let starting = Idle.request_start().unwrap();
        assert_eq!(starting, Starting);
        let active = starting.after(Started);
        assert_eq!(active, Active);
        let stopping = active.request_stop().unwrap();
        assert_eq!(stopping, Stopping);
        assert_eq!(stopping.after(Stopped), Idle);
    }

    #[test]
    fn only_an_idle_output_can_start_and_only_a_running_one_can_stop() {
        for busy in [Starting, Active, OutputState::Reconnecting, Stopping] {
            assert!(matches!(busy.request_start(), Err(Error::OutputBusy)));
        }
        for not_running in [Idle, Stopping] {
            assert!(matches!(
                not_running.request_stop(),
                Err(Error::OutputNotRunning)
            ));
        }
        assert_eq!(Starting.request_stop().unwrap(), Stopping);
        assert_eq!(OutputState::Reconnecting.request_stop().unwrap(), Stopping);
    }

    #[test]
    fn a_dropped_connection_reconnects_or_ends() {
        let reconnecting = Active.after(Reconnecting);
        assert_eq!(reconnecting, OutputState::Reconnecting);
        assert_eq!(reconnecting.after(Reconnected), Active);
        assert_eq!(reconnecting.after(Stopped), Idle);
    }

    #[test]
    fn a_failed_start_returns_to_idle_and_stray_signals_change_nothing() {
        assert_eq!(Starting.after(Stopped), Idle);
        assert_eq!(Idle.after(Started), Idle);
        assert_eq!(Stopping.after(Started), Stopping);
        assert_eq!(Idle.after(Reconnected), Idle);
        assert_eq!(Starting.after(Reconnecting), Starting);
    }
}
