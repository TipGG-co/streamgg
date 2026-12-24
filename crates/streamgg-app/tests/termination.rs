//! SIGTERM and SIGINT quit the app as Cmd+Q does (`platform/termination.rs`): the quit hooks run,
//! so the session marker is gone and the next launch shows no unclean-exit notice.
//!
//! This starts the real app (its windows and the media engine) under a throwaway HOME, so nothing
//! of the user's is read or written. It opens windows, so it is ignored by default:
//! `cargo test -p streamgg-app --test termination -- --ignored`.
#![cfg(target_os = "macos")]

use std::io::{BufRead as _, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// The app's data folder under `home` (`platform::paths::app_data_dir`).
fn data_dir(home: &std::path::Path) -> PathBuf {
    home.join("Library/Application Support/co.streamgg.desktop")
}

fn quits_cleanly_on(signal: &str) {
    let home = std::env::temp_dir().join(format!(
        "streamgg-termination-{signal}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let mut app = Command::new(env!("CARGO_BIN_EXE_streamgg"))
        .env("HOME", &home)
        // "UI ready" on stderr once the main window drew its first frame: everything is set up.
        .env("STREAMGG_BENCH_STARTUP", "1")
        .stderr(Stdio::piped())
        .spawn()
        .expect("the app starts");
    let (lines, ready) = mpsc::channel();
    let stderr = BufReader::new(app.stderr.take().unwrap());
    std::thread::spawn(move || {
        for line in stderr.lines().map_while(Result::ok) {
            if line.contains("streamgg-bench startup_ms=") {
                let _ = lines.send(());
            }
        }
    });
    let started = ready.recv_timeout(Duration::from_secs(120));
    let marker = data_dir(&home).join("session-running");
    assert!(marker.exists(), "a running session has its marker");

    let sent = Command::new("kill")
        .args([format!("-{signal}"), app.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success());
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = app.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = app.kill();
            panic!("the app did not quit after SIG{signal}");
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    started.expect("the app reported its first frame");
    assert!(
        status.success(),
        "a clean exit, not death by signal: {status}"
    );
    assert!(!marker.exists(), "the quit hooks ended the session");
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
#[ignore = "starts the real app with windows; run with --ignored"]
fn sigterm_runs_the_quit_hooks() {
    quits_cleanly_on("TERM");
}

#[test]
#[ignore = "starts the real app with windows; run with --ignored"]
fn sigint_runs_the_quit_hooks() {
    quits_cleanly_on("INT");
}
