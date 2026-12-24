//! Test support for the Mixer and Scenes screens: an app with an engine on a temporary folder, the
//! sources the specs use, and clicks by `debug_selector`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use gpui::{Modifiers, MouseButton, TestAppContext, VisualTestContext};
use streamgg_engine::{AudioChannel, NewSource, Settings, SourceId, SourceKind};

use crate::i18n::{self, Locale};
use crate::services::engine::EngineService;

/// An app with the engine open on a folder of its own, removed when the value is dropped.
pub struct Fixture {
    dir: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub fn setup(cx: &mut TestAppContext) -> Fixture {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "streamgg-app-screens-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    cx.update(|cx| {
        crate::app::init(cx);
        i18n::init(Locale::En, cx);
        crate::services::engine::start(dir.clone(), cx).expect("the engine opens");
    });
    Fixture { dir }
}

/// Runs one engine operation, then lets its change set reach the mirrors.
pub fn engine<T>(
    cx: &mut TestAppContext,
    operation: impl FnOnce(&mut streamgg_engine::Engine) -> Result<T, streamgg_engine::Error>,
) -> T {
    let result = cx.update(|cx| EngineService::global(cx).with(operation));
    cx.run_until_parked();
    result.expect("the engine accepts it")
}

/// [`engine`] for a test that already has a window.
pub fn engine_in<T>(
    cx: &mut VisualTestContext,
    operation: impl FnOnce(&mut streamgg_engine::Engine) -> Result<T, streamgg_engine::Error>,
) -> T {
    let result = cx.update(|_, cx| EngineService::global(cx).with(operation));
    cx.run_until_parked();
    result.expect("the engine accepts it")
}

/// A source with no scene (audio sources may be) of `kind`.
pub fn audio_source(cx: &mut TestAppContext, kind: SourceKind, name: &str) -> SourceId {
    engine(cx, |engine| {
        engine.create_source(
            None,
            NewSource {
                kind,
                name: name.into(),
                settings: Settings::new(),
                tipgg_widget: None,
            },
        )
    })
}

/// The mixer channel of `id` as the engine has it.
pub fn channel(cx: &mut VisualTestContext, id: SourceId) -> AudioChannel {
    engine_in(cx, |engine| {
        Ok(engine
            .sources()
            .iter()
            .find(|source| source.id == id)
            .and_then(|source| source.audio)
            .expect("a channel"))
    })
}

/// A selector with a number in it, as `debug_bounds` wants it (`&'static`; a test leaks a few bytes).
pub fn selector(prefix: &str, id: u32) -> &'static str {
    Box::leak(format!("{prefix}-{id}").into_boxed_str())
}

/// Clicks the element with `selector`, then lets what it asked for settle.
pub fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("no element {selector}"));
    cx.simulate_click(bounds.center(), Modifiers::none());
    cx.run_until_parked();
}

/// Whether the element with `selector` is drawn.
pub fn drawn(cx: &mut VisualTestContext, selector: &'static str) -> bool {
    cx.debug_bounds(selector).is_some()
}

/// Presses on the element with selector `from`, drags to the one with `to` and lets go there, the
/// way a person drags a row onto another.
pub fn drag(cx: &mut VisualTestContext, from: &'static str, to: &'static str) {
    let start = cx
        .debug_bounds(from)
        .unwrap_or_else(|| panic!("no element {from}"))
        .center();
    let end = cx
        .debug_bounds(to)
        .unwrap_or_else(|| panic!("no element {to}"))
        .center();
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    // The first move starts the drag; the next one is the first a drop target hears of.
    cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::none());
    // The drop target learns it is hovered when the next frame is drawn.
    for _ in 0..2 {
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
    }
    cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
}
