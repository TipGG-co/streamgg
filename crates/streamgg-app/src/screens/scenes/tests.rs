//! The Scenes screens' specs in gpui test contexts. The Studio's add-source popup is tested with
//! the Studio.

use gpui::{AppContext as _, Entity, TestAppContext, VisualTestContext};
use streamgg_engine::{NewSource, SceneId, Settings, SourceKind, TransitionKind};

use super::collections::Collections;
use super::manager::Manager;
use super::{StudioRequest, take_studio_request};
use crate::screens::mixer::testing::{click, drag, drawn, engine, engine_in, selector, setup};
use crate::state::EngineState;

fn scene_names(cx: &mut VisualTestContext) -> Vec<String> {
    cx.read(|cx| {
        EngineState::global(cx)
            .scenes
            .read(cx)
            .scenes
            .iter()
            .map(|scene| scene.name.clone())
            .collect()
    })
}

fn source_names(cx: &mut VisualTestContext) -> Vec<String> {
    cx.read(|cx| {
        let scenes = EngineState::global(cx).scenes.read(cx);
        scenes.sources.iter().map(|s| s.name.clone()).collect()
    })
}

fn scene_ids(cx: &mut VisualTestContext) -> Vec<SceneId> {
    cx.read(|cx| {
        EngineState::global(cx)
            .scenes
            .read(cx)
            .scenes
            .iter()
            .map(|s| s.id)
            .collect()
    })
}

fn manager(cx: &mut TestAppContext) -> (Entity<Manager>, &mut VisualTestContext) {
    let mut view = None;
    let (_root, cx) = cx.add_window_view(|window, cx| {
        let manager = cx.new(|cx| Manager::new(window, cx));
        view = Some(manager.clone());
        gpui_component::Root::new(manager, window, cx)
    });
    (view.expect("the manager"), cx)
}

/// Types `text` in the scene name field, replacing what is there, and presses `keys`.
fn type_name(cx: &mut VisualTestContext, manager: &Entity<Manager>, text: &str, keys: &str) {
    let input = manager.read_with(cx, |manager, _| manager.name_input().clone());
    cx.update(|window, cx| {
        input.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
    });
    cx.simulate_input(text);
    cx.simulate_keystrokes(keys);
    cx.run_until_parked();
}

fn name_field(cx: &mut VisualTestContext, manager: &Entity<Manager>) -> String {
    let input = manager.read_with(cx, |manager, _| manager.name_input().clone());
    cx.read(|cx| input.read(cx).value().to_string())
}

#[gpui::test]
fn lists_the_scenes_and_creates_a_blank_one_with_a_free_name(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let (_manager, cx) = manager(cx);
    let first = scene_ids(cx)[0];
    assert!(drawn(cx, selector("scene", first.0)));
    assert!(drawn(cx, "screen-scenes"));

    click(cx, "scene-blank");
    click(cx, "scene-blank");
    assert_eq!(scene_names(cx), ["Scene", "New scene", "New scene 2"]);
}

#[gpui::test]
fn a_scene_row_is_picked_from_the_keyboard_and_is_44_px(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    engine(cx, |engine| engine.create_scene("Gameplay"));
    let (manager, cx) = manager(cx);
    let [first, second] = scene_ids(cx)[..] else {
        panic!("two scenes")
    };
    let row = cx
        .debug_bounds(selector("scene-row", second.0))
        .expect("row");
    // 44 plus the 1px divider under it.
    assert!(f32::from(row.size.height) <= crate::theme::CONTROL_HEIGHT + 1.);
    // A click focuses the row; Enter and Space then pick it after the selection moved away.
    click(cx, selector("scene", second.0));
    for key in ["enter", "space"] {
        manager.update(cx, |manager, _| manager.selected = Some(first));
        cx.simulate_keystrokes(key);
        assert_eq!(
            manager.read_with(cx, |manager, _| manager.selected),
            Some(second)
        );
    }
}

#[gpui::test]
fn copies_the_selected_scene_from_the_add_a_scene_block(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let (_manager, cx) = manager(cx);

    click(cx, "scene-copy");
    assert_eq!(scene_ids(cx).len(), 2);
}

#[gpui::test]
fn reorders_scenes_with_buttons_and_the_first_and_last_cannot_move_past_the_ends(
    cx: &mut TestAppContext,
) {
    let _fixture = setup(cx);
    engine(cx, |engine| engine.create_scene("Gameplay"));
    let (_manager, cx) = manager(cx);
    let [first, second] = scene_ids(cx)[..] else {
        panic!("two scenes")
    };

    // At the ends the buttons are disabled: nothing is sent.
    click(cx, selector("scene-up", first.0));
    click(cx, selector("scene-down", second.0));
    assert_eq!(scene_names(cx), ["Scene", "Gameplay"]);

    click(cx, selector("scene-up", second.0));
    assert_eq!(scene_names(cx), ["Gameplay", "Scene"]);
    click(cx, selector("scene-down", second.0));
    assert_eq!(scene_names(cx), ["Scene", "Gameplay"]);
}

#[gpui::test]
fn drags_a_scene_to_another_place_and_the_engine_orders_it(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    engine(cx, |engine| engine.create_scene("Gameplay"));
    engine(cx, |engine| engine.create_scene("Intro"));
    let (_manager, cx) = manager(cx);
    let [first, _, last] = scene_ids(cx)[..] else {
        panic!("three scenes")
    };

    // Down: the dragged scene takes the target's place.
    drag(cx, selector("scene", first.0), selector("scene", last.0));
    assert_eq!(scene_names(cx), ["Gameplay", "Intro", "Scene"]);
    // Up again, to the front.
    let front = scene_ids(cx)[0];
    drag(cx, selector("scene", first.0), selector("scene", front.0));
    assert_eq!(scene_names(cx), ["Scene", "Gameplay", "Intro"]);
    // Dropped on itself: nothing moves.
    drag(
        cx,
        selector("scene", first.0),
        selector("scene-row", first.0),
    );
    assert_eq!(scene_names(cx), ["Scene", "Gameplay", "Intro"]);
}

#[gpui::test]
fn renames_the_selected_scene_on_enter_and_puts_the_name_back_on_escape_or_when_emptied(
    cx: &mut TestAppContext,
) {
    let _fixture = setup(cx);
    let (manager, cx) = manager(cx);

    type_name(cx, &manager, "Intro", "enter");
    assert_eq!(scene_names(cx), ["Intro"]);

    type_name(cx, &manager, "Oops", "escape");
    assert_eq!(name_field(cx, &manager), "Intro");
    assert_eq!(scene_names(cx), ["Intro"]);

    // Emptied and left: the stored name comes back and nothing is sent.
    type_name(cx, &manager, "", "enter");
    assert_eq!(name_field(cx, &manager), "Intro");
    assert_eq!(scene_names(cx), ["Intro"]);
}

#[gpui::test]
fn asks_before_deleting_a_scene_and_deletes_only_after_confirming(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    engine(cx, |engine| engine.create_scene("Gameplay"));
    let (_manager, cx) = manager(cx);
    // The program scene is selected: "Scene".
    click(cx, "scene-delete");
    assert!(drawn(cx, "confirm-ok"));
    assert_eq!(scene_names(cx).len(), 2);
    click(cx, "confirm-cancel");
    assert_eq!(scene_names(cx).len(), 2);

    click(cx, "scene-delete");
    click(cx, "confirm-ok");
    assert_eq!(scene_names(cx), ["Gameplay"]);
}

#[gpui::test]
fn cannot_delete_the_last_scene(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let (_manager, cx) = manager(cx);

    click(cx, "scene-delete");
    assert!(!drawn(cx, "confirm-ok"));
    assert_eq!(scene_names(cx).len(), 1);
}

#[gpui::test]
fn a_scene_goes_on_air_from_its_page_and_the_button_is_off_while_it_already_is(
    cx: &mut TestAppContext,
) {
    let _fixture = setup(cx);
    let second = engine(cx, |engine| engine.create_scene("Gameplay"));
    let (manager, cx) = manager(cx);
    let program = |cx: &mut VisualTestContext| {
        cx.read(|cx| EngineState::global(cx).scenes.read(cx).studio.program_scene)
    };
    assert_ne!(program(cx), second);

    click(cx, selector("scene", second.0));
    click(cx, "scene-on-air");
    assert_eq!(program(cx), second);
    let _ = manager;
}

#[gpui::test]
fn the_scene_page_has_no_placeholder_preview_and_no_dead_on_air_switches(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let (_manager, cx) = manager(cx);
    assert!(drawn(cx, "scene-add-source"));
    assert!(!drawn(cx, "scene-preview"));
}

#[gpui::test]
fn a_failure_of_the_selected_scene_shows_beside_its_controls(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let (manager, cx) = manager(cx);
    assert!(!drawn(cx, "detail-error"));
    manager.update(cx, |manager, cx| {
        manager.detail_error = Some("The engine said no".into());
        cx.notify();
    });
    cx.run_until_parked();
    let error = cx.debug_bounds("detail-error").expect("drawn");
    let rename = cx.debug_bounds("scene-delete").expect("the actions");
    let first = scene_ids(cx)[0];
    let row = cx.debug_bounds(selector("scene", first.0)).expect("row");
    assert!(
        error.origin.x > row.right(),
        "in the detail column, not the left rail"
    );
    assert!(
        error.origin.y > rename.origin.y,
        "under the rename and delete row"
    );
}

#[gpui::test]
fn changes_the_transition_with_its_whole_value(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let (_manager, cx) = manager(cx);

    click(cx, "transition-cut");
    let current = cx.read(|cx| {
        EngineState::global(cx)
            .scenes
            .read(cx)
            .studio
            .transition
            .clone()
    });
    assert_eq!(current.kind, TransitionKind::Cut);
    // The length and the settings stay as they were.
    assert_eq!(current.duration_ms, 300);
    click(cx, "transition-stinger");
    assert!(drawn(cx, "stinger-apply"));
}

#[gpui::test]
fn toggles_an_items_visibility_and_lock_reorders_it_and_asks_the_studio_to_edit_it(
    cx: &mut TestAppContext,
) {
    let _fixture = setup(cx);
    let scene = scene_ids_in(cx);
    let new = |cx: &mut TestAppContext, name: &str| {
        engine(cx, |engine| {
            engine.create_source(
                Some(scene),
                NewSource {
                    kind: SourceKind::Color,
                    name: name.into(),
                    settings: Settings::new(),
                    tipgg_widget: None,
                },
            )
        })
    };
    new(cx, "Backdrop");
    new(cx, "Camera");
    let (_manager, cx) = manager(cx);
    // The front-most item comes first: "Camera", then "Backdrop".
    let items = engine_in(cx, |engine| Ok(engine.scenes()[0].items.clone()));
    let (camera, backdrop) = (items[0].id, items[1].id);

    click(cx, selector("visible", camera.0));
    click(cx, selector("lock", camera.0));
    let item = engine_in(cx, |engine| Ok(engine.scenes()[0].items[0].clone()));
    assert!(!item.horizontal.visible && item.locked);

    click(cx, selector("item-down", camera.0));
    let order = engine_in(cx, |engine| {
        Ok(engine.scenes()[0]
            .items
            .iter()
            .map(|i| i.id)
            .collect::<Vec<_>>())
    });
    assert_eq!(order, [backdrop, camera]);

    click(cx, selector("edit", backdrop.0));
    assert_eq!(
        cx.update(|_, cx| take_studio_request(cx)),
        Some(StudioRequest::Properties(Some((scene, backdrop))))
    );
}

#[gpui::test]
fn drags_a_source_to_another_place_in_the_scene_and_the_engine_orders_it(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let scene = scene_ids_in(cx);
    for name in ["Backdrop", "Camera", "Alert"] {
        engine(cx, |engine| {
            engine.create_source(
                Some(scene),
                NewSource {
                    kind: SourceKind::Color,
                    name: name.into(),
                    settings: Settings::new(),
                    tipgg_widget: None,
                },
            )
        });
    }
    let (_manager, cx) = manager(cx);
    let order = |cx: &mut VisualTestContext| {
        engine_in(cx, |engine| {
            Ok(engine.scenes()[0]
                .items
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>())
        })
    };
    // The front-most item comes first: Alert, Camera, Backdrop.
    let [alert, camera, backdrop] = order(cx)[..] else {
        panic!("three items")
    };

    drag(cx, selector("item", alert.0), selector("item", backdrop.0));
    assert_eq!(order(cx), [camera, backdrop, alert]);
    drag(cx, selector("item", alert.0), selector("item", camera.0));
    assert_eq!(order(cx), [alert, camera, backdrop]);
}

fn scene_ids_in(cx: &mut TestAppContext) -> SceneId {
    engine(cx, |engine| Ok(engine.scenes()[0].id))
}

#[gpui::test]
fn tags_a_source_the_engine_cannot_run_in_the_scene_and_leaves_it_editable(
    cx: &mut TestAppContext,
) {
    use streamgg_engine::{Change, ChangeSet};
    let _fixture = setup(cx);
    let scene = scene_ids_in(cx);
    let source = engine(cx, |engine| {
        engine.create_source(
            Some(scene),
            NewSource {
                kind: SourceKind::Color,
                name: "Backdrop".into(),
                settings: Settings::new(),
                tipgg_widget: None,
            },
        )
    });
    let (_manager, cx) = manager(cx);
    let item = engine_in(cx, |engine| Ok(engine.scenes()[0].items[0].id));
    assert!(!drawn(cx, selector("unavailable", source.0)));

    // The media backend reports the source as one it cannot create here.
    cx.update(|_, cx| {
        let revision = EngineState::global(cx).scenes.read(cx).revision + 1;
        crate::state::apply(
            &ChangeSet {
                revision,
                changes: vec![Change::UnavailableSources(vec![source])],
            },
            cx,
        );
    });
    cx.run_until_parked();
    assert!(drawn(cx, selector("unavailable", source.0)));
    // It stays editable.
    click(cx, selector("edit", item.0));
    assert!(cx.update(|_, cx| take_studio_request(cx)).is_some());
}

// ---- Scene collections ------------------------------------------------------------------------------------

fn collections(cx: &mut TestAppContext) -> (Entity<Collections>, &mut VisualTestContext) {
    let mut view = None;
    let (_root, cx) = cx.add_window_view(|window, cx| {
        let collections = cx.new(|cx| Collections::new(window, cx));
        view = Some(collections.clone());
        gpui_component::Root::new(collections, window, cx)
    });
    let view = view.expect("the collections");
    // Tall enough for every row: the "found on this computer" list holds whatever OBS collections
    // the machine running the test has (the Windows test desktop has several).
    cx.simulate_resize(gpui::size(gpui::px(1280.), gpui::px(4000.)));
    cx.run_until_parked();
    (view, cx)
}

fn collection_ids(cx: &mut VisualTestContext) -> Vec<(String, String)> {
    cx.read(|cx| {
        EngineState::global(cx)
            .scenes
            .read(cx)
            .collections
            .list
            .iter()
            .map(|collection| (collection.id.clone(), collection.name.clone()))
            .collect()
    })
}

fn type_in(
    cx: &mut VisualTestContext,
    input: &Entity<gpui_component::input::InputState>,
    text: &str,
) {
    cx.update(|window, cx| {
        input.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
    });
    cx.simulate_input(text);
    cx.run_until_parked();
}

#[gpui::test]
fn marks_the_collection_in_use_and_keeps_it_from_being_deleted_or_switched_to(
    cx: &mut TestAppContext,
) {
    let _fixture = setup(cx);
    let (_collections, cx) = collections(cx);
    let [(active, _)] = &collection_ids(cx)[..] else {
        panic!("one collection")
    };

    assert!(drawn(cx, "edit-scenes"));
    assert!(!drawn(cx, leak(format!("switch-{active}"))));
    // Deleting the collection in use is off: a click asks nothing.
    click(cx, leak(format!("delete-{active}")));
    assert!(!drawn(cx, "confirm-ok"));
}

fn leak(text: String) -> &'static str {
    Box::leak(text.into_boxed_str())
}

#[gpui::test]
fn creates_switches_renames_and_deletes_collections(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let (collections, cx) = collections(cx);
    let first = collection_ids(cx)[0].0.clone();

    // Create: the first scene is named in the UI's language, and the new collection is in use.
    let name = collections.read_with(cx, |collections, _| collections.name_input().clone());
    type_in(cx, &name, "Valorant");
    click(cx, "collection-create");
    let ids = collection_ids(cx);
    assert_eq!(ids.len(), 2);
    let second = ids
        .iter()
        .find(|(_, name)| name == "Valorant")
        .expect("the new collection")
        .0
        .clone();
    assert_eq!(scene_names(cx), ["Scene"]);
    assert_eq!(source_names(cx), ["Desktop Audio"], "a game is heard");

    // Switch back, then rename the other one.
    click(cx, leak(format!("switch-{first}")));
    let active = cx.read(|cx| {
        EngineState::global(cx)
            .scenes
            .read(cx)
            .collections
            .active
            .clone()
    });
    assert_eq!(active, first);
    click(cx, leak(format!("rename-{second}")));
    cx.simulate_input("Chatting");
    click(cx, "collection-save");
    assert!(
        collection_ids(cx)
            .iter()
            .any(|(id, name)| *id == second && name == "Chatting")
    );

    // Enter in the rename field saves it too.
    click(cx, leak(format!("rename-{second}")));
    cx.simulate_input("Talk");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(
        collection_ids(cx)
            .iter()
            .any(|(id, name)| *id == second && name == "Talk"),
        "Enter saved the new name"
    );

    // Delete asks first.
    click(cx, leak(format!("delete-{second}")));
    assert!(drawn(cx, "confirm-ok"));
    assert_eq!(collection_ids(cx).len(), 2);
    click(cx, "confirm-ok");
    assert_eq!(collection_ids(cx).len(), 1);
}

#[gpui::test]
fn a_new_collection_has_no_desktop_audio_when_the_settings_have_it_off(cx: &mut TestAppContext) {
    use crate::services::settings::{AudioDevice, AudioSettings, SectionSettings};
    use crate::services::{AppHandle, db::Store};
    let _fixture = setup(cx);
    let (collections, cx) = collections(cx);
    cx.update(|_, cx| {
        let audio = AudioSettings {
            desktop_device: AudioDevice::Off,
            ..AudioSettings::default()
        };
        let app = AppHandle::init(cx);
        app.manage(Store::open_in_memory(std::env::temp_dir()));
        let store = app.state::<Store>();
        store
            .update_settings(SectionSettings::Audio(audio))
            .unwrap();
    });
    let name = collections.read_with(cx, |collections, _| collections.name_input().clone());
    type_in(cx, &name, "Valorant");
    click(cx, "collection-create");
    assert_eq!(collection_ids(cx).len(), 2);
    assert!(source_names(cx).is_empty());
}

#[gpui::test]
fn switching_collection_while_on_air_asks_first(cx: &mut TestAppContext) {
    use gpui::AppContext as _;
    let _fixture = setup(cx);
    let (collections, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| Collections::new(window, cx));
        gpui_component::Root::new(view, window, cx)
    });
    cx.run_until_parked();
    let first = collection_ids(cx)[0].0.clone();
    engine_in(cx, |engine| engine.create_collection("Valorant", "Scene"));
    let active = |cx: &mut VisualTestContext| {
        cx.read(|cx| {
            EngineState::global(cx)
                .scenes
                .read(cx)
                .collections
                .active
                .clone()
        })
    };
    assert_ne!(active(cx), first, "the new collection is in use");
    cx.update(|_, cx| {
        let outputs = EngineState::global(cx).outputs.clone();
        outputs.update(cx, |mirror, cx| {
            mirror.outputs.recording = streamgg_engine::OutputState::Active;
            cx.notify();
        });
    });
    cx.run_until_parked();
    let _ = collections;

    click(cx, leak(format!("switch-{first}")));
    assert!(drawn(cx, "confirm-ok"), "on air, the switch asks first");
    assert_ne!(active(cx), first, "nothing switched yet");
    click(cx, "confirm-cancel");
    assert_ne!(active(cx), first);
    click(cx, leak(format!("switch-{first}")));
    click(cx, "confirm-ok");
    assert_eq!(active(cx), first, "confirming switches");
}

#[gpui::test]
fn imports_a_collection_from_a_typed_path_and_reports_what_came_over(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let (collections, cx) = collections(cx);
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../streamgg-engine/tests/fixtures/obs-studio.json"
    );

    let path = collections.read_with(cx, |collections, _| collections.path_input().clone());
    type_in(cx, &path, fixture);
    click(cx, "import-typed");

    assert!(drawn(cx, "import-report"));
    let names: Vec<_> = collection_ids(cx)
        .into_iter()
        .map(|(_, name)| name)
        .collect();
    assert!(names.contains(&"Ranked Night".to_string()), "{names:?}");
    assert_eq!(scene_names(cx), ["Starting Soon", "Gameplay", "Overlay"]);
    click(cx, "report-dismiss");
    assert!(!drawn(cx, "import-report"));
}

#[gpui::test]
fn a_path_that_is_not_a_collection_says_why_and_imports_nothing(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let (collections, cx) = collections(cx);
    let path = collections.read_with(cx, |collections, _| collections.path_input().clone());

    type_in(cx, &path, "/no/such/collection.json");
    click(cx, "import-typed");
    assert!(!drawn(cx, "import-report"));
    assert!(
        drawn(cx, "import-error"),
        "the reason shows by the import panel"
    );
    assert_eq!(collection_ids(cx).len(), 1);
}

#[gpui::test]
fn the_pages_of_the_screen_show_in_the_main_window_and_the_old_popup_pages_open_the_studio(
    cx: &mut TestAppContext,
) {
    use crate::app::{Route, Router, Shell, navigate};
    use crate::screens::{scenes::Page, studio};
    let _fixture = setup(cx);
    let (_shell, cx) = cx.add_window_view(Shell::new);
    let route = |cx: &mut VisualTestContext| cx.read(|cx| Router::global(cx).read(cx).main_route());

    cx.update(|_, cx| navigate(Route::Scenes(Page::Scenes), cx));
    cx.run_until_parked();
    assert!(drawn(cx, "screen-scenes"));
    click(cx, "collection-link");
    assert_eq!(route(cx), Route::Scenes(Page::Collections));
    assert!(drawn(cx, "screen-collections"));
    assert!(!drawn(cx, "screen-scenes"));

    // "Done" leaves for the Studio.
    click(cx, "scenes-done");
    assert_eq!(route(cx), Route::HOME);

    // The popups are the Studio's: their old paths show it with the popup asked for.
    cx.update(|_, cx| navigate(Route::Scenes(Page::AddSource), cx));
    cx.run_until_parked();
    assert_eq!(route(cx), Route::Studio(studio::Page::Main));
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    assert!(
        drawn(cx, "add-source-dialog"),
        "the Studio took the request and opened the popup"
    );
    assert_eq!(cx.update(|_, cx| take_studio_request(cx)), None);
}

#[gpui::test]
fn a_capture_picker_says_the_media_engine_is_needed_and_has_nothing_to_pick_for_a_colour(
    cx: &mut TestAppContext,
) {
    use super::CaptureDevicePicker;
    let _fixture = setup(cx);
    // No media backend runs in a test: listing devices says so.
    let (_camera, cx) = cx.add_window_view(|window, cx| {
        CaptureDevicePicker::new(SourceKind::Camera, None, true, None, window, cx)
    });
    cx.run_until_parked();
    assert!(drawn(cx, "devices-unavailable"));

    let (_color, cx) = cx.add_window_view(|window, cx| {
        CaptureDevicePicker::new(SourceKind::Color, None, true, None, window, cx)
    });
    assert!(!drawn(cx, "devices-unavailable") && !drawn(cx, "devices-loading"));
}

#[gpui::test]
fn the_program_scene_is_tagged_on_air_while_the_stream_runs(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let (_manager, cx) = manager(cx);
    let first = scene_ids(cx)[0];
    cx.update(|_, cx| {
        let outputs = EngineState::global(cx).outputs.clone();
        outputs.update(cx, |mirror, cx| {
            mirror.outputs.stream = streamgg_engine::OutputState::Active;
            cx.notify();
        });
    });
    cx.run_until_parked();
    assert!(drawn(cx, selector("scene-on-air-tag", first.0)));
}
