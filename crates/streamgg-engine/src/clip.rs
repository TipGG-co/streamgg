//! What the clip editor needs from a video file: a still picture at a time, to show where the
//! playhead is, and a trimmed copy, to export. Both read the file through FFmpeg (ADR 0008), off
//! the hot path: call them off the UI thread. A still is one picture in system memory, made when
//! asked for; no frame is ever streamed to the UI (CLAUDE.md, Hard rules).

use std::path::Path;

use crate::Error;

/// One picture of a file: `height` rows of `width` BGRA pixels, tightly packed, alpha
/// premultiplied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Still {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
    /// How long the file plays, when it says.
    pub duration_nanos: Option<i64>,
}

/// The picture shown at `at_nanos` (the last one when the file ends before), no wider than
/// `max_width`. A file without video is [`Error::Invalid`].
pub fn still(path: &Path, at_nanos: i64, max_width: u32) -> Result<Still, Error> {
    imp::still(path, at_nanos.max(0), max_width.max(1))
}

/// Copies `input` from `start_nanos` to `end_nanos` into `output` without re-encoding, in the
/// container of `output`'s extension. The copy starts at the keyframe at or before `start_nanos`.
/// `output` must not exist yet; on failure nothing is left there.
pub fn trim(input: &Path, output: &Path, start_nanos: i64, end_nanos: i64) -> Result<(), Error> {
    if output.exists() {
        return Err(Error::NameTaken(output.display().to_string()));
    }
    let result = imp::trim(input, output, start_nanos, end_nanos);
    if result.is_err() {
        let _ = std::fs::remove_file(output);
    }
    result
}

/// Every `step`th pixel of every `step`th row: a still is small, and a nearest pick is enough.
fn shrink(data: &[u8], stride: usize, width: u32, height: u32, max_width: u32) -> Still {
    let step = width.div_ceil(max_width).max(1) as usize;
    let (out_width, out_height) = (
        (width as usize).div_ceil(step),
        (height as usize).div_ceil(step),
    );
    let mut bgra = Vec::with_capacity(out_width * out_height * 4);
    for row in (0..height as usize).step_by(step) {
        let line = &data[row * stride..];
        for column in (0..width as usize).step_by(step) {
            bgra.extend_from_slice(&line[column * 4..column * 4 + 4]);
        }
    }
    Still {
        width: out_width as u32,
        height: out_height as u32,
        bgra,
        duration_nanos: None,
    }
}

#[cfg(media)]
mod imp {
    use std::path::Path;
    use std::sync::Arc;

    use streamgg_ffmpeg::{Decoded, Demuxer};

    use super::{Still, shrink};
    use crate::Error;

    fn text(path: &Path) -> Result<&str, Error> {
        path.to_str()
            .ok_or_else(|| Error::Invalid(format!("{} is not a UTF-8 path", path.display())))
    }

    fn media(error: streamgg_ffmpeg::Error) -> Error {
        Error::Media(error.message)
    }

    pub(super) fn still(path: &Path, at_nanos: i64, max_width: u32) -> Result<Still, Error> {
        let mut file = Demuxer::open(text(path)?, false, Arc::default()).map_err(media)?;
        let info = file.info();
        if info.video.is_none() {
            return Err(Error::Invalid(format!("{} has no video", path.display())));
        }
        if at_nanos > 0 {
            file.seek(at_nanos).map_err(media)?;
        }
        // Frames from the keyframe before come first; the one showing at `at_nanos` is the last
        // that starts at or before it.
        let mut shown = None;
        while let Some(decoded) = file.decode_next().map_err(media)? {
            if let Decoded::Video(frame) = decoded {
                let starts_later = frame.pts_nanos > at_nanos;
                if shown.is_none() || !starts_later {
                    shown = Some(frame);
                }
                if starts_later {
                    break;
                }
            }
        }
        let frame = shown.ok_or_else(|| Error::Media("no picture could be decoded".into()))?;
        let bgra = frame
            .bgra()
            .ok_or_else(|| Error::Media("the picture is not in system memory".into()))?;
        let mut still = shrink(bgra.data, bgra.stride, bgra.width, bgra.height, max_width);
        still.duration_nanos = info.duration_nanos;
        Ok(still)
    }

    pub(super) fn trim(input: &Path, output: &Path, start: i64, end: i64) -> Result<(), Error> {
        streamgg_ffmpeg::trim(text(input)?, text(output)?, start, end).map_err(media)
    }
}

#[cfg(not(media))]
mod imp {
    use std::path::Path;

    use super::Still;
    use crate::Error;

    pub(super) fn still(_: &Path, _: i64, _: u32) -> Result<Still, Error> {
        Err(Error::MediaBackendUnavailable)
    }

    pub(super) fn trim(_: &Path, _: &Path, _: i64, _: i64) -> Result<(), Error> {
        Err(Error::MediaBackendUnavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_still_is_shrunk_by_whole_steps_to_fit() {
        // 4x2, stride with 8 bytes of padding: pixel n is [n; 4].
        let (width, height, stride) = (4u32, 2u32, 24usize);
        let mut data = vec![0xEE; stride * height as usize];
        for row in 0..height as usize {
            for column in 0..width as usize {
                let n = (row * width as usize + column) as u8;
                data[row * stride + column * 4..][..4].copy_from_slice(&[n; 4]);
            }
        }
        let same = shrink(&data, stride, width, height, 4);
        assert_eq!((same.width, same.height), (4, 2));
        assert_eq!(same.bgra.len(), 4 * 2 * 4);
        let half = shrink(&data, stride, width, height, 2);
        assert_eq!((half.width, half.height), (2, 1));
        assert_eq!(half.bgra, [[0u8; 4], [2; 4]].concat());
        let odd = shrink(&data, stride, width, height, 3);
        assert_eq!((odd.width, odd.height), (2, 1));
    }

    #[test]
    fn a_trim_never_overwrites_a_file_and_leaves_nothing_when_it_fails() {
        let dir = std::env::temp_dir().join(format!("streamgg-clip-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let taken = dir.join("taken.mkv");
        std::fs::write(&taken, b"keep").unwrap();
        let missing = dir.join("missing.mkv");
        assert!(matches!(
            trim(&missing, &taken, 0, 1_000_000_000),
            Err(Error::NameTaken(_))
        ));
        assert_eq!(std::fs::read(&taken).unwrap(), b"keep");
        let out = dir.join("out.mkv");
        assert!(trim(&missing, &out, 0, 1_000_000_000).is_err());
        assert!(!out.exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}
