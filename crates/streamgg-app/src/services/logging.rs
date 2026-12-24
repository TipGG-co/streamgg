//! The log file: where it lives, what masks secrets on the way in, panics, and the "Export logs"
//! archive. Logs stay on this computer unless the user exports them; nothing is uploaded.
//!
//! macOS: `~/Library/Logs/co.streamgg.desktop/`. Windows: `%LOCALAPPDATA%\co.streamgg.desktop\logs\`.
//! The same folder, file names and rotation as earlier releases, so the history continues.

use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

/// Base name of the log file: `streamgg.log`, rotated to `streamgg_<date>.log`.
const LOG_NAME: &str = "streamgg";
/// 5 MB a file, the current one and four rotated: at most 25 MB on disk.
const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;
const KEEP_ROTATED: usize = 4;
/// How many crash reports the export takes, the newest first.
const CRASH_REPORTS: usize = 10;

const HIDDEN: &str = "***";

/// The folder of the log files.
pub fn log_dir() -> Option<PathBuf> {
    let identifier = crate::platform::paths::IDENTIFIER;
    if cfg!(target_os = "macos") {
        dirs::home_dir().map(|home| home.join("Library/Logs").join(identifier))
    } else {
        dirs::data_local_dir().map(|dir| dir.join(identifier).join("logs"))
    }
}

/// Installs the logger: Info and above to the log file (and to stderr in a development build),
/// every message masked by [`redact`] first. Call it first thing; without a log folder only stderr
/// gets the messages.
pub fn init() {
    let file = log_dir().and_then(|dir| match Rotating::open(dir) {
        Ok(file) => Some(file),
        Err(error) => {
            eprintln!("streamgg: no log file: {error}");
            None
        }
    });
    let logger = Logger {
        file: file.map(Mutex::new),
        stderr: cfg!(debug_assertions),
    };
    if log::set_boxed_logger(Box::new(logger)).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
}

struct Logger {
    file: Option<Mutex<Rotating>>,
    stderr: bool,
}

impl log::Log for Logger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let line = format!(
            "{} {:<5} [{}] {}\n",
            jiff::ZonedDateTime::now().strftime("%Y-%m-%d %H:%M:%S%.6f %:z"),
            record.level(),
            record.target(),
            redact(&record.args().to_string())
        );
        if self.stderr {
            eprint!("{line}");
        }
        if let Some(file) = &self.file {
            // A full disk or a lost file must not take the app down; the line is lost.
            let _ = file
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .write(line.as_bytes());
        }
    }

    fn flush(&self) {
        if let Some(file) = &self.file {
            let _ = file
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .file
                .flush();
        }
    }
}

/// `streamgg.log`, renamed to `streamgg_<local date and time>.log` when the next line would take it
/// past [`MAX_FILE_BYTES`], keeping the [`KEEP_ROTATED`] newest rotated files.
struct Rotating {
    dir: PathBuf,
    file: File,
    size: u64,
}

impl Rotating {
    fn open(dir: PathBuf) -> std::io::Result<Self> {
        std::fs::create_dir_all(&dir)?;
        let file = File::options()
            .append(true)
            .create(true)
            .open(dir.join(format!("{LOG_NAME}.log")))?;
        let size = file.metadata()?.len();
        Ok(Self { dir, file, size })
    }

    fn write(&mut self, line: &[u8]) -> std::io::Result<()> {
        if self.size > 0 && self.size + line.len() as u64 > MAX_FILE_BYTES {
            self.rotate()?;
        }
        self.file.write_all(line)?;
        self.size += line.len() as u64;
        Ok(())
    }

    fn rotate(&mut self) -> std::io::Result<()> {
        self.file.flush()?;
        let date = jiff::ZonedDateTime::now()
            .strftime("%Y-%m-%d_%H-%M-%S")
            .to_string();
        let free = |name: String| Some(self.dir.join(name)).filter(|path| !path.exists());
        // Two rotations within one second take `<name>_<date>_<n>.log`.
        let to = free(format!("{LOG_NAME}_{date}.log"))
            .or_else(|| (1..).find_map(|n| free(format!("{LOG_NAME}_{date}_{n}.log"))))
            .unwrap_or_else(|| self.dir.join(format!("{LOG_NAME}_{date}.log")));
        std::fs::rename(self.dir.join(format!("{LOG_NAME}.log")), to)?;
        *self = Self::open(self.dir.clone())?;
        for old in rotated(&self.dir).into_iter().skip(KEEP_ROTATED) {
            let _ = std::fs::remove_file(old);
        }
        Ok(())
    }
}

/// The rotated log files in `dir`, the newest first. Their names sort by date.
fn rotated(dir: &Path) -> Vec<PathBuf> {
    let prefix = format!("{LOG_NAME}_");
    let mut files: Vec<PathBuf> = files_in(dir)
        .into_iter()
        .filter(|path| {
            let name = file_name(path);
            name.starts_with(&prefix) && (name.ends_with(".log") || name.ends_with(".log.bak"))
        })
        .collect();
    files.sort_by_key(|path| std::cmp::Reverse(file_name(path)));
    files
}

/// Writes every panic to the log, with its thread and a backtrace, and flushes the file before the
/// hook that was set before (Rust's default: the message on stderr) runs.
pub fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let message = info.payload_as_str().unwrap_or("a panic without a message");
        let place = info
            .location()
            .map_or_else(|| "an unknown place".to_owned(), ToString::to_string);
        log::error!(
            target: "panic",
            "thread '{}' panicked at {place}: {message}\n{}",
            thread.name().unwrap_or("unnamed"),
            std::backtrace::Backtrace::force_capture()
        );
        log::logger().flush();
        previous(info);
    }));
}

/// The one line a crash log needs to be read: version, OS and architecture. Off the main thread,
/// because Windows says its version only through a program.
pub fn log_startup() {
    let version = env!("CARGO_PKG_VERSION");
    std::thread::spawn(move || {
        log::info!(
            "StreamGG {version} on {} {} ({})",
            std::env::consts::OS,
            os_version(),
            std::env::consts::ARCH
        );
    });
}

#[cfg(target_os = "macos")]
fn os_version() -> String {
    let plist = std::fs::read_to_string("/System/Library/CoreServices/SystemVersion.plist");
    plist
        .ok()
        .and_then(|plist| {
            let after = plist.split("<key>ProductVersion</key>").nth(1)?;
            let value = after.split("<string>").nth(1)?.split("</string>").next()?;
            Some(value.trim().to_owned())
        })
        .unwrap_or_default()
}

#[cfg(windows)]
fn os_version() -> String {
    use std::os::windows::process::CommandExt as _;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new("cmd")
        .args(["/c", "ver"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .unwrap_or_default()
}

#[cfg(not(any(target_os = "macos", windows)))]
fn os_version() -> String {
    String::new()
}

/// `text` without what could be a secret: the stream key of an `rtmp://` or `rtmps://` URL
/// (everything after the app name) and its password, the value of a query parameter whose name
/// says key, token, code, secret, password or signature, an `X-StreamGG-Token` value and a
/// `Bearer` token.
pub fn redact(text: &str) -> String {
    let text = redact_rtmp(text);
    let text = redact_query(&text);
    let text = redact_after(&text, "x-streamgg-token");
    redact_after(&text, "bearer ")
}

/// Where a URL or a value stops.
fn ends(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ',' | ')' | ']' | '}')
}

fn redact_rtmp(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while let Some(found) = ["rtmp://", "rtmps://"]
        .iter()
        .filter_map(|scheme| lower[at..].find(scheme).map(|i| (at + i, scheme.len())))
        .min()
    {
        let (start, scheme) = found;
        let rest = &text[start + scheme..];
        let url = &rest[..rest.find(ends).unwrap_or(rest.len())];
        out.push_str(&text[at..start + scheme]);
        let (authority, path) = url.split_at(url.find('/').unwrap_or(url.len()));
        match authority.rsplit_once('@') {
            Some((_, host)) => {
                out.push_str(HIDDEN);
                out.push('@');
                out.push_str(host);
            }
            None => out.push_str(authority),
        }
        // `/app` stays, whatever follows it (the key, a query) does not.
        let app_end = path[1.min(path.len())..]
            .find(['/', '?'])
            .map_or(path.len(), |i| i + 1);
        out.push_str(&path[..app_end]);
        if app_end < path.len() {
            out.push_str(&path[app_end..=app_end]);
            if app_end + 1 < path.len() {
                out.push_str(HIDDEN);
            }
        }
        at = start + scheme + url.len();
    }
    out.push_str(&text[at..]);
    out
}

fn redact_query(text: &str) -> String {
    const SECRET: [&str; 7] = ["key", "token", "code", "secret", "password", "sig", "auth"];
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find(['?', '&']) {
        out.push_str(&rest[..=i]);
        rest = &rest[i + 1..];
        let Some(eq) = rest.find('=') else { continue };
        let name = &rest[..eq];
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_-.".contains(c))
        {
            continue;
        }
        let lower = name.to_ascii_lowercase();
        if !SECRET.iter().any(|secret| lower.contains(secret)) {
            continue;
        }
        let value = &rest[eq + 1..];
        let len = value
            .find(|c| ends(c) || c == '&' || c == '#')
            .unwrap_or(value.len());
        out.push_str(name);
        out.push('=');
        if len > 0 {
            out.push_str(HIDDEN);
        }
        rest = &value[len..];
    }
    out.push_str(rest);
    out
}

/// Masks the value after each `marker` (matched without case), past any `:`, `=`, quote or space.
fn redact_after(text: &str, marker: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while let Some(i) = lower[at..].find(marker) {
        let start = at + i + marker.len();
        let gap = text[start..]
            .find(|c: char| !(c == ':' || c == '=' || c == '"' || c == '\'' || c == ' '))
            .unwrap_or(text.len() - start);
        let value_start = start + gap;
        let value = &text[value_start..];
        let len = value.find(ends).unwrap_or(value.len());
        out.push_str(&text[at..value_start]);
        if len > 0 {
            out.push_str(HIDDEN);
        }
        at = value_start + len;
    }
    out.push_str(&text[at..]);
    out
}

/// One file of the export: its name in the archive and where it is.
struct Entry {
    name: String,
    path: PathBuf,
}

/// Writes the current and rotated log files and the newest StreamGG crash reports to a zip file at
/// `target`. Blocking: call it off the UI thread.
pub fn export(target: &Path) -> std::io::Result<()> {
    log::logger().flush();
    let dir = log_dir().ok_or_else(|| std::io::Error::other("no log folder on this system"))?;
    let mut entries: Vec<Entry> = files_in(&dir)
        .into_iter()
        .filter(|path| path.extension().is_some_and(|ext| ext == "log"))
        .map(|path| Entry {
            name: format!("logs/{}", file_name(&path)),
            path,
        })
        .collect();
    entries.extend(crash_reports());
    let mut zip = Zip::default();
    let mut out = std::io::BufWriter::new(std::fs::File::create(target)?);
    for entry in entries {
        // A file that went away meanwhile (a rotation) is left out.
        if let Ok(data) = std::fs::read(&entry.path) {
            zip.add(&mut out, &entry.name, &data)?;
        }
    }
    zip.finish(&mut out)?;
    out.flush()
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn files_in(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
        .unwrap_or_default()
}

/// The `limit` newest of `paths`.
fn newest(mut paths: Vec<PathBuf>, limit: usize) -> Vec<PathBuf> {
    let modified = |path: &PathBuf| std::fs::metadata(path).and_then(|m| m.modified()).ok();
    paths.sort_by_key(|path| std::cmp::Reverse(modified(path)));
    paths.truncate(limit);
    paths
}

/// The name of this program without its extension: what crash reports are named after.
fn process_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|exe| {
            exe.file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| LOG_NAME.into())
}

/// macOS keeps a `.ips` report of each crash, named after the process.
#[cfg(target_os = "macos")]
fn crash_reports() -> Vec<Entry> {
    let Some(home) = std::env::var_os("HOME") else {
        return Vec::new();
    };
    let dir = Path::new(&home).join("Library/Logs/DiagnosticReports");
    let prefix = process_name().to_lowercase();
    let reports = files_in(&dir)
        .into_iter()
        .filter(|path| file_name(path).to_lowercase().starts_with(&prefix))
        .collect();
    newest(reports, CRASH_REPORTS)
        .into_iter()
        .map(|path| Entry {
            name: format!("crash-reports/{}", file_name(&path)),
            path,
        })
        .collect()
}

/// Windows Error Reporting keeps a `Report.wer` (exception, faulting module, offset) in a folder
/// `AppCrash_<exe>_…` per crash, for each user and without elevation.
#[cfg(windows)]
fn crash_reports() -> Vec<Entry> {
    let Some(local) = std::env::var_os("LOCALAPPDATA") else {
        return Vec::new();
    };
    let wer = Path::new(&local).join("Microsoft\\Windows\\WER");
    let prefix = format!("appcrash_{}.exe_", process_name().to_lowercase());
    let folders = ["ReportArchive", "ReportQueue"]
        .iter()
        .flat_map(|kind| files_in(&wer.join(kind)))
        .filter(|path| file_name(path).to_lowercase().starts_with(&prefix))
        .collect();
    newest(folders, CRASH_REPORTS)
        .into_iter()
        .map(|folder| Entry {
            name: format!("crash-reports/{}/Report.wer", file_name(&folder)),
            path: folder.join("Report.wer"),
        })
        .collect()
}

#[cfg(not(any(target_os = "macos", windows)))]
fn crash_reports() -> Vec<Entry> {
    Vec::new()
}

/// A zip file whose entries are stored, not compressed: logs are small and every OS opens it.
/// shortcut: no ZIP64, so the archive must stay under 4 GB (the logs are 25 MB at most).
#[derive(Default)]
struct Zip {
    central: Vec<u8>,
    offset: u32,
    count: u16,
}

/// 1980-01-01 00:00, the first date a zip file can hold; the file names carry the real dates.
const DOS_DATE: u16 = 0x21;

impl Zip {
    fn add(
        &mut self,
        out: &mut impl std::io::Write,
        name: &str,
        data: &[u8],
    ) -> std::io::Result<()> {
        let too_big = || std::io::Error::other("the export is larger than a zip file can hold");
        let size = u32::try_from(data.len()).map_err(|_| too_big())?;
        let name_len = u16::try_from(name.len()).map_err(|_| too_big())?;
        let crc = crc32(data);
        // Version 2.0, bit 11: the name is UTF-8, method 0: stored.
        let common = |buf: &mut Vec<u8>| {
            for field in [20u16, 0x0800, 0, 0, DOS_DATE] {
                buf.extend_from_slice(&field.to_le_bytes());
            }
            for field in [crc, size, size] {
                buf.extend_from_slice(&field.to_le_bytes());
            }
            buf.extend_from_slice(&name_len.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
        };
        let mut local = 0x0403_4b50u32.to_le_bytes().to_vec();
        common(&mut local);
        local.extend_from_slice(name.as_bytes());
        out.write_all(&local)?;
        out.write_all(data)?;

        self.central
            .extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        self.central.extend_from_slice(&20u16.to_le_bytes());
        common(&mut self.central);
        // Comment length, disk, internal and external attributes, then the local header's offset.
        self.central.extend_from_slice(&[0; 6]);
        self.central.extend_from_slice(&0u32.to_le_bytes());
        self.central.extend_from_slice(&self.offset.to_le_bytes());
        self.central.extend_from_slice(name.as_bytes());

        let written = u32::try_from(local.len()).map_err(|_| too_big())?;
        self.offset = self
            .offset
            .checked_add(written)
            .and_then(|offset| offset.checked_add(size))
            .ok_or_else(too_big)?;
        self.count = self.count.checked_add(1).ok_or_else(too_big)?;
        Ok(())
    }

    fn finish(self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        let central_len = u32::try_from(self.central.len())
            .map_err(|_| std::io::Error::other("too many files for a zip file"))?;
        out.write_all(&self.central)?;
        let mut end = 0x0605_4b50u32.to_le_bytes().to_vec();
        end.extend_from_slice(&[0; 4]);
        end.extend_from_slice(&self.count.to_le_bytes());
        end.extend_from_slice(&self.count.to_le_bytes());
        end.extend_from_slice(&central_len.to_le_bytes());
        end.extend_from_slice(&self.offset.to_le_bytes());
        end.extend_from_slice(&0u16.to_le_bytes());
        out.write_all(&end)
    }
}

/// CRC-32 (IEEE), as zip files use it.
fn crc32(data: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0u32; 256];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u32;
            let mut k = 0;
            while k < 8 {
                c = if c & 1 == 1 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
                k += 1;
            }
            table[i] = c;
            i += 1;
        }
        table
    };
    !data.iter().fold(!0u32, |crc, &byte| {
        TABLE[((crc ^ u32::from(byte)) & 0xFF) as usize] ^ (crc >> 8)
    })
}

/// Panic-hook tests swap the process-wide hook; they hold this so they do not undo each other.
#[cfg(test)]
pub static PANIC_HOOK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use std::sync::OnceLock;

    use super::*;

    #[test]
    fn stream_keys_lose_everything_after_the_app_name() {
        assert_eq!(
            redact("connect rtmp://a.rtmp.youtube.com/live2/abcd-efgh-ijkl-mnop failed"),
            "connect rtmp://a.rtmp.youtube.com/live2/*** failed"
        );
        assert_eq!(
            redact("RTMPS://live.twitch.tv:443/app/live_123_secret?bandwidthtest=true"),
            "RTMPS://live.twitch.tv:443/app/***"
        );
        assert_eq!(
            redact("rtmp://user:pass@host/app/key"),
            "rtmp://***@host/app/***"
        );
        // Nothing after the app name: nothing to hide.
        assert_eq!(redact("rtmp://host/app"), "rtmp://host/app");
        assert_eq!(redact("rtmp://host/app/"), "rtmp://host/app/");
        assert_eq!(redact("\"rtmp://h/a/k\", next"), "\"rtmp://h/a/***\", next");
    }

    #[test]
    fn secret_query_values_are_masked() {
        assert_eq!(
            redact("GET https://tipgg.test/cb?code=abc123&state=xyz&access_token=t0k"),
            "GET https://tipgg.test/cb?code=***&state=xyz&access_token=***"
        );
        assert_eq!(
            redact("https://h/p?streamKey=k1#frag ok"),
            "https://h/p?streamKey=***#frag ok"
        );
        assert_eq!(redact("https://h/p?page=2&q=a"), "https://h/p?page=2&q=a");
        assert_eq!(redact("why? because & then"), "why? because & then");
    }

    #[test]
    fn device_tokens_and_bearer_tokens_are_masked() {
        assert_eq!(
            redact("headers: X-StreamGG-Token: dev_abc123, accept: json"),
            "headers: X-StreamGG-Token: ***, accept: json"
        );
        assert_eq!(
            redact(r#"{"x-streamgg-token":"dev_abc123"}"#),
            r#"{"x-streamgg-token":"***"}"#
        );
        assert_eq!(
            redact("Authorization: Bearer eyJhbGciOi.xyz"),
            "Authorization: Bearer ***"
        );
        assert_eq!(
            redact("the media backend did not start: no GPU"),
            "the media backend did not start: no GPU"
        );
    }

    #[test]
    fn crc32_matches_the_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn the_zip_file_lists_and_extracts() {
        let dir = std::env::temp_dir().join(format!("streamgg-zip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("logs.zip");
        let mut out = std::fs::File::create(&path).unwrap();
        let mut zip = Zip::default();
        zip.add(&mut out, "logs/streamgg.log", b"first line\n")
            .unwrap();
        zip.add(&mut out, "crash-reports/streamgg-2026.ips", b"{}")
            .unwrap();
        zip.add(&mut out, "logs/empty.log", b"").unwrap();
        zip.finish(&mut out).unwrap();
        drop(out);

        if Path::new("/usr/bin/unzip").exists() {
            let test = std::process::Command::new("unzip")
                .arg("-t")
                .arg(&path)
                .output()
                .unwrap();
            assert!(test.status.success(), "{test:?}");
            let listed = String::from_utf8_lossy(&test.stdout);
            assert!(listed.contains("logs/streamgg.log") && listed.contains("No errors"));
            let printed = std::process::Command::new("unzip")
                .args(["-p"])
                .arg(&path)
                .arg("logs/streamgg.log")
                .output()
                .unwrap();
            assert_eq!(printed.stdout, b"first line\n");
        }
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[..4], b"PK\x03\x04");
        assert_eq!(&bytes[bytes.len() - 22..bytes.len() - 18], b"PK\x05\x06");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Keeps what is logged, as the log file would.
    struct Memory(Mutex<Vec<String>>);

    impl log::Log for Memory {
        fn enabled(&self, _: &log::Metadata) -> bool {
            true
        }
        fn log(&self, record: &log::Record) {
            let line = format!("{} [{}] {}", record.level(), record.target(), record.args());
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(line);
        }
        fn flush(&self) {}
    }

    #[test]
    fn a_panic_is_written_to_the_log_with_its_thread_and_backtrace() {
        static MEMORY: OnceLock<&'static Memory> = OnceLock::new();
        let memory = *MEMORY.get_or_init(|| {
            let memory: &'static Memory = Box::leak(Box::new(Memory(Mutex::new(Vec::new()))));
            log::set_logger(memory).unwrap();
            log::set_max_level(log::LevelFilter::Info);
            memory
        });
        let _hooks = PANIC_HOOK.lock().unwrap_or_else(PoisonError::into_inner);
        let before = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        install_panic_hook();
        let joined = std::thread::Builder::new()
            .name("probe".into())
            .spawn(|| panic!("a test panic"))
            .unwrap()
            .join();
        let _ = std::panic::take_hook();
        std::panic::set_hook(before);
        assert!(joined.is_err());

        let lines = memory.0.lock().unwrap_or_else(PoisonError::into_inner);
        let logged = lines
            .iter()
            .find(|line| line.contains("a test panic"))
            .expect("the panic is in the log");
        assert!(logged.starts_with("ERROR [panic] thread 'probe' panicked at"));
        assert!(logged.contains("logging.rs"), "{logged}");
        assert!(logged.lines().count() > 3, "a backtrace follows: {logged}");
    }

    #[test]
    fn the_file_rotates_past_its_size_and_keeps_four_rotated_files() {
        let dir = std::env::temp_dir().join(format!("streamgg-rotate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // Older rotations, as earlier sessions left them.
        std::fs::create_dir_all(&dir).unwrap();
        for day in 1..=5 {
            std::fs::write(
                dir.join(format!("streamgg_2026-01-0{day}_00-00-00.log")),
                "old",
            )
            .unwrap();
        }
        let mut file = Rotating::open(dir.clone()).unwrap();
        let line = vec![b'x'; 1024 * 1024];
        for _ in 0..6 {
            file.write(&line).unwrap();
        }
        drop(file);
        let current = std::fs::metadata(dir.join("streamgg.log")).unwrap().len();
        assert_eq!(current, 1024 * 1024, "the sixth megabyte starts a new file");
        let kept = rotated(&dir);
        assert_eq!(kept.len(), KEEP_ROTATED, "{kept:?}");
        assert!(file_name(&kept[0]).starts_with("streamgg_2"), "{kept:?}");
        assert!(
            !kept
                .iter()
                .any(|path| file_name(path) == "streamgg_2026-01-01_00-00-00.log"),
            "the oldest went first: {kept:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
