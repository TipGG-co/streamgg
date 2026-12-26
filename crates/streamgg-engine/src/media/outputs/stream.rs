//! A stream destination: one RTMP or RTMPS connection, on a thread of its own, fed by a queue that
//! never makes the encoders or the other destinations wait.
//!
//! - **The codec.** H.264 goes out as RTMP always had it. HEVC and AV1 go out as enhanced RTMP:
//!   FFmpeg's FLV muxer writes their FourCC (`hvc1`, `av01`) and configuration record, which a
//!   server has to know (MediaMTX and the large platforms' ingests do; a server that does not
//!   refuses the stream or shows no picture).
//! - **Connecting.** The first connection that fails ends the destination: `ConnectFailed` when
//!   the server was not reached, `InvalidStream` when it refused the stream (a wrong key).
//! - **Reconnecting.** A connection that drops is retried when `OutputConfig::reconnect` is on:
//!   [`retry_delay`] says when, up to [`RETRIES`] times. Each new connection starts at a keyframe
//!   with its timestamps from zero. A drop without reconnecting, or after the last retry, is
//!   `Disconnected`.
//! - **Falling behind.** The queue sheds frames ([`super::queue::shed`]) beyond [`QUEUE_LIMIT`].
//! - **Stream delay.** With [`crate::OutputConfig::stream_delay_seconds`] the queue holds every
//!   frame back that long (see `queue.rs`). The connection is made when the first frame is due,
//!   so the destination is `Starting` for the delay: the server gets nothing until then. A
//!   reconnect goes on with what the queue still holds, its timestamps from zero again.
//! - **Stopping.** The queue closes when the destination's encoders are done with it: what is
//!   queued is sent and the connection closed. With a stream delay that includes what the delay
//!   still holds, each frame when it is due, and a drop meanwhile reconnects as above; "Stop now"
//!   ([`super::queue::Queue::abandon`]) drops the rest and closes. The cancel flag abandons the
//!   connection instead: a stop while connecting or reconnecting, and quitting. A thread that waits on a socket then ends within a
//!   tenth of a second, but one whose server's name is being looked up ends only when the
//!   system's resolver answers or gives up. So a stop does not wait for the thread: the engine
//!   forgets the destination at once and the thread ends by itself, its last reports unheard.
//!
//! Nothing here logs a URL: it holds the stream key. FFmpeg's messages come with it removed.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::time::Duration;

use streamgg_ffmpeg::{ErrorKind, Muxer, Stream};

use super::super::VideoSettings;
use super::file::ffmpeg_failure;
use super::queue::Queue;
use super::{Event, Headers, ffmpeg_audio, ffmpeg_video};
use crate::{CanvasKind, OutputFailure, OutputSignal, OutputState, OutputStats, VideoCodec};

/// The most video a destination queues while its connection does not keep up: beyond it, frames
/// are dropped.
pub(crate) const QUEUE_LIMIT: i64 = 2_000_000_000;
/// How often a dropped connection is retried.
pub(crate) const RETRIES: u32 = 20;
/// A connect, read or write that takes longer than this fails (FFmpeg's `rw_timeout`, in µs).
const NETWORK_TIMEOUT: &str = "5000000";

/// What the engine and the destination's thread share.
pub(crate) struct Link {
    pub(crate) queue: Arc<Queue>,
    /// Abandons the connection, whatever it is doing.
    pub(crate) cancel: Arc<AtomicBool>,
    /// Video frames and bytes sent.
    pub(crate) frames: AtomicU64,
    pub(crate) bytes: AtomicU64,
}

impl Link {
    /// What the destination has sent and dropped so far.
    pub(crate) fn stats(&self) -> OutputStats {
        OutputStats {
            frames: self.frames.load(Ordering::Relaxed),
            dropped: self.queue.dropped(),
            bytes: self.bytes.load(Ordering::Relaxed),
            ..OutputStats::default()
        }
    }
}

/// For tests: while it is set, connecting to [`tests::UNRESOLVED`] neither returns nor looks at
/// the cancel flag, as FFmpeg does while the system resolves a name.
#[cfg(test)]
pub(crate) static RESOLVING: AtomicBool = AtomicBool::new(false);
/// For tests: how many threads have waited there.
#[cfg(test)]
pub(crate) static RESOLVERS: AtomicU64 = AtomicU64::new(0);

/// How long to wait before retry `attempt` (from 1) of a dropped connection: 2 s, then half as
/// long again each time up to 30 s. `None` after the last.
pub(crate) fn retry_delay(attempt: u32) -> Option<Duration> {
    if !(1..=RETRIES).contains(&attempt) {
        return None;
    }
    let millis = 2000.0 * 1.5f64.powi(attempt as i32 - 1);
    Some(Duration::from_millis(millis.min(30_000.0) as u64))
}

/// The stream's state from its destinations': `Active` while one is up, else `Reconnecting` while
/// one retries, else `Starting`; `Idle` when none is left. A stop that is being carried out is
/// `Stopping` until the last destination is gone.
pub(crate) fn stream_state(stopping: bool, destinations: &[OutputState]) -> OutputState {
    let any = |state| destinations.contains(&state);
    if destinations.is_empty() {
        OutputState::Idle
    } else if stopping {
        OutputState::Stopping
    } else if any(OutputState::Active) {
        OutputState::Active
    } else if any(OutputState::Reconnecting) {
        OutputState::Reconnecting
    } else {
        OutputState::Starting
    }
}

/// What the log calls an output of the destination `id` of the settings.
pub(crate) fn name(id: u32, canvas: CanvasKind) -> String {
    match canvas {
        CanvasKind::Horizontal => id.to_string(),
        CanvasKind::Vertical => format!("{id} (vertical)"),
    }
}

/// The URL to publish to: the server's URL and the key as its last part. `None` for a protocol
/// the native engine does not stream to yet (SRT, WHIP).
pub(crate) fn publish_url(url: &str, key: &str) -> Option<String> {
    let rtmp = ["rtmp://", "rtmps://"];
    if !rtmp.iter().any(|scheme| url.starts_with(scheme)) {
        return None;
    }
    Some(match key {
        "" => url.to_owned(),
        key => format!("{}/{key}", url.trim_end_matches('/')),
    })
}

fn open(
    url: &str,
    video: &VideoSettings,
    headers: &Headers,
    cancel: &Arc<AtomicBool>,
) -> Result<(Muxer, bool), streamgg_ffmpeg::Error> {
    #[cfg(test)]
    if url.starts_with(tests::UNRESOLVED) && RESOLVING.load(Ordering::Relaxed) {
        RESOLVERS.fetch_add(1, Ordering::Relaxed);
        while RESOLVING.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let none = (VideoCodec::H264, &[][..]);
    let video_header = headers.video.as_ref();
    let video_header = video_header.map_or(none, |(codec, config)| (*codec, &config[..]));
    // The stream's one audio track: track 1.
    let audio: Vec<_> = headers.audio.iter().take(1).map(ffmpeg_audio).collect();
    let options = [("rw_timeout", NETWORK_TIMEOUT)];
    let video = ffmpeg_video(video, video_header);
    let muxer = Muxer::open(
        url,
        Some("flv"),
        &video,
        &audio,
        &options,
        Arc::clone(cancel),
    )?;
    Ok((muxer, !audio.is_empty()))
}

/// The destination's thread: connects to `url`, sends what the link's queue hands out and
/// reconnects as the module comment says, then reports `Stopped` as its last word. Its events
/// carry `id`; its log lines name it by `destination`, the id in the settings.
/// FFmpeg's code of `error`, when FFmpeg was reached.
fn code(error: &streamgg_ffmpeg::Error) -> Option<i32> {
    (error.code != 0).then_some(error.code)
}

pub(crate) fn run(
    id: u64,
    destination: &str,
    url: &str,
    video: &VideoSettings,
    reconnect: bool,
    link: &Link,
    events: &Sender<Event>,
) {
    let send = |signal, failure| {
        let _ = events.send(Event::Destination(id, signal, failure));
    };
    let (queue, cancel) = (&link.queue, &link.cancel);
    let cancelled = |error: &streamgg_ffmpeg::Error| {
        error.kind == ErrorKind::Cancelled || cancel.load(Ordering::Relaxed)
    };
    let mut connected = false;
    let mut attempt = 0;
    let failure = 'stream: loop {
        // A connection starts with a keyframe, and the headers came before it.
        let Some(first) = queue.pop(cancel) else {
            break None;
        };
        let (mut muxer, audio) = match open(url, video, &queue.headers(), cancel) {
            Ok(opened) => opened,
            Err(error) if cancelled(&error) => break None,
            Err(error) => {
                log::error!("stream destination {destination} did not connect: {error}");
                if !connected {
                    break Some((ffmpeg_failure(error.kind), code(&error)));
                }
                attempt += 1;
                match retry_delay(attempt) {
                    None => break Some((OutputFailure::Disconnected, code(&error))),
                    Some(delay) if queue.wait(delay, cancel) => break None,
                    Some(_) => {
                        queue.restart();
                        continue;
                    }
                }
            }
        };
        send(
            match connected {
                true => OutputSignal::Reconnected,
                false => OutputSignal::Started,
            },
            None,
        );
        connected = true;

        // A reconnect with a stream delay goes on in the middle of the queue's times.
        let origin = first.pts;
        let mut next = Some(first);
        let lost = loop {
            let Some(frame) = next.take().or_else(|| queue.pop(cancel)) else {
                break None;
            };
            let stream = match frame.video {
                true => Stream::Video,
                false if audio => Stream::Audio,
                false => continue,
            };
            let (pts, keyframe) = (frame.pts - origin, frame.keyframe);
            if let Err(error) = muxer.write(stream, pts, pts, keyframe, &frame.data) {
                break Some(error);
            }
            link.frames
                .fetch_add(u64::from(frame.video), Ordering::Relaxed);
            link.bytes
                .fetch_add(frame.data.len() as u64, Ordering::Relaxed);
        };
        match lost {
            // Abandoned: closed without a goodbye.
            None if cancel.load(Ordering::Relaxed) => break None,
            None => {
                if let Err(error) = muxer.finish() {
                    log::warn!("stream destination {destination} did not close cleanly: {error}");
                }
                break None;
            }
            Some(error) if cancelled(&error) => break None,
            Some(error) => {
                log::error!("stream destination {destination} lost its connection: {error}");
                if !reconnect {
                    break Some((OutputFailure::Disconnected, code(&error)));
                }
                // Said first: closing says goodbye, which a dead connection lets wait for the
                // network timeout.
                send(OutputSignal::Reconnecting, None);
                drop(muxer);
                attempt = 1;
                let delay = retry_delay(attempt).unwrap_or_default();
                if queue.wait(delay, cancel) {
                    break 'stream None;
                }
                queue.restart();
            }
        }
    };
    send(OutputSignal::Stopped, failure);
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use OutputState::{Active, Reconnecting, Starting, Stopping};

    /// A server whose name does not resolve while [`RESOLVING`] is set. Nothing listens there.
    pub(crate) const UNRESOLVED: &str = "rtmp://127.0.0.1:9/unresolved";

    #[test]
    fn a_dropped_connection_is_retried_20_times_2_s_apart_at_first_then_backing_off() {
        let delays: Vec<_> = (1..=RETRIES)
            .map(|attempt| retry_delay(attempt).unwrap().as_millis())
            .collect();
        assert_eq!(&delays[..4], [2000, 3000, 4500, 6750]);
        assert!(delays.windows(2).all(|pair| pair[0] <= pair[1]));
        assert_eq!(*delays.last().unwrap(), 30_000);
        assert_eq!(retry_delay(RETRIES + 1), None);
        assert_eq!(retry_delay(0), None);
    }

    #[test]
    fn the_stream_is_up_while_one_destination_is() {
        assert_eq!(stream_state(false, &[]), OutputState::Idle);
        assert_eq!(stream_state(false, &[Starting, Active]), Active);
        assert_eq!(stream_state(false, &[Reconnecting, Active]), Active);
        assert_eq!(stream_state(false, &[Starting, Reconnecting]), Reconnecting);
        assert_eq!(stream_state(false, &[Starting, Starting]), Starting);
        assert_eq!(stream_state(true, &[Active]), Stopping);
        assert_eq!(stream_state(true, &[]), OutputState::Idle);
    }

    #[test]
    fn the_key_is_the_last_part_of_the_url_and_only_rtmp_is_streamed_to() {
        assert_eq!(
            publish_url("rtmp://example.com/live/", "abc").as_deref(),
            Some("rtmp://example.com/live/abc")
        );
        assert_eq!(
            publish_url("rtmps://example.com/app", "").as_deref(),
            Some("rtmps://example.com/app")
        );
        assert_eq!(publish_url("srt://example.com:9000", "abc"), None);
        assert_eq!(publish_url("https://example.com/whip", "token"), None);
    }
}
