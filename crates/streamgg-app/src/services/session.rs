//! Notices a session that did not end with a clean exit: a crash, a forced quit, a power cut.
//!
//! A marker file in the app data folder is written when the app starts and removed when it
//! exits. One that is there at the start was left by a session that never got to remove it.
//! That is logged, and the UI is told once, with where the log is. Nothing is sent anywhere.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use gpui::{App, Global};

use crate::platform::paths;

/// The marker's name in the app data folder. Its modification time is when its session began.
const MARKER: &str = "session-running";

/// What the UI says after a session that ended unexpectedly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UncleanExit {
    /// The folder the log files are in.
    pub log_dir: PathBuf,
    /// The file name of the newest recording that session wrote, if it wrote one.
    pub recording: Option<String>,
}

/// When the session that ended unexpectedly began, until the UI has asked.
struct PreviousSession(Option<SystemTime>);

impl Global for PreviousSession {}

/// Starts this session's marker in `dir`. Returns when the session before began, if its marker
/// is still there.
fn begin(dir: &Path) -> Option<SystemTime> {
    let marker = dir.join(MARKER);
    let left = std::fs::metadata(&marker)
        .ok()
        .map(|left| left.modified().unwrap_or(SystemTime::UNIX_EPOCH));
    if let Err(error) = std::fs::create_dir_all(dir).and_then(|()| std::fs::write(&marker, b"")) {
        log::warn!("an unexpected end of this session will not be noticed: {error}");
    }
    left
}

/// Marks this session as running. Called once, when the app starts.
pub fn start(cx: &mut App) {
    let left = paths::app_data_dir().and_then(|dir| begin(&dir));
    if left.is_some() {
        log::warn!("the previous session ended unexpectedly: it did not exit cleanly");
    }
    cx.set_global(PreviousSession(left));
}

/// Marks this session as running again, after [`end`] was called for an exit that did not come.
pub fn resume() {
    if let Some(dir) = paths::app_data_dir() {
        begin(&dir);
    }
}

/// The session ends cleanly: the next launch has nothing to report.
pub fn end() {
    if let Some(dir) = paths::app_data_dir() {
        let _ = std::fs::remove_file(dir.join(MARKER));
    }
}

/// The newest video file in `folder` written at or after `since`.
fn recording_since(folder: &Path, since: SystemTime, video_extensions: &[&str]) -> Option<String> {
    std::fs::read_dir(folder)
        .ok()?
        .flatten()
        // A hidden file is the copy of a recording that was being rewritten.
        .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
        .filter(|entry| {
            let path = entry.path();
            let extension = path.extension().and_then(|extension| extension.to_str());
            extension.is_some_and(|extension| {
                video_extensions.contains(&extension.to_ascii_lowercase().as_str())
            })
        })
        .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.file_name())))
        .filter(|(written, _)| *written >= since)
        .max()
        .map(|(_, name)| name.to_string_lossy().into_owned())
}

/// What to tell the user about the session before, the first time this is called after it ended
/// unexpectedly; `None` every other time. `recordings` is the recording folder of the output
/// settings and `video_extensions` the library's list (lower case), both from their owners.
pub fn take_unclean_exit(
    recordings: Option<&Path>,
    video_extensions: &[&str],
    cx: &mut App,
) -> Option<UncleanExit> {
    let began = cx.try_global::<PreviousSession>()?.0?;
    cx.set_global(PreviousSession(None));
    Some(UncleanExit {
        log_dir: super::logging::log_dir().unwrap_or_default(),
        recording: recordings.and_then(|folder| recording_since(folder, began, video_extensions)),
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    const VIDEO: &[&str] = &["mkv", "mp4"];

    fn folder(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("streamgg-session-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_marker_left_behind_is_a_session_that_ended_unexpectedly() {
        let dir = folder("marker");
        // The first launch ever: nothing was left, and the data folder is made.
        assert_eq!(begin(&dir), None);
        // That session never ended: the next launch finds its marker, and leaves its own.
        assert!(begin(&dir).is_some());
        assert!(begin(&dir).is_some());
        // A clean exit takes the marker away.
        std::fs::remove_file(dir.join(MARKER)).unwrap();
        assert_eq!(begin(&dir), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_a_recording_written_since_the_session_began_is_named() {
        let dir = folder("recordings");
        std::fs::create_dir_all(&dir).unwrap();
        let began = SystemTime::now();
        let write = |name: &str, at: SystemTime| {
            let file = std::fs::File::create(dir.join(name)).unwrap();
            file.set_modified(at).unwrap();
        };
        assert_eq!(recording_since(&dir, began, VIDEO), None);
        write("before.mkv", began - Duration::from_secs(60));
        write("notes.txt", began + Duration::from_secs(60));
        assert_eq!(recording_since(&dir, began, VIDEO), None);
        write("first.mp4", began + Duration::from_secs(10));
        write(".first.mp4.rewrite.mp4", began + Duration::from_secs(30));
        write("second.MKV", began + Duration::from_secs(20));
        assert_eq!(
            recording_since(&dir, began, VIDEO),
            Some("second.MKV".into())
        );
        // A recordings folder that is not there has no recording.
        assert_eq!(recording_since(&dir.join("gone"), began, VIDEO), None);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
