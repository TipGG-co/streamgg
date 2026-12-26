//! The engine service: owns the [`Engine`], forwards its changes to the UI thread and saves the
//! active scene collection in the background.
//!
//! The engine is the source of truth. Callers lock it, run one operation and return; the UI learns
//! what changed from the change sets that `crate::state` applies, never from an operation's return
//! value alone.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError, mpsc};
use std::time::Duration;

use futures::StreamExt;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use gpui::{App, Global};
use streamgg_engine::{ChangeSet, Engine};

/// How long the saver waits after a change, so a drag saves once and not sixty times a second.
const SAVE_DELAY: Duration = Duration::from_secs(1);

/// What the engine's threads tell the UI thread.
#[derive(Debug)]
pub enum EngineEvent {
    /// One engine operation changed something, with everything it changed.
    Changed(ChangeSet),
    /// A background save of the active scene collection ended: `None` when it was written,
    /// otherwise why it could not be.
    Saved(Option<String>),
}

/// Why the engine service did not start.
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error(transparent)]
    Engine(#[from] streamgg_engine::Error),
    #[error("could not start the scene collection saver: {0}")]
    Saver(#[from] std::io::Error),
}

struct Shared {
    engine: Mutex<Engine>,
    /// Set by the first [`flush`] at exit.
    flushed: AtomicBool,
    events: UnboundedSender<EngineEvent>,
}

/// The engine, as a gpui global: `EngineService::global(cx).with(|engine| ...)` runs one operation.
#[derive(Clone)]
pub struct EngineService(Arc<Shared>);

impl Global for EngineService {}

/// The engine behind `lock`, also after an operation panicked while it held the lock. A poisoned
/// lock that refused everyone would make a live stream unstoppable and keep the media backend
/// from shutting down at exit, which finishes a recording. The engine state is a plain model that
/// stays usable.
fn locked(lock: &Mutex<Engine>) -> MutexGuard<'_, Engine> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

/// As [`locked`], without waiting: `None` only while someone else holds the lock.
#[cfg_attr(not(media), allow(dead_code))]
fn locked_now(lock: &Mutex<Engine>) -> Option<MutexGuard<'_, Engine>> {
    match lock.try_lock() {
        Ok(engine) => Some(engine),
        Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

impl EngineService {
    pub fn global(cx: &App) -> &Self {
        cx.global::<Self>()
    }

    /// Runs one engine operation. What it changed reaches the UI as a change set, and the services
    /// that follow the engine through `services::engine_changed`.
    pub fn with<T>(
        &self,
        operation: impl FnOnce(&mut Engine) -> Result<T, streamgg_engine::Error>,
    ) -> Result<T, streamgg_engine::Error> {
        operation(&mut locked(&self.0.engine))
    }
}

fn save(shared: &Shared) {
    let result = locked(&shared.engine).save();
    // The UI shows a failed save; there is nobody else to tell.
    let error = result.err().map(|error| error.to_string());
    // gpui's test scheduler refuses a wake-up from a thread it does not run (the save comes a
    // second after a change, while a long test may still run), so a test build is not told.
    if cfg!(not(test)) {
        let _ = shared.events.unbounded_send(EngineEvent::Saved(error));
    }
}

/// Runs `last_save` the first time it is called on `flushed`, never again.
fn once(flushed: &AtomicBool, last_save: impl FnOnce()) {
    if !flushed.swap(true, Ordering::SeqCst) {
        last_save();
    }
}

/// Writes what the saver has not written yet, once, as the app ends (`App::on_app_quit`: the main
/// window closed, Cmd+Q, the app menu's Quit, logout or shutdown).
pub fn flush(cx: &mut App) {
    let Some(service) = cx.try_global::<EngineService>().cloned() else {
        return;
    };
    once(&service.0.flushed, || {
        // A push-to-talk key held while quitting must not leave the mic open next launch.
        crate::services::hotkeys::release_push_to_talk(cx);
        save(&service.0);
    });
}

/// One event from the engine's threads, on the UI thread: the mirrors first, then the services
/// that follow the engine.
fn dispatch(event: EngineEvent, cx: &mut App) {
    match event {
        EngineEvent::Changed(set) => {
            crate::state::apply(&set, cx);
            crate::services::engine_changed(&set, cx);
        }
        EngineEvent::Saved(error) => crate::state::saved(error, cx),
    }
}

/// How often the UI thread takes what the media backend did into the engine. Output states and
/// the like reach the UI this late at most; the audio meters have their own, faster path.
#[cfg(media)]
const PUMP_INTERVAL: Duration = Duration::from_millis(100);

/// Starts the media backend with the stored settings and keeps the engine pumped. Call it on the
/// main thread, after [`start`]. The app runs without it: when the backend does not start, the
/// engine stays what it is in a build without one and the UI shows its "not available" states.
///
/// Returns why the backend did not start; `None` when it runs.
#[cfg(media)]
pub fn start_media(cx: &mut App) -> Option<String> {
    let service = EngineService::global(cx).clone();
    let started = (|| {
        let settings = crate::services::settings::media_settings(cx);
        // Browser sources' WebView2 data. Local, not roaming: it is mostly cache.
        let browser_data_dir = crate::platform::paths::app_local_data_dir()
            .ok_or("no local app data folder on this system")?
            .join("browser-sources");
        let config = streamgg_engine::MediaConfig {
            fps: settings.fps.into(),
            recording_dir: settings.recording_folder,
            browser_data_dir,
            channels: settings.audio.channels,
        };
        service
            .with(|engine| {
                crate::services::settings::apply_audio(engine, &settings.audio);
                engine.set_vertical_layout(settings.vertical_layout);
                engine.start_media(config)
            })
            .map_err(|error| error.to_string())
    })();
    if let Err(error) = started {
        log::error!("the media backend did not start: {error}");
        return Some(error);
    }
    crate::services::settings::sync_global_audio(None, cx);

    // A timer on the UI thread: a busy UI thread gets one pump when it is free again, not a backlog.
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(PUMP_INTERVAL).await;
            cx.update(pump_media);
        }
    })
    .detach();
    bench_outputs(&service);
    None
}

/// The benchmark's outputs, started as soon as the media backend runs. Local only, off by default:
/// without `STREAMGG_BENCH_RECORD` and `STREAMGG_BENCH_STREAM` nothing happens.
///
/// - `STREAMGG_BENCH_RECORD=<folder>` records the program scene into that folder.
/// - `STREAMGG_BENCH_STREAM=<rtmp url>` streams it to that address, which holds the whole path
///   (`rtmp://127.0.0.1:1935/live/bench`): there is no key, and nothing is read from the keychain.
/// - `STREAMGG_BENCH_ENCODER=software` asks for the software H.264 encoder instead of the
///   hardware one.
/// - `STREAMGG_BENCH_DELAY=<seconds>` holds the stream back that long (the stream delay of
///   Settings › Stream; off without it).
///
/// The outputs are those of the engine's own benchmark (`OutputConfig::in_folder`: H.264,
/// 6000 kbps CBR, a keyframe every 2 seconds, Matroska) and not those of Settings. An empty
/// program scene first gets that benchmark's scene, a colour backdrop and the main display; a
/// scene with sources is used as it is. Quitting finishes the file.
#[cfg(media)]
fn bench_outputs(service: &EngineService) {
    use streamgg_engine::{NewSource, SourceKind};

    let var = |name| std::env::var_os(name);
    let Some((mut config, record, stream)) = bench_plan(
        var("STREAMGG_BENCH_RECORD"),
        var("STREAMGG_BENCH_STREAM"),
        var("STREAMGG_BENCH_ENCODER"),
    ) else {
        return;
    };
    if let Some(seconds) = var("STREAMGG_BENCH_DELAY").and_then(|v| v.to_str()?.parse().ok()) {
        config.stream_delay_seconds = seconds;
    }
    let started = service.with(|engine| {
        let scene = engine.program_scene();
        let scenes = engine.scenes();
        if scenes.iter().any(|s| s.id == scene && s.items.is_empty()) {
            let backdrop =
                serde_json::json!({ "color": 0xFF20_3040_u32, "width": 1920, "height": 1080 });
            let sources = [
                (SourceKind::Color, "Backdrop", backdrop),
                (SourceKind::Display, "Display", serde_json::json!({})),
            ];
            for (kind, name, settings) in sources {
                let source = NewSource {
                    kind,
                    name: name.into(),
                    settings: settings.as_object().cloned().unwrap_or_default(),
                    tipgg_widget: None,
                };
                engine.create_source(Some(scene), source)?;
            }
        }
        engine.configure_outputs(config);
        if record {
            engine.start_recording()?;
        }
        if let Some(target) = stream {
            engine.start_stream(vec![target])?;
        }
        Ok(())
    });
    match started {
        Ok(()) => eprintln!("streamgg-bench outputs=started"),
        Err(error) => eprintln!("streamgg-bench outputs=failed error={error:?}"),
    }
}

/// What the benchmark variables ask for: the outputs' settings, whether to record, and where to
/// stream. `None` when neither a recording nor a stream is asked for.
#[cfg(media)]
fn bench_plan(
    record: Option<std::ffi::OsString>,
    stream: Option<std::ffi::OsString>,
    encoder: Option<std::ffi::OsString>,
) -> Option<(
    streamgg_engine::OutputConfig,
    bool,
    Option<streamgg_engine::StreamTarget>,
)> {
    use streamgg_engine::{CanvasKind, OutputConfig, StreamTarget};

    if record.is_none() && stream.is_none() {
        return None;
    }
    let recording = record.is_some();
    // A stream alone writes no file: the folder is only named.
    let folder = record.map_or_else(std::env::temp_dir, Into::into);
    let mut config = OutputConfig::in_folder(folder);
    config.hardware = encoder.is_none_or(|encoder| encoder != "software");
    let target = stream.map(|url| StreamTarget {
        id: 0,
        url: url.to_string_lossy().into_owned(),
        key: String::new(),
        canvas: CanvasKind::Horizontal,
    });
    Some((config, recording, target))
}

/// One beat of the pump, on the UI thread.
#[cfg(media)]
fn pump_media(cx: &mut App) {
    let service = EngineService::global(cx).clone();
    // The saver holds the engine: skip the beat instead of stalling the UI.
    if let Some(mut engine) = locked_now(&service.0.engine) {
        engine.pump_media();
        crate::preview::follow_window(&mut engine, cx);
    }
}

/// Applies the frame rate from Settings › Video to the running media backend.
// shortcut: while an output runs the backend keeps its frame rate and the new one waits for the
// next launch; restart the outputs here once the "interrupts live" confirmation exists.
#[cfg(media)]
#[allow(dead_code)] // Called by Settings › Video once it is ported.
pub fn apply_fps(fps: u8, cx: &App) {
    let _ = EngineService::global(cx).with(|engine| engine.set_media_fps(fps.into()));
}

/// How long shutting the media backend down may take when the app quits. Finishing a recording
/// and ending the engine's threads takes well under a second; longer than this and something
/// hangs (a driver that does not answer, a server that does not take the end of a stream).
const STOP_LIMIT: Duration = Duration::from_secs(5);

/// Runs `work`. When it is not over after `limit`, `late` runs on a thread of its own.
fn within<T>(limit: Duration, late: impl FnOnce() + Send + 'static, work: impl FnOnce() -> T) -> T {
    let (done, working) = mpsc::channel::<()>();
    let watch = move || {
        if working.recv_timeout(limit) == Err(mpsc::RecvTimeoutError::Timeout) {
            late();
        }
    };
    // Without the thread nobody watches, and the work takes as long as it takes.
    let watching = std::thread::Builder::new().name("quit-watch".into());
    let _ = watching.spawn(watch);
    let result = work();
    drop(done);
    result
}

/// Shuts the media backend down. Call it on the main thread when the app quits: it stops on the
/// thread that started it, which is what finishes a recording, and the global is never dropped.
///
/// Quitting must not hang: when the backend has not stopped after [`STOP_LIMIT`], the process
/// ends anyway. The settings and the scene collection are saved before this ([`flush`]). A
/// recording that was not finished by then still plays: an MP4 is written in fragments and is
/// good up to its last one, and an MKV needs no end.
pub fn stop_media(cx: &App) {
    let give_up = || {
        let seconds = STOP_LIMIT.as_secs();
        log::error!("the media backend did not stop within {seconds} s of quitting: exiting");
        log::logger().flush();
        std::process::exit(0);
    };
    within(STOP_LIMIT, give_up, || {
        if let Some(service) = cx.try_global::<EngineService>() {
            locked(&service.0.engine).stop_media();
        }
    });
}

/// Opens the engine on the scene collections in `collections`, mirrors it in `crate::state` and
/// starts saving changes.
pub fn start(collections: PathBuf, cx: &mut App) -> Result<(), StartError> {
    let (events, mut received) = unbounded::<EngineEvent>();
    let (changed, changes) = mpsc::channel::<()>();
    let forward = events.clone();
    let engine = Engine::open(collections, move |set| {
        // The operation already happened; a UI that cannot be told must not undo or fail it.
        let _ = forward.unbounded_send(EngineEvent::Changed(set.clone()));
        let _ = changed.send(());
    })?;
    // Change sets at or below the snapshot's revision are already in it (`state::apply`).
    crate::state::init(&engine.snapshot(), cx);
    let shared = Arc::new(Shared {
        engine: Mutex::new(engine),
        flushed: AtomicBool::new(false),
        events,
    });
    cx.set_global(EngineService(Arc::clone(&shared)));

    std::thread::Builder::new()
        .name("scene-collection-saver".into())
        .spawn(move || {
            // Blocks while nothing changes, so an idle app does no work here.
            while changes.recv().is_ok() {
                std::thread::sleep(SAVE_DELAY);
                while changes.try_recv().is_ok() {}
                save(&shared);
            }
        })?;

    cx.spawn(async move |cx| {
        while let Some(event) = received.next().await {
            cx.update(|cx| dispatch(event, cx));
        }
    })
    .detach();
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;

    use streamgg_engine::Engine;

    use super::{locked, locked_now, once, within};

    #[test]
    fn work_that_takes_too_long_is_given_up_on_and_work_in_time_is_left_alone() {
        use std::sync::mpsc::channel;
        use std::time::{Duration, Instant};

        // In time: its result comes back and nobody is told, also not later.
        let (late, told) = channel();
        let limit = Duration::from_millis(50);
        assert_eq!(within(limit, move || late.send(()).unwrap(), || 7), 7);
        assert!(told.recv_timeout(Duration::from_millis(200)).is_err());

        // Too long: told at the limit, while the work is still going on.
        let (late, told) = channel();
        let started = Instant::now();
        let waited = within(
            limit,
            move || late.send(()).unwrap(),
            || {
                told.recv_timeout(Duration::from_secs(5))
                    .map(|()| started.elapsed())
            },
        );
        let waited = waited.expect("told while the work went on");
        assert!(
            waited >= limit && waited < Duration::from_secs(2),
            "{waited:?}"
        );
    }

    #[test]
    fn a_panic_under_the_engine_lock_does_not_lock_everyone_out() {
        let dir = std::env::temp_dir().join(format!("streamgg-app-poison-{}", std::process::id()));
        let lock = Mutex::new(Engine::open(&dir, |_| {}).unwrap());
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            let _engine = locked(&lock);
            panic!("an operation failed")
        }));
        std::panic::set_hook(hook);
        assert!(panicked.is_err() && lock.is_poisoned());

        // The next operation still runs, the pump still gets the engine, and so does the exit.
        assert!(locked(&lock).create_scene("After the panic").is_ok());
        assert!(locked_now(&lock).is_some(), "the pump is not shut out");
        locked(&lock).stop_media();
        assert_eq!(locked(&lock).scenes().len(), 2);

        let held = locked(&lock);
        assert!(
            locked_now(&lock).is_none(),
            "a held lock is still a held lock"
        );
        drop(held);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(media)]
    #[test]
    fn the_benchmark_starts_only_what_its_variables_ask_for() {
        use super::bench_plan;

        assert!(bench_plan(None, None, Some("software".into())).is_none());

        let (config, record, stream) = bench_plan(Some("/tmp/rec".into()), None, None).unwrap();
        assert!(record && stream.is_none() && config.hardware);
        assert_eq!(config.recording_dir, std::path::Path::new("/tmp/rec"));

        let url = "rtmp://127.0.0.1:1935/live/bench";
        let (config, record, stream) =
            bench_plan(None, Some(url.into()), Some("software".into())).unwrap();
        let stream = stream.unwrap();
        // The address is the whole path: no key is added to it.
        assert_eq!((stream.url.as_str(), stream.key.as_str()), (url, ""));
        assert!(!record && !config.hardware);
        assert!((config.video_kbps, config.constant_bitrate) == (6000, true));
    }

    #[test]
    fn the_exit_flush_saves_once_however_many_ways_the_app_ends() {
        let flushed = AtomicBool::new(false);
        let mut saves = 0;
        // The main window closing, then the app quitting; or the quit alone after Cmd+Q.
        once(&flushed, || saves += 1);
        once(&flushed, || saves += 1);
        assert_eq!(saves, 1);
    }
}
