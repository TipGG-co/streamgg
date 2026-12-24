//! Making a recording's file whole after it was written: an MP4 or MOV that was written in
//! fragments becomes a regular one with its index in front, and a file that a crash cut short
//! gets the index it lacks (Matroska's cues and duration). Both copy the file through FFmpeg
//! without re-encoding (ADR 0008), off the hot path: call them off the UI thread.
//!
//! The recording is never at risk: the copy is written to a hidden file next to it and takes
//! its place only once it is complete (a rename on the same volume). When anything fails, or the
//! app quits in the middle, the file stays as it was and the copy is removed.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use crate::Error;

/// Gives the recording at `path` the index it lacks, after a crash cut it short: a Matroska file
/// becomes seekable with a duration, a fragmented MP4 or MOV a regular one. On failure `path` is
/// as it was.
pub fn repair(path: &Path) -> Result<(), Error> {
    rewrite(path, &AtomicBool::new(false))
}

/// The hidden copy of `path` that [`rewrite`] writes, with the same extension so the muxer is the
/// same.
fn copy_of(path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!(".{name}.rewrite.{}", extension(path)))
}

fn extension(path: &Path) -> String {
    path.extension()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// Copies `path` whole into a hidden file next to it and puts the copy in its place. Setting
/// `cancel` stops the copy; the file then stays as it was.
pub(crate) fn rewrite(path: &Path, cancel: &AtomicBool) -> Result<(), Error> {
    if !path.is_file() {
        return Err(Error::NotFound(path.display().to_string()));
    }
    let copy = copy_of(path);
    let _ = std::fs::remove_file(&copy);
    let result = imp::remux(path, &copy, cancel).and_then(|()| {
        std::fs::rename(&copy, path).map_err(|source| Error::Io {
            path: path.to_owned(),
            source,
        })
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&copy);
    }
    result
}

#[cfg(media)]
mod imp {
    use std::path::Path;
    use std::sync::atomic::AtomicBool;

    use crate::Error;

    pub(super) fn remux(input: &Path, output: &Path, cancel: &AtomicBool) -> Result<(), Error> {
        let text = |path: &Path| {
            path.to_str()
                .map(str::to_owned)
                .ok_or_else(|| Error::Invalid(format!("{} is not a UTF-8 path", path.display())))
        };
        streamgg_ffmpeg::remux(&text(input)?, &text(output)?, cancel)
            .map_err(|error| Error::Media(error.message))
    }
}

#[cfg(not(media))]
mod imp {
    use std::path::Path;
    use std::sync::atomic::AtomicBool;

    use crate::Error;

    pub(super) fn remux(_: &Path, _: &Path, _: &AtomicBool) -> Result<(), Error> {
        Err(Error::MediaBackendUnavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_copy_is_hidden_next_to_the_file_with_its_extension() {
        let copy = copy_of(Path::new("/videos/Recording 1.mp4"));
        assert_eq!(copy, Path::new("/videos/.Recording 1.mp4.rewrite.mp4"));
    }

    #[test]
    fn a_file_that_cannot_be_read_is_kept_as_it_was_and_no_copy_is_left() {
        let dir = std::env::temp_dir().join(format!("streamgg-rewrite-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("broken.mkv");
        std::fs::write(&path, b"not a video").unwrap();
        assert!(repair(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"not a video");
        assert!(!copy_of(&path).exists());
        assert!(matches!(
            repair(&dir.join("gone.mkv")),
            Err(Error::NotFound(_))
        ));
        let _ = std::fs::remove_dir_all(dir);
    }
}
