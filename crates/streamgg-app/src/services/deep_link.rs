//! `streamgg://` deep links. Any program on the machine can open one, so every URL is untrusted input.
//!
//! No route is accepted today: TipGG sign-in moved from an OAuth callback (`streamgg://auth/callback`) to
//! device pairing (ADR 0009), which needs no link back into the app. The scheme stays registered so a future
//! route (and the single-instance hand-off on Windows) needs no installer change; every URL is dropped unread.
//!
//! macOS hands a link to the running app (`on_open_urls`). Windows starts the app with the link as its
//! argument; that launch hands it to the running instance (`platform::single_instance`) and exits.

use futures::StreamExt as _;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use gpui::{App, Application};

/// What reaches the running app from outside: links (macOS) and later launches (both systems).
#[derive(Debug, PartialEq)]
pub enum Arrival {
    Urls(Vec<String>),
    /// Another launch of StreamGG, with its arguments.
    Launch(Vec<String>),
}

/// The channel both sources feed; the receiving end goes to [`start`].
pub fn channel() -> (UnboundedSender<Arrival>, UnboundedReceiver<Arrival>) {
    unbounded()
}

/// Listens for links the system opens with StreamGG. Before the app runs: macOS delivers a link that
/// launched the app as soon as it has finished launching.
pub fn listen(app: &Application, arrivals: UnboundedSender<Arrival>) {
    app.on_open_urls(move |urls| {
        let _ = arrivals.unbounded_send(Arrival::Urls(urls));
    });
}

/// Handles what arrives, on the UI thread: a later launch brings the main window forward; links
/// are dropped.
pub fn start(mut arrivals: UnboundedReceiver<Arrival>, cx: &mut App) {
    #[cfg(all(windows, debug_assertions))]
    register_scheme();
    cx.spawn(async move |cx| {
        while let Some(arrival) = arrivals.next().await {
            cx.update(|cx| match arrival {
                Arrival::Urls(urls) => {
                    log::info!(
                        "{} link(s) arrived and were dropped: no route takes links",
                        urls.len()
                    );
                }
                Arrival::Launch(args) => {
                    log::info!("StreamGG was launched again ({} argument(s))", args.len());
                    // Also when the main window was closed to the tray.
                    crate::app::show_main_window(cx);
                }
            });
        }
    })
    .detach();
}

/// Installers register the scheme; a debug build registers itself (for the current user) so it
/// behaves the same from `cargo run`.
#[cfg(all(windows, debug_assertions))]
fn register_scheme() {
    use std::os::windows::process::CommandExt as _;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let key = r"HKCU\Software\Classes\streamgg";
    let command = format!("\"{}\" \"%1\"", exe.display());
    let entries = [
        (key.to_owned(), None, "URL:streamgg protocol".to_owned()),
        (key.to_owned(), Some("URL Protocol"), String::new()),
        (format!(r"{key}\shell\open\command"), None, command),
    ];
    std::thread::spawn(move || {
        for (key, name, value) in entries {
            let mut reg = std::process::Command::new("reg");
            reg.args(["add", &key, "/f", "/d", &value]);
            match name {
                Some(name) => reg.args(["/v", name]),
                None => reg.arg("/ve"),
            };
            if let Err(error) = reg.creation_flags(CREATE_NO_WINDOW).status() {
                log::warn!("streamgg:// links will not open this debug build: {error}");
                return;
            }
        }
    });
}
