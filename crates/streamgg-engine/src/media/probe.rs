//! Frame timing for the benchmark (`bench/macos-smooth.sh`), on only when the environment has
//! `STREAMGG_BENCH_TIMING`. Off, every call is one load of a flag that is never set.
//!
//! Every [`REPORT_FRAMES`] canvas frames the render thread writes one line on stderr:
//!
//! `streamgg-bench timing frames=… wake_late_max_ms=… wake_late_over_2ms=… busy_max_ms=…
//! busy_over_20ms=… behind=… command_max_ms=… command_max=… encoded=… encoder_skipped=… presented=… preview_dropped=…
//! no_drawable=… interval_over_20ms=… interval_over_25ms=… interval_max_ms=… latency_min_ms=… latency_max_ms=…`
//!
//! Counts are of that window; `encoded` and `encoder_skipped` are frames the video encoders
//! took and had no room for. `presented` and the intervals are what the display did with the preview's frames
//! (macOS: `MTLDrawable::presentedTime`); `preview_dropped` is a frame the preview handed over
//! and the display never showed, `no_drawable` one the preview skipped for want of a drawable.
//! With `STREAMGG_BENCH_TIMING=raw` every presented frame is a line as well:
//! `streamgg-bench shown surface=… due=… time=…` (seconds; `time` 0 when never shown), and when
//! the GPU finished drawing it: `streamgg-bench drawn due=… end=…`.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::Duration;

/// Canvas frames per report: ten seconds at 60 fps.
const REPORT_FRAMES: u64 = 600;

static ON: LazyLock<bool> = LazyLock::new(|| std::env::var_os("STREAMGG_BENCH_TIMING").is_some());
/// `STREAMGG_BENCH_TIMING=raw`: every presented frame on a line of its own as well.
static RAW: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("STREAMGG_BENCH_TIMING").is_some_and(|v| v == "raw"));

#[derive(Default)]
struct Window {
    frames: u64,
    wake_late_max: Duration,
    wake_late_over_2ms: u64,
    busy_max: Duration,
    busy_over_20ms: u64,
    behind: u64,
    /// The slowest command the render thread handled between frames, and its name.
    command: (Duration, &'static str),
    presented: u64,
    dropped: u64,
    no_drawable: u64,
    over_20ms: u64,
    over_25ms: u64,
    interval_max: f64,
    /// From a frame's due time to the refresh that showed it, the shortest and the longest.
    latency: (f64, f64),
    /// The encoder totals at the end of the last window.
    encoded: (u64, u64),
    /// The last presented time of each preview surface, in seconds of `CACurrentMediaTime`.
    last: HashMap<usize, f64>,
}

static WINDOW: LazyLock<Mutex<Window>> = LazyLock::new(Mutex::default);

fn window() -> std::sync::MutexGuard<'static, Window> {
    WINDOW.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn on() -> bool {
    *ON
}

/// A canvas frame: woken `wake_late` after its frame time, drawn in `busy`, then `behind` frame
/// times skipped. `encoded` and `skipped` are the encoder totals so far.
pub(crate) fn frame(wake_late: Duration, busy: Duration, behind: u64, encoded: u64, skipped: u64) {
    if !on() {
        return;
    }
    let mut w = window();
    w.frames += 1;
    w.wake_late_max = w.wake_late_max.max(wake_late);
    w.wake_late_over_2ms += u64::from(wake_late > Duration::from_millis(2));
    w.busy_max = w.busy_max.max(busy);
    w.busy_over_20ms += u64::from(busy > Duration::from_millis(20));
    w.behind += behind;
    if w.frames < REPORT_FRAMES {
        return;
    }
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    eprintln!(
        "streamgg-bench timing frames={} wake_late_max_ms={:.2} wake_late_over_2ms={} \
         busy_max_ms={:.2} busy_over_20ms={} behind={} command_max_ms={:.2} command_max={} encoded={} \
         encoder_skipped={} \
         presented={} preview_dropped={} no_drawable={} interval_over_20ms={} \
         interval_over_25ms={} interval_max_ms={:.2} latency_min_ms={:.2} latency_max_ms={:.2}",
        w.frames,
        ms(w.wake_late_max),
        w.wake_late_over_2ms,
        ms(w.busy_max),
        w.busy_over_20ms,
        w.behind,
        ms(w.command.0),
        if w.command.1.is_empty() {
            "none"
        } else {
            w.command.1
        },
        encoded - w.encoded.0,
        skipped - w.encoded.1,
        w.presented,
        w.dropped,
        w.no_drawable,
        w.over_20ms,
        w.over_25ms,
        w.interval_max * 1000.0,
        w.latency.0 * 1000.0,
        w.latency.1 * 1000.0,
    );
    let last = std::mem::take(&mut w.last);
    *w = Window {
        last,
        encoded: (encoded, skipped),
        ..Window::default()
    };
}

/// Whether every frame is reported as well (`STREAMGG_BENCH_TIMING=raw`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn raw() -> bool {
    *RAW
}

/// The GPU finished drawing the preview frame due at `due` at `end` (seconds of
/// `CACurrentMediaTime`). Raw reports only.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn drawn(due: f64, end: f64) {
    eprintln!("streamgg-bench drawn due={due:.6} end={end:.6}");
}

/// The render thread handled the command `name` in `took`, between two frames.
pub(crate) fn command(name: &'static str, took: Duration) {
    let mut w = window();
    if took > w.command.0 {
        w.command = (took, name);
    }
}

/// The display showed the frame due at `due` of the preview `surface` at `time`, or never (`0`);
/// both in seconds of `CACurrentMediaTime`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn presented(surface: usize, time: f64, due: f64) {
    if *RAW {
        eprintln!("streamgg-bench shown surface={surface} due={due:.6} time={time:.6}");
    }
    window().presented(surface, time, due);
}

impl Window {
    fn presented(&mut self, surface: usize, time: f64, due: f64) {
        if time <= 0.0 {
            self.dropped += 1;
            return;
        }
        self.presented += 1;
        let latency = time - due;
        self.latency = if self.presented == 1 {
            (latency, latency)
        } else {
            (self.latency.0.min(latency), self.latency.1.max(latency))
        };
        if let Some(previous) = self.last.insert(surface, time) {
            let interval = time - previous;
            self.over_20ms += u64::from(interval > 0.020);
            // Three refreshes of a 120 Hz display are 25 ms: half a millisecond for the clock.
            self.over_25ms += u64::from(interval > 0.025 + 0.000_5);
            self.interval_max = self.interval_max.max(interval);
        }
    }
}

/// A preview skipped a frame: no drawable was ready.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn no_drawable() {
    if on() {
        window().no_drawable += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::Window;

    #[test]
    fn intervals_are_counted_per_preview() {
        let mut w = Window::default();
        let frame = 1.0 / 60.0;
        for (n, time) in [0.0, frame, 2.0 * frame, 3.6 * frame, 4.0 * frame]
            .iter()
            .enumerate()
        {
            w.presented(1, 10.0 + time, 10.0 + n as f64 * frame);
            // Another preview, shown at the same refreshes, has intervals of its own.
            w.presented(2, 10.0 + time, 10.0 + n as f64 * frame);
        }
        w.presented(1, 0.0, 11.0);
        assert_eq!((w.presented, w.dropped), (10, 1));
        assert_eq!((w.over_20ms, w.over_25ms), (2, 2));
        assert!((w.latency.1 - 0.6 * frame).abs() < 1e-9, "{:?}", w.latency);
    }
}
