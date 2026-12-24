//! The status bar's numbers: one [`StudioStats`] event a second with the app's CPU use, the
//! frames the engine draws per second and what the stream sends. Each is a difference between two
//! readings of the engine's counters, so nothing here is invented: a value the engine cannot give
//! is `None`. With them, the space left for recordings and whether a muted microphone picks up a
//! voice.

use serde::{Deserialize, Serialize};
use streamgg_engine::OutputStats;

/// Emitted once a second.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StudioStats {
    /// CPU used by StreamGG over the last second, as a percentage of the whole machine.
    pub cpu_percent: Option<f32>,
    /// Frames the engine drew a second, over the last second's frame times: the canvas' rate
    /// less the frame times drawing fell behind on. `None` while the engine draws nothing (no
    /// preview in sight and no output).
    pub fps: Option<f32>,
    /// What the stream sent over the last second, in kilobits per second; 0 while not streaming.
    pub stream_kbps: f32,
    /// Video frames the stream dropped because a connection was too slow, and the frames it sent,
    /// both since the stream started.
    pub dropped_frames: u32,
    pub sent_frames: u32,
    /// Since the stream started: canvas frames never drawn because drawing fell behind, frames
    /// the video encoder had no room for, and frames it left out to hold the bitrate (the
    /// picture is too detailed for it). None of them reached the stream.
    pub late_frames: u32,
    pub skipped_frames: u32,
    pub held_frames: u32,
    /// The bitrate the stream's video is encoded at now, in kbps: below the settings' while
    /// "Lower bitrate when congested" holds it down. 0 while not streaming.
    pub video_kbps: u32,
    /// The median time the engine took to draw a frame over the last 15 seconds, in
    /// milliseconds: over the frame interval, drawing does not keep up. `None` while the engine
    /// draws nothing and for its first seconds.
    pub render_ms: Option<f32>,
    /// Bytes free on the volume recordings go to, read every [`DISK_EVERY`] seconds. `None`
    /// until read, or when the system did not say.
    pub disk_free_bytes: Option<u64>,
    /// The muted microphones that pick up a voice: the user may have forgotten to unmute them.
    pub muted_mics: Vec<streamgg_engine::SourceId>,
}

/// How often, in seconds, the free space of the recording folder's volume is read: it changes
/// slowly, and a network drive can take a moment to answer.
const DISK_EVERY: u64 = 10;

impl gpui::EventEmitter<StudioStats> for crate::services::ServiceEvents {}

/// One reading of the counters the stats are worked out from.
#[derive(Debug, Clone, Copy, Default)]
struct Reading {
    at_seconds: f64,
    cpu_seconds: Option<f64>,
    frames: Option<u64>,
    /// Frame times that passed undrawn so far, and the canvas' frame rate.
    late: u64,
    canvas_fps: u32,
    /// Time the engine spent drawing so far, in nanoseconds.
    busy_nanos: Option<u64>,
    bytes: u64,
}

/// Seconds of draw times left out after drawing starts: the first frames set everything up.
const WARM_UP: usize = 5;
/// Seconds the median draw time is taken over: one slow second is not a machine that cannot
/// keep up.
const WINDOW: usize = 15;

/// The draw time of a frame, second by second: what the frame budget signal is read from.
#[derive(Debug, Default)]
struct DrawTimes {
    left_out: usize,
    /// The mean draw time of a frame in each of the last [`WINDOW`] seconds, in milliseconds.
    recent: std::collections::VecDeque<f32>,
}

impl DrawTimes {
    /// Takes in the second between two readings and gives the median of the window.
    fn add(&mut self, earlier: Reading, now: Reading) -> Option<f32> {
        let drawn = |reading: Reading| Some((reading.frames?, reading.busy_nanos?));
        let second = drawn(earlier)
            .zip(drawn(now))
            .and_then(|((frames, busy), now)| {
                let frames = now.0.checked_sub(frames).filter(|frames| *frames > 0)?;
                Some((now.1.checked_sub(busy)? as f64 / frames as f64 / 1e6) as f32)
            });
        let Some(second) = second else {
            // Nothing was drawn (no preview shown, no output), or the engine started over.
            *self = Self::default();
            return None;
        };
        if self.left_out < WARM_UP {
            self.left_out += 1;
            return None;
        }
        if self.recent.len() == WINDOW {
            self.recent.pop_front();
        }
        self.recent.push_back(second);
        let mut sorted: Vec<f32> = self.recent.iter().copied().collect();
        sorted.sort_by(f32::total_cmp);
        Some(sorted[sorted.len() / 2])
    }
}

/// Frames drawn a second between two readings. Counted in frame times, not wall-clock time: a
/// second read off a sleeping thread holds 60 or 61 frame times at random, which read as 59.9
/// or 60.7 where every frame was drawn. A second the engine drew nothing in reads `None`.
fn drawn_fps(earlier: Reading, now: Reading) -> Option<f32> {
    let drawn = now.frames?.checked_sub(earlier.frames?)?;
    let times = drawn + now.late.checked_sub(earlier.late)?;
    (times > 0).then(|| (drawn as f64 / times as f64 * f64::from(now.canvas_fps)) as f32)
}

/// The stats between two readings `earlier` and `now`, on a machine with `cores` cores, with
/// what the stream has done so far.
fn between(earlier: Reading, now: Reading, cores: f64, stream: OutputStats) -> StudioStats {
    let count = |count: u64| u32::try_from(count).unwrap_or(u32::MAX);
    let span = now.at_seconds - earlier.at_seconds;
    let rate = |a: Option<f64>, b: Option<f64>| match (a, b) {
        (Some(a), Some(b)) if span > 0.0 && b >= a => Some(((b - a) / span) as f32),
        _ => None,
    };
    StudioStats {
        cpu_percent: rate(earlier.cpu_seconds, now.cpu_seconds)
            .map(|share| share * 100.0 / cores as f32),
        fps: drawn_fps(earlier, now),
        // A new stream starts its byte count over; that second reads 0.
        stream_kbps: rate(Some(earlier.bytes as f64), Some(now.bytes as f64))
            .map_or(0.0, |bytes| bytes * 8.0 / 1000.0),
        dropped_frames: count(stream.dropped),
        sent_frames: count(stream.frames),
        late_frames: count(stream.late),
        skipped_frames: count(stream.skipped),
        held_frames: count(stream.held),
        video_kbps: stream.video_kbps,
        render_ms: None,
        disk_free_bytes: None,
        muted_mics: Vec::new(),
    }
}

/// Starts the emitter thread. A build without a media backend has no counters and starts nothing.
#[cfg(media)]
pub fn start(app: &crate::services::AppHandle) {
    let app = app.clone();
    let spawned = std::thread::Builder::new()
        .name("studio-stats".into())
        .spawn(move || emit(&app));
    if let Err(error) = spawned {
        log::warn!("the status bar will show no numbers: {error}");
    }
}

#[cfg(media)]
fn emit(app: &crate::services::AppHandle) {
    use std::time::{Duration, Instant};

    use crate::services::engine::EngineService;

    let engine = app.state::<EngineService>();
    let cores = std::thread::available_parallelism().map_or(1, |cores| cores.get()) as f64;
    let start = Instant::now();
    let read = || {
        let (render, stream, talking) = engine
            .with(|engine| {
                let talking = engine.talking_while_muted();
                Ok((engine.render_stats(), engine.stream_stats(), talking))
            })
            .unwrap_or_default();
        let reading = Reading {
            at_seconds: start.elapsed().as_secs_f64(),
            cpu_seconds: streamgg_engine::process_cpu_time().map(|time| time.as_secs_f64()),
            frames: render.map(|stats| stats.frames),
            late: render.map_or(0, |stats| stats.late),
            canvas_fps: render.map_or(0, |stats| stats.fps),
            busy_nanos: render.map(|stats| stats.busy_nanos),
            bytes: stream.bytes,
        };
        (reading, stream, talking)
    };
    let (mut earlier, ..) = read();
    let mut draw_times = DrawTimes::default();
    let mut disk_free_bytes = None;
    let mut second = 0u64;
    loop {
        std::thread::sleep(Duration::from_secs(1));
        second += 1;
        if second % DISK_EVERY == 1 {
            let folder = crate::services::settings::recording_folder(app);
            disk_free_bytes = streamgg_engine::free_space(&folder);
        }
        let (now, stream, muted_mics) = read();
        let stats = StudioStats {
            render_ms: draw_times.add(earlier, now),
            disk_free_bytes,
            muted_mics,
            ..between(earlier, now, cores, stream)
        };
        bench_report(&engine, stream);
        // A lost second does not matter: the next one sends fresh numbers anyway.
        app.emit(stats);
        earlier = now;
    }
}

/// With `STREAMGG_BENCH_STREAM` set (`services::engine`), what the stream has sent so far, on
/// stderr. Without the variable nothing is printed.
#[cfg(media)]
fn bench_report(engine: &crate::services::engine::EngineService, stream: OutputStats) {
    thread_local! {
        static ON: bool = std::env::var_os("STREAMGG_BENCH_STREAM").is_some();
    }
    if !ON.with(|on| *on) {
        return;
    }
    let reported = engine.with(|engine| {
        let snapshot = engine.snapshot();
        Ok((snapshot.outputs.stream, snapshot.output_report.notices))
    });
    let Ok((state, notices)) = reported else {
        return;
    };
    let OutputStats {
        frames,
        dropped,
        bytes,
        late,
        skipped,
        held,
        video_kbps,
    } = stream;
    eprintln!(
        "streamgg-bench stream state={state:?} frames={frames} dropped={dropped} late={late} \
         skipped={skipped} held={held} bytes={bytes} video_kbps={video_kbps} notices={notices:?}"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates_are_per_second_and_cpu_is_a_share_of_every_core() {
        let earlier = Reading {
            at_seconds: 10.0,
            cpu_seconds: Some(4.0),
            frames: Some(300),
            canvas_fps: 30,
            busy_nanos: None,
            bytes: 1_000,
            ..Reading::default()
        };
        let now = Reading {
            at_seconds: 12.0,
            cpu_seconds: Some(4.8),
            frames: Some(360),
            canvas_fps: 30,
            busy_nanos: None,
            bytes: 1_501_000,
            ..Reading::default()
        };
        let stream = OutputStats {
            frames: 120,
            dropped: 3,
            late: 2,
            skipped: 1,
            held: 5,
            video_kbps: 4800,
            ..OutputStats::default()
        };
        let stats = between(earlier, now, 4.0, stream);
        assert_eq!(stats.fps, Some(30.0));
        assert_eq!(stats.cpu_percent, Some(10.0));
        assert_eq!(stats.stream_kbps, 6000.0);
        assert_eq!((stats.dropped_frames, stats.sent_frames), (3, 120));
        assert_eq!((stats.late_frames, stats.skipped_frames), (2, 1));
        // Held back for the bitrate: a cause of its own, not the encoder's lack of room.
        assert_eq!(stats.held_frames, 5);
        assert_eq!(stats.video_kbps, 4800);
    }

    #[test]
    fn the_frame_rate_counts_frame_times_so_it_neither_wobbles_nor_counts_idle_time() {
        let at = |seconds: f64, frames: u64, late: u64| Reading {
            at_seconds: seconds,
            frames: Some(frames),
            late,
            canvas_fps: 60,
            ..Reading::default()
        };
        // 61 frames in a reading 1.005 s long: every frame was drawn.
        assert_eq!(drawn_fps(at(1.0, 600, 0), at(2.005, 661, 0)), Some(60.0));
        // Drawing fell behind on 15 of 60 frame times.
        assert_eq!(drawn_fps(at(1.0, 600, 0), at(2.0, 645, 15)), Some(45.0));
        // Half the second idle (no preview in sight): what was drawn kept up.
        assert_eq!(drawn_fps(at(1.0, 600, 0), at(2.0, 630, 0)), Some(60.0));
        // Nothing drawn at all.
        assert_eq!(drawn_fps(at(1.0, 600, 0), at(2.0, 600, 0)), None);
        // The engine started over.
        assert_eq!(drawn_fps(at(1.0, 600, 0), at(2.0, 10, 0)), None);
    }

    #[test]
    fn the_draw_time_is_the_median_of_fifteen_seconds_after_a_warm_up() {
        // A second draws `frames` frames, each taking `millis`.
        let mut at = Reading {
            frames: Some(0),
            busy_nanos: Some(0),
            ..Reading::default()
        };
        let mut times = DrawTimes::default();
        let mut second = |times: &mut DrawTimes, frames: u64, millis: u64| {
            let earlier = at;
            at.frames = Some(earlier.frames.unwrap() + frames);
            at.busy_nanos = Some(earlier.busy_nanos.unwrap() + frames * millis * 1_000_000);
            times.add(earlier, at)
        };
        // The first five seconds are slow (everything is set up) and are left out.
        for _ in 0..WARM_UP {
            assert_eq!(second(&mut times, 60, 40), None);
        }
        assert_eq!(second(&mut times, 60, 4), Some(4.0));
        // One slow second among fast ones does not move the median.
        assert_eq!(second(&mut times, 60, 30), Some(30.0));
        assert_eq!(second(&mut times, 60, 4), Some(4.0));
        // A machine that stays slow does, once slow seconds are more than half the window.
        for _ in 0..7 {
            second(&mut times, 60, 4);
        }
        for _ in 0..7 {
            assert_eq!(second(&mut times, 60, 20), Some(4.0));
        }
        assert_eq!(second(&mut times, 60, 20), Some(20.0));
        // Nothing drawn for a second: no number, and the warm-up starts over.
        assert_eq!(second(&mut times, 0, 0), None);
        assert_eq!(second(&mut times, 60, 4), None);
        // A counter the engine cannot give reads nothing either.
        assert_eq!(times.add(Reading::default(), Reading::default()), None);
    }

    #[test]
    fn a_counter_the_engine_cannot_give_or_that_started_over_reads_nothing() {
        let earlier = Reading {
            at_seconds: 1.0,
            cpu_seconds: None,
            frames: Some(90),
            busy_nanos: None,
            bytes: 9_000,
            ..Reading::default()
        };
        let now = Reading {
            at_seconds: 2.0,
            cpu_seconds: Some(1.0),
            frames: None,
            busy_nanos: None,
            bytes: 100,
            ..Reading::default()
        };
        let stats = between(earlier, now, 8.0, OutputStats::default());
        assert_eq!(
            (stats.cpu_percent, stats.fps, stats.stream_kbps),
            (None, None, 0.0)
        );
    }
}
