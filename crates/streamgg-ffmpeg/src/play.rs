//! Playing a file: [`Demuxer`] reads and decodes on the calling thread, [`Player`] does it on a
//! thread of its own and keeps a few frames ready for a clock that someone else runs.
//!
//! Video frames come out as VideoToolbox frames on macOS when the hardware decodes them (a BGRA
//! `CVPixelBuffer` over an IOSurface, no copy in system memory), otherwise as BGRA in system
//! memory with premultiplied alpha. Audio comes out as interleaved 48 kHz `f32`, in stereo or the
//! channels asked for ([`Player::set_channel_mask`]).
//! Timestamps are nanoseconds of media time from the start of the file.

use std::collections::VecDeque;
use std::ffi::{c_char, c_int, c_void};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::{Error, Stream, c_string, error, init, interrupted};

const SECOND: i64 = 1_000_000_000;
/// `AVERROR(EAGAIN)` on macOS and Windows alike: `-EAGAIN`, 35 on macOS and 11 on Windows.
#[cfg(target_os = "macos")]
const AGAIN: c_int = -35;
#[cfg(windows)]
const AGAIN: c_int = -11;
/// `AVERROR_EOF`: `-MKTAG('E','O','F',' ')`.
const END: c_int = -i32::from_le_bytes(*b"EOF ");

/// What a file holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Info {
    /// How long the file plays, when it says.
    pub duration_nanos: Option<i64>,
    /// The size of the video, when it has a video stream a decoder of the build reads.
    pub video: Option<(u32, u32)>,
    /// Whether it has an audio stream a decoder of the build reads.
    pub audio: bool,
}

/// A decoded picture. `Send`; dropping it frees it.
pub struct VideoFrame {
    raw: NonNull<RawFrame>,
    pub pts_nanos: i64,
    /// How long it shows; 0 when the file does not say.
    pub duration_nanos: i64,
}

// SAFETY: the frame is owned here alone, and FFmpeg frees a frame (and releases the pixel buffer
// it may hold) on any thread.
unsafe impl Send for VideoFrame {}

/// The pixels of a [`VideoFrame`] in system memory: `height` rows of `stride` bytes, each with
/// `width` BGRA pixels, alpha premultiplied.
pub struct Bgra<'a> {
    pub data: &'a [u8],
    pub stride: usize,
    pub width: u32,
    pub height: u32,
}

impl VideoFrame {
    pub fn size(&self) -> (u32, u32) {
        let (mut width, mut height) = (0, 0);
        // SAFETY: a live frame and two writable integers.
        unsafe { sgg_frame_size(self.raw.as_ptr(), &mut width, &mut height) };
        (width.max(0) as u32, height.max(0) as u32)
    }

    /// The `CVPixelBufferRef` of a frame the hardware decoded (macOS): BGRA, normally backed by
    /// an IOSurface. It lives as long as this frame; retain it to keep it longer. `None` for a
    /// frame in system memory.
    pub fn pixel_buffer(&self) -> Option<NonNull<c_void>> {
        // SAFETY: a live frame.
        NonNull::new(unsafe { sgg_frame_pixel_buffer(self.raw.as_ptr()) })
    }

    /// The pixels of a frame in system memory; `None` for a hardware frame.
    pub fn bgra(&self) -> Option<Bgra<'_>> {
        let (mut data, mut stride, mut width, mut height) = (ptr::null(), 0, 0, 0);
        // SAFETY: a live frame and writable locals.
        let code = unsafe {
            sgg_frame_bgra(
                self.raw.as_ptr(),
                &mut data,
                &mut stride,
                &mut width,
                &mut height,
            )
        };
        if code < 0 || data.is_null() || stride <= 0 {
            return None;
        }
        let (stride, rows) = (stride as usize, height.max(0) as usize);
        // SAFETY: FFmpeg's BGRA frame has `height` rows of `stride` bytes, which live as long as
        // the frame this borrows.
        let data = unsafe { std::slice::from_raw_parts(data, stride * rows) };
        Some(Bgra {
            data,
            stride,
            width: width.max(0) as u32,
            height: rows as u32,
        })
    }

    fn end_nanos(&self) -> i64 {
        self.pts_nanos + self.duration_nanos.max(1)
    }
}

impl Drop for VideoFrame {
    fn drop(&mut self) {
        // SAFETY: the frame this value owns, freed once.
        unsafe { sgg_frame_free(self.raw.as_ptr()) };
    }
}

/// The WAVE channel mask of stereo: front left and right.
const STEREO: u64 = 0x3;

/// Decoded sound: interleaved 48 kHz `f32`.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioFrame {
    pub pts_nanos: i64,
    /// Two, or as many as the channel mask that was asked for has.
    pub channels: usize,
    pub samples: Vec<f32>,
}

impl AudioFrame {
    /// When the sound ends.
    pub fn end_nanos(&self) -> i64 {
        self.pts_nanos + (self.samples.len() / self.channels.max(1)) as i64 * SECOND / 48_000
    }
}

/// One frame of either stream, in the order [`Demuxer::decode_next`] decodes them.
pub enum Decoded {
    Video(VideoFrame),
    Audio(AudioFrame),
}

/// A compressed packet of one stream, read but not decoded yet.
pub struct Packet {
    raw: NonNull<RawPacket>,
    stream: Stream,
}

// SAFETY: owned here alone; FFmpeg frees a packet on any thread.
unsafe impl Send for Packet {}

impl Packet {
    pub fn stream(&self) -> Stream {
        self.stream
    }

    fn size(&self) -> usize {
        // SAFETY: a live packet.
        unsafe { sgg_packet_size(self.raw.as_ptr()) }.max(0) as usize
    }
}

impl Drop for Packet {
    fn drop(&mut self) {
        // SAFETY: the packet this value owns, freed once.
        unsafe { sgg_packet_free(self.raw.as_ptr()) };
    }
}

/// What a decoder gave.
enum Received<T> {
    Frame(T),
    /// It needs a packet first.
    Hungry,
    /// It was drained.
    End,
}

/// Reads a file and decodes its best video and audio stream, on the calling thread: every call
/// blocks while FFmpeg reads. `Send`.
pub struct Demuxer {
    raw: NonNull<RawDemuxer>,
    /// FFmpeg holds a pointer to the flag for as long as `raw` lives.
    cancel: Arc<AtomicBool>,
    url: String,
    info: Info,
    /// The channels the sound comes out with.
    channel_mask: u64,
    /// For [`Demuxer::decode_next`]: whether the file was read to its end and each decoder was told.
    read_all: bool,
    drained: [bool; 2],
}

// SAFETY: the demuxer owns its FFmpeg contexts, which nothing else points to and which are not
// tied to the thread that made them. The flag FFmpeg polls is atomic.
unsafe impl Send for Demuxer {}

impl Demuxer {
    /// Opens `url`: a file path, or an `http(s)://` URL. `hardware` decodes video with
    /// VideoToolbox on macOS where the hardware takes the stream; elsewhere it is ignored.
    /// Setting `cancel` makes a blocking read fail with [`crate::ErrorKind::Cancelled`].
    pub fn open(url: &str, hardware: bool, cancel: Arc<AtomicBool>) -> Result<Self, Error> {
        init()?;
        let c_url = c_string(url)?;
        let mut raw = ptr::null_mut();
        // SAFETY: the string outlives the call; FFmpeg keeps a pointer to the flag inside
        // `cancel`, which the demuxer made below holds until it freed `raw`.
        let code = unsafe {
            sgg_demuxer_open(
                &mut raw,
                c_url.as_ptr(),
                c_int::from(hardware),
                interrupted,
                Arc::as_ptr(&cancel).cast_mut().cast(),
            )
        };
        let Some(raw) = NonNull::new(raw).filter(|_| code >= 0) else {
            return Err(error(code, url, true, &cancel));
        };
        let mut info = RawInfo::default();
        // SAFETY: a live demuxer and a writable struct of the shim's layout.
        unsafe { sgg_demuxer_info(raw.as_ptr(), &mut info) };
        Ok(Self {
            raw,
            cancel,
            url: url.to_owned(),
            info: Info {
                duration_nanos: (info.duration_nanos >= 0).then_some(info.duration_nanos),
                video: (info.has_video != 0)
                    .then_some((info.width.max(0) as u32, info.height.max(0) as u32)),
                audio: info.has_audio != 0,
            },
            channel_mask: STEREO,
            read_all: false,
            drained: [false; 2],
        })
    }

    pub fn info(&self) -> Info {
        self.info
    }

    /// See [`Player::set_channel_mask`].
    pub fn set_channel_mask(&mut self, mask: u64) {
        self.channel_mask = mask;
    }

    fn check(&self, code: c_int) -> Result<c_int, Error> {
        if code >= 0 {
            return Ok(code);
        }
        Err(error(code, &self.url, false, &self.cancel))
    }

    /// The next packet of the video or the audio stream; `None` at the end of the file.
    pub fn read(&mut self) -> Result<Option<Packet>, Error> {
        let mut packet = ptr::null_mut();
        // SAFETY: a live demuxer and a writable pointer.
        let code = unsafe { sgg_demuxer_read(self.raw.as_ptr(), &mut packet) };
        if code == END {
            return Ok(None);
        }
        let stream = match self.check(code)? {
            0 => Stream::Video,
            _ => Stream::Audio,
        };
        let raw = NonNull::new(packet).ok_or_else(|| crate::invalid("no packet"))?;
        Ok(Some(Packet { raw, stream }))
    }

    /// Hands a packet of `stream` to its decoder, or `None`: no more come. `Ok(false)` when the
    /// decoder has frames to give first; give the packet again after taking them.
    fn send(&mut self, stream: Stream, packet: Option<&Packet>) -> Result<bool, Error> {
        let packet = packet.map_or(ptr::null(), |packet| packet.raw.as_ptr().cast_const());
        // SAFETY: a live demuxer and a live packet or null; the decoder references the data.
        let code = unsafe { sgg_demuxer_send(self.raw.as_ptr(), stream as c_int, packet) };
        if code == AGAIN || code == END {
            return Ok(code == END);
        }
        self.check(code).map(|_| true)
    }

    fn receive_video(&mut self) -> Result<Received<VideoFrame>, Error> {
        let (mut frame, mut pts, mut duration) = (ptr::null_mut(), 0, 0);
        // SAFETY: a live demuxer and writable locals.
        let code = unsafe {
            sgg_demuxer_receive_video(self.raw.as_ptr(), &mut frame, &mut pts, &mut duration)
        };
        match code {
            AGAIN => Ok(Received::Hungry),
            END => Ok(Received::End),
            code => {
                self.check(code)?;
                let raw = NonNull::new(frame).ok_or_else(|| crate::invalid("no frame"))?;
                Ok(Received::Frame(VideoFrame {
                    raw,
                    pts_nanos: pts,
                    duration_nanos: duration.max(0),
                }))
            }
        }
    }

    fn receive_audio(&mut self) -> Result<Received<AudioFrame>, Error> {
        let (mask, channels) = (self.channel_mask, self.channel_mask.count_ones() as usize);
        let (mut samples, mut frames, mut pts) = (ptr::null(), 0, 0);
        // SAFETY: a live demuxer and writable locals.
        let code = unsafe {
            sgg_demuxer_receive_audio(self.raw.as_ptr(), mask, &mut samples, &mut frames, &mut pts)
        };
        match code {
            AGAIN => Ok(Received::Hungry),
            END => Ok(Received::End),
            code => {
                self.check(code)?;
                let samples = if samples.is_null() || frames <= 0 {
                    Vec::new()
                } else {
                    // SAFETY: the shim's buffer of `frames` frames of `channels` samples, valid
                    // until the next call on this demuxer.
                    unsafe { std::slice::from_raw_parts(samples, frames as usize * channels) }
                        .to_vec()
                };
                Ok(Received::Frame(AudioFrame {
                    pts_nanos: pts,
                    channels,
                    samples,
                }))
            }
        }
    }

    fn receive(&mut self, stream: Stream) -> Result<Received<Decoded>, Error> {
        Ok(match stream {
            Stream::Video => match self.receive_video()? {
                Received::Frame(frame) => Received::Frame(Decoded::Video(frame)),
                Received::Hungry => Received::Hungry,
                Received::End => Received::End,
            },
            Stream::Audio => match self.receive_audio()? {
                Received::Frame(frame) => Received::Frame(Decoded::Audio(frame)),
                Received::Hungry => Received::Hungry,
                Received::End => Received::End,
            },
        })
    }

    fn has(&self, stream: Stream) -> bool {
        match stream {
            Stream::Video => self.info.video.is_some(),
            Stream::Audio => self.info.audio,
        }
    }

    /// The next frame of either stream in the order of the file; `None` when both are drained.
    /// For reading a whole file; [`Player`] decodes each stream as far as it is wanted.
    pub fn decode_next(&mut self) -> Result<Option<Decoded>, Error> {
        loop {
            for stream in [Stream::Video, Stream::Audio] {
                if self.has(stream) && !self.drained[stream as usize] {
                    match self.receive(stream)? {
                        Received::Frame(frame) => return Ok(Some(frame)),
                        Received::End => self.drained[stream as usize] = true,
                        Received::Hungry => {}
                    }
                }
            }
            let drained = |stream: Stream| !self.has(stream) || self.drained[stream as usize];
            if drained(Stream::Video) && drained(Stream::Audio) {
                return Ok(None);
            }
            if self.read_all {
                // Told the decoders already and they still say hungry: nothing more comes.
                return Ok(None);
            }
            match self.read()? {
                Some(packet) => {
                    // Both decoders were emptied above, so the packet is taken.
                    self.send(packet.stream, Some(&packet))?;
                }
                None => {
                    self.read_all = true;
                    for stream in [Stream::Video, Stream::Audio] {
                        if self.has(stream) {
                            self.send(stream, None)?;
                        }
                    }
                }
            }
        }
    }

    /// Goes to `nanos`: the frames from the keyframe before it come out first.
    pub fn seek(&mut self, nanos: i64) -> Result<(), Error> {
        // SAFETY: a live demuxer.
        let code = unsafe { sgg_demuxer_seek(self.raw.as_ptr(), nanos) };
        self.check(code)?;
        self.read_all = false;
        self.drained = [false; 2];
        Ok(())
    }
}

/// Copies the video and audio of the file `input` from `start_nanos` to `end_nanos` into the file
/// `output`, without decoding: the copy starts at the video keyframe at or before `start_nanos`
/// and its timestamps start at 0. The container goes by the extension of `output`. Blocks while
/// it copies; on failure `output` may hold part of the copy.
pub fn trim(input: &str, output: &str, start_nanos: i64, end_nanos: i64) -> Result<(), Error> {
    init()?;
    if start_nanos < 0 || end_nanos <= start_nanos {
        return Err(crate::invalid(
            "the end of a trim must come after its start",
        ));
    }
    let (c_input, c_output) = (c_string(input)?, c_string(output)?);
    // SAFETY: two NUL-terminated strings that outlive the call; the shim keeps no pointer.
    let code = unsafe { sgg_trim(c_input.as_ptr(), c_output.as_ptr(), start_nanos, end_nanos) };
    if code < 0 {
        return Err(error(code, input, true, &AtomicBool::new(false)));
    }
    Ok(())
}

/// Copies all of `input` into `output` without re-encoding, in the container of `output`'s
/// extension: what a file that was cut short lacks of its index is written again (Matroska's cues
/// and duration), and an MP4 or MOV gets its index in front of the samples (faststart). Setting
/// `cancel` stops the copy with [`crate::ErrorKind::Cancelled`]. On failure `output` may hold part
/// of the copy.
pub fn remux(input: &str, output: &str, cancel: &AtomicBool) -> Result<(), Error> {
    init()?;
    let (c_input, c_output) = (c_string(input)?, c_string(output)?);
    let opaque = std::ptr::from_ref(cancel).cast_mut().cast::<c_void>();
    // SAFETY: two NUL-terminated strings and the flag `interrupted` reads, all of which outlive
    // the call; the shim keeps no pointer after it returns.
    let code = unsafe { sgg_remux(c_input.as_ptr(), c_output.as_ptr(), interrupted, opaque) };
    if code < 0 {
        return Err(error(code, input, true, cancel));
    }
    Ok(())
}

impl Drop for Demuxer {
    fn drop(&mut self) {
        // SAFETY: the demuxer this value owns, freed once; `cancel` is dropped after it.
        unsafe { sgg_demuxer_free(self.raw.as_ptr()) };
    }
}

/// How a [`Player`] plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlayerOptions {
    /// Decode video with the hardware where it can (macOS).
    pub hardware: bool,
    /// Start again at the end. The timestamps go on growing: the second time through starts
    /// where the first ended.
    pub looping: bool,
}

/// Decoded video frames kept ready. A hardware frame holds a surface of the decoder's pool, a
/// software 1080p frame 8 MB.
pub const VIDEO_AHEAD: usize = 4;
/// Decoded sound kept ready: 0.5 s, 192 kB.
pub const AUDIO_AHEAD_NANOS: i64 = SECOND / 2;
/// Compressed packets kept while the other stream is decoded: the interleaving of a file.
const PACKETS_AHEAD_BYTES: usize = 32 << 20;
/// The same for a stream that has nothing decoded to give: the clock waits for its first frame,
/// or it is late already, so it reads on past [`PACKETS_AHEAD_BYTES`] up to this. A file with
/// more of one stream than this before the next packet of the other does not play that other.
const PACKETS_STARVING_BYTES: usize = 128 << 20;
/// Sound older than this behind the picture is dropped: nobody listens to it.
const AUDIO_STALE_NANOS: i64 = SECOND;

#[derive(Default)]
struct State {
    info: Option<Info>,
    failure: Option<Error>,
    video: VecDeque<VideoFrame>,
    audio: VecDeque<AudioFrame>,
    /// The decoder has given everything (not looping).
    finished: bool,
    seek: Option<i64>,
    generation: u64,
    stop: bool,
}

impl State {
    fn audio_ahead(&self) -> i64 {
        match (self.audio.front(), self.audio.back()) {
            (Some(first), Some(last)) => last.end_nanos() - first.pts_nanos,
            _ => 0,
        }
    }
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    /// The channels the sound is asked for with; see [`Player::set_channel_mask`].
    channel_mask: AtomicU64,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Plays a file on a thread of its own: opens it, decodes each stream a little ahead of what was
/// taken ([`VIDEO_AHEAD`] frames, [`AUDIO_AHEAD_NANOS`] of sound), seeks and loops. The clock is
/// the caller's: it takes the frames whose time has come. Nothing is decoded while nothing is
/// taken.
///
/// Dropping it never waits, so it may be dropped on a render or an audio thread: the decoding
/// thread is told to end and left to it. It ends at once unless it is inside FFmpeg, where a
/// read that waits on a socket ends within about a tenth of a second and a name that is being
/// resolved only when the system's resolver is done. Everything the thread uses is its own or
/// shared by reference count; the frames that were ready are freed by the drop.
pub struct Player {
    shared: Arc<Shared>,
    cancel: Arc<AtomicBool>,
}

impl Player {
    /// Starts opening `url`. Never waits: [`Player::info`] is `None` until the file is open, and
    /// [`Player::failure`] says when it did not open or could not be read on.
    pub fn open(url: &str, options: PlayerOptions) -> Result<Self, Error> {
        let shared = Arc::new(Shared {
            state: Mutex::default(),
            changed: Condvar::new(),
            channel_mask: AtomicU64::new(STEREO),
        });
        let cancel = Arc::new(AtomicBool::new(false));
        let (url, inner, flag) = (url.to_owned(), Arc::clone(&shared), Arc::clone(&cancel));
        std::thread::Builder::new()
            .name("media-decode".into())
            .spawn(move || {
                let result = Demuxer::open(&url, options.hardware, flag)
                    .and_then(|demuxer| decode(demuxer, &inner, options.looping));
                let mut state = inner.lock();
                if let Err(error) = result
                    && !state.stop
                {
                    state.failure = Some(error);
                }
                inner.changed.notify_all();
            })
            .map_err(|error| crate::invalid(&format!("no thread to decode on: {error}")))?;
        Ok(Self { shared, cancel })
    }

    pub fn info(&self) -> Option<Info> {
        self.shared.lock().info
    }

    /// Why the file does not play (any more).
    pub fn failure(&self) -> Option<Error> {
        self.shared.lock().failure.clone()
    }

    /// Whether the first frame of each stream is there (or the stream has ended): a clock can
    /// start.
    pub fn ready(&self) -> bool {
        let state = self.shared.lock();
        let Some(info) = state.info else {
            return false;
        };
        let video = info.video.is_none() || !state.video.is_empty();
        let audio = !info.audio || !state.audio.is_empty();
        state.finished || (video && audio)
    }

    /// Whether everything was decoded and every picture taken: the file played to its end (not
    /// looping). Sound may still wait in [`Player::audio`].
    pub fn finished(&self) -> bool {
        let state = self.shared.lock();
        state.finished && state.video.is_empty()
    }

    /// The newest video frame whose time is at or before `nanos`, when there is one that was
    /// not taken yet; older ones are dropped. Sound more than a second behind `nanos` is dropped
    /// too, so that a file whose sound nobody takes keeps playing.
    pub fn video_at(&self, nanos: i64) -> Option<VideoFrame> {
        let mut state = self.shared.lock();
        let mut newest = None;
        while state
            .video
            .front()
            .is_some_and(|frame| frame.pts_nanos <= nanos)
        {
            newest = state.video.pop_front();
        }
        let stale = |frame: &AudioFrame| frame.end_nanos() < nanos - AUDIO_STALE_NANOS;
        let mut dropped = false;
        while state.audio.front().is_some_and(stale) {
            state.audio.pop_front();
            dropped = true;
        }
        if newest.is_some() || dropped {
            self.shared.changed.notify_all();
        }
        newest
    }

    /// Has the sound decoded from now on come out for these speakers, a WAVE channel mask of two to
    /// eight with front left and right; stereo until then. A file with other channels is put on them
    /// by FFmpeg's rules, but mono, which goes to front left and right as it is. What was decoded
    /// already keeps its channels: see [`AudioFrame::channels`].
    pub fn set_channel_mask(&self, mask: u64) {
        self.shared.channel_mask.store(mask, Ordering::Relaxed);
    }

    /// The next piece of sound, in order.
    pub fn audio(&self) -> Option<AudioFrame> {
        let mut state = self.shared.lock();
        let frame = state.audio.pop_front();
        if frame.is_some() {
            self.shared.changed.notify_all();
        }
        frame
    }

    /// Goes to `nanos` of the file. What was decoded is dropped at once, and the frames from
    /// `nanos` on follow: everything taken after this call is of the new position.
    pub fn seek(&self, nanos: i64) {
        let mut state = self.shared.lock();
        state.video.clear();
        state.audio.clear();
        state.finished = false;
        state.seek = Some(nanos.max(0));
        state.generation += 1;
        self.shared.changed.notify_all();
    }

    /// Counts the calls of [`Player::seek`]: a taker that keeps frames of its own drops them when
    /// this changed.
    pub fn generation(&self) -> u64 {
        self.shared.lock().generation
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.stop = true;
        // Not kept until the thread is gone: a frame may hold a surface of the decoder's pool.
        state.video.clear();
        state.audio.clear();
        drop(state);
        self.shared.changed.notify_all();
        // Ends a read that waits for the network. The thread is not joined: see the type.
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// The decoding thread, until the player is dropped or the file fails.
fn decode(mut demuxer: Demuxer, shared: &Shared, looping: bool) -> Result<(), Error> {
    let info = demuxer.info();
    let has = [info.video.is_some(), info.audio];
    shared.lock().info = Some(info);
    shared.changed.notify_all();

    let mut packets: [VecDeque<Packet>; 2] = Default::default();
    let mut packet_bytes = 0;
    // Per stream: the decoder was told that no more packets come, and it was drained.
    let (mut told, mut drained) = ([false; 2], [false; 2]);
    let mut read_all = false;
    let mut generation = shared.lock().generation;
    // Frames that end before this are of before a seek: dropped.
    let mut skip_until = i64::MIN;
    // Added to every timestamp: the length of the passes before this one, when looping.
    let mut offset = 0;
    // The end of the latest frame of this pass, file time.
    let mut pass_end = 0;

    loop {
        let wanted = {
            let mut state = shared.lock();
            loop {
                if state.stop {
                    return Ok(());
                }
                if let Some(nanos) = state.seek.take() {
                    generation = state.generation;
                    drop(state);
                    demuxer.seek(nanos)?;
                    packets = Default::default();
                    packet_bytes = 0;
                    (told, drained, read_all) = ([false; 2], [false; 2], false);
                    (skip_until, offset, pass_end) = (nanos, 0, 0);
                    state = shared.lock();
                    continue;
                }
                let all_drained = (0..2).all(|index| !has[index] || drained[index]);
                if all_drained && !state.finished {
                    // shortcut: a file shorter than a millisecond (one picture) is not looped,
                    // it would only be read again and again.
                    if looping && pass_end > SECOND / 1000 {
                        drop(state);
                        demuxer.seek(0)?;
                        packets = Default::default();
                        packet_bytes = 0;
                        (told, drained, read_all) = ([false; 2], [false; 2], false);
                        // A pass after the one a seek went into is played from its start.
                        skip_until = i64::MIN;
                        (offset, pass_end) = (offset + pass_end, 0);
                        state = shared.lock();
                        continue;
                    }
                    state.finished = true;
                    shared.changed.notify_all();
                }
                let video = has[0] && !drained[0] && state.video.len() < VIDEO_AHEAD;
                let audio = has[1] && !drained[1] && state.audio_ahead() < AUDIO_AHEAD_NANOS;
                if video || audio {
                    break [video, audio];
                }
                // A seek or a stop wakes it, and every frame taken.
                state = shared
                    .changed
                    .wait_timeout(state, Duration::from_millis(500))
                    .map(|(state, _)| state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner().0);
            }
        };

        for stream in [Stream::Video, Stream::Audio] {
            let index = stream as usize;
            if !wanted[index] {
                continue;
            }
            demuxer.set_channel_mask(shared.channel_mask.load(Ordering::Relaxed));
            match demuxer.receive(stream)? {
                Received::Frame(frame) => {
                    let (end, mut frame) = match frame {
                        Decoded::Video(frame) => (frame.end_nanos(), Decoded::Video(frame)),
                        Decoded::Audio(frame) => (frame.end_nanos(), Decoded::Audio(frame)),
                    };
                    pass_end = pass_end.max(end);
                    if end <= skip_until {
                        continue;
                    }
                    let mut state = shared.lock();
                    if state.generation != generation {
                        // A seek came while this was decoded; it is handled next time round.
                        continue;
                    }
                    match &mut frame {
                        Decoded::Video(video) => video.pts_nanos += offset,
                        Decoded::Audio(audio) => audio.pts_nanos += offset,
                    }
                    match frame {
                        Decoded::Video(video) => state.video.push_back(video),
                        Decoded::Audio(audio) => state.audio.push_back(audio),
                    }
                    shared.changed.notify_all();
                }
                Received::End => drained[index] = true,
                Received::Hungry => {
                    if let Some(packet) = packets[index].pop_front() {
                        packet_bytes -= packet.size();
                        if !demuxer.send(stream, Some(&packet))? {
                            // The decoder wants its frames taken first: the packet goes back.
                            packet_bytes += packet.size();
                            packets[index].push_front(packet);
                        }
                    } else if !read_all {
                        let state = shared.lock();
                        let starving = match stream {
                            Stream::Video => state.video.is_empty(),
                            Stream::Audio => state.audio.is_empty(),
                        };
                        let limit = match starving {
                            true => PACKETS_STARVING_BYTES,
                            false => PACKETS_AHEAD_BYTES,
                        };
                        if packet_bytes > limit {
                            // The other stream is far behind in the file: wait until it took
                            // some of its packets.
                            let _ = shared
                                .changed
                                .wait_timeout(state, Duration::from_millis(50));
                            continue;
                        }
                        drop(state);
                        match demuxer.read()? {
                            Some(packet) => {
                                packet_bytes += packet.size();
                                packets[packet.stream() as usize].push_back(packet);
                            }
                            None => read_all = true,
                        }
                    } else if !told[index] {
                        told[index] = true;
                        demuxer.send(stream, None)?;
                    } else {
                        // Told the end and still hungry: it has nothing more to give.
                        drained[index] = true;
                    }
                }
            }
        }
    }
}

/// Opaque: `sgg_demuxer` in `shim.c`.
#[repr(C)]
struct RawDemuxer {
    _opaque: [u8; 0],
}

/// Opaque: FFmpeg's `AVPacket`.
#[repr(C)]
struct RawPacket {
    _opaque: [u8; 0],
}

/// Opaque: FFmpeg's `AVFrame`.
#[repr(C)]
struct RawFrame {
    _opaque: [u8; 0],
}

/// `sgg_info` in `shim.c`.
#[repr(C)]
#[derive(Default)]
struct RawInfo {
    duration_nanos: i64,
    has_video: i32,
    has_audio: i32,
    width: i32,
    height: i32,
}

// The functions of `shim.c`, which says what each does.
unsafe extern "C" {
    fn sgg_demuxer_open(
        out: *mut *mut RawDemuxer,
        url: *const c_char,
        hardware: c_int,
        interrupt: extern "C" fn(*mut c_void) -> c_int,
        opaque: *mut c_void,
    ) -> c_int;
    fn sgg_demuxer_info(demuxer: *const RawDemuxer, info: *mut RawInfo);
    fn sgg_demuxer_read(demuxer: *mut RawDemuxer, out: *mut *mut RawPacket) -> c_int;
    fn sgg_packet_size(packet: *const RawPacket) -> c_int;
    fn sgg_packet_free(packet: *mut RawPacket);
    fn sgg_demuxer_send(demuxer: *mut RawDemuxer, kind: c_int, packet: *const RawPacket) -> c_int;
    fn sgg_demuxer_receive_video(
        demuxer: *mut RawDemuxer,
        out: *mut *mut RawFrame,
        pts_nanos: *mut i64,
        duration_nanos: *mut i64,
    ) -> c_int;
    fn sgg_demuxer_receive_audio(
        demuxer: *mut RawDemuxer,
        mask: u64,
        samples: *mut *const f32,
        frames: *mut c_int,
        pts_nanos: *mut i64,
    ) -> c_int;
    fn sgg_demuxer_seek(demuxer: *mut RawDemuxer, nanos: i64) -> c_int;
    fn sgg_demuxer_free(demuxer: *mut RawDemuxer);
    fn sgg_frame_pixel_buffer(frame: *const RawFrame) -> *mut c_void;
    fn sgg_frame_bgra(
        frame: *const RawFrame,
        data: *mut *const u8,
        stride: *mut i32,
        width: *mut i32,
        height: *mut i32,
    ) -> c_int;
    fn sgg_frame_size(frame: *const RawFrame, width: *mut i32, height: *mut i32);
    fn sgg_frame_free(frame: *mut RawFrame);
    fn sgg_trim(
        input: *const c_char,
        output: *const c_char,
        start_nanos: i64,
        end_nanos: i64,
    ) -> c_int;
    fn sgg_remux(
        input: *const c_char,
        output: *const c_char,
        interrupt: extern "C" fn(*mut c_void) -> c_int,
        opaque: *mut c_void,
    ) -> c_int;
}
