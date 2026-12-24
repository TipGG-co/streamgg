//! Text read from a file, for the text sources of both systems: a tool (a now-playing script, a
//! counter, a stream timer) writes the file and the source shows what it says.
//!
//! The file is looked at about once a second on a thread of its own, and only its modified time
//! and length unless they changed: the render thread never touches the file, and the picture is
//! made again only when the text changes.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::Value;

use crate::Settings;

/// The most of a file that is read. A text source shows a few lines; a log of megabytes would
/// only make a picture larger than a texture.
pub(crate) const CAP: usize = 64 * 1024;

/// How often the file is looked at.
const EVERY: Duration = Duration::from_secs(1);

/// The file a text source reads its text from: the one `file` names when `on` is set, an empty
/// path when it names none (which shows nothing). `None` when the text is the settings' own.
pub(crate) fn path(settings: &Settings, on: &str, file: &str) -> Option<PathBuf> {
    if settings.get(on).and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let file = settings
        .get(file)
        .and_then(Value::as_str)
        .unwrap_or_default();
    Some(PathBuf::from(file))
}

/// The text of `bytes`: UTF-8, or UTF-16 after its byte order mark, as Windows tools write it. A
/// character cut off at the end (by [`CAP`], or by a write not yet done) is left out. `None` for
/// bytes that are not text in these encodings.
fn decode(bytes: &[u8]) -> Option<String> {
    let utf16 = |rest: &[u8], unit: fn([u8; 2]) -> u16| {
        let units = rest.as_chunks::<2>().0.iter().map(|pair| unit(*pair));
        let mut chars = char::decode_utf16(units).peekable();
        let mut text = String::with_capacity(rest.len() / 2);
        while let Some(char) = chars.next() {
            match char {
                Ok(char) => text.push(char),
                // The first half of a pair whose second half is not there yet.
                Err(_) if chars.peek().is_none() => break,
                Err(_) => return None,
            }
        }
        Some(text)
    };
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return utf16(rest, u16::from_le_bytes);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return utf16(rest, u16::from_be_bytes);
    }
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    match std::str::from_utf8(bytes) {
        Ok(text) => Some(text.to_owned()),
        Err(cut) if cut.error_len().is_none() => {
            let whole = &bytes[..cut.valid_up_to()];
            std::str::from_utf8(whole).ok().map(str::to_owned)
        }
        Err(_) => None,
    }
}

/// Up to [`CAP`] bytes of the file, as text.
fn read(path: &Path) -> Option<String> {
    let mut bytes = Vec::new();
    let file = File::open(path).ok()?;
    file.take(CAP as u64).read_to_end(&mut bytes).ok()?;
    decode(&bytes)
}

/// A file a text source shows, and what of it was shown last.
pub(crate) struct TextFile {
    path: PathBuf,
    /// The modified time and the length of the file when it was read last.
    seen: Option<(Option<SystemTime>, u64)>,
    shown: Option<String>,
    /// Whether it was logged that the file is not there, or not text.
    said: bool,
}

impl TextFile {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self {
            path,
            seen: None,
            shown: None,
            said: false,
        }
    }

    /// The text to show, when it is not what was shown last: at once on the first call, `""` for
    /// a file that is not there. A file that cannot be read or is not text keeps the last text
    /// it had (it may be half written) and is read again on the next call.
    pub(crate) fn changed(&mut self) -> Option<String> {
        let Ok(metadata) = std::fs::metadata(&self.path) else {
            self.seen = None;
            let gone = self.show(String::new());
            if gone.is_some() && !self.said {
                self.said = true;
                log::warn!("the text file {} is not there", self.path.display());
            }
            return gone;
        };
        let stamp = (metadata.modified().ok(), metadata.len());
        if self.seen == Some(stamp) {
            return None;
        }
        let Some(text) = read(&self.path) else {
            if !self.said {
                self.said = true;
                log::warn!("the text file {} is not UTF-8 text", self.path.display());
            }
            return None;
        };
        self.seen = Some(stamp);
        self.said = false;
        self.show(text)
    }

    fn show(&mut self, text: String) -> Option<String> {
        (self.shown.as_ref() != Some(&text)).then(|| {
            self.shown = Some(text.clone());
            text
        })
    }
}

/// Looks at the file at `path` about once a second on a thread of its own, from now on, and
/// calls `tick` with its text when that changed (the first time at once) and with `None` when it
/// did not. The thread ends when `tick` answers `false`: the source it draws for is gone.
pub(crate) fn watch(
    path: PathBuf,
    mut tick: impl FnMut(Option<String>) -> bool + Send + 'static,
) -> std::io::Result<()> {
    let mut file = TextFile::new(path);
    let watch = move || {
        while tick(file.changed()) {
            std::thread::sleep(EVERY);
        }
    };
    std::thread::Builder::new()
        .name("text-file".into())
        .spawn(watch)
        .map(drop)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use serde_json::json;

    use super::*;

    /// A file of its own for each test, in the temporary folder.
    fn scratch(name: &str) -> PathBuf {
        let name = format!("streamgg-text-file-{}-{name}.txt", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = std::fs::remove_file(&path);
        path
    }

    /// Writes `bytes` so that the file's modified time and length say it changed, as a second
    /// write within the resolution of the file system's clock would not.
    fn write(path: &Path, bytes: &[u8]) {
        std::fs::write(path, bytes).unwrap();
        let later = SystemTime::now() + Duration::from_secs(5);
        let file = File::options().write(true).open(path).unwrap();
        file.set_modified(later).unwrap();
    }

    #[test]
    fn the_file_is_named_by_one_setting_and_switched_on_by_another() {
        let on = json!({ "read_from_file": true, "file": "/tmp/now playing.txt" });
        let on = on.as_object().unwrap();
        let named = path(on, "read_from_file", "file");
        assert_eq!(named, Some(PathBuf::from("/tmp/now playing.txt")));
        // The macOS source's keys are others.
        assert_eq!(path(on, "from_file", "text_file"), None);
        let off = json!({ "read_from_file": false, "file": "/tmp/a.txt" });
        assert_eq!(
            path(off.as_object().unwrap(), "read_from_file", "file"),
            None
        );
        let unnamed = json!({ "from_file": true });
        let unnamed = path(unnamed.as_object().unwrap(), "from_file", "text_file");
        assert_eq!(
            unnamed,
            Some(PathBuf::new()),
            "on, but no file: nothing to show"
        );
    }

    #[test]
    fn text_is_utf8_or_utf16_after_its_mark() {
        assert_eq!(decode("Now: Café".as_bytes()).as_deref(), Some("Now: Café"));
        assert_eq!(decode(b"\xEF\xBB\xBFmarked").as_deref(), Some("marked"));
        let little: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain("Hé😀".encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        assert_eq!(decode(&little).as_deref(), Some("Hé😀"));
        let big: Vec<u8> = [0xFE, 0xFF]
            .into_iter()
            .chain("Hé".encode_utf16().flat_map(u16::to_be_bytes))
            .collect();
        assert_eq!(decode(&big).as_deref(), Some("Hé"));
        // A character cut off at the end is left out; one broken in the middle is not text.
        assert_eq!(decode(b"caf\xC3").as_deref(), Some("caf"));
        assert_eq!(decode(&little[..little.len() - 2]).as_deref(), Some("Hé"));
        assert_eq!(decode(b"caf\xE9 au lait"), None, "Latin-1 is not UTF-8");
    }

    #[test]
    fn a_changed_file_is_read_again_and_an_unchanged_one_is_not() {
        let file = scratch("changes");
        write(&file, b"first");
        let mut text = TextFile::new(file.clone());
        assert_eq!(text.changed().as_deref(), Some("first"), "at once");
        assert_eq!(text.changed(), None, "nothing changed");
        std::fs::write(&file, b"second").unwrap();
        assert_eq!(text.changed().as_deref(), Some("second"));
        // Rewritten with the same text: nothing new to draw.
        write(&file, b"second");
        assert_eq!(text.changed(), None);
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn a_file_is_read_up_to_the_cap() {
        let file = scratch("cap");
        let long = format!("a{}", "é".repeat(CAP));
        write(&file, long.as_bytes());
        let read = TextFile::new(file.clone()).changed().unwrap();
        std::fs::remove_file(&file).unwrap();
        // Two bytes a character after the first: the cap cuts the last one in half, and that
        // half is left out.
        assert_eq!(read.len(), CAP - 1);
        assert!(read.starts_with("aé") && read.ends_with('é'));
    }

    #[test]
    fn bad_text_keeps_the_last_good_text_until_the_file_is_text_again() {
        let file = scratch("bad");
        write(&file, b"good");
        let mut text = TextFile::new(file.clone());
        assert_eq!(text.changed().as_deref(), Some("good"));
        std::fs::write(&file, b"bad \xE9 text").unwrap();
        assert_eq!(text.changed(), None, "the last good text stays");
        assert_eq!(text.changed(), None, "and the file is read again");
        std::fs::write(&file, b"good again").unwrap();
        assert_eq!(text.changed().as_deref(), Some("good again"));
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn a_missing_file_shows_nothing_until_it_is_there() {
        let file = scratch("missing");
        let mut text = TextFile::new(file.clone());
        assert_eq!(text.changed().as_deref(), Some(""), "nothing, at once");
        assert_eq!(text.changed(), None);
        write(&file, b"here");
        assert_eq!(text.changed().as_deref(), Some("here"));
        std::fs::remove_file(&file).unwrap();
        assert_eq!(text.changed().as_deref(), Some(""), "gone again");
        let mut unnamed = TextFile::new(PathBuf::new());
        assert_eq!(unnamed.changed().as_deref(), Some(""));
    }

    #[test]
    fn the_watch_reports_changes_and_ends_when_told() {
        let file = scratch("watch");
        write(&file, b"one");
        let (texts, changes) = mpsc::channel();
        watch(file.clone(), move |text| match text {
            Some(text) => texts.send(text).is_ok(),
            None => true,
        })
        .unwrap();
        let next = || changes.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(next(), "one");
        std::fs::write(&file, b"two").unwrap();
        assert_eq!(next(), "two", "picked up within a second or so");
        drop(changes);
        std::fs::write(&file, b"three").unwrap();
        std::fs::remove_file(&file).unwrap();
    }
}
