//! FFmpeg for what is off the hot path (ADR 0008): muxing, network protocols and playing media
//! files. The engine captures, composes and encodes with the operating system's APIs; this crate
//! packages the encoded video (H.264, HEVC or AV1) and AAC packets into a file or sends them to a server, and decodes
//! the files of media sources ([`Player`], in `play`).
//!
//! FFmpeg is an LGPL build, linked dynamically (`scripts/fetch-ffmpeg.sh`). No FFmpeg struct is
//! declared here: `shim.c` is compiled against the real headers and this side sees opaque
//! pointers.
//!
//! # Using a [`Muxer`] on a network thread
//!
//! - Every call blocks: [`Muxer::open`] until the server accepted the stream, [`Muxer::write`]
//!   while the connection does not take the data, [`Muxer::finish`] and a drop until the
//!   connection is closed. Keep the muxer on a thread of its own, never on the render thread.
//! - Give the `rw_timeout` option (microseconds) for every network target. Without it FFmpeg
//!   gives up a TCP connect after five seconds an address, but a connection that is made and
//!   then goes silent blocks for ever. With it, a connect, a read or a write that takes longer
//!   fails: while opening as [`ErrorKind::TimedOut`], later as [`ErrorKind::ConnectionLost`].
//! - Packets go out as they are written: FFmpeg flushes after each packet to a network target.
//! - Setting the `cancel` flag makes a call that waits on a socket (a connect, a handshake, a
//!   read, a write) return [`ErrorKind::Cancelled`] within about a tenth of a second, which is
//!   how often FFmpeg looks at the flag, and every later call fail the same way, for a file too.
//!   A muxer that was cancelled writes no trailer.
//! - **The flag does not reach a name that is being resolved.** FFmpeg looks a host up with the
//!   system's blocking `getaddrinfo` and checks the flag only afterwards: [`Muxer::open`] (and
//!   [`Demuxer::open`]) then returns when the resolver answers or gives up, which without a
//!   working network can take the resolver's own timeout, tens of seconds. So a stop must not
//!   wait for (join) a thread that is opening a network target: set the flag and let the thread
//!   end by itself.
//! - After any error the muxer is finished: drop it.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

mod play;

pub use play::{
    AUDIO_AHEAD_NANOS, AudioFrame, Bgra, Decoded, Demuxer, Info, Packet, Player, PlayerOptions,
    VIDEO_AHEAD, VideoFrame, remux, trim,
};

/// What an [`Error`] means for the person using the app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// No answer in time while connecting or setting the stream up.
    TimedOut,
    /// Nothing at the server's address took the connection: a wrong port, a server that is down,
    /// or a firewall.
    ConnectionRefused,
    /// The server's name does not resolve: a typo in it, or no working DNS.
    HostNotFound,
    /// No route to the server: the network is down or the address cannot be reached.
    Unreachable,
    /// The secure (TLS) connection was not set up: the handshake or the certificate failed.
    Tls,
    /// The server reset the connection (ECONNRESET) while the stream was set up.
    Reset,
    /// The server was reached and did not take the stream: it answered with an error or closed
    /// the connection while the stream was set up. Usually a wrong stream key or path.
    Refused,
    /// A stream that was running timed out or lost its connection.
    ConnectionLost,
    /// The disk is full.
    NoSpace,
    /// The file cannot be made: the folder is missing or may not be written to.
    BadPath,
    /// The cancel flag was set.
    Cancelled,
    Other,
}

/// A failed FFmpeg call. `message` is FFmpeg's text for `code`, followed by what FFmpeg logged
/// as errors during the call, without what could be a stream key (see `redact`): the path, the
/// query and the password of every URL in it, and those of the target wherever they stand.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct Error {
    pub kind: ErrorKind,
    /// FFmpeg's error code (`AVERROR`), or 0 when FFmpeg was not reached.
    pub code: i32,
    pub message: String,
}

/// What a video stream is encoded as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264 = 0,
    /// In MP4 and MOV under the sample entry `hvc1`, which Apple's players want; over RTMP as
    /// enhanced RTMP, like AV1.
    Hevc = 1,
    Av1 = 2,
}

/// The video stream.
#[derive(Debug, Clone, Copy)]
pub struct Video<'a> {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    /// Frames per second as a fraction: `(60, 1)`, `(60000, 1001)`.
    pub frame_rate: (u32, u32),
    /// The codec's configuration record with the parameter sets: the content of an `avcC`, `hvcC`
    /// or `av1C` box.
    pub config: &'a [u8],
}

/// The audio stream: AAC-LC.
#[derive(Debug, Clone, Copy)]
pub struct Audio<'a> {
    pub sample_rate: u32,
    pub channels: u32,
    /// The `AudioSpecificConfig`.
    pub config: &'a [u8],
}

/// Which stream a packet belongs to. For a [`Muxer`], `Audio` is its first audio stream; see
/// [`Muxer::write_audio`] for the others.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Video = 0,
    Audio = 1,
}

/// The most audio streams a muxer takes (`SGG_STREAMS` in `shim.c`).
pub const MAX_AUDIO_STREAMS: usize = 6;

/// Writes encoded packets to a file or sends them to a server. See the crate documentation for
/// how it blocks.
pub struct Muxer {
    raw: NonNull<RawMuxer>,
    /// FFmpeg holds a pointer to the flag for as long as `raw` lives.
    cancel: Arc<AtomicBool>,
    target: String,
}

// SAFETY: the muxer owns its FFmpeg context, which nothing else points to and which is not
// tied to the thread that made it. The shim's only thread-local state, the log of the last
// call, is filled and read within one call. The flag FFmpeg polls is atomic.
unsafe impl Send for Muxer {}

impl Muxer {
    /// Opens `target`, a file path or a URL (`rtmp://`, `rtmps://`), and writes the header. For
    /// a URL this connects and waits until the server accepted the stream.
    ///
    /// `format` is the short name of FFmpeg's muxer (`"flv"`, `"mp4"`, `"mov"`, `"matroska"`,
    /// `"mpegts"`); `None` goes by the file extension. RTMP needs `Some("flv")`.
    ///
    /// `options` go to the protocol and the muxer, for example `("rw_timeout", "5000000")`,
    /// `("movflags", "frag_keyframe+empty_moov+default_base_moof")` or `("flush_packets", "1")`.
    /// An option neither knows is an error.
    ///
    /// `audio` are the audio streams, at most [`MAX_AUDIO_STREAMS`], in the order of their index
    /// in [`Muxer::write_audio`]. FFmpeg orders the packets of all streams by time and holds the
    /// others back for up to ten seconds while it waits for one.
    pub fn open(
        target: &str,
        format: Option<&str>,
        video: &Video<'_>,
        audio: &[Audio<'_>],
        options: &[(&str, &str)],
        cancel: Arc<AtomicBool>,
    ) -> Result<Self, Error> {
        init()?;
        let c_target = c_string(target)?;
        let c_format = format.map(c_string).transpose()?;
        let c_options = options
            .iter()
            .flat_map(|(key, value)| [key, value])
            .map(|text| c_string(text))
            .collect::<Result<Vec<_>, _>>()?;
        let mut option_pointers: Vec<*const c_char> =
            c_options.iter().map(|text| text.as_ptr()).collect();
        option_pointers.push(ptr::null());

        let raw_video = RawVideo {
            codec: video.codec as i32,
            width: int(video.width)?,
            height: int(video.height)?,
            fps_num: int(video.frame_rate.0)?,
            fps_den: int(video.frame_rate.1)?,
            config: video.config.as_ptr(),
            config_size: size(video.config)?,
        };
        if audio.len() > MAX_AUDIO_STREAMS {
            return Err(invalid("more audio streams than a muxer takes"));
        }
        let raw_audio = audio
            .iter()
            .map(|audio| {
                Ok(RawAudio {
                    sample_rate: int(audio.sample_rate)?,
                    channels: int(audio.channels)?,
                    config: audio.config.as_ptr(),
                    config_size: size(audio.config)?,
                })
            })
            .collect::<Result<Vec<_>, Error>>()?;

        let mut raw = ptr::null_mut();
        // SAFETY: every pointer is to a value that outlives the call, the strings are
        // NUL-terminated and the option list ends with a null pointer; the shim copies what it
        // keeps. The one pointer FFmpeg keeps is to the flag inside `cancel`, which the muxer
        // made below holds until after it freed `raw`; on failure nothing is left to hold it.
        let code = unsafe {
            sgg_muxer_open(
                &mut raw,
                c_target.as_ptr(),
                c_format
                    .as_ref()
                    .map_or(ptr::null(), |format| format.as_ptr()),
                &raw_video,
                raw_audio.as_ptr(),
                raw_audio.len() as i32,
                option_pointers.as_ptr(),
                interrupted,
                Arc::as_ptr(&cancel).cast_mut().cast(),
            )
        };
        match NonNull::new(raw) {
            Some(raw) if code >= 0 => Ok(Self {
                raw,
                cancel,
                target: target.to_owned(),
            }),
            _ => Err(error(code, target, true, &cancel)),
        }
    }

    /// Writes one packet: for [`Stream::Video`] one H.264 or HEVC access unit whose NAL units
    /// each follow a 4-byte length, or the OBUs of one AV1 temporal unit without its delimiter
    /// (as the engine's encoders give them); for [`Stream::Audio`] one raw AAC frame without an
    /// ADTS header (`keyframe` is ignored) of the first audio stream.
    ///
    /// Timestamps are nanoseconds on one clock for all streams. The decoding time must grow
    /// from packet to packet within a stream. FFmpeg puts the streams in order
    /// (`av_interleaved_write_frame`), so they may arrive a little apart.
    pub fn write(
        &mut self,
        stream: Stream,
        pts_nanos: i64,
        dts_nanos: i64,
        keyframe: bool,
        data: &[u8],
    ) -> Result<(), Error> {
        self.write_to(stream as c_int, pts_nanos, dts_nanos, keyframe, data)
    }

    /// Writes one raw AAC frame of the audio stream `index` (0 is the first) that [`Muxer::open`]
    /// was given, like [`Muxer::write`]. An index it was not given is an error.
    pub fn write_audio(&mut self, index: usize, pts_nanos: i64, data: &[u8]) -> Result<(), Error> {
        // The shim refuses an index it has no stream for.
        let stream = c_int::try_from(index).map_or(c_int::MAX, |index| index.saturating_add(1));
        self.write_to(stream, pts_nanos, pts_nanos, true, data)
    }

    fn write_to(
        &mut self,
        stream: c_int,
        pts_nanos: i64,
        dts_nanos: i64,
        keyframe: bool,
        data: &[u8],
    ) -> Result<(), Error> {
        let size = size(data)?;
        // SAFETY: `raw` is the live muxer this value owns, and `data` is readable for `size`
        // bytes; the shim copies it before it returns.
        let code = unsafe {
            sgg_muxer_write(
                self.raw.as_ptr(),
                stream,
                pts_nanos,
                dts_nanos,
                c_int::from(keyframe),
                data.as_ptr(),
                size,
            )
        };
        self.check(code)
    }

    /// Writes what FFmpeg still holds and the trailer, and closes the file or the connection.
    /// Dropping a muxer instead closes it without a trailer: a fragmented MP4, a Matroska or an
    /// FLV file stays readable up to there, a plain MP4 or MOV does not.
    pub fn finish(self) -> Result<(), Error> {
        // SAFETY: `raw` is the live muxer this value owns. Dropping `self` frees it.
        let code = unsafe { sgg_muxer_finish(self.raw.as_ptr()) };
        self.check(code)
    }

    fn check(&self, code: c_int) -> Result<(), Error> {
        if code >= 0 {
            return Ok(());
        }
        Err(error(code, &self.target, false, &self.cancel))
    }
}

impl Drop for Muxer {
    fn drop(&mut self) {
        // SAFETY: `raw` is the live muxer this value owns, and it is not used again. `cancel`,
        // which FFmpeg may read while it closes the connection, is dropped after this.
        unsafe { sgg_muxer_free(self.raw.as_ptr()) };
    }
}

/// The version of the FFmpeg that is loaded, for logs: `9.1`.
pub fn version() -> Result<String, Error> {
    init()?;
    // SAFETY: FFmpeg returns a static NUL-terminated string.
    Ok(unsafe { text(sgg_version()) })
}

/// The licence of the FFmpeg that is loaded. StreamGG may only ship one that starts with
/// `LGPL`.
pub fn license() -> Result<String, Error> {
    init()?;
    // SAFETY: FFmpeg returns a static NUL-terminated string.
    Ok(unsafe { text(sgg_license()) })
}

/// The configure line the loaded FFmpeg was built with. The LGPL asks for it to be published
/// with the app.
pub fn configuration() -> Result<String, Error> {
    init()?;
    // SAFETY: FFmpeg returns a static NUL-terminated string.
    Ok(unsafe { text(sgg_configuration()) })
}

/// Opaque: `sgg_muxer` in `shim.c`.
#[repr(C)]
struct RawMuxer {
    _opaque: [u8; 0],
}

/// `sgg_video` in `shim.c`.
#[repr(C)]
struct RawVideo {
    codec: i32,
    width: i32,
    height: i32,
    fps_num: i32,
    fps_den: i32,
    config: *const u8,
    config_size: i32,
}

/// `sgg_audio` in `shim.c`.
#[repr(C)]
struct RawAudio {
    sample_rate: i32,
    channels: i32,
    config: *const u8,
    config_size: i32,
}

// The functions of `shim.c`, which says what each does.
unsafe extern "C" {
    fn sgg_init(sink: extern "C" fn(c_int, *const c_char, c_int));
    fn sgg_version() -> *const c_char;
    fn sgg_license() -> *const c_char;
    fn sgg_configuration() -> *const c_char;
    fn sgg_last_log() -> *const c_char;
    fn sgg_last_log_full() -> c_int;
    fn sgg_strerror(code: c_int, text: *mut c_char, size: usize);
    fn sgg_classify(code: c_int, network: c_int, opening: c_int) -> c_int;
    fn sgg_muxer_open(
        out: *mut *mut RawMuxer,
        target: *const c_char,
        format: *const c_char,
        video: *const RawVideo,
        audio: *const RawAudio,
        audio_count: i32,
        options: *const *const c_char,
        interrupt: extern "C" fn(*mut c_void) -> c_int,
        opaque: *mut c_void,
    ) -> c_int;
    fn sgg_muxer_write(
        muxer: *mut RawMuxer,
        stream: c_int,
        pts_nanos: i64,
        dts_nanos: i64,
        keyframe: c_int,
        data: *const u8,
        size: i32,
    ) -> c_int;
    fn sgg_muxer_finish(muxer: *mut RawMuxer) -> c_int;
    fn sgg_muxer_free(muxer: *mut RawMuxer);
}

/// FFmpeg's interrupt callback: whether the muxer's cancel flag is set.
extern "C" fn interrupted(cancel: *mut c_void) -> c_int {
    // SAFETY: FFmpeg passes the pointer `Muxer::open` gave it, to the flag the muxer keeps
    // alive for as long as FFmpeg can call this.
    c_int::from(unsafe { &*cancel.cast::<AtomicBool>() }.load(Ordering::Relaxed))
}

/// Makes FFmpeg usable, once: loads it where the system does not on its own, and takes over its
/// log so that nothing FFmpeg prints can carry a stream key.
fn init() -> Result<(), Error> {
    static LOADED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let loaded = *LOADED.get_or_init(|| {
        if !find_libraries() {
            return false;
        }
        // SAFETY: FFmpeg is loaded, and its log callback may be set at any time.
        unsafe { sgg_init(log_line) };
        true
    });
    if loaded {
        return Ok(());
    }
    Err(Error {
        kind: ErrorKind::Other,
        code: 0,
        message: "the FFmpeg libraries were not found".into(),
    })
}

/// FFmpeg's warnings and errors, one line each, for the app's log. Without a target to compare
/// with, every URL loses its path and query, and every word that looks like a key is masked.
extern "C" fn log_line(level: c_int, line: *const c_char, cut: c_int) {
    // SAFETY: the shim passes a NUL-terminated line that lives for the length of this call.
    let line = unsafe { std::ffi::CStr::from_ptr(line) }.to_string_lossy();
    let line = if cut != 0 {
        whole_words(&line)
    } else {
        line.trim_end()
    };
    if line.is_empty() {
        return;
    }
    let line = mask_keys(&redact_urls(line));
    // FFmpeg's levels: 8 fatal, 16 error, 24 warning.
    if level <= 16 {
        log::error!(target: "ffmpeg", "{line}");
    } else {
        log::warn!(target: "ffmpeg", "{line}");
    }
}

/// `text` with every word that could be a stream key masked: 16 characters or more of letters,
/// digits, `-` and `_`, with both a letter and a digit (`abcd-1234-efgh-5678`, `live_1_abc…`).
fn mask_keys(text: &str) -> String {
    let key = |word: &str| {
        word.len() >= 16
            && word
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            && word.chars().any(|c| c.is_ascii_digit())
            && word.chars().any(|c| c.is_ascii_alphabetic())
    };
    let mut out = String::with_capacity(text.len());
    let mut word = String::new();
    for c in text.chars().chain(std::iter::once(' ')) {
        if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
            word.push(c);
            continue;
        }
        out.push_str(if key(&word) { HIDDEN } else { &word });
        word.clear();
        out.push(c);
    }
    out.pop();
    out
}

/// macOS loads the libraries with the program, through its rpath.
#[cfg(not(windows))]
fn find_libraries() -> bool {
    true
}

/// Loads FFmpeg's DLLs, which every program delay-loads (`build.rs`): Windows has no rpath and
/// they are not on `PATH`. A development build takes them from the folder it was built against,
/// a packaged app from next to the program. Once they are in the process, the delay-loaded
/// imports resolve to them by name.
#[cfg(windows)]
fn find_libraries() -> bool {
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
    }
    // Look for the DLLs a DLL needs in its own folder: avformat brings avcodec and avutil.
    const LOAD_WITH_ALTERED_SEARCH_PATH: u32 = 0x8;

    let load = |path: &Path, flags| {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: the path is NUL-terminated and outlives the call. Loading FFmpeg's DLLs runs
        // no code of theirs that depends on the state of this program.
        !unsafe { LoadLibraryExW(wide.as_ptr(), ptr::null_mut(), flags) }.is_null()
    };
    // Every DLL, not only avformat and what it brings: the media source's swresample and
    // swscale are delay-loaded by name too.
    let built_against = Path::new(env!("STREAMGG_FFMPEG_AVFORMAT"));
    // Development builds only: a release build carries the CI runner's path, and any user who can
    // create that folder on this machine would get their DLLs loaded first.
    let folder = built_against
        .parent()
        .filter(|_| cfg!(debug_assertions) && built_against.is_file());
    env!("STREAMGG_FFMPEG_DLLS").split(';').all(|dll| {
        folder.is_some_and(|folder| load(&folder.join(dll), LOAD_WITH_ALTERED_SEARCH_PATH))
            || load(Path::new(dll), 0)
    })
}

/// The error for FFmpeg's `code`, returned by the call that just ended on this thread.
fn error(code: c_int, target: &str, opening: bool, cancel: &AtomicBool) -> Error {
    let network = target
        .split_once("://")
        .is_some_and(|(scheme, _)| scheme != "file");
    let mut reason = [0; 128];
    // SAFETY: the buffer is writable for the length given, and FFmpeg NUL-terminates what it
    // writes there. The log is a NUL-terminated buffer of this thread that nothing changes
    // before the next shim call.
    let (reason, cut, log) = unsafe {
        sgg_strerror(code, reason.as_mut_ptr(), reason.len());
        (
            text(reason.as_ptr()),
            // Asked first: reading the log takes a newline off its end.
            sgg_last_log_full() != 0,
            text(sgg_last_log()),
        )
    };
    let log = if cut { whole_words(&log) } else { &log };
    // Whatever failed after the flag was set failed because of it.
    let kind = if cancel.load(Ordering::Relaxed) {
        ErrorKind::Cancelled
    } else {
        classify(code, network, opening)
    };
    let message = if log.is_empty() {
        reason
    } else {
        format!("{reason}: {}", redact(log, target))
    };
    Error {
        kind,
        code,
        message,
    }
}

/// What FFmpeg's `code` means, from the call that just ended on this thread (its log tells a
/// name that does not resolve and a failed TLS handshake apart).
fn classify(code: c_int, network: bool, opening: bool) -> ErrorKind {
    // SAFETY: plain values; the shim reads only this thread's log buffer.
    let class = unsafe { sgg_classify(code, c_int::from(network), c_int::from(opening)) };
    // The values of the enum in `shim.c`.
    match class {
        1 => ErrorKind::TimedOut,
        2 => ErrorKind::Refused,
        3 => ErrorKind::ConnectionLost,
        4 => ErrorKind::NoSpace,
        5 => ErrorKind::BadPath,
        6 => ErrorKind::Cancelled,
        7 => ErrorKind::ConnectionRefused,
        8 => ErrorKind::HostNotFound,
        9 => ErrorKind::Unreachable,
        10 => ErrorKind::Reset,
        11 => ErrorKind::Tls,
        _ => ErrorKind::Other,
    }
}

/// A log that was cut off without its last word: half a stream key is not recognised as one.
fn whole_words(log: &str) -> &str {
    let words = log.trim_end_matches(|last: char| !last.is_whitespace());
    words.trim_end()
}

const HIDDEN: &str = "***";

/// `text` without what could be a stream key. In every URL in it, whichever server it names (a
/// redirect, FFmpeg's own `tcp://` under the target): the password of `user:password@` and
/// everything after the host, the path and the query. And what could be the key of the URL
/// `target` wherever else it stands, as a server may repeat only the key: its path, each part of
/// the path and the query, its user name and password. Parts shorter than four characters are
/// left when they stand alone.
fn redact(text: &str, target: &str) -> String {
    let Some((_, rest)) = target.split_once("://") else {
        // A file path is no secret.
        return text.to_owned();
    };
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let credentials = authority.rsplit_once('@').map_or("", |(before, _)| before);
    let mut secrets: Vec<&str> = [credentials, path]
        .into_iter()
        .chain(credentials.split(':'))
        .chain(path.split(['/', '?', '&', '=']))
        .filter(|secret| secret.len() >= 4)
        .collect();
    // The longest first, so that a part does not break up the whole it is in.
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    secrets.iter().fold(redact_urls(text), |text, secret| {
        text.replace(secret, HIDDEN)
    })
}

/// `text` with every URL in it cut down to `scheme://user:***@host:port/***`. A `file://` URL
/// is kept: it is what a message about a file is about.
fn redact_urls(text: &str) -> String {
    let mut redacted = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, after)) = rest.split_once("://") {
        let scheme = before.rsplit(|c: char| !c.is_ascii_alphanumeric()).next();
        let scheme = scheme.unwrap_or_default();
        let ends = |c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>');
        let (url, tail) = after.split_at(after.find(ends).unwrap_or(after.len()));
        redacted.push_str(before);
        redacted.push_str("://");
        if scheme.is_empty() || scheme.eq_ignore_ascii_case("file") {
            redacted.push_str(url);
        } else {
            let (authority, secret) = url.split_at(url.find(['/', '?']).unwrap_or(url.len()));
            match authority.rsplit_once('@') {
                Some((credentials, host)) => {
                    let (user, password) = credentials.split_once(':').unzip();
                    redacted.push_str(user.unwrap_or(credentials));
                    redacted.push_str(password.map_or("", |_: &str| ":***"));
                    redacted.push('@');
                    redacted.push_str(host);
                }
                None => redacted.push_str(authority),
            }
            // The `/` or `?` stays; a URL that ends there has nothing to hide.
            let (kept, hidden) = secret.split_at(secret.len().min(1));
            redacted.push_str(kept);
            redacted.push_str(if hidden.is_empty() { "" } else { HIDDEN });
        }
        rest = tail;
    }
    redacted.push_str(rest);
    redacted
}

fn invalid(what: &str) -> Error {
    Error {
        kind: ErrorKind::Other,
        code: 0,
        message: what.into(),
    }
}

fn c_string(text: &str) -> Result<CString, Error> {
    CString::new(text).map_err(|_| invalid("a NUL character in a target, format or option"))
}

fn int(value: u32) -> Result<i32, Error> {
    i32::try_from(value).map_err(|_| invalid("a stream parameter is out of range"))
}

fn size(data: &[u8]) -> Result<i32, Error> {
    i32::try_from(data.len()).map_err(|_| invalid("more than 2 GB in one packet"))
}

/// Copies a C string.
///
/// # Safety
/// `pointer` is to a NUL-terminated string.
unsafe fn text(pointer: *const c_char) -> String {
    // SAFETY: the caller's.
    unsafe { CStr::from_ptr(pointer) }
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::{ErrorKind, classify, mask_keys, redact, redact_urls, whole_words};

    /// The errno values FFmpeg returns on this platform, negated by `AVERROR`, and what each
    /// means while a stream is set up.
    #[cfg(target_os = "macos")]
    const NETWORK: &[(i32, ErrorKind)] = &[
        (60, ErrorKind::TimedOut),
        (61, ErrorKind::ConnectionRefused),
        (65, ErrorKind::Unreachable),
        (51, ErrorKind::Unreachable),
        (50, ErrorKind::Unreachable),
        (49, ErrorKind::Unreachable),
        (54, ErrorKind::Reset),
        (53, ErrorKind::Refused),
        (5, ErrorKind::Refused),
        (32, ErrorKind::Refused),
    ];
    /// The C runtime's values and the Winsock ones FFmpeg passes through as they are.
    #[cfg(windows)]
    const NETWORK: &[(i32, ErrorKind)] = &[
        (138, ErrorKind::TimedOut),
        (10060, ErrorKind::TimedOut),
        (107, ErrorKind::ConnectionRefused),
        (10061, ErrorKind::ConnectionRefused),
        (110, ErrorKind::Unreachable),
        (10065, ErrorKind::Unreachable),
        (118, ErrorKind::Unreachable),
        (10051, ErrorKind::Unreachable),
        (116, ErrorKind::Unreachable),
        (10050, ErrorKind::Unreachable),
        (101, ErrorKind::Unreachable),
        (10049, ErrorKind::Unreachable),
        (108, ErrorKind::Reset),
        (10054, ErrorKind::Reset),
        (106, ErrorKind::Refused),
        (10053, ErrorKind::Refused),
        (5, ErrorKind::Refused),
        (32, ErrorKind::Refused),
        (10057, ErrorKind::Refused),
    ];

    #[cfg(any(target_os = "macos", windows))]
    #[test]
    fn a_failed_connection_says_why() {
        for &(errno, kind) in NETWORK {
            assert_eq!(classify(-errno, true, true), kind, "errno {errno}");
            assert_eq!(
                classify(-errno, true, false),
                ErrorKind::ConnectionLost,
                "errno {errno}"
            );
            // A file is not a connection.
            assert_eq!(
                classify(-errno, false, true),
                ErrorKind::Other,
                "errno {errno}"
            );
        }
    }

    #[test]
    fn a_logged_ffmpeg_line_keeps_no_key() {
        let line = "[rtmp @ 0x600002f0c000] Server error: stream abcd-1234-efgh-5678-ijkl unknown \
                    on rtmp://a.rtmp.youtube.com/live2/abcd-1234-efgh-5678-ijkl";
        let masked = mask_keys(&redact_urls(line));
        assert!(!masked.contains("abcd-1234"), "{masked:?}");
        assert!(masked.contains("[rtmp @ 0x600002f0c000] Server error: stream *** unknown"));
        assert!(masked.contains("a.rtmp.youtube.com/***"), "{masked:?}");
        assert_eq!(
            mask_keys("Non-monotonic DTS; previous: 12, current: 9"),
            "Non-monotonic DTS; previous: 12, current: 9"
        );
    }

    #[test]
    fn a_message_never_keeps_the_stream_key() {
        let target = "rtmps://user:secret@live.example.com:443/app/sk_live_1234?token=abcdef";
        let log = "Cannot open rtmps://user:secret@live.example.com:443/app/sk_live_1234?token=abcdef; \
                   Server error: stream sk_live_1234 not found (abcdef)";
        let redacted = redact(log, target);
        for secret in ["sk_live_1234", "abcdef", "secret", "token"] {
            assert!(!redacted.contains(secret), "{secret} is in {redacted:?}");
        }
        assert!(redacted.contains("live.example.com:443"), "{redacted:?}");
        assert!(redacted.contains("Server error"), "{redacted:?}");
        // A file path is kept: it is what the message is about.
        assert_eq!(redact("no /tmp/a.mp4", "/tmp/a.mp4"), "no /tmp/a.mp4");
    }

    #[test]
    fn a_password_and_the_path_of_any_url_are_hidden() {
        let target = "rtmp://user:hunter2secret@live.example.com/app/sk_live_1234";
        // The password alone, a URL of another server with a key of its own, and FFmpeg's own
        // connection under the target.
        let log = "Auth failed for user (hunter2secret); redirected to \
                   rtmps://bob:pw@edge7.example.net:443/live2/sk_other_9?sig=zz9 and \
                   'http://example.org/hook?k=v'; tcp://10.0.0.1:1935?timeout=5 failed";
        let redacted = redact(log, target);
        for secret in [
            "hunter2secret",
            "pw@",
            "live2",
            "sk_other_9",
            "zz9",
            "hook",
            "k=v",
        ] {
            assert!(!redacted.contains(secret), "{secret} is in {redacted:?}");
        }
        for kept in [
            "rtmps://bob:***@edge7.example.net:443/***",
            "'http://example.org/***'",
            "tcp://10.0.0.1:1935?*** failed",
        ] {
            assert!(redacted.contains(kept), "{kept} is not in {redacted:?}");
        }
        assert_eq!(
            redact("no rtmp://live.example.com:1935", target),
            "no rtmp://live.example.com:1935"
        );
        assert_eq!(
            redact("in file:///tmp/a.mp4", target),
            "in file:///tmp/a.mp4"
        );
    }

    #[test]
    fn a_log_that_was_cut_off_loses_its_last_word() {
        let target = "rtmp://user:hunter2secret@live.example.com/app/sk_live_1234";
        // Cut in the key a server repeated, and in the password of a URL before its `@`: neither
        // half is something `redact` knows.
        for (cut, half) in [
            ("Server error: stream sk_live_1", "sk_live_1"),
            ("Cannot open rtmp://user:hunter2s", "hunter2s"),
        ] {
            assert!(redact(cut, target).contains(half), "{half} is known");
            let whole = redact(whole_words(cut), target);
            assert!(!whole.contains(half), "{whole:?}");
            assert!(
                whole.ends_with("stream") || whole.ends_with("open"),
                "{whole:?}"
            );
        }
        assert_eq!(whole_words("oneword"), "");
    }
}
