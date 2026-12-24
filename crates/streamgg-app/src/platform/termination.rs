//! Quits cleanly when the system, not the user, ends the app: SIGTERM and SIGINT on macOS (and
//! other unix systems), Ctrl+C, Ctrl+Break and closing the console on Windows. Each runs the same
//! quit as Cmd+Q or closing the main window (`App::quit`, so the `on_app_quit` hooks: settings
//! saved, media stopped, session ended), and the next launch shows no unclean-exit notice.
//!
//! The rest is gpui's: macOS logout and shutdown terminate the app through AppKit
//! (`applicationWillTerminate:`), and on Windows gpui answers `WM_QUERYENDSESSION` and, at
//! `WM_ENDSESSION`, runs the quit hooks before it exits.

use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui::App;

/// Listens from now on. Call it once, on the main thread, as the app starts.
pub fn init(cx: &mut App) {
    let (asked, mut asks) = mpsc::unbounded();
    os::listen(asked);
    cx.spawn(async move |cx| {
        if asks.next().await.is_some() {
            log::info!("the system asked StreamGG to quit");
            cx.update(|cx| cx.quit());
        }
    })
    .detach();
}

#[cfg(unix)]
mod os {
    use std::io::Read as _;
    use std::os::fd::IntoRawFd as _;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicI32, Ordering};

    use futures::channel::mpsc::UnboundedSender;

    /// The write end of the self-pipe; -1 until it is made.
    static WAKE: AtomicI32 = AtomicI32::new(-1);

    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    use libc::__errno_location as errno;
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    use libc::__error as errno;

    /// The signal handler: only async-signal-safe work. It writes one byte to the self-pipe and
    /// puts the signal back to its default, so a second one ends the app at once if the quit
    /// hangs.
    extern "C" fn on_signal(signal: libc::c_int) {
        // SAFETY: `errno` is this thread's errno, kept and put back so the interrupted code sees
        // its own; `write` and `signal` are async-signal-safe (POSIX), the byte lives through the
        // call and the descriptor is a socket this process keeps open for its whole life.
        unsafe {
            let saved = *errno();
            let byte = 1u8;
            libc::write(WAKE.load(Ordering::Relaxed), (&raw const byte).cast(), 1);
            libc::signal(signal, libc::SIG_DFL);
            *errno() = saved;
        }
    }

    pub fn listen(asked: UnboundedSender<()>) {
        let (mut reader, writer) = match UnixStream::pair() {
            Ok(pair) => pair,
            Err(error) => {
                log::warn!("SIGTERM and SIGINT end StreamGG without its quit: {error}");
                return;
            }
        };
        let thread = std::thread::Builder::new()
            .name("termination".into())
            .spawn(move || {
                let mut byte = [0u8; 1];
                if reader.read(&mut byte).is_ok_and(|read| read == 1) {
                    let _ = asked.unbounded_send(());
                }
            });
        if let Err(error) = thread {
            log::warn!("SIGTERM and SIGINT end StreamGG without its quit: {error}");
            return;
        }
        WAKE.store(writer.into_raw_fd(), Ordering::Relaxed);
        for signal in [libc::SIGTERM, libc::SIGINT] {
            // SAFETY: the handler only makes async-signal-safe calls (above).
            unsafe { libc::signal(signal, on_signal as extern "C" fn(libc::c_int) as usize) };
        }
    }
}

#[cfg(windows)]
mod os {
    use std::sync::OnceLock;
    use std::time::Duration;

    use futures::channel::mpsc::UnboundedSender;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<extern "system" fn(u32) -> i32>, add: i32) -> i32;
    }

    const CTRL_CLOSE_EVENT: u32 = 2;

    static ASKED: OnceLock<UnboundedSender<()>> = OnceLock::new();

    /// Runs on a thread Windows starts for the event. Ctrl+C (0), Ctrl+Break (1) and closing the
    /// console (2) quit; logoff (5) and shutdown (6) are left to the windows, which get
    /// `WM_ENDSESSION` (gpui).
    extern "system" fn on_console(event: u32) -> i32 {
        if event > CTRL_CLOSE_EVENT {
            return 0;
        }
        if let Some(asked) = ASKED.get() {
            let _ = asked.unbounded_send(());
        }
        if event == CTRL_CLOSE_EVENT {
            // Windows ends the process as soon as this returns: wait for the quit, which exits
            // the process when its hooks have run (`run` in lib.rs). Windows waits about 5 s.
            std::thread::sleep(Duration::from_secs(10));
        }
        1
    }

    pub fn listen(asked: UnboundedSender<()>) {
        let _ = ASKED.set(asked);
        // SAFETY: the handler is a plain function, valid for the life of the process. Without a
        // console (a release build) it is never called.
        if unsafe { SetConsoleCtrlHandler(Some(on_console), 1) } == 0 {
            log::warn!("Ctrl+C in the console ends StreamGG without its quit");
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod os {
    pub fn listen(_asked: futures::channel::mpsc::UnboundedSender<()>) {}
}
