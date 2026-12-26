//! The media source (`ffmpeg_source`): a video or audio file played in a scene. Shared by both
//! platforms; the platform modules only turn a decoded picture into a texture (`mac/media.rs`,
//! `win/media.rs`).
//!
//! # Threads
//!
//! - `media-decode` (`streamgg_ffmpeg::Player`): opens the file, decodes each stream a little
//!   ahead of what was taken, seeks and loops. At most [`streamgg_ffmpeg::VIDEO_AHEAD`] pictures
//!   and [`streamgg_ffmpeg::AUDIO_AHEAD_NANOS`] of sound are decoded ahead (some 35 MB for 1080p
//!   in software, a few surfaces of VideoToolbox's pool in hardware), plus the compressed packets
//!   of one stream while the other is read (the interleaving of the file, at most 32 MB, or
//!   128 MB while the other stream has nothing decoded to give).
//! - The render thread: [`Video::advance`] once a canvas frame takes the newest picture whose
//!   time has come; pictures that came too late are dropped, and the last one is held.
//! - `media-audio` ([`Sound`]): writes the sound into the mixer's ring every 5 ms.
//!
//! # One clock
//!
//! The picture and the sound of a source share one [`Playback`] and its clock: media time as a
//! function of wall time, `position + (wall - anchor) × speed`. The render thread shows the
//! picture of the media time of the moment it draws. The sound thread writes, for every frame of
//! the 48 kHz stream, the sample of the media time of the wall time that frame stands for, and it
//! writes [`LEAD`] ahead of now: the mixer's ring holds that much (its cushion) before the mix
//! reads it, so a sample written for wall time `t` is in the mix block of time `t`, which is the
//! block an output stamps next to the canvas frame drawn at `t`. That keeps them in sync without
//! either side waiting for the other. When no sound is decoded for a time (the start, a gap, a
//! seek) silence is written there, so the ring never runs dry and its delay never changes.
//!
//! The clock runs while a picture that is drawn shows the source, or always for a file without
//! video (a global audio source plays as soon as the mixer runs). It starts once the first frames
//! are decoded. When nothing draws the source any more the clock stops, and the file is closed
//! when the sound is not heard either (**pay only for what is used**): nothing is decoded and no
//! thread runs for a source nobody sees or hears.
//!
//! # Settings (the scene collection format)
//!
//! `local_file` (path) and `is_local_file` (default `true`; when `false`, `input` is an
//! `http(s)://` URL); `looping`; `restart_on_activate` (default `true`: from the start each time
//! the source becomes visible again, and each time it goes on air, so that a scene that played
//! in studio mode's preview starts over when it becomes the programme; otherwise it goes on
//! where it stopped);
//! `close_when_inactive` (the file is always closed while nothing uses it: see the shortcut at
//! [`Settings`]); `speed_percent` (1 to 200, default 100: the sound's pitch changes with it);
//! `clear_on_media_end` (default `true`: nothing is shown after the end, otherwise the last
//! picture); `hw_decode` (default `true`).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::Value;
use streamgg_ffmpeg::{AudioFrame, Player, PlayerOptions, VideoFrame};

use super::audio::layout::{MOST, PAIR};
use super::audio::{RATE, Sink};
use super::compose::SourceSpec;
use super::{MediaError, platform};
use crate::SourceId;

/// The source type of the scene collection format.
pub(crate) const SOURCE: &str = "ffmpeg_source";

/// How far ahead of now the sound is written: the cushion of the mixer's ring (`CUSHION_MS` in
/// `audio/ring.rs`). What is left over is the mixer's own lateness in waking up, which makes the
/// sound a few milliseconds early (5 to 9 ms in the debug build of `tests/native_media.rs`).
const LEAD: Duration = Duration::from_millis(20);
/// How often the sound is written.
const TICK: Duration = Duration::from_millis(5);
const SECOND: i64 = 1_000_000_000;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A source's settings.
///
/// shortcut: `close_when_inactive` is not read: the file is closed whenever nothing draws or
/// hears the source, and opened again (in a few milliseconds for a local file) when something
/// does. Keep it open while the setting is `false` if a stream from the network takes too long
/// to start again.
#[derive(Debug, Clone, PartialEq)]
struct Settings {
    input: Option<String>,
    looping: bool,
    restart: bool,
    speed: f64,
    clear_at_end: bool,
    hardware: bool,
}

impl Settings {
    fn read(spec: &SourceSpec) -> Self {
        let settings = &spec.settings;
        let flag = |key: &str, default: bool| {
            settings
                .get(key)
                .and_then(Value::as_bool)
                .unwrap_or(default)
        };
        let text = |key: &str| {
            let text = settings.get(key).and_then(Value::as_str).map(str::trim);
            text.filter(|text| !text.is_empty()).map(str::to_owned)
        };
        // The settings may come from an imported scene collection: a local file goes through
        // FFmpeg's `file:` protocol so its text cannot name another one, and a URL must be http(s).
        let input = if flag("is_local_file", true) {
            text("local_file").map(|path| format!("file:{path}"))
        } else {
            text("input").filter(|url| {
                url.split_once("://").is_some_and(|(scheme, _)| {
                    scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
                })
            })
        };
        let percent = settings.get("speed_percent").and_then(Value::as_f64);
        Self {
            input,
            looping: flag("looping", false),
            restart: flag("restart_on_activate", true),
            speed: percent.unwrap_or(100.0).clamp(1.0, 200.0) / 100.0,
            clear_at_end: flag("clear_on_media_end", true),
            hardware: flag("hw_decode", true),
        }
    }
}

/// The media clock. Wall time to media time: `position` while it stands, `media + (wall -
/// anchor) × speed` while it runs.
#[derive(Default)]
struct Clock {
    /// The pictures being drawn: the render thread's [`Video`]s of the source.
    viewers: usize,
    anchor: Option<(Instant, i64)>,
    position: i64,
}

/// One source's file, shared by its picture and its sound.
pub(crate) struct Playback {
    id: SourceId,
    settings: Settings,
    player: Player,
    clock: Mutex<Clock>,
}

/// The playbacks in use, so that the picture and the sound of a source find the same one.
static PLAYBACKS: Mutex<Vec<(SourceId, Settings, Weak<Playback>)>> = Mutex::new(Vec::new());
/// Where the sources that do not restart stopped, for when they are used again.
static POSITIONS: Mutex<Vec<(SourceId, i64)>> = Mutex::new(Vec::new());

/// Nanoseconds from `from` to `to`, negative when `to` is earlier.
fn nanos_between(from: Instant, to: Instant) -> i64 {
    match to.checked_duration_since(from) {
        Some(after) => after.as_nanos() as i64,
        None => -(from.duration_since(to).as_nanos() as i64),
    }
}

impl Playback {
    /// The source's playback: the one its picture or its sound already has, or a new one that
    /// starts opening the file. `None` when the settings name no file.
    fn shared(spec: &SourceSpec) -> Result<Option<Arc<Self>>, MediaError> {
        let settings = Settings::read(spec);
        let Some(input) = settings.input.clone() else {
            return Ok(None);
        };
        let mut playbacks = lock(&PLAYBACKS);
        // One whose file failed is not shared: the retry opens the file again.
        let usable = |weak: &Weak<Self>| {
            let playback = weak.upgrade();
            playback.is_some_and(|playback| playback.player.failure().is_none())
        };
        playbacks.retain(|(.., playback)| usable(playback));
        let same = |(id, known, _): &&(SourceId, Settings, Weak<Self>)| {
            *id == spec.id && *known == settings
        };
        if let Some(playback) = playbacks
            .iter()
            .find(same)
            .and_then(|(.., weak)| weak.upgrade())
        {
            return Ok(Some(playback));
        }
        let options = PlayerOptions {
            hardware: settings.hardware,
            looping: settings.looping,
        };
        let player = Player::open(&input, options)
            .map_err(|error| MediaError::Capture(format!("{input}: {error}")))?;
        let mut position = 0;
        if !settings.restart {
            let mut positions = lock(&POSITIONS);
            if let Some(at) = positions.iter().position(|(id, _)| *id == spec.id) {
                position = positions.swap_remove(at).1;
                player.seek(position);
            }
        }
        let playback = Arc::new(Self {
            id: spec.id,
            settings: settings.clone(),
            player,
            clock: Mutex::new(Clock {
                position,
                ..Clock::default()
            }),
        });
        playbacks.push((spec.id, settings, Arc::downgrade(&playback)));
        Ok(Some(playback))
    }

    fn has_video(&self) -> bool {
        self.player.info().is_some_and(|info| info.video.is_some())
    }

    /// The media time at wall time `at`; `None` while the clock stands.
    fn media_at(&self, at: Instant) -> Option<i64> {
        let mut clock = lock(&self.clock);
        if clock.viewers == 0 && !self.player.info().is_some_and(|info| info.video.is_none()) {
            // Nothing draws a file with video (or it is not open yet): the clock stands.
            return None;
        }
        if clock.anchor.is_none() {
            if !self.player.ready() {
                return None;
            }
            clock.anchor = Some((at, clock.position));
        }
        let (wall, media) = clock.anchor?;
        Some(media + (nanos_between(wall, at) as f64 * self.settings.speed) as i64)
    }

    /// A picture of the source is drawn.
    fn join(&self) {
        let mut clock = lock(&self.clock);
        clock.viewers += 1;
        if clock.viewers == 1 && clock.position > 0 && self.settings.restart {
            // Visible again: from the start.
            clock.position = 0;
            clock.anchor = None;
            self.player.seek(0);
        }
    }

    /// The source is part of the programme from now on: a file that restarts and has played
    /// (in studio mode's preview) starts over.
    fn go_on_air(&self) {
        let mut clock = lock(&self.clock);
        if self.settings.restart && (clock.position > 0 || clock.anchor.is_some()) {
            clock.position = 0;
            clock.anchor = None;
            self.player.seek(0);
        }
    }

    /// A picture of the source is no longer drawn.
    fn leave(&self) {
        let has_video = self.has_video();
        let mut clock = lock(&self.clock);
        clock.viewers = clock.viewers.saturating_sub(1);
        if clock.viewers == 0
            && has_video
            && let Some((wall, media)) = clock.anchor.take()
        {
            let elapsed = nanos_between(wall, Instant::now()) as f64 * self.settings.speed;
            clock.position = media + elapsed as i64;
        }
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        if self.settings.restart {
            return;
        }
        let clock = lock(&self.clock);
        let position = match clock.anchor {
            Some((wall, media)) => {
                media + (nanos_between(wall, Instant::now()) as f64 * self.settings.speed) as i64
            }
            None => clock.position,
        };
        let duration = self.player.info().and_then(|info| info.duration_nanos);
        let position = resume_at(position, duration, self.settings.looping);
        let mut positions = lock(&POSITIONS);
        positions.retain(|(id, _)| *id != self.id);
        positions.push((self.id, position));
    }
}

/// Where a file whose clock stopped at `position` goes on. The clock goes on past the end of the
/// file: a looping file is somewhere in a later pass then, and one that does not loop has ended
/// and stays at its end.
fn resume_at(position: i64, duration: Option<i64>, looping: bool) -> i64 {
    let position = position.max(0);
    match duration.filter(|duration| *duration > 0) {
        Some(duration) if looping => position % duration,
        Some(duration) => position.min(duration),
        None => position,
    }
}

/// The source `id` went on air: its picture is part of the programme from this frame on, and
/// was not in the frame before. The render thread says so; see `restart_on_activate`.
pub(crate) fn went_on_air(id: SourceId) {
    let playbacks: Vec<_> = lock(&PLAYBACKS)
        .iter()
        .filter(|(known, ..)| *known == id)
        .filter_map(|(.., playback)| playback.upgrade())
        .collect();
    for playback in playbacks {
        playback.go_on_air();
    }
}

/// How far the file of the source `id` played, for the stinger transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Played {
    /// Not playing yet: the file opens, or nothing draws it.
    Waiting,
    /// Media time at `at`.
    At(i64),
    /// Played to its end, did not open or could not be read on, or is not open at all.
    Over,
}

pub(crate) fn played(id: SourceId, at: Instant) -> Played {
    let playback = lock(&PLAYBACKS)
        .iter()
        .filter(|(known, ..)| *known == id)
        .find_map(|(.., playback)| playback.upgrade());
    let Some(playback) = playback else {
        return Played::Over;
    };
    if playback.player.failure().is_some() || playback.player.finished() {
        return Played::Over;
    }
    playback.media_at(at).map_or(Played::Waiting, Played::At)
}

/// Failures already reported, so that the retry every two seconds says it once.
static COMPLAINTS: Mutex<Vec<(SourceId, String)>> = Mutex::new(Vec::new());

/// What the render thread does with the source's picture.
pub(crate) enum Change {
    Keep,
    Show(VideoFrame),
    /// The file ended and shows nothing now.
    Clear,
}

/// The picture of a media source, on the render thread. Dropping it stops the clock.
pub(crate) struct Video {
    playback: Arc<Playback>,
    generation: u64,
    /// When the picture shown ends, media time.
    shown_until: Option<i64>,
}

impl Video {
    /// The picture of `spec`. `None` when its settings name no file: it shows nothing.
    pub(crate) fn start(spec: &SourceSpec) -> Result<Option<Self>, MediaError> {
        let Some(playback) = Playback::shared(spec)? else {
            return Ok(None);
        };
        playback.join();
        let generation = playback.player.generation();
        Ok(Some(Self {
            playback,
            generation,
            shown_until: None,
        }))
    }

    /// What to show in the canvas frame due at `due`. Never waits.
    ///
    /// The frame's due time, not the moment the render thread gets here: that moment varies by
    /// milliseconds, and a 30 fps file on a 60 fps canvas then showed a fifth of its pictures
    /// once or three times instead of twice.
    pub(crate) fn advance(&mut self, due: Instant) -> Change {
        let playback = &self.playback;
        let Some(now) = playback.media_at(due) else {
            return Change::Keep;
        };
        let generation = playback.player.generation();
        if generation != self.generation {
            self.generation = generation;
            self.shown_until = None;
        }
        if let Some(frame) = playback.player.video_at(now) {
            self.shown_until = Some(frame.pts_nanos + frame.duration_nanos);
            return Change::Show(frame);
        }
        let over = self.shown_until.is_some_and(|until| now >= until);
        if playback.settings.clear_at_end && over && playback.player.finished() {
            self.shown_until = None;
            return Change::Clear;
        }
        Change::Keep
    }

    /// Whether the file could not be opened or read on. Says why once.
    pub(crate) fn failed(&self) -> bool {
        let Some(error) = self.playback.player.failure() else {
            return false;
        };
        let message = error.to_string();
        let mut complaints = lock(&COMPLAINTS);
        let id = self.playback.id;
        if !complaints.contains(&(id, message.clone())) {
            log::warn!("media source {} does not play: {message}", id.0);
            complaints.retain(|(known, _)| *known != id);
            complaints.push((id, message));
        }
        true
    }
}

impl Drop for Video {
    fn drop(&mut self) {
        self.playback.leave();
    }
}

/// The sound of a media source: a thread that writes it into the mixer's ring. Dropping it ends
/// the thread.
pub(crate) struct Sound {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Sound {
    /// The sound of `spec`, into `sink`. A source whose settings name no file is silent, and so
    /// is a file without sound: neither has a thread.
    pub(crate) fn start(spec: &SourceSpec, sink: Sink) -> Result<Self, MediaError> {
        let stop = Arc::new(AtomicBool::new(false));
        let Some(playback) = Playback::shared(spec)? else {
            return Ok(Self { stop, thread: None });
        };
        // Known when the picture opened the file before; otherwise the thread finds out.
        if playback.player.info().is_some_and(|info| !info.audio) {
            return Ok(Self { stop, thread: None });
        }
        let stopped = Arc::clone(&stop);
        // The file's channels are put on the speakers of the mix as they are decoded, from here on:
        // what was decoded for the picture before is stereo.
        let speakers = sink.speakers();
        playback.player.set_channel_mask(speakers.into());
        let thread = std::thread::Builder::new()
            .name("media-audio".into())
            .spawn(move || match speakers {
                PAIR => write::<2>(&playback, sink, &stopped),
                _ => write::<MOST>(&playback, sink, &stopped),
            })
            .map_err(|error| MediaError::Platform(format!("the media sound thread: {error}")))?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Sound {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The decoded sound the thread is reading from, oldest first.
#[derive(Default)]
struct Pending {
    frames: VecDeque<AudioFrame>,
    generation: u64,
}

/// How long a sample of the 48 kHz stream lasts, rounded down like [`AudioFrame::end_nanos`].
const SAMPLE: i64 = SECOND / RATE as i64;

impl Pending {
    /// Takes the decoded sound for the media times `from` to `until` from the player and lets go
    /// of what is older. Once for a chunk of samples, not for each: the player is behind a lock
    /// that the decoder takes too.
    fn take(&mut self, player: &Player, from: i64, until: i64) {
        loop {
            while self
                .frames
                .front()
                .is_some_and(|frame| frame.end_nanos() <= from)
            {
                self.frames.pop_front();
            }
            let enough = |frame: &AudioFrame| frame.end_nanos() > until + SAMPLE;
            if self.frames.back().is_some_and(enough) {
                return;
            }
            match player.audio() {
                Some(frame) => self.frames.push_back(frame),
                None => return,
            }
        }
    }

    /// The frame nearest to media time `at` in what was taken, silence where there is no sound: `N`
    /// channels, those the sound does not have silent.
    ///
    /// shortcut: the nearest sample by its time. Where a frame is stamped a fraction of a sample
    /// before the end of the one before, a sample is skipped now and then (never silenced), and
    /// at another speed samples repeat or are left out. Resample from a running position when
    /// that is heard.
    fn sample<const N: usize>(&mut self, at: i64) -> [f32; N] {
        // Half a sample on, once: rounding down from here is the nearest sample, for a frame's
        // end as for the index in it.
        let at = at + SAMPLE / 2;
        while self
            .frames
            .front()
            .is_some_and(|frame| frame.end_nanos() <= at)
        {
            self.frames.pop_front();
        }
        let Some(frame) = self.frames.front() else {
            return [0.0; N];
        };
        // A frame's time is rounded, so it may start a fraction of a sample after the one before
        // ended: there its first sample is the nearest, not silence.
        if at + SAMPLE <= frame.pts_nanos {
            return [0.0; N];
        }
        let offset = (at - frame.pts_nanos).max(0) as i128 * i128::from(RATE);
        let index = (offset / i128::from(SECOND)) as usize * frame.channels;
        match frame.samples.get(index..index + frame.channels) {
            Some(frame) => {
                std::array::from_fn(|channel| frame.get(channel).copied().unwrap_or(0.0))
            }
            None => [0.0; N],
        }
    }
}

/// The sound thread: every [`TICK`] writes the frames up to [`LEAD`] ahead of now, each the
/// sample of the media time its wall time has, until `stop`. A frame has `N` channels: 2, or in a
/// surround mix the most there are.
fn write<const N: usize>(playback: &Playback, mut sink: Sink, stop: &AtomicBool) {
    const CHUNK: usize = 480;
    let started = Instant::now();
    let mut written: u64 = 0;
    let mut pending = Pending::default();
    let mut chunk = [[0.0f32; N]; CHUNK];
    let speakers = sink.speakers();
    let step = playback.settings.speed * SECOND as f64 / f64::from(RATE);
    // Whether the file is known to have sound.
    let mut sounds = false;
    // The mixer's priority: a write more than the ring's cushion late is a gap, and one in the
    // ring's first two seconds doubles its cushion, which puts the sound 20 ms behind until the
    // ring has shrunk it again (half a minute, see `audio/ring.rs`).
    platform::render_thread_started();
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(TICK);
        if playback.player.failure().is_some() {
            // The mixer starts a new one in two seconds, which opens the file again.
            sink.lost_flag().store(true, Ordering::Relaxed);
            return;
        }
        if !sounds && let Some(info) = playback.player.info() {
            if !info.audio {
                // Nothing to write, ever: the ring stays empty, which the mixer reads as
                // silence, and this thread and its hold on the file end here.
                return;
            }
            sounds = true;
        }
        let due = (started.elapsed().as_nanos() * u128::from(RATE) / SECOND as u128) as u64;
        // After a stall (the machine slept) the time in between is skipped, not caught up on.
        written = written.max(due.saturating_sub(u64::from(RATE) / 2));
        let generation = playback.player.generation();
        if generation != pending.generation {
            pending = Pending {
                frames: VecDeque::new(),
                generation,
            };
        }
        while written < due {
            let count = ((due - written) as usize).min(CHUNK);
            // The wall time the first frame stands for: it is heard in the mix block of then.
            let wall =
                started + LEAD + Duration::from_nanos(written * SECOND as u64 / u64::from(RATE));
            let media = playback.media_at(wall);
            if let Some(media) = media {
                let until = media + (count as f64 * step) as i64;
                pending.take(&playback.player, media, until);
            }
            for (index, frame) in chunk[..count].iter_mut().enumerate() {
                *frame = match media {
                    Some(media) => pending.sample(media + (index as f64 * step) as i64),
                    None => [0.0; N],
                };
            }
            sink.frames_for(speakers, chunk[..count].iter().copied(), RATE);
            written += count as u64;
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::SourceKind;

    fn spec(settings: Value) -> SourceSpec {
        SourceSpec {
            id: SourceId(7),
            kind: SourceKind::Media,
            obs_id: SOURCE.into(),
            settings: settings.as_object().cloned().unwrap(),
        }
    }

    #[test]
    fn settings_have_the_defaults_of_the_format_and_a_speed_in_range() {
        let defaults = Settings::read(&spec(json!({ "local_file": " /a.mp4 " })));
        assert_eq!(
            defaults,
            Settings {
                input: Some("file:/a.mp4".into()),
                looping: false,
                restart: true,
                speed: 1.0,
                clear_at_end: true,
                hardware: true,
            }
        );
        let url = Settings::read(&spec(json!({
            "is_local_file": false,
            "local_file": "/a.mp4",
            "input": "https://example.com/a.mp4",
            "speed_percent": 500,
            "looping": true,
        })));
        assert_eq!(url.input.as_deref(), Some("https://example.com/a.mp4"));
        assert_eq!(url.speed, 2.0);
        assert!(url.looping);
        assert_eq!(
            Settings::read(&spec(json!({ "local_file": "" }))).input,
            None
        );
        // From an imported collection: no other protocol, and a URL is not read as a file name.
        for input in [
            "tcp://10.0.0.1:80",
            "gopher://h/x",
            "concat:/a|/b",
            "/a.mp4",
        ] {
            let read = Settings::read(&spec(json!({ "is_local_file": false, "input": input })));
            assert_eq!(read.input, None, "{input}");
        }
        assert_eq!(
            Settings::read(&spec(json!({ "local_file": "tcp://10.0.0.1:80" })))
                .input
                .as_deref(),
            Some("file:tcp://10.0.0.1:80")
        );
        assert_eq!(
            Settings::read(&spec(json!({ "speed_percent": 0 }))).speed,
            0.01
        );
    }

    #[test]
    fn a_source_without_a_file_shows_nothing_and_is_silent() {
        let blank = spec(json!({}));
        assert!(Video::start(&blank).unwrap().is_none());
        let (sink, _reader) = super::super::audio::ring(RATE);
        assert!(Sound::start(&blank, sink).unwrap().thread.is_none());
    }

    #[test]
    fn a_sample_is_taken_at_its_media_time_and_silence_where_there_is_none() {
        let mut pending = Pending::default();
        // 10 ms of a ramp from 1 s on: frame n is (n + 1) / 1000.
        let samples = (0..480)
            .flat_map(|n| [(n + 1) as f32 / 1000.0; 2])
            .collect();
        pending.frames.push_back(AudioFrame {
            pts_nanos: SECOND,
            channels: 2,
            samples,
        });
        // A player whose file does not open gives nothing more, and what is there stays.
        let player = Player::open(
            "/nonexistent/streamgg.mp4",
            PlayerOptions {
                hardware: false,
                looping: false,
            },
        )
        .unwrap();
        pending.take(&player, SECOND - 2 * SAMPLE, SECOND + SECOND / 100);
        assert_eq!(pending.frames.len(), 1);
        // Silence before the frame; within a sample of its start its first sample is the nearest.
        assert_eq!(pending.sample(SECOND - 2 * SAMPLE), [0.0; 2]);
        assert_eq!(pending.sample(SECOND - 1), [0.001; 2]);
        assert_eq!(pending.sample(SECOND), [0.001; 2]);
        let at = SECOND + 100 * SECOND / i64::from(RATE);
        assert_eq!(pending.sample(at), [0.101; 2]);
        // The nearest sample: 0.4 of a sample on it is still this one, 0.6 on the next.
        assert_eq!(pending.sample(at + SAMPLE * 4 / 10), [0.101; 2]);
        assert_eq!(pending.sample(at + SAMPLE * 6 / 10), [0.102; 2]);
        // Past its end the frame is let go.
        assert_eq!(pending.sample(SECOND + SECOND / 50), [0.0; 2]);
        assert!(pending.frames.is_empty());

        // Surround, after a frame that was decoded in stereo for the picture.
        for (pts_nanos, channels, samples) in [
            (SECOND, 2, vec![0.1, 0.2]),
            (SECOND + SAMPLE, 6, vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6]),
        ] {
            pending.frames.push_back(AudioFrame {
                pts_nanos,
                channels,
                samples,
            });
        }
        let front = [0.1, 0.2, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        assert_eq!(pending.sample(SECOND), front);
        let all = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.0, 0.0];
        assert_eq!(pending.sample(SECOND + SAMPLE), all);
    }

    /// The amplitude and frequency of the sine the continuity test plays, and the largest step
    /// between two of its samples at 48 kHz.
    const SINE: (f32, f32) = (0.5, 997.0);
    const SINE_STEP: f32 = SINE.0 * std::f32::consts::TAU * SINE.1 / 48_000.0 * 1.001;

    /// Half a second of the sine as the decoder hands it out for a file of `rate` frames per
    /// second: frames of 1024 of the file's samples (1114 or 1115 at 48 kHz for a 44.1 kHz
    /// file), each stamped `stamp(n)` nanoseconds off its true time.
    fn decoded(rate: i64, stamp: impl Fn(i64) -> i64) -> VecDeque<AudioFrame> {
        let sine = |n: i64| {
            let phase = std::f64::consts::TAU * f64::from(SINE.1) * n as f64 / 48_000.0;
            SINE.0 * (phase + 0.3).sin() as f32
        };
        let first = |frame: i64| frame * 1024 * 48_000 / rate;
        let frames = (0..rate / 2 / 1024).map(|frame| AudioFrame {
            pts_nanos: SECOND + first(frame) * SECOND / 48_000 + stamp(frame),
            channels: 2,
            samples: (first(frame)..first(frame + 1))
                .flat_map(|n| [sine(n), -sine(n)])
                .collect(),
        });
        frames.collect()
    }

    /// Reads 0.4 s of `frames` like the sound thread does, a sample every 1/48000 s from
    /// `phase` nanoseconds after their start, and returns how many samples were silent and the
    /// largest step between two.
    fn played(frames: &VecDeque<AudioFrame>, phase: i64) -> (usize, f32) {
        let mut pending = Pending {
            frames: frames.clone(),
            generation: 0,
        };
        let step = SECOND as f64 / f64::from(RATE);
        let start = SECOND + SECOND / 100 + phase;
        let samples = (0..RATE as usize * 4 / 10).map(|n| {
            let [left, right] = pending.sample(start + (n as f64 * step) as i64);
            assert_eq!(right, -left);
            left
        });
        let samples: Vec<f32> = samples.collect();
        let silent = samples.iter().filter(|sample| **sample == 0.0).count();
        let steps = samples.windows(2).map(|pair| (pair[1] - pair[0]).abs());
        (silent, steps.fold(0.0, f32::max))
    }

    #[test]
    fn a_steady_tone_stays_steady_across_the_decoder_s_frames() {
        // 48 kHz and 44.1 kHz files, their frames stamped to the nanosecond: rounded down, or a
        // nanosecond early or late.
        let exact = |phase: i64, most: f32| {
            for rate in [48_000, 44_100] {
                for stamp in [|_| 0, |frame| frame % 3 - 1] {
                    let (silent, step) = played(&decoded(rate, stamp), phase);
                    assert_eq!(silent, 0, "{rate} Hz at {phase} ns");
                    assert!(step <= most, "{rate} Hz at {phase} ns: {step}");
                }
            }
        };
        // Everywhere in a sample: every sample once, in order.
        for phase in (0..SAMPLE).step_by(1500).chain([1, SAMPLE - 1]) {
            exact(phase, SINE_STEP);
            // Frames stamped up to half a sample late or early, so up to a sample apart or into
            // each other: no silence either; a sample may be played twice or left out.
            let sloppy = |frame: i64| (frame * 7919) % (SAMPLE - 2) - (SAMPLE / 2 - 1);
            let (silent, step) = played(&decoded(44_100, sloppy), phase);
            assert_eq!(silent, 0, "stamped loosely at {phase} ns");
            assert!(
                step <= 2.0 * SINE_STEP,
                "stamped loosely at {phase} ns: {step}"
            );
        }
        // Exactly between two samples a nanosecond decides which is the nearest, so one may be
        // played twice or left out at a frame's start. Still no silence.
        for phase in [SAMPLE / 2 - 1, SAMPLE / 2, SAMPLE / 2 + 1] {
            exact(phase, 2.0 * SINE_STEP);
        }
    }

    #[test]
    fn a_file_without_sound_has_no_sound_thread() {
        // The smallest GIF: one white pixel, one picture.
        let gif = [
            &b"GIF89a"[..],
            &[1, 0, 1, 0, 0x80, 0, 0, 0xff, 0xff, 0xff, 0, 0, 0],
            &[0x2c, 0, 0, 0, 0, 1, 0, 1, 0, 0, 2, 2, 0x44, 1, 0, 0x3b],
        ]
        .concat();
        let name = format!("streamgg-{}-silent.gif", std::process::id());
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, gif).unwrap();
        let source = spec(json!({ "local_file": path.to_str().unwrap() }));
        let wait = |done: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !done() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            done()
        };

        // Nobody knows the file yet: the thread opens it, finds no sound and ends, and the ring
        // is not lost, so the mixer does not start it again. The decoder opens the file at once,
        // so on a busy machine it may know already when the sound looks: then there is no thread.
        let (sink, reader) = super::super::audio::ring(RATE);
        let sound = Sound::start(&source, sink).unwrap();
        if let Some(thread) = sound.thread.as_ref() {
            assert!(wait(&|| thread.is_finished()));
        }
        assert!(!reader.lost());
        drop(sound);

        // The picture has it open: the sound is told at once and starts no thread.
        let video = Video::start(&source).unwrap().unwrap();
        assert!(wait(&|| video.playback.player.info().is_some()));
        assert_eq!(
            video
                .playback
                .player
                .failure()
                .map(|error| error.to_string()),
            None
        );
        let (sink, _reader) = super::super::audio::ring(RATE);
        assert!(Sound::start(&source, sink).unwrap().thread.is_none());
        let _ = std::fs::remove_file(path);
    }

    /// A WAV of `frames` frames of silence, 48 kHz mono 16-bit.
    fn silence(name: &str, frames: u32) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("streamgg-{}-{name}.wav", std::process::id()));
        let data = frames * 2;
        let mut bytes = Vec::new();
        for (part, value) in [(&b"RIFF"[..], 36 + data), (b"WAVEfmt ", 16)] {
            bytes.extend_from_slice(part);
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        // PCM, one channel, 48 kHz, 96000 bytes a second, 2 bytes a frame, 16 bits.
        for (value, size) in [(1, 2), (1, 2), (48_000, 4), (96_000, 4), (2, 2), (16, 2)] {
            bytes.extend_from_slice(&u32::to_le_bytes(value)[..size]);
        }
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data.to_le_bytes());
        bytes.resize(bytes.len() + data as usize, 0);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn picture_and_sound_share_one_clock_that_stands_while_nothing_draws_a_video() {
        let path = silence("shared", 4800);
        let source = spec(json!({ "local_file": path.to_str().unwrap() }));
        let video = Video::start(&source).unwrap().unwrap();
        let again = Playback::shared(&source).unwrap().unwrap();
        assert!(Arc::ptr_eq(&video.playback, &again));
        assert_eq!(lock(&again.clock).viewers, 1);
        // A file without video runs once it is ready, drawn or not.
        let deadline = Instant::now() + Duration::from_secs(5);
        while again.media_at(Instant::now()).is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        let start = Instant::now();
        let first = again.media_at(start).expect("the clock runs");
        let later = again.media_at(start + Duration::from_millis(100)).unwrap();
        assert_eq!(later - first, SECOND / 10);
        drop(video);
        assert_eq!(lock(&again.clock).viewers, 0);
        assert!(again.media_at(Instant::now()).is_some());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn each_picture_is_held_for_the_canvas_frames_its_time_covers_however_late_the_thread_wakes() {
        // 30 pictures of 5 centiseconds (20 fps): on a 60 fps canvas each one is three frames.
        let mut gif = [
            &b"GIF89a"[..],
            &[1, 0, 1, 0, 0x80, 0, 0, 0xff, 0xff, 0xff, 0, 0, 0],
        ]
        .concat();
        for _ in 0..30 {
            gif.extend_from_slice(&[0x21, 0xf9, 4, 0, 5, 0, 0, 0]);
            gif.extend_from_slice(&[0x2c, 0, 0, 0, 0, 1, 0, 1, 0, 0, 2, 2, 0x44, 1, 0]);
        }
        gif.push(0x3b);
        let name = format!("streamgg-{}-cadence.gif", std::process::id());
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, gif).unwrap();
        let source = spec(json!({ "local_file": path.to_str().unwrap() }));
        let mut video = Video::start(&source).unwrap().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !video.playback.player.ready() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }

        let frame = Duration::from_nanos(SECOND as u64 / 60);
        let start = Instant::now();
        let mut shown = Vec::new();
        for tick in 0..80_u32 {
            let due = start + frame * tick;
            // The render thread gets to a source up to 9 ms after the frame's time.
            let late = Duration::from_millis(u64::from(tick * 7 % 10));
            std::thread::sleep((due + late).saturating_duration_since(Instant::now()));
            if let Change::Show(picture) = video.advance(due) {
                shown.push((tick, picture.pts_nanos));
            }
        }
        let held: Vec<u32> = shown.windows(2).map(|pair| pair[1].0 - pair[0].0).collect();
        assert!(held.len() >= 20, "{shown:?}");
        // After the first picture, which waits for the decoder to get ahead.
        assert!(held[1..].iter().all(|ticks| *ticks == 3), "{held:?}");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_file_that_does_not_open_fails_and_is_opened_again_by_the_next_try() {
        let source = spec(json!({ "local_file": "/nonexistent/streamgg.mp4" }));
        let video = Video::start(&source).unwrap().unwrap();
        assert_eq!(video.playback.media_at(Instant::now()), None);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !video.failed() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(video.failed());
        let retry = Playback::shared(&source).unwrap().unwrap();
        assert!(!Arc::ptr_eq(&video.playback, &retry));
    }

    #[test]
    fn a_file_goes_on_where_it_stopped_or_stays_at_its_end() {
        // In its third pass, a second into it.
        assert_eq!(resume_at(7 * SECOND, Some(3 * SECOND), true), SECOND);
        // Not looping, it has ended: its tail is not played again.
        assert_eq!(resume_at(7 * SECOND, Some(3 * SECOND), false), 3 * SECOND);
        assert_eq!(resume_at(2 * SECOND, Some(3 * SECOND), false), 2 * SECOND);
        assert_eq!(resume_at(-5, Some(3 * SECOND), false), 0);
        // A file that does not say how long it is.
        assert_eq!(resume_at(7 * SECOND, None, true), 7 * SECOND);
        assert_eq!(resume_at(7 * SECOND, Some(0), false), 7 * SECOND);
    }

    /// Waits until the clock of `playback` runs, and returns the media time it started at.
    fn running(playback: &Playback) -> i64 {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(media) = playback.media_at(Instant::now()) {
                return media;
            }
            assert!(Instant::now() < deadline, "the clock never ran");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn a_file_that_played_in_the_preview_starts_over_when_it_goes_on_air() {
        let path = silence("on-air", 48_000);
        let file = path.to_str().unwrap();
        let source = SourceSpec {
            id: SourceId(8),
            ..spec(json!({ "local_file": file }))
        };
        // Drawn, in studio mode's preview or on air at once: nothing has played, nothing restarts.
        let video = Video::start(&source).unwrap().unwrap();
        let playback = &video.playback;
        let opened = playback.player.generation();
        went_on_air(source.id);
        assert_eq!(playback.player.generation(), opened);
        // It plays in the preview.
        assert_eq!(running(playback), 0);
        let later = Instant::now() + Duration::from_millis(300);
        assert!(playback.media_at(later).unwrap() >= 3 * SECOND / 10);
        // On air: sought to the start, and the clock starts at 0 with the first frames.
        went_on_air(source.id);
        assert_eq!(playback.player.generation(), opened + 1);
        assert!(lock(&playback.clock).anchor.is_none());
        assert_eq!(running(playback), 0);

        // A file that does not restart goes on.
        let keeps = SourceSpec {
            id: SourceId(9),
            ..spec(json!({ "local_file": file, "restart_on_activate": false }))
        };
        let video = Video::start(&keeps).unwrap().unwrap();
        let playback = &video.playback;
        let opened = playback.player.generation();
        running(playback);
        went_on_air(keeps.id);
        assert_eq!(playback.player.generation(), opened);
        assert!(lock(&playback.clock).anchor.is_some());
        drop(video);
        let _ = std::fs::remove_file(path);
    }
}
