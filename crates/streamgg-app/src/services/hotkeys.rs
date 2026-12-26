//! Hotkeys: what a binding does, which bindings are valid, which can act on the engine right now,
//! and running one.
//!
//! Registering the bindings with the OS is `crate::platform::hotkeys`; [`init`] and [`sync`] here
//! decide what it registers (focus, typing, capturing) and dispatch what it hears. A registered key is taken away from
//! every other app, so only the bindings that can do something right now are registered: see
//! [`registrable`].

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use global_hotkey::hotkey::HotKey as Shortcut;
use gpui::{App, Global};
use gpui_component::input::{InputEvent, InputState};
use serde::{Deserialize, Serialize};
use streamgg_engine::{CanvasKind, ChangeSet, Engine, OutputState, Source, SourceId, SourceKind};

use crate::platform::hotkeys::{self as os, Flags, Mode, Registered};
use crate::services::AppHandle;
use crate::services::db::Store;
use crate::services::engine::EngineService;
use crate::services::error::ServiceError;
use crate::services::outputs;
use crate::services::platforms::broadcast;
use crate::services::settings::{SectionSettings, SettingsChanged};
use crate::services::tipgg_alerts::{self, AlertAction};
use crate::services::tipgg_auth::TipggAccountChanged;
use crate::state::EngineState;

/// What a hotkey does. A channel, scene or source is named by its engine `uuid`, which survives
/// restarts and collection switches. A binding whose target is not in the loaded collection
/// stays saved and does nothing.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum HotkeyAction {
    ToggleStream,
    ToggleRecording,
    /// Pauses the running recording, or resumes it.
    TogglePauseRecording,
    SaveClip,
    /// Saves the programme as a picture in the recording folder.
    TakeScreenshot,
    /// Unmutes the microphone (the first audio input) while held.
    PushToTalk,
    /// Mutes or unmutes the mixer channel of the source `channel`.
    ToggleMute {
        channel: String,
    },
    SwitchScene {
        scene: String,
    },
    /// Shows or hides the source's items in the scene that is on air.
    ToggleSource {
        source: String,
    },
    SkipAlert,
    ReplayLastAlert,
    ToggleAlertsPaused,
    PlayNextMediashare,
    SkipMediashare,
    /// Soundboard pad 1 to 6.
    SoundboardPad {
        pad: u8,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HotkeyBinding {
    pub action: HotkeyAction,
    /// An accelerator such as `"Ctrl+Shift+L"`, `"Alt+Enter"` or `"Num1"`.
    pub shortcut: String,
}

/// Emitted on every press and release of a bound hotkey.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HotkeyTriggered {
    pub action: HotkeyAction,
    /// False on release; only push-to-talk needs it.
    pub pressed: bool,
}

/// Emitted when the OS refused some bindings, usually because another app already holds them.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HotkeysUnavailable {
    pub actions: Vec<HotkeyAction>,
}

impl gpui::EventEmitter<HotkeyTriggered> for crate::services::ServiceEvents {}
impl gpui::EventEmitter<HotkeysUnavailable> for crate::services::ServiceEvents {}

/// Why a set of bindings was refused, so the UI can say it in the user's language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum HotkeyProblem {
    /// `shortcuts[0]` cannot be registered.
    InvalidShortcut,
    /// `shortcuts[0]` and `shortcuts[1]` are the same key.
    SameShortcut,
    /// One action has two shortcuts, `shortcuts[0]` and `shortcuts[1]`.
    ActionBoundTwice,
    /// Too many bindings, a soundboard pad or target id out of range: not something the UI sends.
    OutOfRange,
}

const MAX_BINDINGS: usize = 256;
const MAX_ID_LEN: usize = 256;
const MAX_SHORTCUT_LEN: usize = 64;

pub fn default_bindings() -> Vec<HotkeyBinding> {
    let bind = |action, shortcut: &str| HotkeyBinding {
        action,
        shortcut: shortcut.into(),
    };
    let mut bindings = vec![
        bind(HotkeyAction::ToggleStream, "Ctrl+Shift+L"),
        bind(HotkeyAction::ToggleRecording, "Ctrl+Shift+R"),
        bind(HotkeyAction::SaveClip, "Alt+C"),
        bind(HotkeyAction::SkipAlert, "Alt+S"),
        bind(HotkeyAction::ReplayLastAlert, "Alt+R"),
        bind(HotkeyAction::ToggleAlertsPaused, "Alt+P"),
        bind(HotkeyAction::PlayNextMediashare, "Alt+Enter"),
        bind(HotkeyAction::SkipMediashare, "Alt+Backspace"),
    ];
    bindings
        .extend((1..=6).map(|pad| bind(HotkeyAction::SoundboardPad { pad }, &format!("Num{pad}"))));
    bindings
}

/// Rejects invalid shortcuts, out-of-range actions and conflicts: one shortcut per action and
/// one action per shortcut (compared after parsing, so `Ctrl+M` and `Control+M` conflict).
pub fn validate(bindings: &[HotkeyBinding]) -> Result<(), ServiceError> {
    let refuse = |problem, shortcuts: &[&String]| {
        let shortcuts = shortcuts.iter().map(|&shortcut| shortcut.clone()).collect();
        Err(ServiceError::Hotkeys { problem, shortcuts })
    };
    if bindings.len() > MAX_BINDINGS {
        return refuse(HotkeyProblem::OutOfRange, &[]);
    }
    let mut actions = HashMap::new();
    let mut shortcuts = HashMap::new();
    for binding in bindings {
        if !in_range(&binding.action) {
            return refuse(HotkeyProblem::OutOfRange, &[]);
        }
        let parsed = (binding.shortcut.len() <= MAX_SHORTCUT_LEN)
            .then(|| binding.shortcut.parse::<Shortcut>().ok())
            .flatten();
        let Some(shortcut) = parsed else {
            return refuse(HotkeyProblem::InvalidShortcut, &[&binding.shortcut]);
        };
        if let Some(other) = actions.insert(&binding.action, &binding.shortcut) {
            return refuse(HotkeyProblem::ActionBoundTwice, &[&binding.shortcut, other]);
        }
        if let Some(other) = shortcuts.insert(shortcut, &binding.shortcut) {
            return refuse(HotkeyProblem::SameShortcut, &[&binding.shortcut, other]);
        }
    }
    Ok(())
}

/// Whether an action's target id and soundboard pad are in range. Control decks share the rule.
pub(crate) fn in_range(action: &HotkeyAction) -> bool {
    match action {
        HotkeyAction::ToggleMute { channel: id }
        | HotkeyAction::SwitchScene { scene: id }
        | HotkeyAction::ToggleSource { source: id } => !id.is_empty() && id.len() <= MAX_ID_LEN,
        HotkeyAction::SoundboardPad { pad } => (1..=6).contains(pad),
        _ => true,
    }
}

/// What the bindings can act on right now.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Targets {
    pub(crate) media_backend: bool,
    /// Uuids of the scenes.
    scenes: HashSet<String>,
    /// Uuids of the sources the scene on air shows: a source toggle acts only there.
    shown: HashSet<String>,
    /// Uuids of the sources with a mixer channel.
    channels: HashSet<String>,
    pub(crate) microphone: bool,
    /// On air and signed in to TipGG: only then are the alert keys taken from other apps.
    alerts: bool,
}

impl Targets {
    pub fn of(engine: &Engine) -> Self {
        let (scenes, sources) = (engine.scenes(), engine.sources());
        let on_air = scenes
            .iter()
            .filter(|scene| scene.id == engine.program_scene());
        let items = on_air.flat_map(|scene| &scene.items);
        let shown: HashSet<SourceId> = items.map(|item| item.source).collect();
        let uuids = |keep: &dyn Fn(&Source) -> bool| {
            let kept = sources.iter().filter(|source| keep(source));
            kept.map(|source| source.uuid.clone()).collect()
        };
        Self {
            media_backend: engine.media_running(),
            scenes: scenes.iter().map(|scene| scene.uuid.clone()).collect(),
            shown: uuids(&|source| shown.contains(&source.id)),
            channels: uuids(&|source| source.audio.is_some()),
            microphone: microphone(sources).is_some(),
            alerts: false,
        }
    }

    /// What the bindings can act on in the running app.
    fn now(cx: &App) -> Option<Self> {
        let targets = EngineService::global(cx).with(|engine| Ok(Self::of(engine)));
        Some(Self {
            alerts: alerts_ready(cx),
            ..targets.ok()?
        })
    }

    /// Whether a press of `action` would do something. Only such bindings are registered.
    pub(crate) fn has(&self, action: &HotkeyAction) -> bool {
        use HotkeyAction::*;
        match action {
            // Without the media backend these could only swallow the key and fail.
            ToggleStream | ToggleRecording | TogglePauseRecording | SaveClip | TakeScreenshot => {
                self.media_backend
            }
            PushToTalk => self.media_backend && self.microphone,
            ToggleMute { channel } => self.channels.contains(channel),
            SwitchScene { scene } => self.scenes.contains(scene),
            ToggleSource { source } => self.shown.contains(source),
            SkipAlert | ReplayLastAlert | ToggleAlertsPaused | SkipMediashare => self.alerts,
            // TipGG plays the next video by itself and there is no soundboard: nothing to run.
            PlayNextMediashare | SoundboardPad { .. } => false,
        }
    }
}

/// Whether the alert hotkeys work now: on air and signed in to TipGG.
pub fn alerts_ready(cx: &App) -> bool {
    EngineState::global(cx).outputs.read(cx).outputs.stream != OutputState::Idle
        && AppHandle::try_global(cx).is_some_and(tipgg_alerts::signed_in)
}

/// The microphone push-to-talk opens: the first audio input, with whether it is muted.
fn microphone(sources: &[Source]) -> Option<(SourceId, bool)> {
    let mut inputs = sources
        .iter()
        .filter(|source| source.kind == SourceKind::AudioInput);
    inputs.find_map(|source| Some((source.id, source.audio?.muted)))
}

/// The bindings to register with the OS, with their parsed shortcuts.
pub(crate) fn registrable(
    bindings: &[HotkeyBinding],
    targets: &Targets,
) -> Vec<(Shortcut, HotkeyAction)> {
    bindings
        .iter()
        .filter(|binding| targets.has(&binding.action))
        // Saved bindings were validated, so a parse failure only drops that one.
        .filter_map(|binding| Some((binding.shortcut.parse().ok()?, binding.action.clone())))
        .collect()
}

/// The microphone push-to-talk holds open, and whether it was muted before. Managed on the
/// services' [`AppHandle`]; the OS glue releases it when it unregisters a held key.
#[derive(Default)]
pub struct Talking(pub(crate) Mutex<Option<(SourceId, bool)>>);

fn poisoned<T>(_: std::sync::PoisonError<T>) -> ServiceError {
    ServiceError::internal("hotkeys lock poisoned".into())
}

/// Runs what a hotkey (or a control deck key) stands for.
pub(crate) fn dispatch(
    app: &AppHandle,
    action: &HotkeyAction,
    pressed: bool,
) -> Result<(), ServiceError> {
    use HotkeyAction::*;
    let engine = app.state::<EngineService>();
    let idle = |output: fn(&Engine) -> OutputState| {
        engine.with(|engine| Ok(output(engine) == OutputState::Idle))
    };
    match action {
        PushToTalk => {
            let microphone = engine.with(|engine| Ok(microphone(engine.sources())))?;
            let change = {
                let talking = app.state::<Talking>();
                let mut talking = talking.0.lock().map_err(poisoned)?;
                push_to_talk(&mut talking, pressed, microphone)
            };
            // shortcut: the temporary unmute is saved like any change, so a crash while the key is held leaves the mic unmuted at next launch, keep it out of the saved collection once the media backend lets push-to-talk register
            match change {
                Some((source, muted)) => Ok(engine.with(|engine| engine.set_muted(source, muted))?),
                None => Ok(()),
            }
        }
        // Everything else acts on the press alone.
        _ if !pressed => Ok(()),
        ToggleStream if idle(|engine| engine.snapshot().outputs.stream)? => {
            let choice = broadcast::Choice::New { thumbnail: None };
            if !broadcast::managed(app, &choice) {
                return outputs::start_stream(&engine, &app.state());
            }
            // The YouTube broadcast is made and bound first, as Go Live does. A key press has no
            // place to show why YouTube refused, so the stream starts either way.
            let app = app.clone();
            crate::services::handle::spawn(async move {
                if let Err(failure) = broadcast::prepare(&app, choice).await {
                    log::warn!("going live without a YouTube broadcast of its own: {failure:?}");
                }
                let started = crate::services::handle::spawn_blocking({
                    let app = app.clone();
                    move || outputs::start_stream(&app.state::<EngineService>(), &app.state())
                })
                .await;
                if !matches!(started, Ok(Ok(()))) {
                    broadcast::abandon(&app);
                    log::warn!("the stream hotkey could not start the stream");
                }
            });
            Ok(())
        }
        ToggleStream => Ok(engine.with(Engine::stop_stream)?),
        ToggleRecording if idle(|engine| engine.snapshot().outputs.recording)? => {
            outputs::start_recording(&engine, &app.state())
        }
        ToggleRecording => Ok(engine.with(Engine::stop_recording)?),
        // A press while nothing records does nothing.
        TogglePauseRecording => {
            let outputs = engine.with(|engine| Ok(engine.snapshot().outputs))?;
            match (outputs.recording, outputs.recording_paused) {
                (OutputState::Active, true) => Ok(engine.with(Engine::resume_recording)?),
                (OutputState::Active, false) => Ok(engine.with(Engine::pause_recording)?),
                _ => Ok(()),
            }
        }
        // The UI indexes the clip once the engine reports the finished file.
        SaveClip => Ok(engine.with(Engine::save_replay)?),
        // The Studio says where it went once the files are written.
        TakeScreenshot => crate::services::screenshot::take(app),
        // The Tips panel says why one failed.
        SkipAlert | ReplayLastAlert | SkipMediashare | ToggleAlertsPaused => {
            match action {
                SkipAlert => tipgg_alerts::run(app, AlertAction::Skip),
                ReplayLastAlert => tipgg_alerts::run(app, AlertAction::ReplayLast),
                SkipMediashare => tipgg_alerts::run(app, AlertAction::SkipMedia),
                _ => tipgg_alerts::toggle_paused(app),
            }
            Ok(())
        }
        _ => Ok(engine.with(|engine| press(engine, action))?),
    }
}

/// What a press of a scene, source or mute hotkey does. A target that is gone does nothing.
fn press(engine: &mut Engine, action: &HotkeyAction) -> Result<(), streamgg_engine::Error> {
    match action {
        HotkeyAction::SwitchScene { scene } => {
            let found = engine.scenes().iter().find(|found| found.uuid == *scene);
            match found.map(|scene| scene.id) {
                Some(scene) => engine.set_current_scene(scene),
                None => Ok(()),
            }
        }
        HotkeyAction::ToggleMute { channel } => {
            let found = engine.sources().iter().find(|found| found.uuid == *channel);
            match found.and_then(|source| Some((source.id, source.audio?.muted))) {
                Some((source, muted)) => engine.set_muted(source, !muted),
                None => Ok(()),
            }
        }
        HotkeyAction::ToggleSource { source } => {
            let snapshot = engine.snapshot();
            let scene = snapshot.studio.program_scene;
            let source = snapshot.sources.iter().find(|found| found.uuid == *source);
            let (Some(source), Some(on_air)) = (
                source,
                snapshot.scenes.iter().find(|found| found.id == scene),
            ) else {
                return Ok(());
            };
            let items = || on_air.items.iter().filter(|item| item.source == source.id);
            // One key, one answer: every copy of the source ends up the same on both canvases.
            let show = !items().any(|item| item.horizontal.visible);
            for item in items() {
                engine.set_item_visible(scene, item.id, CanvasKind::Horizontal, show)?;
                if snapshot.canvases.vertical.is_some() && item.vertical.is_some() {
                    engine.set_item_visible(scene, item.id, CanvasKind::Vertical, show)?;
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Push-to-talk: the press opens the microphone and remembers whether it was muted, the release
/// mutes it again only if the press opened it. Returns the mute change to make, if any.
pub(crate) fn push_to_talk(
    talking: &mut Option<(SourceId, bool)>,
    pressed: bool,
    microphone: Option<(SourceId, bool)>,
) -> Option<(SourceId, bool)> {
    if !pressed {
        // A microphone that was already open stays as the user leaves it, even muted in the mixer.
        return talking.take().filter(|&(_, was_muted)| was_muted);
    }
    // The OS may repeat the press while the key is held; only the first one counts.
    if talking.is_some() {
        return None;
    }
    *talking = microphone;
    microphone
        .filter(|&(_, muted)| muted)
        .map(|(source, _)| (source, false))
}

/// Mutes the microphone again if push-to-talk holds it open. Called before the last save on quit,
/// whose release never arrives.
pub fn release_push_to_talk(cx: &mut App) {
    let Some(talking) = AppHandle::try_global(cx).and_then(|app| app.try_state::<Talking>()) else {
        return;
    };
    let change = match talking.0.lock() {
        Ok(mut talking) => push_to_talk(&mut talking, false, None),
        Err(_) => None,
    };
    if let Some((source, muted)) = change {
        let _ = EngineService::global(cx).with(|engine| engine.set_muted(source, muted));
    }
}

/// The OS registration and what decides it. On the UI thread, which is the main thread: both
/// systems register there, and that serialises re-registrations.
struct Runtime {
    /// `None` when the OS would not open a registration; hotkeys then never fire.
    registered: Option<Registered<HotkeyAction>>,
    flags: Flags,
    /// What the registered bindings were chosen for; `None` until the first registration.
    targets: Option<Targets>,
}

impl Global for Runtime {}

/// Registers the saved bindings, dispatches their presses, and follows what decides whether they
/// are registered: Settings › Hotkeys, the engine's scenes and sources, the windows' focus and the
/// app's text fields. Call before the main window opens, after the services started.
pub fn init(cx: &mut App) {
    let registered = Registered::new()
        .inspect_err(|error| log::warn!("global hotkeys are unavailable: {error}"))
        .ok();
    cx.set_global(Runtime {
        registered,
        flags: Flags::default(),
        targets: None,
    });
    os::listen(on_hotkey, cx);
    os::follow_focus(
        |focused, cx| {
            if focused && let Some(app) = AppHandle::try_global(cx) {
                crate::services::platforms::on_focus(app);
            }
            set_flag(cx, |flags| flags.window_focused = focused);
        },
        cx,
    );
    // A text field of the app has the keyboard: "ignore while typing" steps hotkeys aside.
    cx.observe_new::<InputState>(|_, _, cx| {
        cx.subscribe_self(|_, event: &InputEvent, cx| match event {
            InputEvent::Focus => set_flag(cx, |flags| flags.typing = true),
            InputEvent::Blur => set_flag(cx, |flags| flags.typing = false),
            _ => {}
        })
        .detach();
    })
    .detach();
    if let Some(events) = AppHandle::try_global(cx).map(|app| app.events().clone()) {
        cx.subscribe(&events, |_, event: &SettingsChanged, cx| {
            if matches!(event.0, SectionSettings::Hotkeys(_)) {
                sync(cx);
            }
        })
        .detach();
        cx.subscribe(&events, |_, _: &TipggAccountChanged, cx| follow(cx))
            .detach();
    }
    sync(cx);
}

/// A registered key was pressed or released.
fn on_hotkey(id: u32, pressed: bool, cx: &mut App) {
    let action = cx
        .try_global::<Runtime>()
        .and_then(|runtime| runtime.registered.as_ref()?.action(id));
    let (Some(action), Some(app)) = (action, AppHandle::try_global(cx).cloned()) else {
        return;
    };
    if let Err(error) = dispatch(&app, &action, pressed) {
        // shortcut: a hotkey that fails is silent apart from the log; show it once the UI has a place for it
        log::warn!("the hotkey {action:?} failed: {error}");
    }
    app.emit(HotkeyTriggered { action, pressed });
}

/// The user starts or stops recording a shortcut in Settings: its key must reach the app.
pub fn set_capturing(capturing: bool, cx: &mut App) {
    set_flag(cx, |flags| flags.capturing = capturing);
}

/// Applies a focus, typing or capturing change, and re-registers only when that turns hotkeys on
/// or off.
fn set_flag(cx: &mut App, update: impl FnOnce(&mut Flags)) {
    let Some(mode) = mode(cx) else { return };
    if !cx.has_global::<Runtime>() {
        return;
    }
    let runtime = cx.global_mut::<Runtime>();
    if os::change(mode, &mut runtime.flags, update) {
        sync(cx);
    }
}

fn mode(cx: &App) -> Option<Mode> {
    let settings = AppHandle::try_global(cx)?
        .state::<Store>()
        .hotkey_settings()
        .ok()?;
    Some(Mode {
        while_game_focused: settings.while_game_focused,
        ignore_while_typing: settings.ignore_while_typing,
    })
}

/// Re-registers the saved bindings that can act on something, or none while hotkeys are
/// suspended, and tells the UI which the OS refused.
pub fn sync(cx: &mut App) {
    let Some(app) = AppHandle::try_global(cx).cloned() else {
        return;
    };
    if cx.try_global::<Runtime>().is_none() {
        return;
    }
    let settings = match app.state::<Store>().hotkey_settings() {
        Ok(settings) => settings,
        Err(error) => return log::warn!("hotkeys were not registered: {error}"),
    };
    let Some(targets) = Targets::now(cx) else {
        return;
    };
    let mode = Mode {
        while_game_focused: settings.while_game_focused,
        ignore_while_typing: settings.ignore_while_typing,
    };
    let runtime = cx.global::<Runtime>();
    let bindings = if os::is_active(mode, runtime.flags) {
        registrable(&settings.bindings, &targets)
    } else {
        Vec::new()
    };
    // The release of a key that is unregistered while held never arrives, and the microphone
    // must not stay open because of it.
    release_push_to_talk(cx);
    let runtime = cx.global_mut::<Runtime>();
    let Some(registered) = runtime.registered.as_mut() else {
        return;
    };
    match registered.sync(bindings) {
        Ok(refused) => {
            runtime.targets = Some(targets);
            // Sent every time, so an empty list tells the UI that earlier refusals are resolved.
            app.emit(HotkeysUnavailable { actions: refused });
        }
        // Nothing stays registered; the targets stay stale, so the next engine change retries.
        Err(error) => log::warn!("hotkeys were not registered: {error}"),
    }
}

/// Called on the UI thread after each engine change set (`services::engine_changed`):
/// re-registers when the bindings were chosen for something else than what the engine has now (a
/// collection was switched, a scene or source came or went, the media backend started, the stream
/// started or ended).
pub fn engine_changed(_set: &ChangeSet, cx: &mut App) {
    follow(cx);
}

fn follow(cx: &mut App) {
    let Some(runtime) = cx.try_global::<Runtime>() else {
        return;
    };
    let Some(targets) = Targets::now(cx) else {
        return;
    };
    if runtime.targets.as_ref() != Some(&targets) {
        sync(cx);
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    use streamgg_engine::NewSource;

    use super::*;

    fn binding(action: HotkeyAction, shortcut: &str) -> HotkeyBinding {
        HotkeyBinding {
            action,
            shortcut: shortcut.into(),
        }
    }

    /// An engine on a scene collections directory that is removed when the test ends.
    struct Studio {
        engine: Engine,
        dir: PathBuf,
    }

    impl Drop for Studio {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// One scene showing a camera, a second empty scene, and a microphone no scene shows.
    fn studio() -> Studio {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let unique = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "streamgg-hotkeys-test-{}-{unique}",
            std::process::id()
        ));
        let mut engine = Engine::open(&dir, |_| {}).unwrap();
        let main = engine.scenes()[0].id;
        let source = |kind, name: &str| NewSource {
            kind,
            name: name.into(),
            settings: Default::default(),
            tipgg_widget: None,
        };
        engine
            .create_source(Some(main), source(SourceKind::Camera, "Camera"))
            .unwrap();
        engine
            .create_source(None, source(SourceKind::AudioInput, "Mic"))
            .unwrap();
        engine.create_scene("Break").unwrap();
        Studio { engine, dir }
    }

    fn uuid(engine: &Engine, name: &str) -> String {
        let scenes = engine
            .scenes()
            .iter()
            .map(|scene| (&scene.name, &scene.uuid));
        let sources = engine
            .sources()
            .iter()
            .map(|source| (&source.name, &source.uuid));
        let found = scenes.chain(sources).find(|(found, _)| *found == name);
        found
            .unwrap_or_else(|| panic!("nothing named {name}"))
            .1
            .clone()
    }

    fn switch_scene(engine: &Engine, name: &str) -> HotkeyAction {
        HotkeyAction::SwitchScene {
            scene: uuid(engine, name),
        }
    }

    fn toggle_source(engine: &Engine, name: &str) -> HotkeyAction {
        HotkeyAction::ToggleSource {
            source: uuid(engine, name),
        }
    }

    fn toggle_mute(engine: &Engine, name: &str) -> HotkeyAction {
        HotkeyAction::ToggleMute {
            channel: uuid(engine, name),
        }
    }

    #[test]
    fn targets_are_what_the_loaded_collection_has() {
        let mut studio = studio();
        let engine = &mut studio.engine;
        let (camera, mic) = (toggle_source(engine, "Camera"), toggle_mute(engine, "Mic"));
        let scene = switch_scene(engine, "Break");

        let targets = Targets::of(engine);
        assert!(targets.has(&scene) && targets.has(&camera) && targets.has(&mic));
        // A microphone no scene shows has nothing to hide, and a camera has no mixer channel.
        assert!(!targets.has(&toggle_source(engine, "Mic")));
        assert!(!targets.has(&toggle_mute(engine, "Camera")));
        assert!(targets.microphone);
        assert!(!targets.media_backend, "no media backend was started");

        // Moving or hiding things is not a new target; removing one is.
        engine.set_muted(engine.sources()[1].id, true).unwrap();
        assert_eq!(Targets::of(engine), targets);
        engine.remove_source(engine.sources()[0].id).unwrap();
        assert!(!Targets::of(engine).has(&camera));

        // Another collection has other scenes and sources: every old target is gone.
        engine.create_collection("Other", "Scene").unwrap();
        let other = Targets::of(engine);
        assert!(!other.has(&scene) && !other.has(&mic) && !other.microphone);
    }

    #[test]
    fn only_bindings_that_can_act_are_registered() {
        let mut studio = studio();
        let engine = &studio.engine;
        let bindings = [
            binding(HotkeyAction::ToggleStream, "Ctrl+Shift+L"),
            binding(HotkeyAction::ToggleRecording, "Ctrl+Shift+R"),
            binding(HotkeyAction::SaveClip, "Alt+C"),
            binding(HotkeyAction::PushToTalk, "F9"),
            binding(toggle_mute(engine, "Mic"), "Ctrl+M"),
            // The id form bindings had before uuids: it names nothing, so it stays inert.
            binding(
                HotkeyAction::ToggleMute {
                    channel: "microphone".into(),
                },
                "Ctrl+N",
            ),
            binding(switch_scene(engine, "Break"), "F1"),
            binding(
                HotkeyAction::SwitchScene {
                    scene: "a scene of another collection".into(),
                },
                "F2",
            ),
            binding(toggle_source(engine, "Camera"), "F3"),
            binding(HotkeyAction::SkipAlert, "Alt+S"),
            binding(HotkeyAction::SoundboardPad { pad: 1 }, "Num1"),
        ];
        let registered = |targets: &Targets| -> Vec<String> {
            let shortcuts = registrable(&bindings, targets);
            let saved = |action: &HotkeyAction| {
                let found = bindings.iter().find(|binding| binding.action == *action);
                found.unwrap().shortcut.clone()
            };
            shortcuts.iter().map(|(_, action)| saved(action)).collect()
        };

        let targets = Targets::of(engine);
        assert_eq!(registered(&targets), ["Ctrl+M", "F1", "F3"]);

        // On air with TipGG the alert key joins; the soundboard has nothing to run.
        let on_air = Targets {
            alerts: true,
            ..Targets::of(engine)
        };
        assert_eq!(registered(&on_air), ["Ctrl+M", "F1", "F3", "Alt+S"]);

        // With a media backend the output hotkeys and push-to-talk join.
        let with_media = Targets {
            media_backend: true,
            ..targets
        };
        assert_eq!(
            registered(&with_media),
            [
                "Ctrl+Shift+L",
                "Ctrl+Shift+R",
                "Alt+C",
                "F9",
                "Ctrl+M",
                "F1",
                "F3"
            ]
        );
        let no_microphone = Targets {
            microphone: false,
            ..with_media
        };
        assert!(!no_microphone.has(&HotkeyAction::PushToTalk));

        // A fresh install must not take a single key away from other apps.
        assert!(registrable(&default_bindings(), &Targets::default()).is_empty());

        // The camera is only in "Scene": with "Break" on air its key could do nothing, so it is
        // not taken from other apps, and the scene switch is a new target.
        let on_air = Targets::of(&studio.engine);
        let other = studio.engine.scenes()[1].id;
        studio.engine.set_current_scene(other).unwrap();
        let off_air = Targets::of(&studio.engine);
        assert_ne!(off_air, on_air);
        assert_eq!(registered(&off_air), ["Ctrl+M", "F1"]);
    }

    #[test]
    fn a_press_switches_scenes_mutes_channels_and_hides_sources() {
        let mut studio = studio();
        let engine = &mut studio.engine;
        let scene = |engine: &Engine| engine.snapshot().studio.program_scene;
        let (main, other) = (engine.scenes()[0].id, engine.scenes()[1].id);
        let visible = |engine: &Engine| engine.scenes()[0].items[0].horizontal.visible;
        let muted = |engine: &Engine| engine.sources()[1].audio.unwrap().muted;
        let (camera, mic) = (toggle_source(engine, "Camera"), toggle_mute(engine, "Mic"));

        press(engine, &camera).unwrap();
        assert!(!visible(engine));
        press(engine, &camera).unwrap();
        assert!(visible(engine));

        press(engine, &mic).unwrap();
        assert!(muted(engine));
        press(engine, &mic).unwrap();
        assert!(!muted(engine));

        press(engine, &switch_scene(engine, "Break")).unwrap();
        assert_eq!(scene(engine), other);
        // The camera is not in the scene on air: its key does nothing there.
        press(engine, &camera).unwrap();
        assert!(visible(engine));
        press(engine, &switch_scene(engine, "Scene")).unwrap();
        assert_eq!(scene(engine), main);

        // A target that is gone is not an error, and nothing changes.
        let revision = engine.revision();
        let gone = HotkeyAction::SwitchScene {
            scene: "gone".into(),
        };
        press(engine, &gone).unwrap();
        assert_eq!(engine.revision(), revision);
    }

    #[test]
    fn a_source_toggle_keeps_both_canvases_in_step() {
        let mut studio = studio();
        let engine = &mut studio.engine;
        engine.set_vertical_canvas(true);
        press(engine, &toggle_source(engine, "Camera")).unwrap();
        let item = &engine.scenes()[0].items[0];
        assert!(!item.horizontal.visible && !item.vertical.unwrap().visible);
    }

    #[test]
    fn push_to_talk_opens_the_microphone_while_held_and_puts_it_back() {
        let mic = SourceId(7);
        let mut talking = None;

        // Muted before: unmuted on the press, muted again on the release.
        assert_eq!(
            push_to_talk(&mut talking, true, Some((mic, true))),
            Some((mic, false))
        );
        // A repeated press while held must not forget that it was muted.
        assert_eq!(push_to_talk(&mut talking, true, Some((mic, false))), None);
        assert_eq!(push_to_talk(&mut talking, false, None), Some((mic, true)));
        assert_eq!(push_to_talk(&mut talking, false, None), None);

        // Open before: the press changes nothing, and the release leaves it as the user left it,
        // even after muting it in the mixer while holding the key.
        assert_eq!(push_to_talk(&mut talking, true, Some((mic, false))), None);
        assert_eq!(push_to_talk(&mut talking, true, Some((mic, true))), None);
        assert_eq!(push_to_talk(&mut talking, false, None), None);

        // No microphone: nothing to do, and nothing to restore.
        assert_eq!(push_to_talk(&mut talking, true, None), None);
        assert_eq!(push_to_talk(&mut talking, false, None), None);
    }

    #[test]
    fn defaults_are_valid() {
        validate(&default_bindings()).unwrap();
    }

    #[test]
    fn same_shortcut_spelled_differently_is_a_conflict() {
        let error = validate(&[
            binding(HotkeyAction::SaveClip, "Ctrl+M"),
            binding(HotkeyAction::SkipAlert, "control+m"),
        ])
        .unwrap_err();
        assert!(matches!(
            error,
            ServiceError::Hotkeys { problem: HotkeyProblem::SameShortcut, shortcuts }
                if shortcuts == ["control+m", "Ctrl+M"]
        ));
    }

    #[test]
    fn one_shortcut_per_action() {
        assert!(
            validate(&[
                binding(HotkeyAction::SaveClip, "Alt+C"),
                binding(HotkeyAction::SaveClip, "Alt+X"),
            ])
            .is_err()
        );
        // The same kind with different targets is fine.
        validate(&[
            binding(HotkeyAction::SwitchScene { scene: "a".into() }, "F1"),
            binding(HotkeyAction::SwitchScene { scene: "b".into() }, "F2"),
        ])
        .unwrap();
    }

    #[test]
    fn rejects_bad_shortcuts_and_targets() {
        for bad in [
            vec![binding(HotkeyAction::SaveClip, "Ctrl+")],
            vec![binding(HotkeyAction::SaveClip, "Hyper+Q")],
            vec![binding(HotkeyAction::SoundboardPad { pad: 7 }, "Num7")],
            vec![binding(
                HotkeyAction::SwitchScene { scene: "".into() },
                "F1",
            )],
        ] {
            assert!(validate(&bad).is_err(), "{bad:?}");
        }
    }
}
