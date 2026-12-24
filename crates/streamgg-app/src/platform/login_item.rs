//! Launching StreamGG when the user logs in, for the current user only: on Windows a value in
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, on macOS a LaunchAgent in
//! `~/Library/LaunchAgents`. Both start this program with [`ARG`], so a launch at login can start
//! in the tray. The OS entry is the truth: Settings › General reads it each time it opens.
//!
//! A LaunchAgent and not `SMAppService`: that needs a crate outside the dependency graph and a
//! signed bundle, and a LaunchAgent works for every build.
//!
//! Tests keep the entry in memory: they never touch the user's login items.

use std::io;
use std::path::Path;

/// The argument the login entry starts StreamGG with.
pub const ARG: &str = "--at-login";

/// Whether this process was started by the login entry.
pub fn started_at_login() -> bool {
    std::env::args_os().any(|arg| arg == ARG)
}

/// Whether the OS starts this program at login.
pub fn is_enabled() -> bool {
    std::env::current_exe()
        .is_ok_and(|exe| os::read().is_some_and(|entry| entry == entry_for(&exe)))
}

/// Adds or removes the login entry for this program.
pub fn set(enabled: bool) -> io::Result<()> {
    if enabled {
        os::write(&entry_for(&std::env::current_exe()?))
    } else {
        os::remove()
    }
}

/// The Run value: the quoted program and [`ARG`].
#[cfg_attr(not(windows), allow(dead_code))]
pub fn run_value(exe: &Path) -> String {
    format!("\"{}\" {ARG}", exe.display())
}

/// The LaunchAgent's property list.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn launch_agent(exe: &Path) -> String {
    let program = exe
        .display()
        .to_string()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{LABEL}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{program}</string>
		<string>{ARG}</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>ProcessType</key>
	<string>Interactive</string>
</dict>
</plist>
"#
    )
}

/// The LaunchAgent's file under the user's home folder.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn launch_agent_path(home: &Path) -> std::path::PathBuf {
    home.join("Library/LaunchAgents")
        .join(format!("{LABEL}.plist"))
}

/// The LaunchAgent's label: the app's identifier (`Cargo.toml`, packager metadata).
const LABEL: &str = "co.streamgg.desktop";

fn entry_for(exe: &Path) -> String {
    if cfg!(target_os = "macos") {
        launch_agent(exe)
    } else {
        run_value(exe)
    }
}

#[cfg(test)]
mod os {
    use std::cell::RefCell;
    use std::io;

    thread_local!(static ENTRY: RefCell<Option<String>> = const { RefCell::new(None) });

    pub fn read() -> Option<String> {
        ENTRY.with_borrow(Clone::clone)
    }

    pub fn write(entry: &str) -> io::Result<()> {
        ENTRY.set(Some(entry.to_owned()));
        Ok(())
    }

    pub fn remove() -> io::Result<()> {
        ENTRY.set(None);
        Ok(())
    }
}

#[cfg(all(not(test), target_os = "macos"))]
mod os {
    use std::io;
    use std::path::PathBuf;

    fn path() -> io::Result<PathBuf> {
        dirs::home_dir()
            .map(|home| super::launch_agent_path(&home))
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no home folder"))
    }

    pub fn read() -> Option<String> {
        std::fs::read_to_string(path().ok()?).ok()
    }

    pub fn write(entry: &str) -> io::Result<()> {
        let path = path()?;
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder)?;
        }
        std::fs::write(path, entry)
    }

    pub fn remove() -> io::Result<()> {
        match std::fs::remove_file(path()?) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

#[cfg(all(not(test), windows))]
mod os {
    use std::io;

    use windows_registry::CURRENT_USER;

    const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const NAME: &str = "StreamGG";

    fn io_error(error: impl std::fmt::Display) -> io::Error {
        io::Error::other(error.to_string())
    }

    pub fn read() -> Option<String> {
        CURRENT_USER.open(RUN).ok()?.get_string(NAME).ok()
    }

    pub fn write(entry: &str) -> io::Result<()> {
        CURRENT_USER
            .create(RUN)
            .and_then(|key| key.set_string(NAME, entry))
            .map_err(io_error)
    }

    pub fn remove() -> io::Result<()> {
        let Ok(key) = CURRENT_USER.open(RUN) else {
            return Ok(());
        };
        if key.get_string(NAME).is_err() {
            return Ok(());
        }
        key.remove_value(NAME).map_err(io_error)
    }
}

#[cfg(all(not(test), not(any(windows, target_os = "macos"))))]
mod os {
    use std::io;

    pub fn read() -> Option<String> {
        None
    }

    pub fn write(_: &str) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }

    pub fn remove() -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn the_run_value_quotes_the_program_and_passes_the_login_argument() {
        let exe = Path::new(r"C:\Users\Ana Putri\AppData\Local\StreamGG\streamgg.exe");
        assert_eq!(
            run_value(exe),
            r#""C:\Users\Ana Putri\AppData\Local\StreamGG\streamgg.exe" --at-login"#
        );
    }

    #[test]
    fn the_launch_agent_starts_the_program_at_load_with_the_login_argument() {
        let plist = launch_agent(Path::new(
            "/Applications/Stream & Chill <beta>.app/Contents/MacOS/streamgg",
        ));
        assert!(plist.contains("<string>co.streamgg.desktop</string>"));
        assert!(plist.contains(
            "<string>/Applications/Stream &amp; Chill &lt;beta&gt;.app/Contents/MacOS/streamgg</string>\n\t\t<string>--at-login</string>"
        ));
        assert!(plist.contains("<key>RunAtLoad</key>\n\t<true/>"));
    }

    #[test]
    fn the_launch_agent_lives_in_the_users_launch_agents_folder() {
        assert_eq!(
            launch_agent_path(Path::new("/Users/ana")),
            Path::new("/Users/ana/Library/LaunchAgents/co.streamgg.desktop.plist")
        );
    }

    #[test]
    fn turning_it_on_and_off_follows_the_entry_for_this_program() {
        assert!(!is_enabled());
        set(true).unwrap();
        assert!(is_enabled());
        // An entry for a program elsewhere (an old install) is not this one.
        os::write(&entry_for(Path::new("/elsewhere/streamgg"))).unwrap();
        assert!(!is_enabled());
        set(false).unwrap();
        assert!(!is_enabled());
    }
}
