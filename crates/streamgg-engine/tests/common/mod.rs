//! What the media integration tests share. Each of them is its own program (`harness = false`):
//! a media backend starts once per process and on the main thread.
#![allow(dead_code)]

use std::fs;
use std::path::PathBuf;
#[cfg(unix)]
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use streamgg_engine::Engine;

/// The folder for this run's scene collection and recording. Removed when the test ends, also
/// when an assertion fails.
pub struct TempDir(pub PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Pumps the engine, as the shell's timer does, until `done` or until `timeout` has passed.
/// Returns whether `done` became true.
pub fn pump_until(engine: &mut Engine, timeout: Duration, done: impl Fn(&Engine) -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        engine.pump_media();
        if done(engine) {
            return true;
        }
        if Instant::now() > deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Pumps the engine for `time`, so that the backend's reports keep arriving while a test waits.
pub fn pump_for(engine: &mut Engine, time: Duration) {
    pump_until(engine, time, |_| false);
}

/// The little of a Matroska (EBML) file this test needs.
#[derive(Default)]
pub struct Matroska {
    pub doc_type: String,
    /// Nanoseconds per duration unit.
    timestamp_scale: u64,
    duration: f64,
    pub video_tracks: usize,
    pub audio_tracks: usize,
    /// The channels of each audio track.
    pub channels: Vec<u64>,
    /// Frames stored as simple blocks, over all tracks.
    pub blocks: usize,
    /// Whether the first simple block is marked as a keyframe.
    pub starts_with_keyframe: bool,
}

impl Matroska {
    const EBML: u64 = 0x1A45_DFA3;
    const DOC_TYPE: u64 = 0x4282;
    const SEGMENT: u64 = 0x1853_8067;
    const INFO: u64 = 0x1549_A966;
    const TIMESTAMP_SCALE: u64 = 0x2A_D7B1;
    const DURATION: u64 = 0x4489;
    const TRACKS: u64 = 0x1654_AE6B;
    const TRACK_ENTRY: u64 = 0xAE;
    const TRACK_TYPE: u64 = 0x83;
    const AUDIO: u64 = 0xE1;
    const CHANNELS: u64 = 0x9F;
    const CLUSTER: u64 = 0x1F43_B675;
    const SIMPLE_BLOCK: u64 = 0xA3;

    /// Reads the header, the duration and the track types. `None` when `bytes` is not EBML or
    /// has neither a duration nor a track.
    pub fn read(bytes: &[u8]) -> Option<Self> {
        let mut file = Self {
            timestamp_scale: 1_000_000,
            ..Self::default()
        };
        if vint(bytes, false)?.0 != Self::EBML {
            return None;
        }
        file.walk(bytes)?;
        (file.duration > 0.0 && file.video_tracks + file.audio_tracks > 0).then_some(file)
    }

    pub fn seconds(&self) -> f64 {
        self.duration * self.timestamp_scale as f64 / 1e9
    }

    /// Walks the elements in `bytes`, into the ones that hold what `read` wants and past the rest.
    fn walk(&mut self, mut bytes: &[u8]) -> Option<()> {
        while !bytes.is_empty() {
            let (id, rest) = vint(bytes, false)?;
            let (size, rest) = vint(rest, true)?;
            // A size that is unknown (all bits set) or runs past the end means "to the end".
            let size = usize::try_from(size).map_or(rest.len(), |size| size.min(rest.len()));
            let (body, rest) = rest.split_at(size);
            match id {
                Self::EBML
                | Self::SEGMENT
                | Self::INFO
                | Self::TRACKS
                | Self::TRACK_ENTRY
                | Self::AUDIO
                | Self::CLUSTER => {
                    self.walk(body)?;
                }
                Self::SIMPLE_BLOCK => {
                    // Track number (one byte for the first 127 tracks), timestamp, flags.
                    if self.blocks == 0 {
                        self.starts_with_keyframe =
                            body.get(3).is_some_and(|flags| flags & 0x80 != 0);
                    }
                    self.blocks += 1;
                }
                Self::CHANNELS => self.channels.push(unsigned(body)),
                Self::DOC_TYPE => self.doc_type = String::from_utf8_lossy(body).into_owned(),
                Self::TIMESTAMP_SCALE => self.timestamp_scale = unsigned(body),
                Self::DURATION => {
                    self.duration = match *body {
                        [a, b, c, d] => f32::from_be_bytes([a, b, c, d]).into(),
                        [a, b, c, d, e, f, g, h] => f64::from_be_bytes([a, b, c, d, e, f, g, h]),
                        _ => return None,
                    }
                }
                Self::TRACK_TYPE => match unsigned(body) {
                    1 => self.video_tracks += 1,
                    2 => self.audio_tracks += 1,
                    _ => {}
                },
                _ => {}
            }
            bytes = rest;
        }
        Some(())
    }
}

/// Reads an EBML variable-length number and returns it with the bytes after it. An element id
/// keeps its length marker; a size (`strip_marker`) does not.
fn vint(bytes: &[u8], strip_marker: bool) -> Option<(u64, &[u8])> {
    let first = *bytes.first()?;
    let length = first.leading_zeros() as usize + 1;
    if length > 8 || bytes.len() < length {
        return None;
    }
    // An 8-byte size has no value bits in its first byte, so shift in a wider type.
    let first = if strip_marker {
        first & (0xFF_u16 >> length) as u8
    } else {
        first
    };
    let value = bytes[1..length]
        .iter()
        .fold(u64::from(first), |value, byte| {
            value << 8 | u64::from(*byte)
        });
    Some((value, &bytes[length..]))
}

/// A big-endian unsigned integer of up to eight bytes.
fn unsigned(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .take(8)
        .fold(0, |value, byte| value << 8 | u64::from(*byte))
}

/// The CPU time this process has used so far, in seconds, and its resident memory in megabytes.
/// `None` where this is not measured yet.
pub fn process_usage() -> Option<(f64, u64)> {
    #[cfg(unix)]
    {
        let pid = std::process::id().to_string();
        let ps = Command::new("ps")
            .args(["-o", "rss=,cputime=", "-p", &pid])
            .output()
            .ok()?;
        let text = String::from_utf8(ps.stdout).ok()?;
        let mut fields = text.split_whitespace();
        let megabytes = fields.next()?.parse::<u64>().ok()? / 1024;
        // `[[dd-]hh:]mm:ss[.cc]`
        let clock = fields.next()?.replace('-', ":");
        let seconds = clock.split(':').try_fold(0.0, |total, part| {
            Some(total * 60.0 + part.parse::<f64>().ok()?)
        })?;
        Some((seconds, megabytes))
    }
    #[cfg(windows)]
    {
        #[repr(C)]
        #[derive(Default)]
        struct FileTime {
            low: u32,
            high: u32,
        }
        /// `PROCESS_MEMORY_COUNTERS`.
        #[repr(C)]
        #[derive(Default)]
        struct MemoryCounters {
            size: u32,
            page_faults: u32,
            peak_working_set: usize,
            working_set: usize,
            quota_peak_paged_pool: usize,
            quota_paged_pool: usize,
            quota_peak_non_paged_pool: usize,
            quota_non_paged_pool: usize,
            pagefile: usize,
            peak_pagefile: usize,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcess() -> isize;
            fn GetProcessTimes(
                process: isize,
                creation: *mut FileTime,
                exit: *mut FileTime,
                kernel: *mut FileTime,
                user: *mut FileTime,
            ) -> i32;
            fn K32GetProcessMemoryInfo(
                process: isize,
                counters: *mut MemoryCounters,
                size: u32,
            ) -> i32;
        }
        let mut times: [FileTime; 4] = Default::default();
        let [creation, exit, kernel, user] = &mut times;
        let mut memory = MemoryCounters {
            size: size_of::<MemoryCounters>() as u32,
            ..Default::default()
        };
        // SAFETY: the pseudo handle of this process is always valid, and each out pointer is a
        // local of the layout and size the call writes.
        let measured = unsafe {
            let process = GetCurrentProcess();
            GetProcessTimes(process, creation, exit, kernel, user) != 0
                && K32GetProcessMemoryInfo(process, &mut memory, memory.size) != 0
        };
        // Kernel and user time, in units of 100 ns.
        let ticks = |time: &FileTime| u64::from(time.high) << 32 | u64::from(time.low);
        let seconds = (ticks(&times[2]) + ticks(&times[3])) as f64 / 1e7;
        measured.then_some((seconds, memory.working_set as u64 >> 20))
    }
    #[cfg(not(any(unix, windows)))]
    None
}
