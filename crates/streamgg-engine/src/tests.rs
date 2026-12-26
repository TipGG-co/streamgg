//! Tests of the engine as the shell uses it: operations in, change sets and snapshots out.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value, json};

use crate::*;

/// A scene collections directory that is removed when the test ends.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let unique = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "streamgg-engine-test-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

type Changes = Arc<Mutex<Vec<ChangeSet>>>;

fn open(dir: &Path) -> (Engine, Changes) {
    let changes = Changes::default();
    let sink = changes.clone();
    let engine = Engine::open(dir, move |set| sink.lock().unwrap().push(set.clone())).unwrap();
    (engine, changes)
}

fn engine() -> (Engine, Changes, TempDir) {
    let dir = TempDir::new();
    let (engine, changes) = open(&dir.0);
    (engine, changes, dir)
}

/// The changes of the most recent operation.
fn last(changes: &Changes) -> Vec<Change> {
    changes.lock().unwrap().last().unwrap().changes.clone()
}

fn settings(value: Value) -> Settings {
    value.as_object().cloned().unwrap()
}

fn new_source(kind: SourceKind, name: &str) -> NewSource {
    NewSource {
        kind,
        name: name.into(),
        settings: Map::new(),
        tipgg_widget: None,
    }
}

fn new_filter(kind: FilterKind, name: &str) -> NewFilter {
    NewFilter {
        kind,
        name: name.into(),
        settings: Map::new(),
    }
}

fn plugin(kind: FilterKind, name: &str, path: &str) -> NewFilter {
    NewFilter {
        settings: settings(json!({ "plugin_path": path })),
        ..new_filter(kind, name)
    }
}

fn first_scene(engine: &Engine) -> SceneId {
    engine.snapshot().scenes[0].id
}

fn scene_names(engine: &Engine) -> Vec<String> {
    let scenes = engine.snapshot().scenes;
    scenes.into_iter().map(|scene| scene.name).collect()
}

fn source<'a>(snapshot: &'a Snapshot, name: &str) -> &'a Source {
    let found = snapshot.sources.iter().find(|source| source.name == name);
    found.unwrap_or_else(|| panic!("no source named {name}"))
}

fn scene<'a>(snapshot: &'a Snapshot, name: &str) -> &'a Scene {
    let found = snapshot.scenes.iter().find(|scene| scene.name == name);
    found.unwrap_or_else(|| panic!("no scene named {name}"))
}

/// The names of the sources a scene shows, front first.
fn item_names(snapshot: &Snapshot, scene_name: &str) -> Vec<String> {
    let items = &scene(snapshot, scene_name).items;
    let name = |item: &SceneItem| {
        let source = snapshot.sources.iter().find(|s| s.id == item.source);
        source.unwrap().name.clone()
    };
    items.iter().map(name).collect()
}

fn item<'a>(snapshot: &'a Snapshot, scene_name: &str, source_name: &str) -> &'a SceneItem {
    let id = source(snapshot, source_name).id;
    let items = &scene(snapshot, scene_name).items;
    items.iter().find(|item| item.source == id).unwrap()
}

fn scale_at(x: f64, y: f64, scale: f64) -> Transform {
    Transform {
        x,
        y,
        rotation: 0.0,
        sizing: Sizing::Scale { x: scale, y: scale },
        flip_horizontal: false,
        flip_vertical: false,
    }
}

fn box_at(x: f64, y: f64, width: f64, height: f64) -> Transform {
    Transform {
        x,
        y,
        rotation: 0.0,
        sizing: Sizing::Box {
            width,
            height,
            fit: Fit::Contain,
        },
        flip_horizontal: false,
        flip_vertical: false,
    }
}

fn has_note(notes: &[ImportNote], kind: ImportNoteKind, subject: &str, detail: &str) -> bool {
    notes.contains(&ImportNote {
        kind,
        subject: subject.into(),
        detail: detail.into(),
    })
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

/// A snapshot with session ids replaced by names, so two engines can be compared.
fn shape(snapshot: &Snapshot) -> Value {
    let source_name = |id: SourceId| &snapshot.sources.iter().find(|s| s.id == id).unwrap().name;
    let scene_name = |id: SceneId| &snapshot.scenes.iter().find(|s| s.id == id).unwrap().name;
    let scenes: Vec<Value> = snapshot
        .scenes
        .iter()
        .map(|scene| {
            let items: Vec<Value> = scene
                .items
                .iter()
                .map(|item| {
                    json!({
                        "id": item.id,
                        "source": source_name(item.source),
                        "locked": item.locked,
                        "horizontal": item.horizontal,
                        "vertical": item.vertical,
                    })
                })
                .collect();
            json!({ "name": scene.name, "items": items })
        })
        .collect();
    let sources: Vec<Value> = snapshot
        .sources
        .iter()
        .map(|source| {
            let filters: Vec<Value> = source
                .filters
                .iter()
                .map(|filter| {
                    json!([
                        filter.name,
                        filter.kind,
                        filter.obs_id,
                        filter.enabled,
                        filter.settings
                    ])
                })
                .collect();
            json!({
                "name": source.name,
                "kind": source.kind,
                "obsId": source.obs_id,
                "widget": source.tipgg_widget,
                "settings": source.settings,
                "audio": source.audio,
                "filters": filters,
            })
        })
        .collect();
    json!({
        "scenes": scenes,
        "sources": sources,
        "program": scene_name(snapshot.studio.program_scene),
        "preview": snapshot.studio.preview_scene.map(scene_name),
        "transition": snapshot.studio.transition,
        "quick_transitions": snapshot.studio.quick_transitions,
        "canvases": snapshot.canvases,
        "outputs": snapshot.outputs,
    })
}

// ---------------------------------------------------------------------------------------------
// Scenes
// ---------------------------------------------------------------------------------------------

#[test]
fn a_new_engine_has_one_scene_on_air_and_no_media_backend_until_one_starts() {
    let (engine, changes, _dir) = engine();
    let snapshot = engine.snapshot();

    assert_eq!(scene_names(&engine), ["Scene"]);
    assert_eq!(snapshot.studio.program_scene, snapshot.scenes[0].id);
    assert_eq!(snapshot.studio.preview_scene, None);
    assert_eq!(snapshot.canvases.vertical, None);
    assert!(!snapshot.media_backend);
    assert!(snapshot.unavailable_sources.is_empty());
    assert_eq!(snapshot.collections.list.len(), 1);
    assert_eq!(snapshot.collections.active, snapshot.collections.list[0].id);
    assert!(changes.lock().unwrap().is_empty());
}

#[test]
fn scenes_keep_the_order_they_are_given() {
    let (mut engine, changes, _dir) = engine();
    let a = first_scene(&engine);
    let b = engine.create_scene("  Gameplay ").unwrap();
    let c = engine.create_scene("Ending").unwrap();
    assert_eq!(scene_names(&engine), ["Scene", "Gameplay", "Ending"]);

    engine.move_scene(c, 0).unwrap();
    assert_eq!(scene_names(&engine), ["Ending", "Scene", "Gameplay"]);
    assert_eq!(last(&changes), [Change::SceneOrder(vec![c, a, b])]);

    let copy = engine.duplicate_scene(a).unwrap();
    assert_eq!(
        scene_names(&engine),
        ["Ending", "Scene", "Scene 2", "Gameplay"]
    );
    assert_eq!(last(&changes)[1], Change::SceneOrder(vec![c, a, copy, b]));

    assert!(matches!(engine.move_scene(a, 4), Err(Error::Invalid(_))));
    assert!(matches!(
        engine.move_scene(SceneId(999), 0),
        Err(Error::NotFound(_))
    ));
}

/// The mixer lists its channels in the order of the sources, and that order comes back after a
/// restart, global audio sources (stored apart from the file's `sources`) included.
#[test]
fn sources_keep_the_order_they_are_moved_to_across_a_restart() {
    let (mut engine, changes, dir) = engine();
    let scene = first_scene(&engine);
    let names = |engine: &Engine| -> Vec<String> {
        engine.sources().iter().map(|s| s.name.clone()).collect()
    };
    let music = engine
        .create_source(Some(scene), new_source(SourceKind::AudioInput, "Music"))
        .unwrap();
    engine
        .set_global_audio(GlobalAudio::Desktop, Some("default"))
        .unwrap();
    let desktop = engine.sources()[1].id;
    assert_eq!(names(&engine), ["Music", "Desktop Audio"]);

    engine.move_source(desktop, 0).unwrap();
    assert_eq!(names(&engine), ["Desktop Audio", "Music"]);
    assert_eq!(last(&changes), [Change::SourceOrder(vec![desktop, music])]);
    assert!(matches!(
        engine.move_source(music, 2),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        engine.move_source(SourceId(999), 0),
        Err(Error::NotFound(_))
    ));

    engine.save().unwrap();
    drop(engine);
    let (engine, _) = open(&dir.0);
    assert_eq!(names(&engine), ["Desktop Audio", "Music"]);
}

/// Monitoring the stream mix is the session's, not the collection's: it is announced, and off
/// again after a restart.
#[test]
fn monitoring_the_stream_mix_is_announced_and_not_saved() {
    let (mut engine, changes, dir) = engine();
    assert!(!engine.snapshot().stream_mix_monitored);
    engine.set_stream_mix_monitored(true);
    assert_eq!(last(&changes), [Change::StreamMixMonitored(true)]);
    assert!(engine.snapshot().stream_mix_monitored);
    // Asking again for what it is changes nothing.
    let sets = changes.lock().unwrap().len();
    engine.set_stream_mix_monitored(true);
    assert_eq!(changes.lock().unwrap().len(), sets);

    engine.save().unwrap();
    drop(engine);
    let (engine, _) = open(&dir.0);
    assert!(!engine.snapshot().stream_mix_monitored);
}

#[test]
fn names_are_unique_across_scenes_and_sources() {
    let (mut engine, changes, _dir) = engine();
    let scene = first_scene(&engine);
    let camera = engine
        .create_source(Some(scene), new_source(SourceKind::Camera, "Camera"))
        .unwrap();
    let before = changes.lock().unwrap().len();

    assert!(matches!(
        engine.create_scene("Camera"),
        Err(Error::NameTaken(_))
    ));
    assert!(matches!(
        engine.rename_scene(scene, "Camera"),
        Err(Error::NameTaken(_))
    ));
    assert!(matches!(
        engine.rename_source(camera, "Scene"),
        Err(Error::NameTaken(_))
    ));
    assert!(matches!(engine.create_scene("   "), Err(Error::Invalid(_))));
    // A failed operation reports nothing.
    assert_eq!(changes.lock().unwrap().len(), before);

    // Renaming to the name it already has is not a conflict, and not a change.
    engine.rename_scene(scene, "Scene").unwrap();
    assert_eq!(changes.lock().unwrap().len(), before);

    engine.rename_source(camera, "Face cam").unwrap();
    engine.rename_scene(scene, "Camera").unwrap();
    assert_eq!(scene_names(&engine), ["Camera"]);
}

#[test]
fn deleting_the_scene_on_air_hands_over_to_its_neighbour() {
    let (mut engine, changes, _dir) = engine();
    let a = first_scene(&engine);
    let b = engine.create_scene("B").unwrap();
    let c = engine.create_scene("C").unwrap();
    engine.set_current_scene(b).unwrap();
    engine.set_studio_mode(true);
    assert_eq!(engine.snapshot().studio.preview_scene, Some(b));

    engine.delete_scene(b).unwrap();
    let studio = engine.snapshot().studio;
    assert_eq!(studio.program_scene, c);
    assert_eq!(studio.preview_scene, Some(c));
    // The new current scene is announced before the old one disappears.
    assert_eq!(
        last(&changes),
        [Change::Studio(studio), Change::SceneRemoved(b)]
    );

    // Deleting the last scene in the list falls back to the one before it.
    engine.delete_scene(c).unwrap();
    assert_eq!(engine.snapshot().studio.program_scene, a);

    assert!(matches!(engine.delete_scene(a), Err(Error::LastScene)));
    assert_eq!(scene_names(&engine), ["Scene"]);
}

#[test]
fn deleting_a_scene_removes_only_the_sources_nothing_else_shows() {
    let (mut engine, changes, _dir) = engine();
    let a = first_scene(&engine);
    let b = engine.create_scene("B").unwrap();
    let shared = engine
        .create_source(Some(a), new_source(SourceKind::Camera, "Camera"))
        .unwrap();
    engine.add_item(b, shared).unwrap();
    let only_b = engine
        .create_source(Some(b), new_source(SourceKind::Image, "Logo"))
        .unwrap();
    let mic = engine
        .create_source(None, new_source(SourceKind::AudioInput, "Mic"))
        .unwrap();

    engine.delete_scene(b).unwrap();

    assert_eq!(
        last(&changes),
        [Change::SceneRemoved(b), Change::SourceRemoved(only_b)]
    );
    let left: Vec<SourceId> = engine.snapshot().sources.iter().map(|s| s.id).collect();
    assert_eq!(left, [shared, mic]);
}

#[test]
fn studio_mode_prepares_a_scene_before_it_goes_on_air() {
    let (mut engine, _changes, _dir) = engine();
    let a = first_scene(&engine);
    let b = engine.create_scene("B").unwrap();

    assert!(matches!(engine.transition(), Err(Error::NotInStudioMode)));

    engine.set_studio_mode(true);
    engine.set_current_scene(b).unwrap();
    let studio = engine.snapshot().studio;
    assert_eq!((studio.program_scene, studio.preview_scene), (a, Some(b)));

    engine.transition().unwrap();
    assert_eq!(engine.snapshot().studio.program_scene, b);

    engine.set_studio_mode(false);
    engine.set_current_scene(a).unwrap();
    let studio = engine.snapshot().studio;
    assert_eq!((studio.program_scene, studio.preview_scene), (a, None));

    let stinger = Transition {
        kind: TransitionKind::Stinger,
        duration_ms: 400,
        settings: settings(json!({ "path": "/stinger.webm" })),
    };
    engine.set_transition(stinger.clone());
    assert_eq!(engine.snapshot().studio.transition, stinger);
}

/// Studio mode is part of the scene collection: a session that ends in it starts in it again,
/// with the same programme and preview scenes (the UI opens the studio mode screen for it), and
/// one that left it starts with the programme as the only scene.
#[test]
fn studio_mode_comes_back_as_the_last_session_left_it() {
    let (mut engine, _changes, dir) = engine();
    let b = engine.create_scene("B").unwrap();
    let c = engine.create_scene("C").unwrap();
    engine.set_studio_mode(true);
    engine.set_current_scene(b).unwrap();
    engine.transition().unwrap();
    engine.set_current_scene(c).unwrap();
    engine.save().unwrap();
    drop(engine);

    let (mut engine, _) = open(&dir.0);
    let studio = engine.snapshot().studio;
    assert_eq!((studio.program_scene, studio.preview_scene), (b, Some(c)));

    engine.set_studio_mode(false);
    engine.save().unwrap();
    drop(engine);

    let (engine, _) = open(&dir.0);
    let studio = engine.snapshot().studio;
    assert_eq!((studio.program_scene, studio.preview_scene), (b, None));
}

// ---------------------------------------------------------------------------------------------
// Sources and items
// ---------------------------------------------------------------------------------------------

#[test]
fn a_new_source_goes_to_the_front_and_fills_the_canvas() {
    let (mut engine, changes, _dir) = engine();
    let scene = first_scene(&engine);
    let game = engine
        .create_source(Some(scene), new_source(SourceKind::Game, "Game"))
        .unwrap();
    let camera = engine
        .create_source(Some(scene), new_source(SourceKind::Camera, "Camera"))
        .unwrap();

    let snapshot = engine.snapshot();
    assert_eq!(item_names(&snapshot, "Scene"), ["Camera", "Game"]);
    let front = &snapshot.scenes[0].items[0];
    assert_eq!(front.source, camera);
    assert_eq!(
        front.horizontal,
        Placement {
            visible: true,
            transform: box_at(0.0, 0.0, 1920.0, 1080.0),
        }
    );
    assert_eq!(front.vertical, None);
    // The source is announced before the scene that shows it.
    assert!(matches!(
        &last(&changes)[..],
        [Change::Source(source), Change::Scene(_)] if source.id == camera
    ));

    let back = snapshot.scenes[0].items[1].id;
    engine.move_item(scene, back, 0).unwrap();
    assert_eq!(item_names(&engine.snapshot(), "Scene"), ["Game", "Camera"]);
    assert_eq!(engine.snapshot().scenes[0].items[0].source, game);
}

#[test]
fn items_can_be_hidden_locked_moved_and_resized() {
    let (mut engine, _changes, _dir) = engine();
    let scene = first_scene(&engine);
    engine
        .create_source(Some(scene), new_source(SourceKind::Camera, "Camera"))
        .unwrap();
    let item = engine.snapshot().scenes[0].items[0].id;

    engine.set_item_locked(scene, item, true).unwrap();
    engine
        .set_item_visible(scene, item, CanvasKind::Horizontal, false)
        .unwrap();
    let transform = Transform {
        rotation: 90.0,
        ..box_at(700.0, 97.0, 518.0, 205.0)
    };
    engine
        .set_item_transform(scene, item, CanvasKind::Horizontal, transform)
        .unwrap();

    let stored = engine.snapshot().scenes[0].items[0].clone();
    assert!(stored.locked);
    assert_eq!(
        stored.horizontal,
        Placement {
            visible: false,
            transform,
        }
    );

    for broken in [
        box_at(0.0, 0.0, 0.0, 100.0),
        box_at(f64::NAN, 0.0, 100.0, 100.0),
        scale_at(0.0, 0.0, 0.0),
    ] {
        let result = engine.set_item_transform(scene, item, CanvasKind::Horizontal, broken);
        assert!(matches!(result, Err(Error::Invalid(_))));
    }
    assert!(matches!(
        engine.set_item_locked(scene, ItemId(99), true),
        Err(Error::NotFound(_))
    ));
}

#[test]
fn a_source_lives_as_long_as_a_scene_shows_it() {
    let (mut engine, changes, _dir) = engine();
    let a = first_scene(&engine);
    let b = engine.create_scene("B").unwrap();
    let camera = engine
        .create_source(Some(a), new_source(SourceKind::Camera, "Camera"))
        .unwrap();
    let in_b = engine.add_item(b, camera).unwrap();
    let in_a = engine.snapshot().scenes[0].items[0].id;

    engine.remove_item(a, in_a).unwrap();
    assert_eq!(engine.snapshot().sources.len(), 1);

    engine.remove_item(b, in_b).unwrap();
    assert!(engine.snapshot().sources.is_empty());
    assert!(matches!(
        &last(&changes)[..],
        [Change::Scene(_), Change::SourceRemoved(id)] if *id == camera
    ));

    // Removing the source itself takes it out of every scene.
    let logo = engine
        .create_source(Some(a), new_source(SourceKind::Image, "Logo"))
        .unwrap();
    engine.add_item(b, logo).unwrap();
    engine.remove_source(logo).unwrap();
    let snapshot = engine.snapshot();
    assert!(snapshot.sources.is_empty());
    assert!(snapshot.scenes.iter().all(|scene| scene.items.is_empty()));
}

#[test]
fn only_audio_sources_exist_outside_a_scene_and_unknown_kinds_cannot_be_created() {
    let (mut engine, _changes, _dir) = engine();
    let scene = first_scene(&engine);

    let mic = engine
        .create_source(None, new_source(SourceKind::AudioInput, "Mic"))
        .unwrap();
    assert!(source(&engine.snapshot(), "Mic").audio.is_some());
    assert!(engine.snapshot().scenes[0].items.is_empty());

    let camera = engine.create_source(None, new_source(SourceKind::Camera, "Camera"));
    assert!(matches!(camera, Err(Error::Invalid(_))));
    let unknown = engine.create_source(Some(scene), new_source(SourceKind::Unknown, "X"));
    assert!(matches!(unknown, Err(Error::Invalid(_))));
    let widget = NewSource {
        tipgg_widget: Some(TipggWidget::Goal),
        ..new_source(SourceKind::Image, "Goal")
    };
    assert!(matches!(
        engine.create_source(Some(scene), widget),
        Err(Error::Invalid(_))
    ));

    engine
        .update_source_settings(mic, settings(json!({ "device_id": "usb", "gone": null })))
        .unwrap();
    assert_eq!(
        source(&engine.snapshot(), "Mic").settings,
        settings(json!({ "device_id": "usb" }))
    );
}

#[test]
fn tipgg_widgets_are_tagged_browser_sources_and_sound_ones_get_a_mixer_channel() {
    let (mut engine, _changes, _dir) = engine();
    let scene = first_scene(&engine);
    let widget = |widget, name: &str| NewSource {
        tipgg_widget: Some(widget),
        ..new_source(SourceKind::Browser, name)
    };

    engine
        .create_source(Some(scene), widget(TipggWidget::TipAlert, "Tip Alert"))
        .unwrap();
    let goal = engine
        .create_source(Some(scene), widget(TipggWidget::Goal, "Tip Goal"))
        .unwrap();
    engine
        .create_source(Some(scene), new_source(SourceKind::Browser, "Web page"))
        .unwrap();

    let snapshot = engine.snapshot();
    let alert = source(&snapshot, "Tip Alert");
    assert_eq!(alert.kind, SourceKind::Browser);
    assert_eq!(alert.obs_id, "browser_source");
    assert_eq!(alert.tipgg_widget, Some(TipggWidget::TipAlert));
    assert_eq!(alert.audio, Some(AudioChannel::default()));
    assert_eq!(source(&snapshot, "Tip Goal").audio, None);
    assert_eq!(source(&snapshot, "Web page").tipgg_widget, None);

    // A browser source enters and leaves the mixer with its audio routing.
    engine
        .update_source_settings(goal, settings(json!({ "reroute_audio": true })))
        .unwrap();
    assert!(source(&engine.snapshot(), "Tip Goal").audio.is_some());
    engine
        .update_source_settings(goal, settings(json!({ "reroute_audio": null })))
        .unwrap();
    assert!(source(&engine.snapshot(), "Tip Goal").audio.is_none());
}

#[test]
fn a_window_or_game_capture_is_heard_only_while_capture_audio_is_on() {
    let (mut engine, _changes, dir) = engine();
    let scene = first_scene(&engine);
    let mut add = |kind, name: &str| {
        engine
            .create_source(Some(scene), new_source(kind, name))
            .unwrap()
    };
    add(SourceKind::Display, "Display");
    let window = add(SourceKind::Window, "Window");
    add(SourceKind::Game, "Game");

    // Off for a new source, as in OBS: no `capture_audio` key, no mixer channel.
    let snapshot = engine.snapshot();
    for name in ["Display", "Window", "Game"] {
        let captured = source(&snapshot, name);
        assert_eq!(captured.audio, None, "{name}");
        assert_eq!(captured.settings.get("capture_audio"), None, "{name}");
    }

    // The switch adds the channel and takes it away again.
    let on = |engine: &mut Engine, on: bool| {
        let patch = settings(json!({ "capture_audio": on }));
        engine.update_source_settings(window, patch).unwrap();
    };
    on(&mut engine, true);
    assert!(source(&engine.snapshot(), "Window").audio.is_some());
    on(&mut engine, false);
    assert!(source(&engine.snapshot(), "Window").audio.is_none());

    // A collection without the key loads off; one with it on loads with the channel.
    engine.save().unwrap();
    let (reopened, _) = open(&dir.0);
    assert!(source(&reopened.snapshot(), "Game").audio.is_none());
    on(&mut engine, true);
    engine.save().unwrap();
    let (reopened, _) = open(&dir.0);
    assert!(source(&reopened.snapshot(), "Window").audio.is_some());
}

#[test]
fn a_runtime_browser_url_is_reported_but_never_saved() {
    let (mut engine, changes, dir) = engine();
    let scene = first_scene(&engine);
    let page = engine
        .create_source(
            Some(scene),
            NewSource {
                settings: settings(json!({ "url": "https://example.com/page" })),
                ..new_source(SourceKind::Browser, "Web page")
            },
        )
        .unwrap();
    let alert = engine
        .create_source(
            Some(scene),
            NewSource {
                tipgg_widget: Some(TipggWidget::TipAlert),
                settings: settings(json!({ "tipgg_widget_id": "wgt_1" })),
                ..new_source(SourceKind::Browser, "Tip Alert")
            },
        )
        .unwrap();
    assert_eq!(engine.browser_url(page), Some("https://example.com/page"));
    assert_eq!(engine.browser_url(alert), None);

    let secret = "http://localhost:5173/alert?token=SECRET-OVERLAY-TOKEN";
    engine.set_browser_url(alert, Some(secret.into())).unwrap();
    assert_eq!(engine.browser_url(alert), Some(secret));
    assert!(matches!(&last(&changes)[..], [Change::Source(source)] if source.id == alert));
    // The same address again changes nothing.
    let revision = engine.revision();
    engine.set_browser_url(alert, Some(secret.into())).unwrap();
    assert_eq!(engine.revision(), revision);

    engine.save().unwrap();
    for file in fs::read_dir(&dir.0).unwrap() {
        let text = fs::read_to_string(file.unwrap().path()).unwrap();
        assert!(!text.contains("SECRET-OVERLAY-TOKEN"), "{text}");
    }
    assert!(!format!("{:?}", engine.snapshot()).contains("SECRET-OVERLAY-TOKEN"));

    engine.set_browser_url(alert, None).unwrap();
    assert_eq!(engine.browser_url(alert), None);
    let camera = engine
        .create_source(Some(scene), new_source(SourceKind::Camera, "Camera"))
        .unwrap();
    assert!(matches!(
        engine.set_browser_url(camera, Some(secret.into())),
        Err(Error::Invalid(_))
    ));

    // A reload reports the source as changed, so the backend opens its page again, and saves
    // nothing.
    let revision = engine.revision();
    engine.reload_browser(page).unwrap();
    assert!(engine.revision() > revision);
    assert!(matches!(&last(&changes)[..], [Change::Source(source)] if source.id == page));
    assert!(matches!(
        engine.reload_browser(camera),
        Err(Error::Invalid(_))
    ));
    #[cfg(media)]
    {
        let spec = crate::media::spec(&engine, 30);
        let shown = spec
            .sources
            .iter()
            .find(|source| source.id == page)
            .unwrap();
        assert_eq!(
            shown.settings.get("reload"),
            Some(&serde_json::Value::from(1))
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Vertical canvas
// ---------------------------------------------------------------------------------------------

#[test]
fn the_vertical_canvas_exists_only_while_enabled_and_keeps_its_layout() {
    let (mut engine, changes, _dir) = engine();
    let scene = first_scene(&engine);
    engine
        .create_source(Some(scene), new_source(SourceKind::Camera, "Camera"))
        .unwrap();
    let camera = engine.snapshot().scenes[0].items[0].id;
    let vertical = CanvasKind::Vertical;

    // Disabled: no canvas, no placements, and nothing to edit.
    assert_eq!(engine.snapshot().canvases.vertical, None);
    let moved = box_at(0.0, 1280.0, 1080.0, 640.0);
    assert!(matches!(
        engine.set_item_transform(scene, camera, vertical, moved),
        Err(Error::VerticalCanvasDisabled)
    ));
    assert!(matches!(
        engine.reflow_vertical(scene),
        Err(Error::VerticalCanvasDisabled)
    ));
    let size = CanvasSize {
        width: 720,
        height: 1280,
    };
    assert!(matches!(
        engine.set_canvas_size(vertical, size),
        Err(Error::VerticalCanvasDisabled)
    ));

    // Enabled: the canvas appears and every item gets a placement derived from the horizontal
    // one, here the full 16:9 frame scaled to the vertical width and centred.
    engine.set_vertical_canvas(true);
    let snapshot = engine.snapshot();
    assert_eq!(
        snapshot.canvases.vertical,
        Some(CanvasSize {
            width: 1080,
            height: 1920,
        })
    );
    assert_eq!(
        snapshot.scenes[0].items[0].vertical,
        Some(Placement {
            visible: true,
            transform: box_at(0.0, 656.25, 1080.0, 607.5),
        })
    );
    assert_eq!(last(&changes), [Change::Snapshot(Box::new(snapshot))]);

    // It has its own layout: editing it leaves the horizontal one alone.
    engine
        .set_item_transform(scene, camera, vertical, moved)
        .unwrap();
    engine
        .set_item_visible(scene, camera, vertical, false)
        .unwrap();
    let stored = engine.snapshot().scenes[0].items[0].clone();
    let own_layout = Some(Placement {
        visible: false,
        transform: moved,
    });
    assert_eq!(stored.vertical, own_layout);
    assert_eq!(
        stored.horizontal.transform,
        box_at(0.0, 0.0, 1920.0, 1080.0)
    );
    engine.set_canvas_size(vertical, size).unwrap();
    assert_eq!(engine.snapshot().canvases.vertical, Some(size));

    // Disabled again: the canvas is dropped and cannot be edited.
    engine.set_vertical_canvas(false);
    let canvases = engine.snapshot().canvases;
    assert_eq!(canvases.vertical, None);
    assert_eq!(last(&changes), [Change::Canvases(canvases)]);
    assert!(matches!(
        engine.set_item_visible(scene, camera, vertical, true),
        Err(Error::VerticalCanvasDisabled)
    ));
    engine
        .create_source(Some(scene), new_source(SourceKind::Game, "Game"))
        .unwrap();
    assert_eq!(engine.snapshot().scenes[0].items[0].vertical, None);

    // Enabled once more: the layout is back, and the item added meanwhile gets a placement.
    engine.set_vertical_canvas(true);
    let snapshot = engine.snapshot();
    assert_eq!(item(&snapshot, "Scene", "Camera").vertical, own_layout);
    assert!(item(&snapshot, "Scene", "Game").vertical.is_some());

    engine.reflow_vertical(scene).unwrap();
    let reflowed = item(&engine.snapshot(), "Scene", "Camera")
        .vertical
        .unwrap();
    assert_eq!(reflowed.transform, box_at(0.0, 656.25, 1080.0, 607.5));
}

// ---------------------------------------------------------------------------------------------
// Filters and audio
// ---------------------------------------------------------------------------------------------

#[test]
fn a_filter_chain_keeps_its_order() {
    let (mut engine, _changes, dir) = engine();
    let mic = engine
        .create_source(None, new_source(SourceKind::AudioInput, "Mic"))
        .unwrap();
    let chain = |engine: &Engine| -> Vec<String> {
        let filters = source(&engine.snapshot(), "Mic").filters.clone();
        filters.into_iter().map(|filter| filter.name).collect()
    };

    let gate = engine
        .add_filter(mic, new_filter(FilterKind::NoiseGate, "Gate"))
        .unwrap();
    let eq = engine
        .add_filter(
            mic,
            plugin(FilterKind::Vst3, "Vocal EQ", "/Plugins/VocalEQ.vst3"),
        )
        .unwrap();
    let limiter = engine
        .add_filter(mic, new_filter(FilterKind::Limiter, "Limiter"))
        .unwrap();
    assert_eq!(chain(&engine), ["Gate", "Vocal EQ", "Limiter"]);

    engine.move_filter(mic, limiter, 0).unwrap();
    assert_eq!(chain(&engine), ["Limiter", "Gate", "Vocal EQ"]);
    engine.move_filter(mic, limiter, 2).unwrap();
    assert_eq!(chain(&engine), ["Gate", "Vocal EQ", "Limiter"]);
    assert!(matches!(
        engine.move_filter(mic, gate, 3),
        Err(Error::Invalid(_))
    ));

    engine.set_filter_enabled(mic, eq, false).unwrap();
    engine
        .update_filter_settings(mic, limiter, settings(json!({ "threshold": -1.0 })))
        .unwrap();
    engine.remove_filter(mic, gate).unwrap();
    assert_eq!(chain(&engine), ["Vocal EQ", "Limiter"]);

    // The order, the bypass and the plugin descriptor survive a restart.
    engine.save().unwrap();
    let (reopened, _) = open(&dir.0);
    let filters = source(&reopened.snapshot(), "Mic").filters.clone();
    assert_eq!(chain(&reopened), ["Vocal EQ", "Limiter"]);
    assert_eq!(
        (filters[0].kind, filters[0].enabled),
        (FilterKind::Vst3, false)
    );
    assert_eq!(filters[0].settings["plugin_path"], "/Plugins/VocalEQ.vst3");
    assert_eq!(filters[1].settings["threshold"], -1.0);
}

#[test]
fn a_source_goes_back_to_an_earlier_copy_in_one_change() {
    let (mut engine, changes, _dir) = engine();
    let scene = engine.program_scene();
    let window = NewSource {
        settings: settings(json!({ "capture_audio": true, "window": 7 })),
        ..new_source(SourceKind::Window, "Browser")
    };
    let id = engine.create_source(Some(scene), window).unwrap();
    engine.set_muted(id, true).unwrap();
    let key = engine
        .add_filter(id, new_filter(FilterKind::ChromaKey, "Key"))
        .unwrap();
    let before = engine.sources()[0].clone();

    engine.rename_source(id, "Page").unwrap();
    engine.remove_filter(id, key).unwrap();
    let off = settings(json!({ "capture_audio": null, "window": 8 }));
    engine.update_source_settings(id, off).unwrap();
    assert!(engine.sources()[0].audio.is_none());

    let sets = changes.lock().unwrap().len();
    engine.restore_source(before.clone()).unwrap();
    assert_eq!(engine.sources()[0], before, "still muted, the filter back");
    assert_eq!(changes.lock().unwrap().len(), sets + 1);

    // Its name went to another source meanwhile: nothing changes.
    engine.rename_source(id, "Page").unwrap();
    engine
        .create_source(Some(scene), new_source(SourceKind::Color, "Browser"))
        .unwrap();
    let refused = engine.restore_source(before);
    assert!(matches!(refused, Err(Error::NameTaken(_))), "{refused:?}");
    assert_eq!(engine.sources()[0].name, "Page");
}

#[test]
fn filters_must_fit_the_source() {
    let (mut engine, _changes, _dir) = engine();
    let scene = first_scene(&engine);
    let mic = engine
        .create_source(None, new_source(SourceKind::AudioInput, "Mic"))
        .unwrap();
    let camera = engine
        .create_source(Some(scene), new_source(SourceKind::Camera, "Camera"))
        .unwrap();

    engine
        .add_filter(camera, new_filter(FilterKind::ChromaKey, "Key"))
        .unwrap();
    assert!(matches!(
        engine.add_filter(camera, new_filter(FilterKind::Compressor, "Comp")),
        Err(Error::NoAudio(_))
    ));
    assert!(matches!(
        engine.add_filter(mic, new_filter(FilterKind::Crop, "Crop")),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        engine.add_filter(camera, new_filter(FilterKind::Sharpen, "Key")),
        Err(Error::NameTaken(_))
    ));
    assert!(matches!(
        engine.add_filter(mic, new_filter(FilterKind::Unknown, "Mystery")),
        Err(Error::Invalid(_))
    ));
    // A plugin slot is a descriptor: it needs the plugin file.
    assert!(matches!(
        engine.add_filter(mic, new_filter(FilterKind::Vst2, "De-esser")),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        engine.remove_filter(mic, FilterId(999)),
        Err(Error::NotFound(_))
    ));
}

#[test]
fn mixer_channels_have_volume_mute_and_monitoring() {
    let (mut engine, changes, _dir) = engine();
    let scene = first_scene(&engine);
    let mic = engine
        .create_source(None, new_source(SourceKind::AudioInput, "Mic"))
        .unwrap();
    let image = engine
        .create_source(Some(scene), new_source(SourceKind::Image, "Logo"))
        .unwrap();

    engine.set_volume(mic, 0.5).unwrap();
    engine.set_muted(mic, true).unwrap();
    engine.set_monitoring(mic, Monitoring::MonitorOnly).unwrap();
    assert_eq!(
        source(&engine.snapshot(), "Mic").audio,
        Some(AudioChannel {
            volume: 0.5,
            muted: true,
            monitoring: Monitoring::MonitorOnly,
            hidden_in_mixer: false,
            ..AudioChannel::default()
        })
    );
    assert!(matches!(&last(&changes)[..], [Change::Source(source)] if source.id == mic));

    for out_of_range in [-0.1, 20.5, f64::NAN, f64::INFINITY] {
        assert!(matches!(
            engine.set_volume(mic, out_of_range),
            Err(Error::Invalid(_))
        ));
    }
    assert!(matches!(
        engine.set_muted(image, true),
        Err(Error::NoAudio(_))
    ));
}

// ---------------------------------------------------------------------------------------------
// Outputs
// ---------------------------------------------------------------------------------------------

#[test]
fn every_media_operation_says_the_backend_is_missing_and_changes_nothing() {
    let (mut engine, changes, _dir) = engine();
    let twitch = StreamTarget {
        id: 1,
        url: "rtmps://live.twitch.tv/app".into(),
        key: "live_123_secret".into(),
        canvas: CanvasKind::Horizontal,
    };
    // A target can be logged without giving its key away.
    let logged = format!("{twitch:?}");
    assert!(logged.contains("rtmps://live.twitch.tv/app") && !logged.contains("secret"));
    let before = changes.lock().unwrap().len();
    let unavailable = |result: Result<(), Error>| {
        assert!(matches!(result, Err(Error::MediaBackendUnavailable)));
    };

    unavailable(engine.start_stream(vec![twitch]));
    unavailable(engine.stop_stream());
    unavailable(engine.start_recording());
    unavailable(engine.stop_recording());
    unavailable(engine.start_replay_buffer());
    unavailable(engine.stop_replay_buffer());
    unavailable(engine.save_replay());
    unavailable(engine.capture_devices(SourceKind::Camera).map(drop));
    unavailable(engine.encoders().map(drop));

    let outputs = engine.snapshot().outputs;
    assert_eq!(outputs.stream, OutputState::Idle);
    assert_eq!(outputs.recording, OutputState::Idle);
    assert_eq!(outputs.replay_buffer, OutputState::Idle);
    assert_eq!(changes.lock().unwrap().len(), before);
}

#[test]
fn a_canvas_size_that_cannot_be_used_is_refused() {
    let (mut engine, _changes, _dir) = engine();
    let before = engine.snapshot().canvases;
    // The smallest canvas is 4 by 2 (`collection::canvas_size_usable`).
    for (width, height) in [
        (0, 720),
        (3, 720),
        (1280, 0),
        (1280, 1),
        (16385, 720),
        (1280, 16385),
    ] {
        let size = CanvasSize { width, height };
        assert!(
            matches!(
                engine.set_canvas_size(CanvasKind::Horizontal, size),
                Err(Error::Invalid(_))
            ),
            "{width}x{height}"
        );
    }
    assert_eq!(engine.snapshot().canvases, before);

    let smallest = CanvasSize {
        width: 4,
        height: 2,
    };
    engine
        .set_canvas_size(CanvasKind::Horizontal, smallest)
        .unwrap();
    assert_eq!(engine.snapshot().canvases.horizontal, smallest);
}

#[test]
fn a_stored_canvas_size_that_cannot_be_used_is_not_taken() {
    use crate::collection::{self, Ids};

    let (engine, _changes, _dir) = engine();
    let mut stored = collection::to_json(&engine.doc);
    // A hand-edited file: a width of 3 and a height of 1 are below the smallest canvas.
    stored["streamgg"]["canvas"] = json!({ "width": 3, "height": 720 });
    stored["streamgg"]["vertical_canvas"] = json!({ "width": 1080, "height": 1 });

    let doc = collection::from_json(stored, &mut Ids::default(), &mut Vec::new()).unwrap();
    assert_eq!(doc.canvases.horizontal, engine.doc.canvases.horizontal);
    assert_eq!(doc.canvases.vertical, None);
}

#[test]
fn collections_and_canvases_cannot_change_while_an_output_runs() {
    let (mut engine, _changes, _dir) = engine();
    let other = engine.create_collection("Other", "Scene").unwrap();
    // No operation can reach this state without a media backend; it is set here to show the rule.
    engine.recording = OutputState::Active;
    let size = CanvasSize {
        width: 1280,
        height: 720,
    };

    assert!(matches!(
        engine.create_collection("New", "Scene"),
        Err(Error::OutputActive)
    ));
    assert!(matches!(
        engine.switch_collection(&other.id),
        Err(Error::OutputActive)
    ));
    assert!(matches!(
        engine.import_collection(
            &fixture("obs-studio.json"),
            ImportFormat::ObsStudio,
            "Imported"
        ),
        Err(Error::OutputActive)
    ));
    assert!(matches!(
        engine.set_canvas_size(CanvasKind::Horizontal, size),
        Err(Error::OutputActive)
    ));

    engine.recording = OutputState::Idle;
    engine
        .set_canvas_size(CanvasKind::Horizontal, size)
        .unwrap();
    assert_eq!(engine.snapshot().canvases.horizontal, size);
}

// ---------------------------------------------------------------------------------------------
// Scene collections
// ---------------------------------------------------------------------------------------------

#[test]
fn change_sets_are_numbered_and_snapshots_say_what_they_include() {
    let (mut engine, changes, _dir) = engine();
    assert_eq!(engine.snapshot().revision, 0);

    engine.create_scene("A").unwrap();
    engine.create_scene("B").unwrap();
    engine.set_vertical_canvas(true);

    let revisions: Vec<u32> = changes
        .lock()
        .unwrap()
        .iter()
        .map(|set| set.revision)
        .collect();
    assert_eq!(revisions, [1, 2, 3]);
    assert_eq!(engine.snapshot().revision, 3);
    let Change::Snapshot(snapshot) = &last(&changes)[0] else {
        panic!("enabling the vertical canvas reports a snapshot");
    };
    assert_eq!(snapshot.revision, 3);
}

#[test]
fn a_collection_survives_a_save_and_a_restart() {
    let (mut engine, _changes, dir) = engine();
    let gameplay = first_scene(&engine);
    engine.rename_scene(gameplay, "Gameplay").unwrap();
    let brb = engine.create_scene("Be Right Back").unwrap();

    engine
        .create_source(Some(gameplay), new_source(SourceKind::Game, "Game Capture"))
        .unwrap();
    let camera = engine
        .create_source(
            Some(gameplay),
            NewSource {
                settings: settings(json!({ "device": "USB Webcam" })),
                ..new_source(SourceKind::Camera, "Camera")
            },
        )
        .unwrap();
    engine
        .add_filter(
            camera,
            NewFilter {
                settings: settings(json!({ "similarity": 420 })),
                ..new_filter(FilterKind::ChromaKey, "Chroma key")
            },
        )
        .unwrap();
    let alert = engine
        .create_source(
            Some(gameplay),
            NewSource {
                tipgg_widget: Some(TipggWidget::TipAlert),
                settings: settings(json!({
                    "widget_id": "wi_123",
                    "url": "https://overlay.example/alert?token=overlay-token",
                })),
                ..new_source(SourceKind::Browser, "Tip Alert")
            },
        )
        .unwrap();
    engine.add_item(brb, alert).unwrap();
    let mic = engine
        .create_source(None, new_source(SourceKind::AudioInput, "Mic"))
        .unwrap();
    engine
        .add_filter(
            mic,
            new_filter(FilterKind::NoiseSuppression, "Noise suppression"),
        )
        .unwrap();
    engine
        .add_filter(
            mic,
            plugin(
                FilterKind::AudioUnit,
                "Reverb",
                "/Library/Audio/Reverb.component",
            ),
        )
        .unwrap();
    engine.set_volume(mic, 0.35).unwrap();
    engine.set_muted(mic, true).unwrap();
    engine
        .set_monitoring(mic, Monitoring::MonitorAndOutput)
        .unwrap();

    let snapshot = engine.snapshot();
    let camera_item = item(&snapshot, "Gameplay", "Camera").id;
    let game_item = item(&snapshot, "Gameplay", "Game Capture").id;
    let horizontal = CanvasKind::Horizontal;
    engine
        .set_item_transform(
            gameplay,
            camera_item,
            horizontal,
            Transform {
                rotation: -3.0,
                ..box_at(1400.0, 760.0, 480.0, 270.0)
            },
        )
        .unwrap();
    engine
        .set_item_transform(gameplay, game_item, horizontal, scale_at(-10.0, 4.5, 1.25))
        .unwrap();
    engine.set_item_locked(gameplay, game_item, true).unwrap();
    engine
        .set_item_visible(gameplay, camera_item, horizontal, false)
        .unwrap();
    engine.set_vertical_canvas(true);
    engine
        .set_item_transform(
            gameplay,
            camera_item,
            CanvasKind::Vertical,
            box_at(0.0, 1280.0, 1080.0, 640.0),
        )
        .unwrap();
    engine.set_studio_mode(true);
    engine.set_current_scene(brb).unwrap();
    engine.set_transition(Transition {
        kind: TransitionKind::Stinger,
        duration_ms: 750,
        settings: settings(json!({ "path": "/old.webm" })),
    });
    engine.set_stinger(Some(" /stinger.webm "), 400);
    engine.set_quick_transitions(vec![
        QuickTransition {
            kind: TransitionKind::Stinger,
            duration_ms: 750,
        },
        QuickTransition {
            kind: TransitionKind::Fade,
            duration_ms: 1000,
        },
    ]);
    engine.save().unwrap();

    let (reopened, _) = open(&dir.0);
    let mut expected = shape(&engine.snapshot());
    // The overlay URL carries the widget's token, so it is the one thing that is not written.
    let saved_alert = &mut expected["sources"][2]["settings"];
    assert_eq!(
        saved_alert.as_object_mut().unwrap().remove("url").unwrap(),
        "https://overlay.example/alert?token=overlay-token"
    );
    assert_eq!(shape(&reopened.snapshot()), expected);
    assert_eq!(
        reopened.snapshot().studio.transition.stinger(),
        Some(Stinger {
            path: "/stinger.webm".into(),
            point: 400,
            point_in_frames: false,
        })
    );
    assert_eq!(
        reopened.snapshot().collections,
        engine.snapshot().collections
    );

    let file = fs::read_to_string(
        dir.0
            .join(format!("{}.json", reopened.snapshot().collections.active)),
    );
    assert!(!file.unwrap().contains("overlay-token"));
}

#[test]
fn collections_can_be_created_switched_renamed_and_deleted() {
    let (mut engine, changes, dir) = engine();
    let first = engine.snapshot().collections.active;
    engine.create_scene("Only in the first").unwrap();

    let second = engine
        .create_collection(" Just Chatting ", "Scene")
        .unwrap();
    assert_eq!(second.name, "Just Chatting");
    let snapshot = engine.snapshot();
    assert_eq!(snapshot.collections.active, second.id);
    assert_eq!(snapshot.collections.list.len(), 2);
    assert_eq!(scene_names(&engine), ["Scene"]);
    assert_eq!(last(&changes), [Change::Snapshot(Box::new(snapshot))]);

    // Switching saves what was loaded and loads the other one.
    engine.create_scene("Only in the second").unwrap();
    engine.switch_collection(&first).unwrap();
    assert_eq!(scene_names(&engine), ["Scene", "Only in the first"]);
    engine.switch_collection(&second.id).unwrap();
    assert_eq!(scene_names(&engine), ["Scene", "Only in the second"]);

    // Renaming keeps the id; it works for the loaded collection and for one on disk.
    engine.rename_collection(&second.id, "IRL").unwrap();
    engine.rename_collection(&first, "Ranked").unwrap();
    let names = |engine: &Engine| -> Vec<String> {
        let list = engine.snapshot().collections.list;
        list.into_iter().map(|info| info.name).collect()
    };
    assert_eq!(names(&engine), ["IRL", "Ranked"]);
    assert!(matches!(&last(&changes)[..], [Change::Collections(_)]));

    assert!(matches!(
        engine.delete_collection(&second.id),
        Err(Error::CollectionInUse)
    ));
    engine.delete_collection(&first).unwrap();
    assert_eq!(names(&engine), ["IRL"]);
    assert!(matches!(
        engine.switch_collection(&first),
        Err(Error::NotFound(_))
    ));

    // The next start opens the collection that was in use.
    let (reopened, _) = open(&dir.0);
    assert_eq!(reopened.snapshot().collections.active, second.id);
    assert_eq!(scene_names(&reopened), ["Scene", "Only in the second"]);
}

#[test]
fn collection_ids_from_outside_cannot_leave_the_directory() {
    let (mut engine, _changes, dir) = engine();
    let outside = dir.0.parent().unwrap().join("streamgg-outside.json");
    fs::write(&outside, r#"{"name":"Outside"}"#).unwrap();

    for id in ["../streamgg-outside", "..", "a/b", ""] {
        assert!(matches!(
            engine.switch_collection(id),
            Err(Error::NotFound(_))
        ));
        assert!(matches!(
            engine.delete_collection(id),
            Err(Error::NotFound(_))
        ));
        assert!(matches!(
            engine.rename_collection(id, "Renamed"),
            Err(Error::NotFound(_))
        ));
    }
    assert_eq!(
        fs::read_to_string(&outside).unwrap(),
        r#"{"name":"Outside"}"#
    );
    fs::remove_file(outside).unwrap();
}

#[test]
fn a_broken_collection_file_is_reported_and_left_alone() {
    let dir = TempDir::new();
    fs::write(dir.0.join("broken.json"), "{ not json").unwrap();
    fs::write(dir.0.join("active"), "broken").unwrap();

    let (engine, _) = open(&dir.0);
    let collections = engine.snapshot().collections;
    assert_eq!(collections.unreadable, ["broken.json"]);
    assert_eq!(collections.list.len(), 1);
    assert_ne!(collections.active, "broken");
    assert_eq!(
        fs::read_to_string(dir.0.join("broken.json")).unwrap(),
        "{ not json"
    );
}

// ---------------------------------------------------------------------------------------------
// Import
// ---------------------------------------------------------------------------------------------

#[test]
fn an_imported_collection_loses_widget_css_and_paths_to_other_machines() {
    let (mut engine, _changes, dir) = engine();
    let file = dir.0.join("shared.json");
    let collection = json!({
        "name": "Shared pack",
        "current_scene": "Live",
        "scene_order": [{ "name": "Live" }],
        "sources": [
            { "name": "Live", "id": "scene", "settings": { "items": [] } },
            {
                "name": "Alerts", "id": "browser_source",
                "settings": { "url": "", "css": "body { background: url(https://x.test/) }" },
                "private_settings": { "streamgg_kind": "browser", "streamgg_tipgg_widget": "tipAlert" }
            },
            {
                "name": "Plain page", "id": "browser_source",
                "settings": { "url": "https://example.test/", "css": "body { margin: 0 }" }
            },
            {
                "name": "Logo", "id": "image_source",
                "settings": { "file": "\\\\evil.test\\share\\logo.png" },
                "filters": [{
                    "id": "clut_filter", "name": "LUT",
                    "settings": { "image_path": "file://evil.test/luts/a.cube" }
                }]
            },
            {
                "name": "Clip", "id": "ffmpeg_source",
                "settings": { "local_file": "\\\\?\\C:\\clips\\intro.mp4", "playlist": ["//evil.test/a.mp4", "C:/b.mp4"] }
            }
        ]
    });
    fs::write(&file, collection.to_string()).unwrap();
    let report = engine
        .import_collection(&file, ImportFormat::ObsStudio, "Imported")
        .unwrap();
    let snapshot = engine.snapshot();
    let settings = |name: &str| source(&snapshot, name).settings.clone();

    assert_eq!(settings("Alerts").get("css"), None);
    assert_eq!(settings("Plain page")["css"], "body { margin: 0 }");
    assert_eq!(settings("Logo")["file"], "");
    assert_eq!(
        source(&snapshot, "Logo").filters[0].settings["image_path"],
        ""
    );
    assert_eq!(
        settings("Clip")["local_file"],
        "\\\\?\\C:\\clips\\intro.mp4"
    );
    assert_eq!(settings("Clip")["playlist"], json!(["", "C:/b.mp4"]));

    use ImportNoteKind::*;
    let notes = &report.notes;
    assert!(has_note(notes, WidgetStyleRemoved, "Alerts", "css"));
    assert!(has_note(notes, NetworkPathRemoved, "Logo", "file"));
    assert!(has_note(notes, NetworkPathRemoved, "Logo", "image_path"));
    assert!(has_note(notes, NetworkPathRemoved, "Clip", "playlist"));
    assert!(!has_note(notes, WidgetStyleRemoved, "Plain page", "css"));
}

#[test]
fn an_obs_studio_collection_is_imported_with_everything_accounted_for() {
    let (mut engine, _changes, dir) = engine();
    let report = engine
        .import_collection(
            &fixture("obs-studio.json"),
            ImportFormat::ObsStudio,
            "Imported",
        )
        .unwrap();
    let snapshot = engine.snapshot();

    assert_eq!(report.collection.name, "Ranked Night");
    assert_eq!(snapshot.collections.active, report.collection.id);
    assert_eq!((report.scenes, report.sources), (3, 8));
    assert_eq!(
        scene_names(&engine),
        ["Starting Soon", "Gameplay", "Overlay"]
    );
    assert_eq!(
        snapshot.studio.program_scene,
        scene(&snapshot, "Gameplay").id
    );
    assert_eq!(snapshot.studio.preview_scene, None);
    assert_eq!(
        snapshot.canvases.horizontal,
        CanvasSize {
            width: 1920,
            height: 1080,
        }
    );

    // Source types map to kinds; the two global audio devices become always-on mixer channels.
    let kind = |name: &str| source(&snapshot, name).kind;
    assert_eq!(kind("Game Capture"), SourceKind::Game);
    assert_eq!(kind("Camera"), SourceKind::Camera);
    assert_eq!(kind("Alerts"), SourceKind::Browser);
    assert_eq!(kind("Logo"), SourceKind::Image);
    assert_eq!(kind("Title"), SourceKind::Text);
    assert_eq!(kind("Desktop Audio"), SourceKind::AudioOutput);
    assert_eq!(kind("Mic/Aux"), SourceKind::AudioInput);
    assert_eq!(
        source(&snapshot, "Desktop Audio").audio,
        Some(AudioChannel {
            volume: 0.5,
            muted: true,
            monitoring: Monitoring::Off,
            hidden_in_mixer: false,
            ..AudioChannel::default()
        })
    );
    assert_eq!(
        source(&snapshot, "Alerts").audio,
        Some(AudioChannel {
            volume: 0.8,
            muted: false,
            monitoring: Monitoring::MonitorOnly,
            hidden_in_mixer: false,
            ..AudioChannel::default()
        })
    );
    assert_eq!(source(&snapshot, "Camera").audio, None);

    // Filters keep their order, bypass and settings.
    let mic = source(&snapshot, "Mic/Aux");
    let chain: Vec<_> = mic.filters.iter().map(|f| (f.kind, f.enabled)).collect();
    assert_eq!(
        chain,
        [
            (FilterKind::NoiseSuppression, true),
            (FilterKind::Vst2, false),
            (FilterKind::Unknown, true),
        ]
    );
    assert_eq!(
        mic.filters[1].settings["plugin_path"],
        "C:/VST/VocalComp.dll"
    );
    assert_eq!(mic.audio.unwrap().monitoring, Monitoring::MonitorAndOutput);
    let camera_filters: Vec<_> = source(&snapshot, "Camera")
        .filters
        .iter()
        .map(|f| f.kind)
        .collect();
    assert_eq!(
        camera_filters,
        [FilterKind::ChromaKey, FilterKind::ColorCorrection]
    );

    // Unknown types are kept as they are.
    let ndi = source(&snapshot, "NDI Feed");
    assert_eq!(
        (ndi.kind, ndi.obs_id.as_str()),
        (SourceKind::Unknown, "ndi_source")
    );
    assert_eq!(ndi.settings["ndi_source_name"], "STUDIO (Cam 2)");
    assert_eq!(mic.filters[2].obs_id, "expander_filter");
    assert_eq!(mic.filters[2].settings["ratio"], 2.0);

    // Items come front first. The group is dissolved into its sources, placed where the group
    // showed them; the nested scene and the item without a source are left out.
    assert_eq!(
        item_names(&snapshot, "Gameplay"),
        [
            "Alerts",
            "NDI Feed",
            "Title",
            "Logo",
            "Camera",
            "Game Capture"
        ]
    );
    let game = item(&snapshot, "Gameplay", "Game Capture");
    assert!(game.locked);
    assert_eq!(game.horizontal.transform, box_at(0.0, 0.0, 1920.0, 1080.0));
    let camera = item(&snapshot, "Gameplay", "Camera");
    assert_eq!(
        camera.horizontal.transform,
        Transform {
            rotation: 2.5,
            ..scale_at(1400.0, 760.0, 0.25)
        }
    );
    assert_eq!(
        item(&snapshot, "Gameplay", "NDI Feed")
            .horizontal
            .transform
            .sizing,
        Sizing::Box {
            width: 400.0,
            height: 225.0,
            fit: Fit::Stretch,
        }
    );
    let logo = item(&snapshot, "Gameplay", "Logo");
    assert_eq!(logo.horizontal.transform, scale_at(40.0, 40.0, 0.5));
    assert!(!item(&snapshot, "Gameplay", "Title").horizontal.visible);
    assert_eq!(item_names(&snapshot, "Starting Soon"), ["Alerts"]);

    // The transition type is not supported, so Fade stands in, at the file's duration.
    assert_eq!(snapshot.studio.transition.kind, TransitionKind::Fade);
    assert_eq!(snapshot.studio.transition.duration_ms, 500);

    use ImportNoteKind::*;
    let notes = &report.notes;
    assert!(has_note(notes, UnknownSourceKept, "NDI Feed", "ndi_source"));
    assert!(has_note(
        notes,
        UnknownFilterKept,
        "Mic/Aux › Expander",
        "expander_filter"
    ));
    assert!(has_note(notes, GroupFlattened, "Brand", "Gameplay"));
    assert!(has_note(notes, NestedSceneSkipped, "Gameplay", "Overlay"));
    assert!(has_note(
        notes,
        MissingSourceSkipped,
        "Gameplay",
        "Deleted Source"
    ));
    assert!(has_note(
        notes,
        TransitionReplaced,
        "Swipe",
        "swipe_transition"
    ));
    assert_eq!(notes.len(), 6);

    // What the model does not interpret is written back untouched.
    let path = dir.0.join(format!("{}.json", report.collection.id));
    let saved: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    let saved_source = |name: &str| {
        let sources = saved["sources"].as_array().unwrap();
        sources.iter().find(|s| s["name"] == name).unwrap().clone()
    };
    let saved_camera = saved_source("Camera");
    assert_eq!(saved_camera["uuid"], "0b1c2d3e-0000-4000-8000-000000000011");
    assert_eq!(saved_camera["versioned_id"], "dshow_input");
    assert_eq!(saved_camera["deinterlace_mode"], 3);
    assert_eq!(
        saved_camera["hotkeys"]["libobs.mute"][0]["key"],
        "OBS_KEY_F8"
    );
    assert_eq!(saved_camera["volume"], 1.0);
    assert_eq!(
        saved_camera["filters"][0]["versioned_id"],
        "chroma_key_filter_v2"
    );
    assert_eq!(saved_source("NDI Feed")["settings"]["ndi_bw_mode"], 0);
    assert_eq!(saved_source("NDI Feed")["volume"], 0.25);
    // The mic is the microphone slot: saved back where the file had it, not in `sources`.
    assert_eq!(saved["AuxAudioDevice1"]["name"], "Mic/Aux");
    assert_eq!(
        saved["AuxAudioDevice1"]["filters"][2]["id"],
        "expander_filter"
    );
    assert_eq!(saved["modules"]["auto-scene-switcher"]["active"], false);
    assert_eq!(saved["groups"][0]["name"], "Brand");
    assert_eq!(saved["quick_transitions"][0]["name"], "Cut");
    let transitions: Vec<&Value> = saved["transitions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| &t["id"])
        .collect();
    assert_eq!(
        transitions,
        [
            "swipe_transition",
            "obs_stinger_transition",
            "fade_transition"
        ]
    );
    assert_eq!(saved["current_transition"], "Fade");

    // Items are saved back to front, by uuid and name, with their extra fields and without the
    // relative copies that would override the edited values in libobs.
    let gameplay = saved_source("Gameplay");
    assert_eq!(
        gameplay["hotkeys"]["OBSBasic.SelectScene"][0]["key"],
        "OBS_KEY_F2"
    );
    assert_eq!(gameplay["settings"]["id_counter"], 9);
    let items = gameplay["settings"]["items"].as_array().unwrap();
    let order: Vec<&Value> = items.iter().map(|item| &item["name"]).collect();
    assert_eq!(
        order,
        [
            "Game Capture",
            "Camera",
            "Logo",
            "Title",
            "NDI Feed",
            "Alerts"
        ]
    );
    assert_eq!(
        items[1]["source_uuid"],
        "0b1c2d3e-0000-4000-8000-000000000011"
    );
    assert_eq!(
        (&items[1]["crop_left"], &items[1]["id"]),
        (&json!(120), &json!(2))
    );
    assert_eq!(items[1]["scale_filter"], "bicubic");
    assert_eq!(items[1]["pos"], json!({ "x": 1400.0, "y": 760.0 }));
    assert!(items.iter().all(|item| item.get("pos_rel").is_none()));
    assert!(
        items
            .iter()
            .all(|item| item.get("group_item_backup").is_none())
    );
}

#[test]
fn a_streamlabs_desktop_collection_is_imported_with_everything_accounted_for() {
    let (mut engine, _changes, dir) = engine();
    let file = fixture("streamlabs/9f2c1a7e-1111-4222-8333-444455556666.json");
    let report = engine
        .import_collection(&file, ImportFormat::StreamlabsDesktop, "Imported")
        .unwrap();
    let snapshot = engine.snapshot();

    // The name comes from the manifest next to the file.
    assert_eq!(report.collection.name, "MLBB Stream");
    assert_eq!((report.scenes, report.sources), (2, 8));
    // Streamlabs allows equal names; they are told apart.
    assert_eq!(scene_names(&engine), ["Live", "Image 3"]);
    assert_eq!(snapshot.studio.program_scene, scene(&snapshot, "Live").id);
    assert_eq!(item_names(&snapshot, "Image 3"), ["Image 2"]);

    let kind = |name: &str| source(&snapshot, name).kind;
    assert_eq!(kind("Desktop Audio"), SourceKind::AudioOutput);
    assert_eq!(kind("Webcam"), SourceKind::Camera);
    assert_eq!(kind("Alert Box"), SourceKind::Browser);
    assert_eq!(kind("Image"), SourceKind::Image);
    // Streamlabs' combined screen capture becomes the capture it was set to.
    let game = source(&snapshot, "Game");
    assert_eq!(
        (game.kind, game.obs_id.as_str()),
        (SourceKind::Game, "game_capture")
    );
    assert!(!game.settings.contains_key("capture_source_list"));
    let collab = source(&snapshot, "Collab Cam");
    assert_eq!(
        (collab.kind, collab.obs_id.as_str()),
        (SourceKind::Unknown, "mediasoupconnector")
    );
    assert_eq!(collab.settings["room"], "abc");

    let mic = source(&snapshot, "Mic/Aux");
    assert_eq!(
        mic.audio,
        Some(AudioChannel {
            volume: 0.7,
            muted: true,
            monitoring: Monitoring::MonitorOnly,
            hidden_in_mixer: false,
            sync_offset_ms: 20,
            ..AudioChannel::default()
        })
    );
    assert_eq!(mic.filters[0].kind, FilterKind::NoiseGate);
    assert_eq!(mic.filters[0].settings["open_threshold"], -26);
    let webcam_filters: Vec<_> = source(&snapshot, "Webcam")
        .filters
        .iter()
        .map(|f| f.kind)
        .collect();
    assert_eq!(webcam_filters, [FilterKind::Crop, FilterKind::Unknown]);

    // Folders are only a grouping in the list; their items are ordinary items.
    assert_eq!(
        item_names(&snapshot, "Live"),
        ["Collab Cam", "Alert Box", "Image", "Webcam", "Game"]
    );
    assert!(item(&snapshot, "Live", "Game").locked);
    assert!(!item(&snapshot, "Live", "Image").horizontal.visible);

    // Dual output: the vertical canvas is on, a pair of items becomes one item with two
    // placements, a vertical-only item is hidden horizontally, and the rest is hidden vertically.
    assert_eq!(
        snapshot.canvases.vertical,
        Some(CanvasSize {
            width: 720,
            height: 1280,
        })
    );
    let webcam = item(&snapshot, "Live", "Webcam");
    assert_eq!(
        webcam.horizontal,
        Placement {
            visible: true,
            transform: scale_at(1440.0, 810.0, 0.25),
        }
    );
    assert_eq!(
        webcam.vertical,
        Some(Placement {
            visible: true,
            transform: scale_at(0.0, 860.0, 0.375),
        })
    );
    let collab_item = item(&snapshot, "Live", "Collab Cam");
    assert!(!collab_item.horizontal.visible);
    assert_eq!(
        collab_item.vertical,
        Some(Placement {
            visible: true,
            transform: scale_at(20.0, 30.0, 0.5),
        })
    );
    assert!(
        !item(&snapshot, "Live", "Alert Box")
            .vertical
            .unwrap()
            .visible
    );

    assert_eq!(snapshot.studio.transition.kind, TransitionKind::Fade);
    assert_eq!(snapshot.studio.transition.duration_ms, 450);

    use ImportNoteKind::*;
    let notes = &report.notes;
    assert!(has_note(notes, StreamlabsWidget, "Alert Box", "AlertBox"));
    assert!(has_note(
        notes,
        UnknownSourceKept,
        "Collab Cam",
        "mediasoupconnector"
    ));
    assert!(has_note(
        notes,
        UnknownFilterKept,
        "Webcam › Face Mask",
        "face_mask_filter"
    ));
    assert!(has_note(notes, MissingSourceSkipped, "Live", ""));
    assert_eq!(notes.len(), 4);

    // The import is a normal collection from here on: it reloads the same.
    engine.save().unwrap();
    let (reopened, _) = open(&dir.0);
    assert_eq!(shape(&reopened.snapshot()), shape(&snapshot));
}

#[test]
fn a_file_of_the_wrong_format_is_refused_and_nothing_changes() {
    let (mut engine, changes, _dir) = engine();
    let before = engine.snapshot();

    let obs_as_streamlabs = engine.import_collection(
        &fixture("obs-studio.json"),
        ImportFormat::StreamlabsDesktop,
        "Imported",
    );
    assert!(matches!(obs_as_streamlabs, Err(Error::Collection(_))));
    let missing =
        engine.import_collection(&fixture("nope.json"), ImportFormat::ObsStudio, "Imported");
    assert!(matches!(missing, Err(Error::Io { .. })));
    let manifest = engine.import_collection(
        &fixture("streamlabs/manifest.json"),
        ImportFormat::ObsStudio,
        "Imported",
    );
    // A JSON object without sources is an empty collection, not an error.
    assert!(manifest.is_ok());

    assert_eq!(
        before.collections.list.len() + 1,
        engine.snapshot().collections.list.len()
    );
    assert_eq!(changes.lock().unwrap().len(), 1);
}

#[test]
fn collections_of_other_apps_are_found_in_the_data_directory() {
    let data = TempDir::new();
    let obs = data.0.join("obs-studio/basic/scenes");
    let streamlabs = data.0.join("slobs-client/SceneCollections");
    fs::create_dir_all(&obs).unwrap();
    fs::create_dir_all(&streamlabs).unwrap();
    fs::copy(fixture("obs-studio.json"), obs.join("Ranked_Night.json")).unwrap();
    fs::write(obs.join("Ranked_Night.json.bak"), "{}").unwrap();
    for file in ["manifest.json", "9f2c1a7e-1111-4222-8333-444455556666.json"] {
        fs::copy(fixture("streamlabs").join(file), streamlabs.join(file)).unwrap();
    }

    let found = find_importable(&data.0);
    let summary: Vec<_> = found.iter().map(|c| (c.format, c.name.as_str())).collect();
    assert_eq!(
        summary,
        [
            (ImportFormat::StreamlabsDesktop, "MLBB Stream"),
            (ImportFormat::ObsStudio, "Ranked Night"),
        ]
    );
    assert!(found[1].path.ends_with("Ranked_Night.json"));
    assert!(find_importable(&data.0.join("nothing-here")).is_empty());
}

#[test]
fn a_failed_rename_keeps_the_old_name() {
    let (mut engine, _changes, dir) = engine();
    let active = engine.snapshot().collections.active;
    let before = engine.snapshot().collections.list;
    // The collection file cannot be replaced while a directory sits in its place.
    let file = dir.0.join(format!("{active}.json"));
    fs::remove_file(&file).unwrap();
    fs::create_dir_all(file.join("blocker")).unwrap();

    assert!(matches!(
        engine.rename_collection(&active, "Renamed"),
        Err(Error::Io { .. })
    ));
    assert_eq!(engine.snapshot().collections.list, before);
    fs::remove_dir_all(&file).unwrap();
    engine.save().unwrap();
    let saved: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    assert_ne!(saved["name"], "Renamed");
}

#[test]
fn streamlabs_manifest_ids_cannot_leave_the_folder() {
    let data = TempDir::new();
    let streamlabs = data.0.join("slobs-client/SceneCollections");
    fs::create_dir_all(&streamlabs).unwrap();
    fs::write(data.0.join("slobs-client/outside.json"), "{}").unwrap();
    fs::write(
        streamlabs.join("manifest.json"),
        r#"{"collections":[{"id":"../outside","name":"Escape"}]}"#,
    )
    .unwrap();

    assert!(find_importable(&data.0).is_empty());
}

#[test]
fn oversized_collection_files_are_refused() {
    let (mut engine, _changes, dir) = engine();
    let big = dir.0.join("big.import");
    let file = fs::File::create(&big).unwrap();
    file.set_len(33 * 1024 * 1024).unwrap();

    assert!(matches!(
        engine.import_collection(&big, ImportFormat::ObsStudio, "Imported"),
        Err(Error::Collection(message)) if message.contains("larger")
    ));
}

/// The uuids of every scene, then every source, in list order.
fn uuids(engine: &Engine) -> Vec<String> {
    let scenes = engine.scenes().iter().map(|scene| scene.uuid.clone());
    let sources = engine.sources().iter().map(|source| source.uuid.clone());
    scenes.chain(sources).collect()
}

#[test]
fn scenes_and_sources_keep_their_uuid_across_a_save_and_a_restart() {
    let (mut engine, _changes, dir) = engine();
    let scene = first_scene(&engine);
    engine
        .create_source(Some(scene), new_source(SourceKind::Color, "Backdrop"))
        .unwrap();
    engine.create_scene("Be Right Back").unwrap();
    // A copy is another scene: it must not answer to the original's hotkey.
    engine.duplicate_scene(scene).unwrap();

    let before = uuids(&engine);
    assert_eq!(before.len(), 4);
    for (index, uuid) in before.iter().enumerate() {
        // The form libobs keeps: 8-4-4-4-12, version 4.
        assert_eq!(uuid.len(), 36, "{uuid}");
        assert_eq!(
            uuid.split('-').map(str::len).collect::<Vec<_>>(),
            [8, 4, 4, 4, 12]
        );
        assert_eq!(&uuid[14..15], "4", "{uuid}");
        assert!(
            !before[..index].contains(uuid),
            "{uuid} was handed out twice"
        );
    }

    engine.save().unwrap();
    drop(engine);
    let (engine, _changes) = open(&dir.0);
    // Session ids are new after a restart; uuids are not.
    assert_eq!(uuids(&engine), before);
}

#[test]
fn an_imported_obs_collection_keeps_the_uuids_obs_gave_it() {
    let (mut engine, _changes, dir) = engine();
    engine
        .import_collection(
            &fixture("obs-studio.json"),
            ImportFormat::ObsStudio,
            "Imported",
        )
        .unwrap();
    let camera = "0b1c2d3e-0000-4000-8000-000000000011";
    assert_eq!(source(&engine.snapshot(), "Camera").uuid, camera);

    let before = uuids(&engine);
    drop(engine);
    let (engine, _changes) = open(&dir.0);
    assert_eq!(uuids(&engine), before);
    assert_eq!(source(&engine.snapshot(), "Camera").uuid, camera);
}

#[test]
fn a_collection_without_uuids_gets_them_and_keeps_them_after_the_next_save() {
    let (mut engine, _changes, dir) = engine();
    let file = dir.0.join("old.txt");
    let old = json!({
        "sources": [
            { "id": "color_source", "name": "Backdrop", "settings": {} },
            // Not a UUID: libobs would replace it too.
            { "id": "image_source", "name": "Logo", "uuid": "7", "settings": {} },
            { "id": "scene", "name": "Main", "settings": { "items": [{ "name": "Backdrop" }] } },
        ],
    });
    fs::write(&file, old.to_string()).unwrap();
    let report = engine
        .import_collection(&file, ImportFormat::ObsStudio, "Imported setup")
        .unwrap();
    // The file does not say its name, so it takes the one the caller offers.
    assert_eq!(report.collection.name, "Imported setup");

    let before = uuids(&engine);
    assert_eq!(before.len(), 3);
    assert!(before.iter().all(|uuid| uuid.len() == 36), "{before:?}");
    assert_eq!(item_names(&engine.snapshot(), "Main"), ["Backdrop"]);

    engine.save().unwrap();
    let path = dir.0.join(format!("{}.json", report.collection.id));
    let saved: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    let backdrop = source(&engine.snapshot(), "Backdrop").uuid.clone();
    let main = saved["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "Main");
    assert_eq!(
        main.unwrap()["settings"]["items"][0]["source_uuid"],
        backdrop
    );

    drop(engine);
    let (engine, _changes) = open(&dir.0);
    assert_eq!(uuids(&engine), before);
}

#[test]
fn a_uuid_two_entries_share_stays_with_the_first() {
    let (mut engine, _changes, dir) = engine();
    let file = dir.0.join("shared.txt");
    let shared = "0b1c2d3e-0000-4000-8000-0000000000aa";
    let doc = json!({
        "sources": [
            { "id": "color_source", "name": "Backdrop", "uuid": shared, "settings": {} },
            { "id": "image_source", "name": "Logo", "uuid": shared, "settings": {} },
            { "id": "scene", "name": "Main", "uuid": shared, "settings": {
                "items": [{ "name": "Logo", "source_uuid": shared }],
            } },
        ],
    });
    fs::write(&file, doc.to_string()).unwrap();
    engine
        .import_collection(&file, ImportFormat::ObsStudio, "Shared")
        .unwrap();

    let snapshot = engine.snapshot();
    assert_eq!(source(&snapshot, "Backdrop").uuid, shared);
    let all = uuids(&engine);
    assert!(
        (1..all.len()).all(|i| !all[..i].contains(&all[i])),
        "{all:?}"
    );
    // The item names the uuid, so it is on the source that kept it.
    assert_eq!(item_names(&snapshot, "Main"), ["Backdrop"]);
}

#[test]
fn a_new_collection_names_its_first_scene_as_asked() {
    let (mut engine, _changes, _dir) = engine();
    engine.create_collection("Valorant", "Adegan").unwrap();
    assert_eq!(scene_names(&engine), ["Adegan"]);
    assert!(matches!(
        engine.create_collection("Other", "  "),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        engine.import_collection(&fixture("obs-studio.json"), ImportFormat::ObsStudio, ""),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn a_capture_source_names_what_it_captures_under_one_key() {
    let (mut engine, _, _dir) = engine();
    let scene = engine.program_scene();
    let key = |engine: &Engine, kind, source| engine.capture_device_key(kind, source).unwrap();

    // A new source: the key of the type the engine would create on this system.
    let display = if cfg!(target_os = "macos") {
        "display_uuid"
    } else {
        "monitor_id"
    };
    assert_eq!(key(&engine, SourceKind::Display, None), Some(display));
    assert_eq!(key(&engine, SourceKind::Window, None), Some("window"));
    assert_eq!(
        key(&engine, SourceKind::AudioInput, None),
        Some("device_id")
    );
    assert_eq!(key(&engine, SourceKind::Color, None), None);
    assert_eq!(key(&engine, SourceKind::Browser, None), None);

    // The choice is a plain setting: written with the source, changed by a patch, and gone
    // again (the default device) when the patch resets it.
    let mut new = new_source(SourceKind::Window, "Game");
    new.settings
        .insert("window".into(), json!("Game:Class:game.exe"));
    let source = engine.create_source(Some(scene), new).unwrap();
    assert_eq!(
        key(&engine, SourceKind::Window, Some(source)),
        Some("window")
    );
    let chosen = |engine: &Engine| {
        let source = engine
            .sources()
            .iter()
            .find(|each| each.id == source)
            .unwrap();
        source.settings.get("window").cloned()
    };
    assert_eq!(chosen(&engine), Some(json!("Game:Class:game.exe")));
    let patch = |value: Value| json!({ "window": value }).as_object().cloned().unwrap();
    engine
        .update_source_settings(source, patch(json!("Other:Class:other.exe")))
        .unwrap();
    assert_eq!(chosen(&engine), Some(json!("Other:Class:other.exe")));
    engine
        .update_source_settings(source, patch(Value::Null))
        .unwrap();
    assert_eq!(chosen(&engine), None);

    assert!(matches!(
        engine.capture_device_key(SourceKind::Window, Some(SourceId(9999))),
        Err(Error::NotFound(_))
    ));
}

#[test]
fn a_capture_shows_the_pointer_under_the_key_of_its_type() {
    let (mut engine, _, _dir) = engine();
    let scene = engine.program_scene();
    let mac = cfg!(target_os = "macos");
    for (kind, windows) in [
        (SourceKind::Display, "capture_cursor"),
        (SourceKind::Window, "cursor"),
        (SourceKind::Game, "capture_cursor"),
    ] {
        let expected = Some(if mac { "show_cursor" } else { windows });
        assert_eq!(engine.capture_cursor_key(kind, None).unwrap(), expected);
        let source = new_source(kind, &format!("{kind:?}"));
        let source = engine.create_source(Some(scene), source).unwrap();
        assert_eq!(
            engine.capture_cursor_key(kind, Some(source)).unwrap(),
            expected
        );
    }
    assert_eq!(
        engine.capture_cursor_key(SourceKind::Camera, None).unwrap(),
        None
    );
    assert!(matches!(
        engine.capture_cursor_key(SourceKind::Window, Some(SourceId(9999))),
        Err(Error::NotFound(_))
    ));
}

#[cfg(media)]
#[test]
fn the_pointer_is_captured_unless_the_type_s_own_key_says_no() {
    let shows = |obs_id, value: Value| collection::shows_cursor(obs_id, &settings(value));
    for obs_id in [
        "screen_capture",
        "monitor_capture",
        "window_capture",
        "game_capture",
    ] {
        let key = collection::cursor_key(obs_id).unwrap();
        assert!(shows(obs_id, json!({})));
        assert!(shows(obs_id, json!({ key: true })));
        assert!(!shows(obs_id, json!({ key: false })));
    }
    // Another type's key says nothing.
    assert!(shows("monitor_capture", json!({ "cursor": false })));
}

// ---------------------------------------------------------------------------------------------
// Duplicate, mixer visibility, flip, video delay
// ---------------------------------------------------------------------------------------------

/// The active collection file, as JSON.
fn collection_file(engine: &Engine, dir: &Path) -> Value {
    let path = dir.join(format!("{}.json", engine.snapshot().collections.active));
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn a_duplicate_is_an_independent_copy_next_to_the_original() {
    let (mut engine, changes, _dir) = engine();
    let scene = first_scene(&engine);
    engine.set_vertical_canvas(true);
    engine
        .create_source(Some(scene), new_source(SourceKind::Image, "Logo"))
        .unwrap();
    let camera = engine
        .create_source(
            Some(scene),
            NewSource {
                settings: settings(json!({ "device": "USB Webcam" })),
                ..new_source(SourceKind::Camera, "Camera")
            },
        )
        .unwrap();
    // Takes the name a plain copy would get, so the copy has to look further.
    engine.create_scene("Camera 2").unwrap();
    engine
        .add_filter(camera, new_filter(FilterKind::ChromaKey, "Key"))
        .unwrap();
    let original = item(&engine.snapshot(), "Scene", "Camera").id;
    let transform = Transform {
        flip_horizontal: true,
        ..box_at(100.0, 50.0, 640.0, 360.0)
    };
    engine
        .set_item_transform(scene, original, CanvasKind::Horizontal, transform)
        .unwrap();

    let copy = engine.duplicate_source(scene, original).unwrap();
    let snapshot = engine.snapshot();
    assert_eq!(
        item_names(&snapshot, "Scene"),
        ["Camera 3", "Camera", "Logo"]
    );
    let (old, new) = (source(&snapshot, "Camera"), source(&snapshot, "Camera 3"));
    assert_ne!((old.id, &old.uuid), (new.id, &new.uuid));
    assert_eq!((new.kind, &new.settings), (old.kind, &old.settings));
    assert_eq!(new.filters.len(), 1);
    assert_eq!(
        (&new.filters[0].name, new.filters[0].kind),
        (&old.filters[0].name, old.filters[0].kind)
    );
    assert_ne!(new.filters[0].id, old.filters[0].id);
    let old_item = item(&snapshot, "Scene", "Camera");
    let new_item = item(&snapshot, "Scene", "Camera 3");
    assert_eq!(new_item.id, copy);
    assert_ne!(new_item.id, old_item.id);
    assert_eq!(new_item.horizontal, old_item.horizontal);
    assert!(new_item.vertical.is_some());
    assert_eq!(new_item.vertical, old_item.vertical);
    assert!(matches!(
        &last(&changes)[..],
        [Change::Source(added), Change::Scene(_)] if added.id == new.id
    ));

    // Independent: changing or deleting the original leaves the copy alone.
    let new_id = new.id;
    engine
        .update_source_settings(camera, settings(json!({ "device": "Other" })))
        .unwrap();
    engine.remove_source(camera).unwrap();
    let snapshot = engine.snapshot();
    let left = source(&snapshot, "Camera 3");
    assert_eq!(
        (left.id, &left.settings["device"]),
        (new_id, &json!("USB Webcam"))
    );

    assert!(matches!(
        engine.duplicate_source(scene, ItemId(999)),
        Err(Error::NotFound(_))
    ));
}

#[test]
fn a_channel_hidden_from_the_mixer_stays_hidden_after_a_restart() {
    let (mut engine, changes, dir) = engine();
    let scene = first_scene(&engine);
    let mic = engine
        .create_source(None, new_source(SourceKind::AudioInput, "Mic"))
        .unwrap();
    let image = engine
        .create_source(Some(scene), new_source(SourceKind::Image, "Logo"))
        .unwrap();
    engine.set_channel_hidden(mic, true).unwrap();
    assert!(matches!(&last(&changes)[..], [Change::Source(source)] if source.id == mic));
    let audio = source(&engine.snapshot(), "Mic").audio.unwrap();
    // Only the mixer list changes: the channel keeps playing.
    assert_eq!((audio.hidden_in_mixer, audio.muted), (true, false));
    assert!(matches!(
        engine.set_channel_hidden(image, true),
        Err(Error::NoAudio(_))
    ));
    engine.save().unwrap();

    let file = collection_file(&engine, &dir.0);
    let sources = file["sources"].as_array().unwrap();
    let saved = sources.iter().find(|s| s["name"] == "Mic").unwrap();
    assert_eq!(saved["private_settings"]["mixer_hidden"], true);
    let (mut reopened, _) = open(&dir.0);
    let mic = source(&reopened.snapshot(), "Mic").id;
    assert!(
        source(&reopened.snapshot(), "Mic")
            .audio
            .unwrap()
            .hidden_in_mixer
    );

    // Shown again, the key goes, which is also what a collection from before the flag looks like.
    reopened.set_channel_hidden(mic, false).unwrap();
    reopened.save().unwrap();
    let file = collection_file(&reopened, &dir.0);
    assert!(!file.to_string().contains("mixer_hidden"));
    let (reopened, _) = open(&dir.0);
    assert!(
        !source(&reopened.snapshot(), "Mic")
            .audio
            .unwrap()
            .hidden_in_mixer
    );
}

#[test]
fn sync_offset_balance_mono_and_tracks_are_checked_and_kept_after_a_restart() {
    let (mut engine, changes, dir) = engine();
    let mic = engine
        .create_source(None, new_source(SourceKind::AudioInput, "Mic"))
        .unwrap();
    let scene = first_scene(&engine);
    let image = engine
        .create_source(Some(scene), new_source(SourceKind::Image, "Logo"))
        .unwrap();
    assert_eq!(
        source(&engine.snapshot(), "Mic").audio,
        Some(AudioChannel::default())
    );
    assert_eq!(AudioChannel::default().tracks, ALL_TRACKS);

    engine.set_sync_offset(mic, 250).unwrap();
    assert!(matches!(&last(&changes)[..], [Change::Source(source)] if source.id == mic));
    engine.set_balance(mic, -0.5).unwrap();
    engine.set_mono(mic, true).unwrap();
    engine.set_audio_tracks(mic, 0b101).unwrap();
    let set = AudioChannel {
        sync_offset_ms: 250,
        balance: -0.5,
        mono: true,
        tracks: 0b101,
        ..AudioChannel::default()
    };
    assert_eq!(source(&engine.snapshot(), "Mic").audio, Some(set));

    // Out of range: nothing changes and nothing is reported.
    let before = changes.lock().unwrap().len();
    let invalid = |result: Result<(), Error>| matches!(result, Err(Error::Invalid(_)));
    assert!(invalid(engine.set_sync_offset(mic, -951)));
    assert!(invalid(engine.set_sync_offset(mic, 20_001)));
    assert!(invalid(engine.set_balance(mic, 1.5)));
    assert!(invalid(engine.set_balance(mic, f64::NAN)));
    assert!(invalid(engine.set_audio_tracks(mic, 0b100_0000)));
    assert!(matches!(
        engine.set_mono(image, true),
        Err(Error::NoAudio(_))
    ));
    assert_eq!(changes.lock().unwrap().len(), before);
    assert_eq!(source(&engine.snapshot(), "Mic").audio, Some(set));

    // Saved as libobs keeps them: nanoseconds, 0 to 1, a flag bit and a mask.
    let keys = |file: &Value| {
        let sources = file["sources"].as_array().unwrap();
        let saved = sources.iter().find(|s| s["name"] == "Mic").unwrap();
        ["sync", "balance", "flags", "mixers"].map(|key| saved[key].clone())
    };
    engine.save().unwrap();
    let saved = keys(&collection_file(&engine, &dir.0));
    assert_eq!(saved, [json!(250_000_000), json!(0.25), json!(2), json!(5)]);
    let (mut reopened, _) = open(&dir.0);
    assert_eq!(source(&reopened.snapshot(), "Mic").audio, Some(set));

    // Back to the defaults, which libobs reads the same.
    let mic = source(&reopened.snapshot(), "Mic").id;
    reopened.set_sync_offset(mic, 0).unwrap();
    reopened.set_balance(mic, 0.0).unwrap();
    reopened.set_mono(mic, false).unwrap();
    reopened.set_audio_tracks(mic, ALL_TRACKS).unwrap();
    reopened.save().unwrap();
    let saved = keys(&collection_file(&reopened, &dir.0));
    assert_eq!(saved, [json!(0), json!(0.5), json!(0), json!(63)]);
}

#[test]
fn an_obs_sync_offset_balance_mono_flag_and_tracks_are_imported_and_what_obs_wrote_stays() {
    let (mut engine, _changes, dir) = engine();
    let file = dir.0.join("obs.json");
    let mic = json!({
        "id": "wasapi_input_capture", "name": "Mic", "settings": {},
        // An unknown flag next to mono, and mixer bits libobs sets beyond its six tracks.
        "sync": 120_000_000, "balance": 0.25, "flags": 3, "mixers": 0b1000_0101,
    });
    // An offset earlier than the mixer can play, and a source without the keys (libobs'
    // defaults).
    let early = json!({
        "id": "wasapi_output_capture", "name": "Desktop", "settings": {}, "sync": -2_000_000_000,
    });
    let plain = json!({ "id": "wasapi_output_capture", "name": "Music", "settings": {} });
    let scene = json!({ "id": "scene", "name": "Main", "settings": { "items": [] } });
    let collection = json!({ "sources": [mic, early, plain, scene] });
    fs::write(&file, collection.to_string()).unwrap();
    engine
        .import_collection(&file, ImportFormat::ObsStudio, "OBS")
        .unwrap();
    let snapshot = engine.snapshot();
    let audio = |name: &str| source(&snapshot, name).audio.unwrap();
    let mic = audio("Mic");
    assert_eq!(
        (mic.sync_offset_ms, mic.balance, mic.mono, mic.tracks),
        (120, -0.5, true, 0b101)
    );
    assert_eq!(audio("Desktop").sync_offset_ms, -950);
    assert_eq!(audio("Music"), AudioChannel::default());

    // Saved unchanged, what libobs wrote stays, the negative offset too; a source that had no
    // keys gets none.
    engine.save().unwrap();
    let saved = |engine: &Engine, name: &str| {
        let file = collection_file(engine, &dir.0);
        let sources = file["sources"].as_array().unwrap().clone();
        sources.into_iter().find(|s| s["name"] == name).unwrap()
    };
    let keys = |source: &Value| ["sync", "balance", "flags", "mixers"].map(|k| source[k].clone());
    let mic = saved(&engine, "Mic");
    let obs = [json!(120_000_000), json!(0.25), json!(3), json!(133)];
    assert_eq!(keys(&mic), obs);
    assert_eq!(saved(&engine, "Desktop")["sync"], -2_000_000_000_i64);
    assert_eq!(
        keys(&saved(&engine, "Music")),
        [(); 4].map(|()| Value::Null)
    );

    // A change writes only its own key, and keeps the other flags.
    let id = source(&engine.snapshot(), "Mic").id;
    engine.set_mono(id, false).unwrap();
    engine.set_audio_tracks(id, 0b11).unwrap();
    engine.save().unwrap();
    let mic = saved(&engine, "Mic");
    let changed = [json!(120_000_000), json!(0.25), json!(1), json!(3)];
    assert_eq!(keys(&mic), changed);
}

#[test]
fn a_flipped_box_survives_a_restart_on_both_canvases() {
    let (mut engine, _changes, dir) = engine();
    let scene = first_scene(&engine);
    engine.set_vertical_canvas(true);
    engine
        .create_source(Some(scene), new_source(SourceKind::Image, "Logo"))
        .unwrap();
    let logo = item(&engine.snapshot(), "Scene", "Logo").id;
    let unflipped = box_at(10.0, 20.0, 300.0, 200.0);
    let flipped = Transform {
        flip_horizontal: true,
        flip_vertical: true,
        ..unflipped
    };
    for canvas in [CanvasKind::Horizontal, CanvasKind::Vertical] {
        engine
            .set_item_transform(scene, logo, canvas, flipped)
            .unwrap();
    }
    engine.save().unwrap();

    // Saved the way OBS saves a flipped box: a negative scale.
    let file = collection_file(&engine, &dir.0);
    let sources = file["sources"].as_array().unwrap();
    let saved = sources.iter().find(|s| s["id"] == "scene").unwrap();
    let entry = &saved["settings"]["items"][0];
    assert_eq!(entry["scale"], json!({ "x": -1.0, "y": -1.0 }));
    let vertical = &entry["private_settings"]["streamgg_vertical"];
    assert_eq!(vertical["scale"], json!({ "x": -1.0, "y": -1.0 }));

    let (mut engine, _) = open(&dir.0);
    let scene = first_scene(&engine);
    let stored = item(&engine.snapshot(), "Scene", "Logo").clone();
    assert_eq!(stored.horizontal.transform, flipped);
    assert_eq!(stored.vertical.unwrap().transform, flipped);

    engine
        .set_item_transform(scene, stored.id, CanvasKind::Horizontal, unflipped)
        .unwrap();
    engine.save().unwrap();
    let (mut engine, _) = open(&dir.0);
    let scene = first_scene(&engine);
    let stored = item(&engine.snapshot(), "Scene", "Logo").clone();
    assert_eq!(stored.horizontal.transform, unflipped);

    // A scaled item flips with its own negative scale, not with the flags.
    for (flip_horizontal, flip_vertical) in [(true, false), (false, true)] {
        let scaled = Transform {
            flip_horizontal,
            flip_vertical,
            ..scale_at(0.0, 0.0, 1.0)
        };
        assert!(matches!(
            engine.set_item_transform(scene, stored.id, CanvasKind::Horizontal, scaled),
            Err(Error::Invalid(_))
        ));
    }
}

/// The only item of the scene `Scene` in the saved file of the loaded collection.
fn saved_item(engine: &Engine, dir: &Path) -> Value {
    let file = collection_file(engine, dir);
    let sources = file["sources"].as_array().unwrap();
    let scene = sources.iter().find(|s| s["id"] == "scene").unwrap();
    scene["settings"]["items"][0].clone()
}

/// A colour source, whose size is known without a backend, of 800 × 600.
fn colour_item(engine: &mut Engine) -> (SceneId, SourceId, ItemId) {
    let scene = first_scene(engine);
    let colour = NewSource {
        settings: settings(json!({ "width": 800, "height": 600 })),
        ..new_source(SourceKind::Color, "Colour")
    };
    let source = engine.create_source(Some(scene), colour).unwrap();
    (
        scene,
        source,
        item(&engine.snapshot(), "Scene", "Colour").id,
    )
}

#[test]
fn a_crop_is_checked_reported_and_survives_a_restart_in_the_obs_keys() {
    let (mut engine, changes, dir) = engine();
    let (scene, source, colour) = colour_item(&mut engine);
    assert_eq!(engine.source_size(source), Some((800, 600)));
    assert_eq!(engine.source_size(SourceId(9999)), None);

    let crop = Crop {
        left: 100,
        top: 20,
        right: 300,
        bottom: 0,
    };
    engine.set_item_crop(scene, colour, crop).unwrap();
    assert!(matches!(
        &last(&changes)[..],
        [Change::Scene(changed)] if changed.items[0].crop == crop
    ));
    let revision = engine.snapshot().revision;
    engine.set_item_crop(scene, colour, crop).unwrap();
    // The picture would be empty, across or down: refused, and nothing changes.
    for empty in [
        Crop { right: 700, ..crop },
        Crop {
            bottom: 580,
            ..crop
        },
        Crop {
            left: u32::MAX,
            right: u32::MAX,
            ..crop
        },
    ] {
        let refused = engine.set_item_crop(scene, colour, empty);
        assert!(matches!(refused, Err(Error::Invalid(_))), "{empty:?}");
    }
    assert!(matches!(
        engine.set_item_crop(scene, ItemId(99), crop),
        Err(Error::NotFound(_))
    ));
    assert_eq!(engine.snapshot().revision, revision);

    let placed = item(&engine.snapshot(), "Scene", "Colour").horizontal;
    engine.save().unwrap();
    let entry = saved_item(&engine, &dir.0);
    let keys = ["crop_left", "crop_top", "crop_right", "crop_bottom"];
    assert_eq!(
        keys.map(|key| entry[key].as_u64()),
        [100, 20, 300, 0].map(Some)
    );
    let (mut engine, _) = open(&dir.0);
    let stored = item(&engine.snapshot(), "Scene", "Colour").clone();
    assert_eq!((stored.crop, stored.horizontal), (crop, placed));

    let scene = first_scene(&engine);
    engine
        .set_item_crop(scene, stored.id, Crop::default())
        .unwrap();
    engine.save().unwrap();
    let entry = saved_item(&engine, &dir.0);
    assert!(keys.iter().all(|key| entry[key] == 0));
}

#[cfg(media)]
#[test]
fn a_crop_is_shared_by_both_canvases_and_keeps_the_picture_in_place_on_each() {
    let (mut engine, _changes, _dir) = engine();
    engine.set_vertical_canvas(true);
    let (scene, source, colour) = colour_item(&mut engine);
    let place = |engine: &mut Engine, canvas, transform| {
        engine
            .set_item_transform(scene, colour, canvas, transform)
            .unwrap();
    };
    // At twice the size with bars left and right, and at half the size.
    let wide = box_at(100.0, 0.0, 1800.0, 1200.0);
    place(&mut engine, CanvasKind::Horizontal, wide);
    let small = box_at(10.0, 20.0, 400.0, 300.0);
    place(&mut engine, CanvasKind::Vertical, small);
    let crop = Crop {
        left: 200,
        bottom: 100,
        ..Crop::default()
    };
    engine.set_item_crop(scene, colour, crop).unwrap();
    let cropped = item(&engine.snapshot(), "Scene", "Colour").clone();
    assert_eq!(
        cropped.horizontal.transform,
        box_at(600.0, 0.0, 1200.0, 1000.0)
    );
    assert_eq!(
        cropped.vertical.unwrap().transform,
        box_at(110.0, 20.0, 300.0, 250.0)
    );

    // The pixels of an item's crop are those the source's crop filters leave.
    let filter = NewFilter {
        settings: settings(json!({ "left": 300 })),
        ..new_filter(FilterKind::Crop, "Crop")
    };
    engine.add_filter(source, filter).unwrap();
    assert_eq!(engine.source_size(source), Some((500, 600)));
    let all = Crop {
        left: 500,
        ..Crop::default()
    };
    assert!(engine.set_item_crop(scene, colour, all).is_err());
}

/// A box an earlier version saved, or OBS: flipped down by a negative y scale, on the horizontal
/// canvas only, with a crop.
#[test]
fn an_older_file_keeps_its_crop_and_its_vertical_flip() {
    let (mut engine, _changes, dir) = engine();
    engine.set_vertical_canvas(true);
    colour_item(&mut engine);
    engine.save().unwrap();
    let path = dir
        .0
        .join(format!("{}.json", engine.snapshot().collections.active));
    let mut file = collection_file(&engine, &dir.0);
    drop(engine);
    let sources = file["sources"].as_array_mut().unwrap();
    let scene = sources.iter_mut().find(|s| s["id"] == "scene").unwrap();
    let entry = scene["settings"]["items"][0].as_object_mut().unwrap();
    entry.insert("scale".into(), json!({ "x": 0.5, "y": -0.25 }));
    entry.insert("crop_top".into(), json!(12));
    entry.insert("crop_left".into(), json!(-5));
    entry.remove("crop_right");
    fs::write(&path, file.to_string()).unwrap();

    let (engine, _) = open(&dir.0);
    let stored = item(&engine.snapshot(), "Scene", "Colour").clone();
    let crop = Crop {
        top: 12,
        ..Crop::default()
    };
    assert_eq!(stored.crop, crop);
    let flips = |placement: Placement| {
        let transform = placement.transform;
        (transform.flip_horizontal, transform.flip_vertical)
    };
    assert_eq!(flips(stored.horizontal), (false, true));
    assert_eq!(flips(stored.vertical.unwrap()), (false, false));
    engine.save().unwrap();
    let entry = saved_item(&engine, &dir.0);
    assert_eq!(entry["scale"], json!({ "x": 0.5, "y": -0.25 }));
}

#[test]
fn values_from_before_the_flip_and_the_hidden_flag_read_as_off() {
    let transform: Transform = serde_json::from_value(json!({
        "x": 1.0, "y": 2.0, "rotation": 0.0,
        "sizing": { "mode": "box", "width": 10.0, "height": 5.0, "fit": "contain" }
    }))
    .unwrap();
    assert!(!transform.flip_horizontal && !transform.flip_vertical);
    let channel: AudioChannel =
        serde_json::from_value(json!({ "volume": 1.0, "muted": false, "monitoring": "off" }))
            .unwrap();
    assert!(!channel.hidden_in_mixer);
}

#[test]
fn a_video_delay_goes_only_on_sources_that_deliver_frames_asynchronously() {
    let (mut engine, _changes, _dir) = engine();
    let scene = first_scene(&engine);
    let camera = engine
        .create_source(Some(scene), new_source(SourceKind::Camera, "Camera"))
        .unwrap();
    let image = engine
        .create_source(Some(scene), new_source(SourceKind::Image, "Logo"))
        .unwrap();
    let delay = NewFilter {
        settings: settings(json!({ "delay_ms": 300 })),
        ..new_filter(FilterKind::VideoDelay, "Video delay")
    };
    engine.add_filter(camera, delay.clone()).unwrap();
    let snapshot = engine.snapshot();
    assert_eq!(
        source(&snapshot, "Camera").filters[0].obs_id,
        "async_delay_filter"
    );
    assert!(matches!(
        engine.add_filter(image, delay),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn folders_organise_the_sources_list_keep_their_items_together_and_survive_a_restart() {
    let (mut engine, _changes, dir) = engine();
    let scene = first_scene(&engine);
    for name in ["Camera", "Logo", "Text"] {
        engine
            .create_source(Some(scene), new_source(SourceKind::Image, name))
            .unwrap();
    }
    let id = |engine: &Engine, name: &str| item(&engine.snapshot(), "Scene", name).id;
    assert_eq!(
        item_names(&engine.snapshot(), "Scene"),
        ["Text", "Logo", "Camera"]
    );

    let overlays = engine.add_folder(scene, "  Overlays ").unwrap();
    assert!(engine.add_folder(scene, "   ").is_err());
    engine
        .set_item_folder(scene, id(&engine, "Text"), Some(overlays))
        .unwrap();
    // Camera joins the folder and moves right behind its other item, past Logo.
    engine
        .set_item_folder(scene, id(&engine, "Camera"), Some(overlays))
        .unwrap();
    assert_eq!(
        item_names(&engine.snapshot(), "Scene"),
        ["Text", "Camera", "Logo"]
    );
    assert!(
        engine
            .set_item_folder(scene, id(&engine, "Logo"), Some(FolderId(99)))
            .is_err()
    );
    engine.rename_folder(scene, overlays, "On screen").unwrap();
    engine.save().unwrap();

    let (mut engine, _) = open(&dir.0);
    let scene = first_scene(&engine);
    let snapshot = engine.snapshot();
    let folders = &self::scene(&snapshot, "Scene").folders;
    assert_eq!(
        folders,
        &[Folder {
            id: overlays,
            name: "On screen".into()
        }]
    );
    assert_eq!(item(&snapshot, "Scene", "Camera").folder, Some(overlays));
    assert_eq!(item(&snapshot, "Scene", "Logo").folder, None);

    // Removing the folder keeps its items, out of any folder.
    engine.remove_folder(scene, overlays).unwrap();
    let snapshot = engine.snapshot();
    assert!(self::scene(&snapshot, "Scene").folders.is_empty());
    assert_eq!(item_names(&snapshot, "Scene"), ["Text", "Camera", "Logo"]);
    assert!(
        self::scene(&snapshot, "Scene")
            .items
            .iter()
            .all(|item| item.folder.is_none())
    );
}

/// Imported items sized by a scale become the box they are drawn in once the backend knows the
/// source's size, so they can be selected, moved and resized.
#[cfg(media)]
#[test]
fn a_scaled_item_becomes_the_box_it_is_drawn_in_once_its_size_is_known() {
    let (mut engine, _changes, _dir) = engine();
    let scene = first_scene(&engine);
    for name in ["Capture", "Mirrored"] {
        engine
            .create_source(Some(scene), new_source(SourceKind::Image, name))
            .unwrap();
    }
    let id = |engine: &Engine, name: &str| item(&engine.snapshot(), "Scene", name).id;
    let source = |engine: &Engine, name: &str| self::source(&engine.snapshot(), name).id;
    let mirrored = Transform {
        sizing: Sizing::Scale { x: -0.5, y: 0.5 },
        ..scale_at(100.0, 50.0, 0.5)
    };
    let plain = scale_at(100.0, 50.0, 0.5);
    let capture = id(&engine, "Capture");
    engine
        .set_item_transform(scene, capture, CanvasKind::Horizontal, plain)
        .unwrap();
    // Cropped by 100 px on the left, as an OBS item can be.
    let index = engine
        .doc
        .scenes
        .iter()
        .position(|s| s.id == scene)
        .unwrap();
    let mut items = engine.doc.scenes[index].items.iter_mut();
    items.find(|i| i.id == capture).unwrap().crop.left = 100;
    let other = id(&engine, "Mirrored");
    engine
        .set_item_transform(scene, other, CanvasKind::Horizontal, mirrored)
        .unwrap();

    engine.box_scaled_items(source(&engine, "Capture"), (1920, 1080), None);
    engine.box_scaled_items(source(&engine, "Mirrored"), (640, 360), None);

    let snapshot = engine.snapshot();
    let boxed = item(&snapshot, "Scene", "Capture").horizontal.transform;
    assert_eq!(
        boxed,
        Transform {
            sizing: Sizing::Box {
                width: 910.0,
                height: 540.0,
                fit: Fit::Stretch
            },
            ..plain
        }
    );
    // A mirrored one keeps its scale.
    assert_eq!(
        item(&snapshot, "Scene", "Mirrored").horizontal.transform,
        mirrored
    );
}

/// Where a scaled item of `source_name` ends up once StreamGG opened the source at `size`, while
/// OBS had it at `default` (the device's default format): its box, its crop, and the transform of
/// a mirrored copy.
#[cfg(media)]
fn rebased(
    engine: &mut Engine,
    source_name: &str,
    size: (u32, u32),
    default: Option<(u32, u32)>,
) -> (Sizing, [u32; 4]) {
    let id = source(&engine.snapshot(), source_name).id;
    engine.box_scaled_items(id, size, default);
    let item = engine
        .doc
        .scenes
        .iter()
        .flat_map(|scene| &scene.items)
        .find(|item| item.source == id)
        .unwrap();
    let Crop {
        left,
        top,
        right,
        bottom,
    } = item.crop;
    let crop = [left, top, right, bottom];
    (item.horizontal.transform.sizing, crop)
}

/// A camera OBS opened at its 4K default and StreamGG at 1080p keeps the size it had in OBS:
/// the box comes from the 4K picture, and the crop moves to the 1080p one.
#[cfg(media)]
#[test]
fn an_imported_camera_keeps_its_obs_size_when_opened_smaller_than_its_default() {
    let stretch = |width, height| Sizing::Box {
        width,
        height,
        fit: Fit::Stretch,
    };
    // OBS: (3840 - 2 * 120) * 0.25 by 2160 * 0.25.
    let (mut engine, _changes, _dir) = engine();
    engine
        .import_collection(&fixture("obs-studio.json"), ImportFormat::ObsStudio, "OBS")
        .unwrap();
    let boxed = rebased(&mut engine, "Camera", (1920, 1080), Some((3840, 2160)));
    assert_eq!(boxed, (stretch(900.0, 540.0), [60, 0, 60, 0]));
    // Moved once: a later report leaves it as it is.
    let again = rebased(&mut engine, "Camera", (1920, 1080), Some((3840, 2160)));
    assert_eq!(again, boxed);

    // Streamlabs collections take the same path (crop 100 on each side, scale 0.25).
    let (mut engine, _changes, _dir) = self::engine();
    let file = fixture("streamlabs/9f2c1a7e-1111-4222-8333-444455556666.json");
    engine
        .import_collection(&file, ImportFormat::StreamlabsDesktop, "SL")
        .unwrap();
    let boxed = rebased(&mut engine, "Webcam", (1920, 1080), Some((3840, 2160)));
    assert_eq!(boxed, (stretch(910.0, 540.0), [50, 0, 50, 0]));
}

/// A resolution set by hand in OBS is the size its items were scaled against, whatever the
/// device's default and whatever StreamGG opened.
#[cfg(media)]
#[test]
fn a_camera_resolution_set_by_hand_is_the_size_its_items_were_scaled_against() {
    let (mut engine, _changes, _dir) = engine();
    engine
        .import_collection(&fixture("obs-studio.json"), ImportFormat::ObsStudio, "OBS")
        .unwrap();
    let id = source(&engine.snapshot(), "Camera").id;
    let at = engine.doc.sources.iter().position(|s| s.id == id).unwrap();
    let settings = &mut engine.doc.sources[at].settings;
    settings.insert("res_type".into(), json!(1));
    settings.insert("resolution".into(), json!("2560x1440"));
    let (sizing, crop) = rebased(&mut engine, "Camera", (1920, 1080), Some((3840, 2160)));
    assert_eq!(
        sizing,
        Sizing::Box {
            width: 580.0,
            height: 360.0,
            fit: Fit::Stretch
        }
    );
    assert_eq!(crop, [90, 0, 90, 0]);
}

/// A mirrored item keeps its scale, moved to the pixels StreamGG has, and only once.
#[cfg(media)]
#[test]
fn a_mirrored_camera_keeps_its_obs_size_as_a_scale() {
    let (mut engine, _changes, _dir) = engine();
    engine
        .import_collection(&fixture("obs-studio.json"), ImportFormat::ObsStudio, "OBS")
        .unwrap();
    let id = source(&engine.snapshot(), "Camera").id;
    for item in engine
        .doc
        .scenes
        .iter_mut()
        .flat_map(|scene| &mut scene.items)
        .filter(|item| item.source == id)
    {
        item.horizontal.transform.sizing = Sizing::Scale { x: -0.25, y: 0.25 };
    }
    let mirrored = (Sizing::Scale { x: -0.5, y: 0.5 }, [60, 0, 60, 0]);
    assert_eq!(
        rebased(&mut engine, "Camera", (1920, 1080), Some((3840, 2160))),
        mirrored
    );
    assert_eq!(
        rebased(&mut engine, "Camera", (1920, 1080), Some((3840, 2160))),
        mirrored
    );
}

#[test]
fn the_size_a_camera_setting_names_is_read_from_obs_settings() {
    let size = |obs_id: &str, settings: Value| {
        collection::stated_size(obs_id, settings.as_object().unwrap())
    };
    let hand = json!({ "res_type": 1, "resolution": "3840x2160" });
    assert_eq!(size("dshow_input", hand), Some((3840, 2160)));
    // "Device Default": the device decides.
    let default = json!({ "res_type": 0, "resolution": "3840x2160" });
    assert_eq!(size("dshow_input", default), None);
    let preset = json!({ "use_preset": true, "preset": "AVCaptureSessionPreset1280x720" });
    assert_eq!(size("macos-avcapture", preset), Some((1280, 720)));
    let high = json!({ "use_preset": true, "preset": "AVCaptureSessionPresetHigh" });
    assert_eq!(size("macos-avcapture", high), None);
    let format = json!({ "use_preset": false, "resolution": "{\"width\":1920,\"height\":1080}" });
    assert_eq!(size("macos-avcapture", format), Some((1920, 1080)));
    assert_eq!(size("browser_source", json!({ "width": 800 })), None);
}

// ---------------------------------------------------------------------------------------------
// Global audio devices
// ---------------------------------------------------------------------------------------------

/// The sources of `slot` and what they capture.
fn global(engine: &Engine, slot: GlobalAudio) -> Vec<(SourceKind, Option<Value>)> {
    let sources = engine.snapshot().sources.into_iter();
    let sources = sources.filter(|source| source.global_audio == Some(slot));
    sources
        .map(|source| (source.kind, source.settings.get("device_id").cloned()))
        .collect()
}

#[test]
fn a_global_audio_device_is_one_source_in_no_scene_that_off_removes_and_the_file_keeps() {
    let (mut engine, _changes, dir) = engine();
    engine
        .set_global_audio(GlobalAudio::Desktop, Some("default"))
        .unwrap();
    engine
        .set_global_audio(GlobalAudio::Microphone, Some("usb"))
        .unwrap();
    engine
        .set_global_audio(GlobalAudio::SecondInput, None)
        .unwrap();
    let desktop = vec![(SourceKind::AudioOutput, Some(json!("default")))];
    assert_eq!(global(&engine, GlobalAudio::Desktop), desktop);
    assert_eq!(
        global(&engine, GlobalAudio::Microphone),
        [(SourceKind::AudioInput, Some(json!("usb")))]
    );
    assert!(global(&engine, GlobalAudio::SecondInput).is_empty());
    let snapshot = engine.snapshot();
    let in_scenes = snapshot.scenes.iter().flat_map(|scene| &scene.items);
    let in_scenes: Vec<SourceId> = in_scenes.map(|item| item.source).collect();
    assert!(
        snapshot
            .sources
            .iter()
            .all(|source| !in_scenes.contains(&source.id))
    );
    let mixer = snapshot
        .sources
        .iter()
        .filter(|source| source.audio.is_some());
    assert_eq!(mixer.count(), 2, "both are mixer channels");

    // The same again changes nothing; another device changes the source, not adds one.
    let before = engine.snapshot().revision;
    engine
        .set_global_audio(GlobalAudio::Desktop, Some("default"))
        .unwrap();
    assert_eq!(engine.snapshot().revision, before);
    engine
        .set_global_audio(GlobalAudio::Microphone, Some("headset"))
        .unwrap();
    assert_eq!(
        global(&engine, GlobalAudio::Microphone),
        [(SourceKind::AudioInput, Some(json!("headset")))]
    );

    // Saved where OBS keeps them, and read back as the same slots.
    engine.save().unwrap();
    let active = engine.snapshot().collections.active;
    let file: Value =
        serde_json::from_str(&fs::read_to_string(dir.0.join(format!("{active}.json"))).unwrap())
            .unwrap();
    assert_eq!(file["DesktopAudioDevice1"]["name"], "Desktop Audio");
    assert_eq!(file["AuxAudioDevice1"]["settings"]["device_id"], "headset");
    let listed = file["sources"].as_array().unwrap().iter();
    assert!(listed.clone().all(|entry| entry["name"] != "Mic/Aux"));
    let (reopened, _) = open(&dir.0);
    assert_eq!(global(&reopened, GlobalAudio::Microphone).len(), 1);

    // Off removes it.
    engine
        .set_global_audio(GlobalAudio::Microphone, None)
        .unwrap();
    assert!(global(&engine, GlobalAudio::Microphone).is_empty());
}

#[test]
fn obs_global_devices_are_the_slots_and_a_collection_switch_makes_no_second_one() {
    let (mut engine, _changes, _dir) = engine();
    let first = engine.snapshot().collections.active;
    engine
        .import_collection(
            &fixture("obs-studio.json"),
            ImportFormat::ObsStudio,
            "Imported",
        )
        .unwrap();
    // DesktopAudioDevice1 and AuxAudioDevice1 of the file.
    assert_eq!(
        global(&engine, GlobalAudio::Desktop),
        [(SourceKind::AudioOutput, Some(json!("default")))]
    );
    engine
        .set_global_audio(GlobalAudio::Desktop, Some("default"))
        .unwrap();
    engine
        .set_global_audio(GlobalAudio::Microphone, Some("usb"))
        .unwrap();
    assert_eq!(global(&engine, GlobalAudio::Desktop).len(), 1);
    assert_eq!(
        global(&engine, GlobalAudio::Microphone),
        [(SourceKind::AudioInput, Some(json!("usb")))]
    );
    let imported = engine.snapshot().collections.active;

    for collection in [&first, &imported, &first, &imported] {
        engine.switch_collection(collection).unwrap();
        engine
            .set_global_audio(GlobalAudio::Desktop, Some("default"))
            .unwrap();
        engine
            .set_global_audio(GlobalAudio::Microphone, Some("usb"))
            .unwrap();
        assert_eq!(global(&engine, GlobalAudio::Desktop).len(), 1);
        assert_eq!(global(&engine, GlobalAudio::Microphone).len(), 1);
    }
}

#[test]
fn a_new_colour_source_is_the_canvas_size() {
    let (mut engine, _changes, _dir) = engine();
    let scene = first_scene(&engine);
    let id = engine
        .create_source(Some(scene), new_source(SourceKind::Color, "Backdrop"))
        .unwrap();
    let source = engine.sources().iter().find(|s| s.id == id).unwrap();
    let canvas = engine.snapshot().canvases.horizontal;
    assert_eq!(source.settings.get("width"), Some(&json!(canvas.width)));
    assert_eq!(source.settings.get("height"), Some(&json!(canvas.height)));
}

#[test]
fn an_items_shape_is_saved_where_obs_does_not_look_and_survives_a_restart() {
    let (mut engine, _changes, dir) = engine();
    let scene = first_scene(&engine);
    engine
        .create_source(Some(scene), new_source(SourceKind::Image, "Camera"))
        .unwrap();
    let id = item(&engine.snapshot(), "Scene", "Camera").id;
    assert_eq!(
        item(&engine.snapshot(), "Scene", "Camera").shape,
        Shape::default()
    );
    let shape = Shape {
        corner_radius: 24.0,
        corners: Some([24.0, 0.0, 8.0, 0.0]),
        circle: true,
        border_width: 6.0,
        border_color: 0xFF00_80FF,
        feather: 30.0,
    };
    engine.set_item_shape(scene, id, shape).unwrap();
    for wrong in [-1.0, f64::NAN, f64::INFINITY, 1e9] {
        let refused = engine.set_item_shape(
            scene,
            id,
            Shape {
                border_width: wrong,
                ..shape
            },
        );
        assert!(matches!(refused, Err(Error::Invalid(_))), "{wrong}");
    }
    let too_soft = Shape {
        feather: 101.0,
        ..shape
    };
    assert!(engine.set_item_shape(scene, id, too_soft).is_err());
    engine.save().unwrap();

    // In the item's private settings, which OBS keeps and does not read.
    let file = dir
        .0
        .join(format!("{}.json", engine.snapshot().collections.active));
    let saved: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    let items = saved["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|source| source["settings"]["items"].as_array())
        .unwrap();
    let private = &items[0]["private_settings"]["streamgg_shape"];
    assert_eq!(private["cornerRadius"], 24.0);
    assert_eq!(private["circle"], true);

    let (mut engine, _) = open(&dir.0);
    let scene = first_scene(&engine);
    assert_eq!(item(&engine.snapshot(), "Scene", "Camera").shape, shape);
    // Back to square and borderless, nothing is saved.
    engine.set_item_shape(scene, id, Shape::default()).unwrap();
    engine.save().unwrap();
    let saved = fs::read_to_string(&file).unwrap();
    assert!(!saved.contains("streamgg_shape"));
}

#[test]
fn the_vertical_layout_is_kept_by_the_engine_and_not_saved() {
    let (mut engine, _changes, dir) = engine();
    engine.set_vertical_layout(VerticalLayout::Split {
        camera: Some("camera-uuid".into()),
    });
    assert_eq!(
        engine.vertical_layout,
        VerticalLayout::Split {
            camera: Some("camera-uuid".into())
        }
    );
    engine.save().unwrap();
    let file = dir
        .0
        .join(format!("{}.json", engine.snapshot().collections.active));
    assert!(!fs::read_to_string(file).unwrap().contains("camera-uuid"));
}
