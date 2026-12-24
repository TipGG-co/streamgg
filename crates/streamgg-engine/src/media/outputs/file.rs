//! Writes an output's frames into a file: a recording, or a clip of the replay buffer.
//!
//! Matroska goes through the engine's own writer (`mkv.rs`), MP4 and MOV through FFmpeg's muxer
//! (ADR 0008), fragmented so that a file the app did not finish is readable up to its last
//! fragment. Once a recording's file is complete it is made a regular one, off this thread
//! (`crate::recording`), because some editors handle fragmented files badly. What the file's video track is (H.264, HEVC as `hvc1`, AV1) is what the encoder's
//! header says, not what the settings asked for: the two differ when the machine has no encoder
//! of the codec. Disk time is spent on the writer's thread, never on the render or audio thread.

use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use streamgg_ffmpeg::{ErrorKind, Muxer, Stream};

use super::super::{VideoSettings, mkv};
use super::order::Frame;
use super::queue::Queue;
use super::{Headers, ffmpeg_audio, ffmpeg_video};
use crate::{Container, OutputFailure, RecordingSplit, VideoCodec};

/// Written in pieces as the file grows: a moov without samples, then a fragment from each
/// keyframe, each with its own base offset (what players expect of a fragmented file). The moov
/// waits for the first fragment, so that its edit lists can say where each track starts: the
/// audio a little after the video, and its AAC priming.
const FRAGMENTED: &str = "frag_keyframe+empty_moov+delay_moov+default_base_moof";

/// Why a file could not be written, and what to log.
type Failed = (OutputFailure, String);

pub(crate) fn io_failure(error: &io::Error) -> OutputFailure {
    match error.kind() {
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => OutputFailure::NoSpace,
        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied => OutputFailure::BadPath,
        _ => OutputFailure::Failed,
    }
}

/// What an FFmpeg error means for an output.
pub(crate) fn ffmpeg_failure(kind: ErrorKind) -> OutputFailure {
    match kind {
        ErrorKind::TimedOut => OutputFailure::TimedOut,
        ErrorKind::ConnectionRefused => OutputFailure::ConnectionRefused,
        ErrorKind::HostNotFound => OutputFailure::HostNotFound,
        ErrorKind::Unreachable => OutputFailure::Unreachable,
        ErrorKind::Tls => OutputFailure::TlsFailed,
        ErrorKind::Reset => OutputFailure::ConnectionReset,
        ErrorKind::Refused => OutputFailure::InvalidStream,
        ErrorKind::ConnectionLost => OutputFailure::Disconnected,
        ErrorKind::NoSpace => OutputFailure::NoSpace,
        ErrorKind::BadPath => OutputFailure::BadPath,
        ErrorKind::Cancelled | ErrorKind::Other => OutputFailure::Failed,
    }
}

fn from_io(error: io::Error) -> Failed {
    (io_failure(&error), error.to_string())
}

fn from_ffmpeg(error: streamgg_ffmpeg::Error) -> Failed {
    (ffmpeg_failure(error.kind), error.message)
}

enum Target {
    Matroska(mkv::Writer<BufWriter<File>>),
    Ffmpeg(Muxer),
}

impl Target {
    fn open(
        path: &Path,
        container: Container,
        video: &VideoSettings,
        headers: &Headers,
    ) -> Result<Self, Failed> {
        let Some((codec, config)) = &headers.video else {
            let message = "the video encoder sent no configuration record";
            return Err((OutputFailure::Encoder, message.into()));
        };
        let format = match container {
            Container::Mkv => {
                let file = File::create(path).map_err(from_io)?;
                let track = mkv::VideoTrack {
                    width: video.size.width,
                    height: video.size.height,
                    fps: video.fps,
                    codec: *codec,
                    config: config.to_vec(),
                };
                let audio: Vec<_> = headers
                    .audio
                    .iter()
                    .map(|(_, config, delay)| mkv::AudioTrack {
                        config: config.to_vec(),
                        delay_nanos: super::sound::nanos(i64::from(*delay)) as u64,
                    })
                    .collect();
                let file = BufWriter::with_capacity(1 << 20, file);
                let writer = mkv::Writer::new(file, &track, &audio).map_err(from_io)?;
                return Ok(Self::Matroska(writer));
            }
            Container::Mp4 => "mp4",
            // shortcut: FFmpeg's muxer writes no AV1 into a QuickTime file ("only supported in
            // MP4 and AVIF"), so the file under the name .mov is an MP4, with a line in the
            // log. Players go by the content. Keep MOV out of the Output settings while AV1 is
            // chosen, or add a notice, once machines with an AV1 encoder are common.
            Container::Mov if *codec == VideoCodec::Av1 => {
                log::warn!(
                    "{} is written as an MP4: AV1 does not go in a QuickTime file",
                    path.display()
                );
                "mp4"
            }
            Container::Mov => "mov",
        };
        let Some(target) = path.to_str() else {
            return Err((OutputFailure::BadPath, "the path is not UTF-8".into()));
        };
        let audio: Vec<_> = headers.audio.iter().map(ffmpeg_audio).collect();
        let options = [("movflags", FRAGMENTED)];
        let never = Arc::new(AtomicBool::new(false));
        let video = ffmpeg_video(video, (*codec, config));
        Muxer::open(target, Some(format), &video, &audio, &options, never)
            .map(Self::Ffmpeg)
            .map_err(from_ffmpeg)
    }

    /// Writes a frame; one of an audio track without a record in `headers` is left out.
    fn write(&mut self, frame: &Frame, headers: &Headers) -> Result<(), Failed> {
        let (pts, keyframe, data) = (frame.pts, frame.keyframe, &frame.data);
        let audio = match frame.video {
            true => None,
            false => match headers.audio_index(frame.track) {
                Some(index) => Some(index),
                None => return Ok(()),
            },
        };
        match (self, audio) {
            (Self::Matroska(writer), None) => writer.video(pts, keyframe, data).map_err(from_io),
            (Self::Matroska(writer), Some(index)) => {
                writer.audio(index, pts, data).map_err(from_io)
            }
            (Self::Ffmpeg(muxer), None) => muxer
                .write(Stream::Video, pts, pts, keyframe, data)
                .map_err(from_ffmpeg),
            (Self::Ffmpeg(muxer), Some(index)) => {
                muxer.write_audio(index, pts, data).map_err(from_ffmpeg)
            }
        }
    }

    fn finish(self) -> Result<(), Failed> {
        match self {
            Self::Matroska(writer) => writer.finish().map(drop).map_err(from_io),
            Self::Ffmpeg(muxer) => muxer.finish().map_err(from_ffmpeg),
        }
    }
}

/// Whether a part of a recording that holds `nanos` of time and `bytes` of frames is to end at
/// the next keyframe.
fn part_is_full(split: RecordingSplit, nanos: i64, bytes: u64) -> bool {
    match split {
        RecordingSplit::Time(time) => nanos >= time.as_nanos().try_into().unwrap_or(i64::MAX),
        RecordingSplit::Size(size) => bytes >= size,
    }
}

/// A new, empty file for part `part` of the recording that began at `first`: its name with the
/// part's number, and another number when that name is taken.
fn part_file(first: &Path, part: u32) -> Result<PathBuf, Failed> {
    let stem = first.file_stem().unwrap_or_default().to_string_lossy();
    let extension = first.extension().unwrap_or_default().to_string_lossy();
    for number in 1.. {
        let name = match number {
            1 => format!("{stem} part {part}.{extension}"),
            number => format!("{stem} part {part} ({number}).{extension}"),
        };
        let path = first.with_file_name(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => return Ok(path),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(from_io(error)),
        }
    }
    unreachable!("some number is free")
}

/// Writes what `queue` hands out into a new `container` file at `path` until the encoders are
/// done, and returns why it stopped early. With `split`, a part that is full ends at the next
/// video keyframe and the next part, a new file, starts with it, its time counted from there:
/// every frame is in one part, and the parts follow each other without a gap. `finished` is
/// told each file that is complete, the last one only when nothing failed. Ending a part takes
/// this thread a moment; the encoders never wait for it, their queue does.
///
/// A file without a single frame is no file: it is removed and reported as a failure, so an
/// encoder that never produced anything cannot look like a success. When writing fails the
/// queue is abandoned and takes nothing more; when the queue gave up because the disk did not
/// keep up, the file is closed with what it has.
pub(crate) fn write(
    path: &Path,
    container: Container,
    video: &VideoSettings,
    queue: &Queue,
    split: Option<RecordingSplit>,
    finished: &dyn Fn(PathBuf),
) -> Option<OutputFailure> {
    let never = AtomicBool::new(false);
    let mut frames = 0u64;
    let mut current = path.to_owned();
    let written = (|| {
        let Some(first) = queue.pop(&never) else {
            return Ok(());
        };
        let headers = queue.headers();
        let mut target = Target::open(path, container, video, &headers)?;
        let (mut part, mut start, mut bytes) = (1, 0, 0u64);
        let rest = std::iter::from_fn(|| queue.pop(&never));
        for mut frame in std::iter::once(first).chain(rest) {
            let full = |split| part_is_full(split, frame.pts - start, bytes);
            if frame.video && frame.keyframe && split.is_some_and(full) {
                target.finish()?;
                finished(current.clone());
                part += 1;
                current = part_file(path, part)?;
                target = Target::open(&current, container, video, &headers)?;
                (start, bytes) = (frame.pts, 0);
            }
            frame.pts -= start;
            target.write(&frame, &headers)?;
            frames += u64::from(frame.video);
            bytes += frame.data.len() as u64;
        }
        let ended = target.finish();
        if queue.overflowed() {
            let message = "the disk did not keep up with the recording";
            return Err((OutputFailure::DiskTooSlow, message.into()));
        }
        ended
    })();
    let mut failed = None;
    if let Err((reason, message)) = written {
        log::error!("{} was not written: {message}", current.display());
        queue.abandon();
        failed = Some(reason);
    }
    if frames == 0 {
        log::warn!("{} has no frames and is removed", path.display());
        let _ = std::fs::remove_file(path);
        failed.get_or_insert(OutputFailure::Failed);
    }
    if failed.is_none() {
        finished(current);
    }
    failed
}
