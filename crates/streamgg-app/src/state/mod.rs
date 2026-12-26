//! UI mirrors of the engine: one gpui entity per engine domain, written only by [`apply`] from the
//! engine's change sets on the UI thread (`services::engine` forwards them), and by [`catch_up`]. Views read a mirror
//! with `EngineState::global(cx).scenes.read(cx)` and re-render when it notifies; nothing else
//! writes them, so the engine stays the one source of truth. Engine operations go through
//! `services::engine::EngineService`, never through a mirror.
//!
//! A new domain is a file here with a struct, its `new(&Snapshot)` and its `apply(&ChangeSet) ->
//! bool` (true when the set touched it), plus one line in [`init`] and one in [`apply`].

mod outputs;
mod scenes;

use gpui::{App, AppContext, Entity, Global};
use streamgg_engine::{Change, ChangeSet, Snapshot};

use crate::services::engine::EngineService;

pub use outputs::OutputMirror;
pub use scenes::SceneMirror;

/// The mirrors, as a gpui global.
pub struct EngineState {
    pub scenes: Entity<SceneMirror>,
    pub outputs: Entity<OutputMirror>,
}

impl Global for EngineState {}

impl EngineState {
    pub fn global(cx: &App) -> &Self {
        cx.global::<Self>()
    }
}

/// Creates the mirrors from the engine's state when the engine opens.
pub fn init(snapshot: &Snapshot, cx: &mut App) {
    let scenes = cx.new(|_| SceneMirror::new(snapshot));
    let outputs = cx.new(|_| OutputMirror::new(snapshot));
    cx.set_global(EngineState { scenes, outputs });
}

/// Applies one change set to every mirror; only those it touched notify their views.
pub fn apply(set: &ChangeSet, cx: &mut App) {
    let state = EngineState::global(cx);
    let (scenes, outputs) = (state.scenes.clone(), state.outputs.clone());
    scenes.update(cx, |mirror, cx| {
        if mirror.apply(set) {
            cx.notify();
        }
    });
    outputs.update(cx, |mirror, cx| {
        if mirror.apply(set) {
            cx.notify();
        }
    });
}

/// Brings the scenes' mirror to where the engine is now, for a view that changes page with what it
/// just asked of the engine: the change set comes a moment later, and the new page's first frame
/// would still show the old state. That set is then skipped by its revision.
pub fn catch_up(cx: &mut App) {
    let now = EngineService::global(cx).with(|engine| Ok(engine.snapshot()));
    let Ok(now) = now else { return };
    let set = ChangeSet {
        revision: now.revision,
        changes: vec![Change::Snapshot(Box::new(now))],
    };
    let scenes = EngineState::global(cx).scenes.clone();
    scenes.update(cx, |mirror, cx| {
        if mirror.apply(&set) {
            cx.notify();
        }
    });
}

/// Records how the last background save of the scene collection ended.
pub fn saved(error: Option<String>, cx: &mut App) {
    let scenes = EngineState::global(cx).scenes.clone();
    scenes.update(cx, |mirror, cx| {
        if mirror.save_error != error {
            mirror.save_error = error;
            cx.notify();
        }
    });
}
