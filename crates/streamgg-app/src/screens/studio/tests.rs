//! gpui tests of the Studio. They drive the
//! real engine (no mocks): a test acts on the view and reads the engine's answer from the mirror.

use std::path::PathBuf;

use gpui::{
    Bounds, Modifiers, MouseButton, Pixels, TestAppContext, VisualTestContext, point, px, size,
};
use streamgg_engine::{
    CanvasKind, Engine, Fit, ItemId, NewSource, SceneId, Settings, Sizing, SourceKind, Transform,
    TransitionKind,
};

use crate::app::Shell;
use crate::i18n::{self, Locale};
use crate::services::engine::EngineService;
use crate::state::{EngineState, SceneMirror};

mod menu_and_crop;

/// The view state of the Studio opened last.
pub(super) struct Ui(pub gpui::Entity<super::ui::StudioUi>);
impl gpui::Global for Ui {}

struct Studio<'a> {
    cx: &'a mut VisualTestContext,
    dir: PathBuf,
}

impl Drop for Studio<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn open<'a>(cx: &'a mut TestAppContext, name: &str) -> Studio<'a> {
    let dir =
        std::env::temp_dir().join(format!("streamgg-app-studio-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    cx.update(|cx| {
        crate::app::init(cx);
        i18n::init(Locale::En, cx);
        crate::services::engine::start(dir.clone(), cx).expect("the engine opens");
    });
    let (_root, cx) = cx.add_window_view(|window, cx| {
        let shell = gpui::AppContext::new(cx, |cx| Shell::new(window, cx));
        gpui_component::Root::new(shell, window, cx)
    });
    cx.simulate_resize(size(px(1600.), px(1000.)));
    let mut studio = Studio { cx, dir };
    studio.settle();
    studio
}

impl Studio<'_> {
    /// Lets change sets reach the mirrors and draws until the layout has settled.
    fn settle(&mut self) {
        for _ in 0..3 {
            self.cx.run_until_parked();
            self.cx.update(|window, _| window.refresh());
            self.cx.run_until_parked();
        }
    }

    fn engine<T>(
        &mut self,
        op: impl FnOnce(&mut Engine) -> Result<T, streamgg_engine::Error>,
    ) -> T {
        let result = self
            .cx
            .update(|_, cx| EngineService::global(cx).with(op))
            .expect("the engine takes it");
        self.settle();
        result
    }

    fn mirror(&mut self) -> SceneMirror {
        self.cx
            .read(|cx| EngineState::global(cx).scenes.read(cx).clone())
    }

    fn program(&mut self) -> SceneId {
        self.mirror().studio.program_scene
    }

    fn items(&mut self, scene: SceneId) -> Vec<streamgg_engine::SceneItem> {
        self.mirror()
            .scenes
            .into_iter()
            .find(|s| s.id == scene)
            .unwrap()
            .items
    }

    /// Adds a colour source to the program scene with a box at `x, y, width, height`.
    fn add_box(&mut self, name: &str, x: f64, y: f64, width: f64, height: f64) -> ItemId {
        let scene = self.program();
        let name = name.to_string();
        self.engine(move |engine| {
            let source = engine.create_source(
                Some(scene),
                NewSource {
                    kind: SourceKind::Color,
                    name,
                    settings: Settings::new(),
                    tipgg_widget: None,
                },
            )?;
            let item = engine
                .scenes()
                .iter()
                .find(|s| s.id == scene)
                .unwrap()
                .items
                .iter()
                .find(|i| i.source == source)
                .unwrap()
                .id;
            let transform = Transform {
                x,
                y,
                rotation: 0.,
                sizing: Sizing::Box {
                    width,
                    height,
                    fit: Fit::Stretch,
                },
                flip_horizontal: false,
                flip_vertical: false,
            };
            engine.set_item_transform(scene, item, CanvasKind::Horizontal, transform)?;
            Ok(item)
        })
    }

    fn transform(&mut self, item: ItemId) -> Transform {
        let scene = self.program();
        self.items(scene)
            .into_iter()
            .find(|i| i.id == item)
            .unwrap()
            .horizontal
            .transform
    }

    fn bounds(&mut self, selector: &str) -> Option<Bounds<Pixels>> {
        let selector: &'static str = Box::leak(selector.to_string().into_boxed_str());
        self.cx.debug_bounds(selector)
    }

    fn click(&mut self, selector: &str) {
        let bounds = self
            .bounds(selector)
            .unwrap_or_else(|| panic!("{selector} is drawn"));
        self.cx.simulate_click(bounds.center(), Modifiers::none());
        self.settle();
    }

    fn keys(&mut self, keystrokes: &str) {
        self.cx.simulate_keystrokes(keystrokes);
        self.settle();
    }
}

#[gpui::test]
fn shows_the_preview_rectangle_and_selects_a_source_on_it(cx: &mut TestAppContext) {
    let mut studio = open(cx, "preview");
    let item = studio.add_box("Box", 0., 0., 960., 540.);
    let canvas = studio
        .bounds("canvas-horizontal")
        .expect("the preview rectangle is drawn");
    assert!(canvas.size.width > px(100.), "{canvas:?}");
    // Without a media backend in tests, the canvas shows the hatch and says why.
    assert!(studio.bounds("preview-hatch").is_some());
    // 16:9, the canvas's own ratio.
    let ratio = canvas.size.width / canvas.size.height;
    assert!((ratio - 16. / 9.).abs() < 0.05, "{ratio}");
    // A press in the top-left quarter lands on the box and selects it.
    let at = point(
        canvas.origin.x + canvas.size.width / 4.,
        canvas.origin.y + canvas.size.height / 4.,
    );
    studio.cx.simulate_click(at, Modifiers::none());
    studio.settle();
    assert!(
        studio.bounds("selection-box").is_some(),
        "the selected box is drawn"
    );
    let _ = item;
}

impl Studio<'_> {
    fn navigate(&mut self, route: crate::app::Route) {
        self.cx.update(|_, cx| crate::app::navigate(route, cx));
        self.settle();
    }

    fn route(&mut self) -> crate::app::Route {
        self.cx
            .read(|cx| crate::app::Router::global(cx).read(cx).main_route())
    }

    /// Presses at `from`, moves to `to` with the button held, and lets go there.
    fn drag(&mut self, from: gpui::Point<Pixels>, to: gpui::Point<Pixels>, escape: bool) {
        self.cx
            .simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
        self.cx
            .simulate_mouse_move(to, MouseButton::Left, Modifiers::none());
        self.settle();
        // The first move starts a row drag; the next one is the first a drop target hears of.
        self.cx
            .simulate_mouse_move(to, MouseButton::Left, Modifiers::none());
        self.settle();
        if escape {
            self.keys("escape");
        }
        self.cx
            .simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
        self.settle();
    }

    fn double_click(&mut self, selector: &str) {
        let at = self
            .bounds(selector)
            .unwrap_or_else(|| panic!("{selector} is drawn"))
            .center();
        for click_count in [1, 2] {
            self.cx.simulate_event(gpui::MouseDownEvent {
                button: MouseButton::Left,
                position: at,
                modifiers: Modifiers::none(),
                click_count,
                first_mouse: false,
            });
            self.cx.simulate_event(gpui::MouseUpEvent {
                button: MouseButton::Left,
                position: at,
                modifiers: Modifiers::none(),
                click_count,
            });
        }
        self.settle();
    }
}

fn scene_named(studio: &mut Studio<'_>, name: &str) -> SceneId {
    let name = name.to_string();
    studio.engine(move |engine| engine.create_scene(&name))
}

#[gpui::test]
fn lists_the_scenes_and_sends_the_one_picked_to_the_engine(cx: &mut TestAppContext) {
    let mut studio = open(cx, "scenes");
    let first = studio.program();
    let second = scene_named(&mut studio, "Second");
    assert!(studio.bounds(&format!("scene-{}", first.0)).is_some());
    studio.click(&format!("scene-{}", second.0));
    assert_eq!(
        studio.program(),
        second,
        "the engine made the picked scene current"
    );

    // Alt+Down on the focused row moves the scene down, through the engine.
    studio.keys("alt-up");
    let order: Vec<_> = studio
        .mirror()
        .scenes
        .iter()
        .map(|scene| scene.id)
        .collect();
    assert_eq!(order, vec![second, first]);

    // Adding names the scene uniquely; the engine answers with the list.
    studio.click("add-scene");
    assert_eq!(studio.mirror().scenes.len(), 3);
}

#[gpui::test]
fn hides_locks_and_reorders_sources_through_the_engine(cx: &mut TestAppContext) {
    let mut studio = open(cx, "sources");
    let back = studio.add_box("Back", 0., 0., 100., 100.);
    let front = studio.add_box("Front", 0., 0., 100., 100.);
    let scene = studio.program();
    studio.click(&format!("eye-{}", front.0));
    let hidden = studio
        .items(scene)
        .into_iter()
        .find(|item| item.id == front)
        .unwrap();
    assert!(!hidden.horizontal.visible, "hidden on the edited canvas");
    studio.click(&format!("lock-{}", back.0));
    assert!(
        studio
            .items(scene)
            .into_iter()
            .find(|item| item.id == back)
            .unwrap()
            .locked
    );

    // Alt+Down on a focused row moves the source back by one.
    studio.click(&format!("source-{}", front.0));
    studio.keys("alt-down");
    let order: Vec<_> = studio.items(scene).iter().map(|item| item.id).collect();
    assert_eq!(order, vec![back, front]);
}

#[gpui::test]
fn removes_duplicates_and_renames_from_the_row_keys(cx: &mut TestAppContext) {
    let mut studio = open(cx, "row-keys");
    let item = studio.add_box("Camera", 0., 0., 100., 100.);
    let scene = studio.program();
    studio.click(&format!("source-{}", item.0));
    studio.keys("ctrl-d");
    assert_eq!(studio.items(scene).len(), 2, "Ctrl+D duplicated the source");

    // F2 renames in the row; Enter saves through the engine.
    studio.click(&format!("source-{}", item.0));
    studio.keys("f2");
    assert!(
        studio.bounds("rename-field").is_some(),
        "the row became a name field"
    );
    studio.cx.simulate_input("Webcam");
    studio.keys("enter");
    let names: Vec<_> = studio
        .mirror()
        .sources
        .iter()
        .map(|source| source.name.clone())
        .collect();
    assert!(names.contains(&"Webcam".to_string()), "{names:?}");

    // Delete asks first; only the confirmation removes the item.
    studio.click(&format!("source-{}", item.0));
    studio.keys("delete");
    assert!(studio.bounds("confirm-ok").is_some(), "Delete asks first");
    assert_eq!(studio.items(scene).len(), 2);
    studio.click("confirm-ok");
    assert_eq!(studio.items(scene).len(), 1);
    assert!(studio.bounds("confirm-ok").is_none());
}

#[gpui::test]
fn selects_on_the_canvas_and_deselects_off_it(cx: &mut TestAppContext) {
    let mut studio = open(cx, "select");
    let back = studio.add_box("Back", 0., 0., 1920., 1080.);
    let front = studio.add_box("Front", 0., 0., 960., 540.);
    let canvas = studio.bounds("canvas-horizontal").unwrap();
    let at = |x: f32, y: f32| {
        point(
            canvas.origin.x + canvas.size.width * x,
            canvas.origin.y + canvas.size.height * y,
        )
    };

    // The front-most item under the pointer: Front in the top-left quarter, Back elsewhere.
    studio.cx.simulate_click(at(0.25, 0.25), Modifiers::none());
    studio.settle();
    let selected = studio.bounds("selection-box").unwrap();
    assert!(
        (selected.size.width - canvas.size.width / 2.).abs() < px(4.),
        "Front is selected: {selected:?}"
    );
    studio.cx.simulate_click(at(0.75, 0.75), Modifiers::none());
    studio.settle();
    let selected = studio.bounds("selection-box").unwrap();
    assert!(
        selected.size.width > canvas.size.width * 0.9,
        "Back is selected"
    );

    // A locked item lets the press through to the one behind it.
    let scene = studio.program();
    studio.engine(move |engine| engine.set_item_locked(scene, front, true));
    studio.cx.simulate_click(at(0.25, 0.25), Modifiers::none());
    studio.settle();
    assert!(studio.bounds("selection-box").unwrap().size.width > canvas.size.width * 0.9);

    // A press in the canvas area off the canvas deselects.
    let area = studio.bounds("canvas-area").unwrap();
    studio
        .cx
        .simulate_click(area.origin + point(px(4.), px(4.)), Modifiers::none());
    studio.settle();
    assert!(studio.bounds("selection-box").is_none());
    let _ = back;
}

#[gpui::test]
fn a_moved_box_snaps_to_the_canvas_centre_unless_ctrl_is_held(cx: &mut TestAppContext) {
    let mut studio = open(cx, "snap");
    let item = studio.add_box("Box", 0., 0., 200., 100.);
    let canvas = studio.bounds("canvas-horizontal").unwrap();
    let scale = 1920. / f64::from(canvas.size.width - px(2.));
    let window = |v: f64| px((v / scale) as f32);
    let drop = |studio: &mut Studio, modifiers: Modifiers| {
        // The box's middle: a press there selects it and starts the move.
        let at = canvas.origin + point(px(1.) + window(100.), px(1.) + window(50.));
        // 3 canvas pixels right of and below the centred place (860, 490).
        let offset = point(window(863.), window(493.));
        let to = at + offset;
        studio
            .cx
            .simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
        studio
            .cx
            .simulate_mouse_move(to, MouseButton::Left, modifiers);
        studio.settle();
        studio
            .cx
            .simulate_mouse_up(to, MouseButton::Left, modifiers);
        studio.settle();
        let moved = studio.transform(item);
        // Back to the corner for the next try.
        let back = Transform {
            x: 0.,
            y: 0.,
            ..moved
        };
        let scene = studio.program();
        studio.engine(move |engine| {
            engine.set_item_transform(scene, item, CanvasKind::Horizontal, back)
        });
        (moved.x, moved.y)
    };
    assert_eq!(drop(&mut studio, Modifiers::none()), (860., 490.));
    let (x, y) = drop(&mut studio, Modifiers::control());
    assert!(
        (x - 863.).abs() <= 2. && (y - 493.).abs() <= 2.,
        "placed freely: {x} × {y}"
    );
}

#[gpui::test]
fn moves_resizes_and_nudges_the_selected_box_then_undoes_it(cx: &mut TestAppContext) {
    let mut studio = open(cx, "drag");
    let item = studio.add_box("Box", 0., 0., 960., 540.);
    let canvas = studio.bounds("canvas-horizontal").unwrap();
    let scale = 1920. / f64::from(canvas.size.width - px(2.));
    let start = point(
        canvas.origin.x + canvas.size.width / 4.,
        canvas.origin.y + canvas.size.height / 4.,
    );

    // One press selects and moves; the engine gets one transform on release.
    studio.drag(start, start + point(px(50.), px(0.)), false);
    let moved = studio.transform(item);
    assert!(
        (moved.x - 50. * scale).abs() <= 2.,
        "moved by 50 window pixels: {}",
        moved.x
    );
    assert_eq!(moved.y, 0.);

    // Mid-drag the engine already has the box where the pointer is, so the picture follows it.
    let at = studio.bounds("selection-box").unwrap().center();
    studio
        .cx
        .simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
    studio.cx.simulate_mouse_move(
        at + point(px(0.), px(30.)),
        MouseButton::Left,
        Modifiers::none(),
    );
    studio.settle();
    assert!(studio.transform(item).y > 0., "the engine follows the drag");
    studio.keys("escape");
    studio
        .cx
        .simulate_mouse_up(at, MouseButton::Left, Modifiers::none());
    studio.settle();
    assert_eq!(studio.transform(item), moved, "Escape puts it back");

    // Escape during a drag drops the draft.
    studio.drag(at, at + point(px(80.), px(80.)), true);
    assert_eq!(studio.transform(item), moved);

    // The south-east handle resizes, keeping the ratio.
    let handle = studio
        .bounds("handle-Se")
        .expect("a handle on an unturned box")
        .center();
    studio.drag(handle, handle + point(px(40.), px(0.)), false);
    let resized = studio.transform(item);
    let Sizing::Box { width, height, .. } = resized.sizing else {
        panic!("a box")
    };
    assert!(
        width > 960. && (width / height - 16. / 9.).abs() < 0.01,
        "{width}×{height}"
    );
    assert_eq!(
        (resized.x, resized.y),
        (moved.x, moved.y),
        "the opposite corner stays"
    );

    // Arrow keys nudge 1 px, Shift 10 px.
    studio.keys("right");
    studio.keys("shift-down");
    let nudged = studio.transform(item);
    assert_eq!((nudged.x, nudged.y), (resized.x + 1., resized.y + 10.));

    // Nudges in quick succession are one undo step; undo walks back through the engine and
    // redo comes forward again.
    studio.keys("cmd-z");
    assert_eq!(
        studio.transform(item),
        resized,
        "both nudges undone at once"
    );
    studio.keys("cmd-shift-z");
    assert_eq!(studio.transform(item), nudged);
    studio.keys("ctrl-z");
    assert_eq!(studio.transform(item), resized);
    studio.keys("ctrl-y");
    assert_eq!(studio.transform(item), nudged);

    // A locked item stays where it is.
    let scene = studio.program();
    studio.engine(move |engine| engine.set_item_locked(scene, item, true));
    studio.keys("right");
    assert_eq!(studio.transform(item), nudged);
    assert!(
        studio.bounds("handle-Se").is_none(),
        "no handles on a locked box"
    );

    // Nothing is undone behind the remove confirmation; Escape cancels it.
    studio.engine(move |engine| engine.set_item_locked(scene, item, false));
    studio.click(&format!("source-{}", item.0));
    studio.keys("delete");
    assert!(studio.bounds("confirm-ok").is_some());
    studio.keys("cmd-z");
    assert_eq!(studio.transform(item), nudged);
    studio.keys("escape");
    assert!(studio.bounds("confirm-ok").is_none(), "Escape cancels");
    assert_eq!(studio.items(scene).len(), 1);
}

#[gpui::test]
fn folders_collapse_hide_and_move_with_their_sources(cx: &mut TestAppContext) {
    let mut studio = open(cx, "folders");
    let a = studio.add_box("A", 0., 0., 10., 10.);
    let b = studio.add_box("B", 0., 0., 10., 10.);
    let c = studio.add_box("C", 0., 0., 10., 10.);
    let scene = studio.program();
    // Items, front first: C, B, A. Put C and B in a folder.
    let folder = studio.engine(move |engine| {
        let folder = engine.add_folder(scene, "Cams")?;
        engine.set_item_folder(scene, c, Some(folder))?;
        engine.set_item_folder(scene, b, Some(folder))?;
        Ok(folder)
    });
    let row = format!("folder-{}", folder.0);
    assert!(
        studio.bounds(&row).is_some(),
        "the folder row stands above its items"
    );

    // Hide everything in it, then collapse it.
    studio.click(&format!("folder-eye-{}", folder.0));
    let items = studio.items(scene);
    assert!(
        items
            .iter()
            .filter(|item| item.folder == Some(folder))
            .all(|item| !item.horizontal.visible)
    );
    studio.click(&row);
    assert!(
        studio.bounds(&format!("source-{}", c.0)).is_none(),
        "collapsed"
    );
    assert!(studio.bounds(&format!("source-{}", a.0)).is_some());

    // Alt+Down moves the folder with its items below the next row.
    studio.keys("alt-down");
    let order: Vec<_> = studio.items(scene).iter().map(|item| item.id).collect();
    assert_eq!(order, vec![a, c, b]);

    // The collapsed folder is Studio view state: it stays collapsed across the layouts.
    studio.navigate(crate::app::Route::Studio(super::Page::Vertical));
    studio.navigate(crate::app::Route::HOME);
    assert!(
        studio.bounds(&format!("source-{}", c.0)).is_none(),
        "the Studio's state survived"
    );
}

/// What a source is now, by its item.
fn source_of(studio: &mut Studio<'_>, item: ItemId) -> streamgg_engine::Source {
    let mirror = studio.mirror();
    let mut items = mirror.scenes.iter().flat_map(|scene| &scene.items);
    let source = items.find(|each| each.id == item).expect("the item").source;
    let mut sources = mirror.sources.into_iter();
    sources.find(|each| each.id == source).expect("the source")
}

impl Studio<'_> {
    /// Adds a source of `kind` to the program scene; its item.
    fn add(&mut self, kind: SourceKind, name: &str, settings: serde_json::Value) -> ItemId {
        let (scene, name) = (self.program(), name.to_string());
        let settings = settings.as_object().cloned().unwrap_or_default();
        let source = self.engine(move |engine| {
            let tipgg_widget = None;
            engine.create_source(
                Some(scene),
                NewSource {
                    kind,
                    name,
                    settings,
                    tipgg_widget,
                },
            )
        });
        let mut items = self.items(scene).into_iter();
        items.find(|item| item.source == source).unwrap().id
    }

    fn open_dialog(&mut self, item: ItemId) {
        self.double_click(&format!("source-{}", item.0));
        assert!(self.bounds("properties").is_some(), "the dialog opens");
    }

    /// Replaces what the field `selector` holds, without leaving it.
    fn retype(&mut self, selector: &str, text: &str) {
        let field = self.bounds(selector).expect(selector);
        // The label is on top, the field below it.
        let at = point(field.center().x, field.bottom() - px(20.));
        self.cx.simulate_click(at, Modifiers::none());
        self.settle();
        self.keys("secondary-a");
        self.cx.simulate_input(text);
        self.settle();
    }
}

#[gpui::test]
fn apply_keeps_what_the_properties_dialog_changed_and_what_is_still_typed(cx: &mut TestAppContext) {
    let mut studio = open(cx, "properties-apply");
    let item = studio.add(SourceKind::Browser, "Page", serde_json::json!({}));
    studio.open_dialog(item);
    // Changes show at once.
    studio.retype("properties-name", "News");
    studio.keys("enter");
    assert_eq!(source_of(&mut studio, item).name, "News");
    assert!(studio.bounds("properties").is_some(), "it stays open");
    // Typed and never entered: Apply sends them.
    studio.retype("url-field", "https://example.com/");
    studio.retype("field-Opacity", "40");
    studio.click("apply-properties");
    assert!(studio.bounds("properties").is_none(), "Apply closes it");
    let source = source_of(&mut studio, item);
    assert_eq!(source.name, "News");
    assert_eq!(source.settings["url"], "https://example.com/");
    assert_eq!(source.filters.len(), 1, "opacity is a filter");
    assert_eq!(source.filters[0].settings["opacity"], 0.4);
}

#[gpui::test]
fn a_name_apply_cannot_use_keeps_the_properties_dialog_open(cx: &mut TestAppContext) {
    let mut studio = open(cx, "properties-refused");
    studio.add_box("Taken", 0., 0., 100., 50.);
    let item = studio.add_box("Box", 10., 20., 100., 50.);
    studio.open_dialog(item);
    studio.retype("properties-name", "Taken");
    studio.click("apply-properties");
    assert!(studio.bounds("properties").is_some(), "with the reason");
    assert_eq!(source_of(&mut studio, item).name, "Box");
    studio.click("cancel-properties");
    assert!(studio.bounds("properties").is_none());
    assert_eq!(source_of(&mut studio, item).name, "Box");
}

#[gpui::test]
fn cancel_escape_and_close_put_everything_back(cx: &mut TestAppContext) {
    let mut studio = open(cx, "properties-cancel");
    // Only in an active window does a field hear that it lost the focus.
    studio.cx.update(|window, _| window.activate_window());
    studio.cx.simulate_resize(size(px(1600.), px(1800.)));
    studio.settle();
    let settings = serde_json::json!({ "capture_audio": true });
    let item = studio.add(SourceKind::Window, "Editor", settings);
    let id = source_of(&mut studio, item).id;
    // Its own volume, which it loses with its sound.
    studio.engine(|engine| engine.set_volume(id, 0.25));
    let before = source_of(&mut studio, item);
    let scene = studio.program();
    let item_before = studio.items(scene).remove(0);
    for way in ["cancel-properties", "close-properties", "escape"] {
        studio.open_dialog(item);
        // Sent as each field loses the focus to the next.
        studio.retype("properties-name", "Renamed");
        studio.retype("field-Opacity", "40");
        pick_form(&mut studio, 1);
        studio.retype("field-CornerRadius", "24");
        studio.keys("enter");
        studio.click("capture-cursor");
        studio.click("capture-audio");
        let changed = source_of(&mut studio, item);
        assert_eq!(changed.name, "Renamed");
        assert_ne!(changed.settings, before.settings);
        assert!(changed.audio.is_none(), "no sound, no channel");
        assert_eq!(changed.filters.len(), 1);
        assert_eq!(studio.items(scene)[0].shape.corner_radius, 24.);
        // Typed, never entered: the field losing the focus must not send it.
        studio.retype("properties-name", "Never");
        match way {
            "escape" => studio.keys("escape"),
            button => studio.click(button),
        }
        assert!(studio.bounds("properties").is_none(), "{way} closes it");
        assert_eq!(source_of(&mut studio, item), before, "{way}");
        assert_eq!(studio.items(scene)[0], item_before, "{way}");
    }
}

#[gpui::test]
fn another_screen_cancels_an_open_dialog(cx: &mut TestAppContext) {
    let mut studio = open(cx, "properties-left");
    let item = studio.add_box("Box", 10., 20., 100., 50.);
    let scene = studio.program();
    let before = (source_of(&mut studio, item), studio.items(scene).remove(0));
    studio.open_dialog(item);
    studio.retype("properties-name", "Renamed");
    pick_form(&mut studio, 1);
    studio.retype("field-CornerRadius", "24");
    studio.keys("enter");
    assert_eq!(studio.items(scene)[0].shape.corner_radius, 24.);
    studio.navigate(crate::app::Route::Scenes(
        crate::screens::scenes::Page::Scenes,
    ));
    let after = (source_of(&mut studio, item), studio.items(scene).remove(0));
    assert_eq!(after, before);
}

#[gpui::test]
fn the_dialog_leaves_a_name_given_elsewhere_alone(cx: &mut TestAppContext) {
    let mut studio = open(cx, "properties-renamed");
    let item = studio.add_box("Box", 10., 20., 100., 50.);
    let id = source_of(&mut studio, item).id;
    for (way, name) in [("cancel-properties", "One"), ("apply-properties", "Two")] {
        studio.open_dialog(item);
        studio.engine(move |engine| engine.rename_source(id, name));
        studio.click(way);
        assert_eq!(source_of(&mut studio, item).name, name, "{way}");
    }
}

#[gpui::test]
fn cancel_puts_the_rest_back_when_the_vertical_canvas_is_gone(cx: &mut TestAppContext) {
    let mut studio = open(cx, "properties-half");
    let camera = studio.add(SourceKind::Camera, "Cam", serde_json::json!({}));
    let scene = studio.program();
    let mut boxed = studio.transform(camera);
    (boxed.x, boxed.y) = (100., 50.);
    boxed.sizing = Sizing::Box {
        width: 200.,
        height: 100.,
        fit: Fit::Contain,
    };
    studio.engine(move |engine| {
        engine.set_vertical_canvas(true);
        engine.set_item_transform(scene, camera, CanvasKind::Vertical, boxed)
    });
    let before = source_of(&mut studio, camera);
    studio.open_dialog(camera);
    studio.click("properties-rotate");
    let vertical = studio.items(scene)[0].vertical.unwrap();
    assert_eq!(vertical.transform.rotation, 90., "on the vertical canvas");
    studio.retype("properties-name", "Renamed");
    studio.keys("enter");
    assert_eq!(source_of(&mut studio, camera).name, "Renamed");
    studio.engine(|engine| {
        engine.set_vertical_canvas(false);
        Ok(())
    });
    studio.click("cancel-properties");
    assert_eq!(source_of(&mut studio, camera), before);
}

#[gpui::test]
fn the_source_preview_lives_as_long_as_its_dialog(cx: &mut TestAppContext) {
    use crate::preview::is_shown;
    use streamgg_engine::PreviewKind;
    let mut studio = open(cx, "properties-preview");
    let item = studio.add_box("Box", 10., 20., 100., 50.);
    let source = PreviewKind::Source(source_of(&mut studio, item).id);
    assert!(!is_shown(source));
    for way in [
        "apply-properties",
        "cancel-properties",
        "close-properties",
        "escape",
    ] {
        studio.open_dialog(item);
        assert!(is_shown(source), "the dialog shows the source");
        assert!(
            studio.bounds("source-preview-none").is_some(),
            "and says why there is no picture"
        );
        match way {
            "escape" => studio.keys("escape"),
            button => studio.click(button),
        }
        assert!(!is_shown(source), "{way} takes the preview away");
    }
    // Another screen, and the source removed elsewhere.
    studio.open_dialog(item);
    studio.navigate(crate::app::Route::Scenes(
        crate::screens::scenes::Page::Scenes,
    ));
    assert!(!is_shown(source));
    studio.navigate(crate::app::Route::HOME);
    studio.open_dialog(item);
    let scene = studio.program();
    studio.engine(move |engine| engine.remove_item(scene, item));
    assert!(studio.bounds("properties").is_none(), "the source is gone");
    assert!(!is_shown(source));
}

#[gpui::test]
fn the_dialog_keeps_its_buttons_and_its_picture_in_a_narrow_window(cx: &mut TestAppContext) {
    let mut studio = open(cx, "properties-narrow");
    let item = studio.add_box("Box", 10., 20., 100., 50.);
    studio.open_dialog(item);
    let picture = studio.bounds("source-preview").unwrap();
    let settings = studio.bounds("properties-body").unwrap();
    assert!(picture.right() <= settings.left() + px(1.), "side by side");
    studio.cx.simulate_resize(size(px(640.), px(640.)));
    studio.settle();
    let dialog = studio.bounds("properties").unwrap();
    let picture = studio.bounds("source-preview").unwrap();
    let settings = studio.bounds("properties-body").unwrap();
    assert!(picture.bottom() <= settings.top(), "the picture on top");
    assert!(settings.size.height > px(80.), "{settings:?}");
    for button in ["cancel-properties", "apply-properties"] {
        let bounds = studio.bounds(button).unwrap();
        assert!(
            dialog.contains(&bounds.origin) && bounds.bottom() <= dialog.bottom(),
            "{button} {bounds:?} in {dialog:?}"
        );
        assert_eq!(bounds.size.height, px(44.));
    }
}

#[gpui::test]
fn undo_waits_while_the_dialog_is_open(cx: &mut TestAppContext) {
    let mut studio = open(cx, "properties-undo");
    let item = studio.add_box("Box", 10., 20., 100., 50.);
    studio.click(&format!("source-{}", item.0));
    studio.click("canvas-horizontal");
    let camera = studio.add(SourceKind::Camera, "Cam", serde_json::json!({}));
    let scene = studio.program();
    let mut boxed = studio.transform(item);
    (boxed.x, boxed.y) = (100., 50.);
    studio.engine(move |engine| {
        engine.set_item_transform(scene, camera, CanvasKind::Horizontal, boxed)
    });
    studio.open_dialog(camera);
    studio.click("properties-rotate");
    let turned = studio.transform(camera);
    // Around (150, 75), its middle.
    assert_eq!(turned.rotation, 90.);
    assert!(
        (turned.x - 175.).abs() < 1e-6 && (turned.y - 25.).abs() < 1e-6,
        "{turned:?}"
    );
    studio.click("properties-flip");
    assert!(studio.transform(camera).flip_horizontal);
    studio.keys("cmd-z");
    assert!(
        studio.transform(camera).flip_horizontal,
        "nothing happens behind it"
    );
    studio.click("cancel-properties");
    assert_eq!(studio.transform(camera), boxed);

    // Applied, both are one step of the canvas' Undo.
    studio.open_dialog(camera);
    studio.click("properties-rotate");
    studio.click("properties-flip");
    studio.click("apply-properties");
    assert_eq!(studio.transform(camera).rotation, 90.);
    studio.click("canvas-horizontal");
    studio.keys("cmd-z");
    assert_eq!(studio.transform(camera), boxed);
}

#[gpui::test]
fn the_pointer_and_keep_active_go_to_the_settings_the_engine_reads(cx: &mut TestAppContext) {
    let mut studio = open(cx, "properties-cursor");
    studio.cx.simulate_resize(size(px(1600.), px(1600.)));
    studio.settle();
    for kind in [SourceKind::Display, SourceKind::Window, SourceKind::Game] {
        let item = studio.add(kind, &format!("{kind:?}"), serde_json::json!({}));
        let id = source_of(&mut studio, item).id;
        let key = studio
            .engine(move |engine| engine.capture_cursor_key(kind, Some(id)))
            .expect("a screen capture has a pointer");
        studio.open_dialog(item);
        // On until it is turned off.
        studio.click("capture-cursor");
        assert_eq!(
            source_of(&mut studio, item).settings[key],
            false,
            "{kind:?}"
        );
        studio.click("capture-cursor");
        assert_eq!(source_of(&mut studio, item).settings[key], true, "{kind:?}");
        assert!(studio.bounds("keep-active").is_none(), "{kind:?}");
        studio.click("cancel-properties");
    }
    let camera = studio.add(SourceKind::Camera, "Cam", serde_json::json!({}));
    studio.open_dialog(camera);
    assert!(studio.bounds("capture-cursor").is_none());
    studio.click("keep-active");
    let kept = |studio: &mut Studio<'_>| {
        let settings = source_of(studio, camera).settings;
        settings.get(streamgg_engine::KEEP_ACTIVE).cloned()
    };
    assert_eq!(kept(&mut studio), Some(true.into()));
    // Look and shape wait under "More settings".
    assert!(studio.bounds("field-Opacity").is_none());
    studio.click("more-settings");
    assert!(studio.bounds("field-Opacity").is_some());
    assert!(studio.bounds("shape-form").is_some());
    studio.click("properties-reset");
    assert_eq!(kept(&mut studio), None);
}

#[gpui::test]
fn reset_keeps_what_the_source_shows_and_its_name(cx: &mut TestAppContext) {
    let mut studio = open(cx, "properties-reset");
    studio.cx.simulate_resize(size(px(1600.), px(1600.)));
    studio.settle();
    let settings = serde_json::json!({
        "local_file": "/tmp/intro.mp4", "looping": true, "restart_on_activate": false,
    });
    let item = studio.add(SourceKind::Media, "Intro", settings);
    studio.open_dialog(item);
    studio.retype("field-Opacity", "40");
    studio.keys("enter");
    pick_form(&mut studio, 1);
    studio.retype("field-CornerRadius", "24");
    studio.keys("enter");
    studio.click("properties-reset");
    let source = source_of(&mut studio, item);
    assert_eq!(source.name, "Intro");
    assert_eq!(
        serde_json::Value::Object(source.settings),
        serde_json::json!({ "local_file": "/tmp/intro.mp4" })
    );
    assert!(source.filters[0].settings.get("opacity").is_none());
    let scene = studio.program();
    assert_eq!(studio.items(scene)[0].shape, Default::default());
    // The old fields must not send what they held.
    studio.click("apply-properties");
    let source = source_of(&mut studio, item);
    assert!(source.filters[0].settings.get("opacity").is_none());
}

#[gpui::test]
fn a_source_that_only_sounds_has_no_picture_and_links_to_the_mixer(cx: &mut TestAppContext) {
    let mut studio = open(cx, "properties-sound");
    let item = studio.add(SourceKind::AudioInput, "Mic", serde_json::json!({}));
    studio.open_dialog(item);
    assert!(studio.bounds("source-preview").is_none());
    assert!(studio.bounds("open-audio-filters").is_some());
    assert!(studio.bounds("shape-form").is_none());
    assert!(studio.bounds("apply-properties").is_some());
}

/// A crop filter as a collection from before has it, and the dialog of its source's filters.
fn open_filters(studio: &mut Studio<'_>) -> (ItemId, streamgg_engine::FilterId) {
    use streamgg_engine::{FilterKind, NewFilter};
    let item = studio.add_box("Box", 10., 20., 100., 50.);
    let source = source_of(studio, item).id;
    let crop = studio.engine(move |engine| {
        let settings = Settings::from_iter([("left".to_owned(), 5.into())]);
        engine.add_filter(
            source,
            NewFilter {
                kind: FilterKind::Crop,
                name: "Crop".into(),
                settings,
            },
        )
    });
    let scene = studio.program();
    open_filter_dialog(studio, scene, item);
    (item, crop)
}

/// As the source menu's "Advanced filters" does it.
fn open_filter_dialog(studio: &mut Studio<'_>, scene: SceneId, item: ItemId) {
    studio.cx.update(|_, cx| {
        let ui = cx.global::<Ui>().0.clone();
        super::source_tools::open_properties(&ui, scene, item, true, None, cx)
    });
    studio.settle();
    assert!(studio.bounds("properties").is_some());
}

#[gpui::test]
fn the_filters_dialog_adds_and_edits_and_cancel_brings_a_removed_filter_back(
    cx: &mut TestAppContext,
) {
    use crate::preview::is_shown;
    use streamgg_engine::{FilterKind, PreviewKind};
    let mut studio = open(cx, "filters");
    let (item, crop) = open_filters(&mut studio);
    let before = source_of(&mut studio, item);
    assert!(is_shown(PreviewKind::Source(before.id)), "with its picture");
    assert!(studio.bounds("properties-name").is_none(), "only filters");

    // The old crop is edited, turned off and removed like any other.
    let left = format!("filter-{}-left", crop.0);
    studio.retype(&left, "12");
    studio.keys("enter");
    assert_eq!(source_of(&mut studio, item).filters[0].settings["left"], 12);
    studio.click(&format!("enabled-{}", crop.0));
    assert!(!source_of(&mut studio, item).filters[0].enabled);
    studio.click("add-filter");
    // Color correction, Chroma key, LUT, Sharpen, Mask: no Crop.
    studio.keys("down down down down down enter");
    let filters = source_of(&mut studio, item).filters;
    assert_eq!(filters.last().unwrap().kind, FilterKind::Mask);
    let added = filters.last().unwrap().id;
    assert!(
        studio
            .bounds(&format!("filter-image-{}", added.0))
            .is_some(),
        "the new filter is selected"
    );
    studio.click(&format!("filter-up-{}", added.0));
    assert_eq!(source_of(&mut studio, item).filters[0].id, added);
    studio.click(&format!("filter-select-{}", crop.0));
    assert!(
        studio.bounds(&left).is_some(),
        "and the crop's settings again"
    );
    studio.click(&format!("filter-remove-{}", crop.0));
    studio.click("confirm-ok");
    let filters = source_of(&mut studio, item).filters;
    assert!(
        filters.iter().all(|filter| filter.id != crop),
        "{filters:?}"
    );

    studio.click("cancel-properties");
    assert_eq!(source_of(&mut studio, item), before, "as they were");
    assert!(!is_shown(PreviewKind::Source(before.id)));
}

#[gpui::test]
fn apply_keeps_the_filters_with_a_value_still_typed_and_escape_does_not(cx: &mut TestAppContext) {
    let mut studio = open(cx, "filters-apply");
    let (item, crop) = open_filters(&mut studio);
    let left = format!("filter-{}-left", crop.0);
    studio.retype(&left, "30");
    studio.keys("escape");
    assert!(studio.bounds("properties").is_none());
    assert_eq!(source_of(&mut studio, item).filters[0].settings["left"], 5);

    let scene = studio.program();
    open_filter_dialog(&mut studio, scene, item);
    studio.retype(&left, "30");
    studio.click("apply-properties");
    assert!(studio.bounds("properties").is_none());
    assert_eq!(source_of(&mut studio, item).filters[0].settings["left"], 30);
}

#[gpui::test]
fn the_properties_panel_opens_centred_focused_and_moves_by_its_title_bar(cx: &mut TestAppContext) {
    let mut studio = open(cx, "properties-move");
    let item = studio.add_box("Box", 10., 20., 100., 50.);
    let row = format!("source-{}", item.0);
    studio.double_click(&row);
    let studio_area = studio.bounds("screen-studio").unwrap();
    let panel = studio.bounds("properties").unwrap();
    let centre = studio_area.center();
    assert!(
        (panel.center().x - centre.x).abs() <= px(1.)
            && (panel.center().y - centre.y).abs() <= px(1.),
        "centred the first time: {panel:?} in {studio_area:?}"
    );
    // Focused at once: Escape closes it without a click inside.
    studio.keys("escape");
    assert!(studio.bounds("properties").is_none());

    studio.double_click(&row);
    let title = studio.bounds("properties-title").unwrap().center();
    studio.drag(title, title - point(px(100.), px(0.)), false);
    let moved = studio.bounds("properties").unwrap();
    assert_eq!(moved.origin, panel.origin - point(px(100.), px(0.)));

    // The arrow keys move the focused title bar 10px.
    studio.keys("tab");
    studio.keys("right");
    let nudged = studio.bounds("properties").unwrap();
    assert_eq!(nudged.origin, moved.origin + point(px(10.), px(0.)));

    // It opens where it was left, and never leaves the Studio.
    studio.keys("escape");
    studio.double_click(&row);
    assert_eq!(studio.bounds("properties").unwrap().origin, nudged.origin);
    let title = studio.bounds("properties-title").unwrap().center();
    studio.drag(title, title - point(px(5000.), px(5000.)), false);
    let kept = studio.bounds("properties").unwrap();
    assert_eq!(kept.origin, studio_area.origin + point(px(16.), px(16.)));

    // The bottom-right corner resizes it, no smaller than 320 × 320, and the size is kept.
    let corner = studio.bounds("properties-resize").unwrap().center();
    studio.drag(corner, corner - point(px(100.), px(200.)), false);
    let resized = studio.bounds("properties").unwrap();
    assert_eq!(
        resized.size,
        kept.size - size(px(100.), px(200.)),
        "{kept:?} then {resized:?}"
    );
    let corner = studio.bounds("properties-resize").unwrap().center();
    studio.drag(corner, corner - point(px(5000.), px(5000.)), false);
    assert_eq!(
        studio.bounds("properties").unwrap().size,
        size(px(320.), px(320.))
    );
    studio.keys("escape");
    studio.double_click(&row);
    assert_eq!(
        studio.bounds("properties").unwrap().size,
        size(px(320.), px(320.))
    );
}

#[gpui::test]
fn a_long_source_name_leaves_the_footer_in_the_properties_panel(cx: &mut TestAppContext) {
    let mut studio = open(cx, "properties-long-name");
    let name = "Webcam overlay with a very long imported name from another machine, sixty more";
    let item = studio.add_box(name, 10., 20., 100., 50.);
    studio.double_click(&format!("source-{}", item.0));
    let panel = studio.bounds("properties").unwrap();
    let remove = studio.bounds("remove-item").unwrap();
    assert!(remove.right() <= panel.right(), "{remove:?} in {panel:?}");
    let title = studio.bounds("properties-title").unwrap();
    assert!(title.right() <= panel.right(), "{title:?} in {panel:?}");
}

#[gpui::test]
fn rotate_on_the_vertical_layout_turns_the_item_on_the_vertical_canvas(cx: &mut TestAppContext) {
    let mut studio = open(cx, "properties-vertical");
    studio.click("dual-output-toggle");
    let item = studio.add(SourceKind::Camera, "Cam", serde_json::json!({}));
    let scene = studio.program();
    let placed = |studio: &mut Studio<'_>| {
        studio
            .items(scene)
            .into_iter()
            .find(|i| i.id == item)
            .unwrap()
    };
    assert!(
        placed(&mut studio).vertical.is_some(),
        "placed on the vertical canvas"
    );
    studio.double_click(&format!("source-{}", item.0));
    let before = placed(&mut studio);
    studio.click("properties-rotate");
    let after = placed(&mut studio);
    assert_eq!(after.vertical.unwrap().transform.rotation, 90.);
    assert_eq!(
        after.horizontal, before.horizontal,
        "the horizontal canvas keeps its place"
    );

    // Opened from the menu of the horizontal canvas, it turns the item there.
    studio.click("cancel-properties");
    studio.cx.update(|_, cx| {
        let ui = cx.global::<Ui>().0.clone();
        let canvas = Some(CanvasKind::Horizontal);
        super::source_tools::open_properties(&ui, scene, item, false, canvas, cx)
    });
    studio.settle();
    studio.click("properties-rotate");
    let after = placed(&mut studio);
    assert_eq!(after.horizontal.transform.rotation, 90.);
    assert_eq!(after.vertical, before.vertical);
}

#[gpui::test]
fn the_sources_header_adds_a_source_or_a_folder_directly(cx: &mut TestAppContext) {
    let mut studio = open(cx, "add-buttons");
    let scene = studio.program();
    studio.click("add-folder");
    let folders = |studio: &mut Studio<'_>| {
        let mirror = studio.mirror();
        let found = mirror.scenes.iter().find(|s| s.id == scene).unwrap();
        found.folders.len()
    };
    assert_eq!(folders(&mut studio), 1);
    // The new folder's name is open for typing; keep it.
    studio.keys("enter");

    studio.click("add-source");
    assert!(studio.bounds("add-source-dialog").is_some());
}

#[gpui::test]
fn adds_a_source_from_the_popup_and_selects_it(cx: &mut TestAppContext) {
    let mut studio = open(cx, "add-source");
    studio.click("add-first-source");
    assert!(studio.bounds("add-source-dialog").is_some());

    // A file source starts from the open panel; cancelling it creates nothing.
    studio.click("kind-image");
    studio.click("add-source-add");
    assert!(studio.cx.did_prompt_for_paths());
    studio.cx.simulate_path_prompt_response(|_| None);
    studio.settle();
    let scene = studio.program();
    assert!(studio.items(scene).is_empty());
    assert!(studio.bounds("add-source-dialog").is_some());

    studio.click("kind-color");
    studio.click("add-source-add");
    assert!(
        studio.bounds("add-source-dialog").is_none(),
        "adding closes the popup"
    );
    assert_eq!(studio.items(scene).len(), 1);
    assert!(
        studio.bounds("selection-box").is_some(),
        "the new source is selected"
    );
}

#[gpui::test]
fn a_new_text_source_opens_its_properties_and_takes_the_typed_text(cx: &mut TestAppContext) {
    let mut studio = open(cx, "text-source");
    // Tall enough that the text field is not under the popup's footer.
    studio.cx.simulate_resize(size(px(1600.), px(1400.)));
    studio.settle();
    studio.click("add-first-source");
    studio.click("kind-text");
    studio.click("add-source-add");
    assert!(
        studio.bounds("text-source-text").is_some(),
        "the properties open on the text field"
    );
    studio.click("text-source-text");
    studio.cx.simulate_input("Halo chat");
    studio.settle();
    let text = studio
        .mirror()
        .sources
        .iter()
        .find(|source| source.kind == SourceKind::Text)
        .and_then(|source| source.settings.get("text")?.as_str().map(str::to_owned));
    assert_eq!(
        text.as_deref(),
        Some("Halo chat"),
        "the engine has the text as typed"
    );
}

#[gpui::test]
fn a_text_source_takes_its_font_size_and_style(cx: &mut TestAppContext) {
    let mut studio = open(cx, "text-font");
    studio.cx.simulate_resize(size(px(1600.), px(1400.)));
    studio.settle();
    studio.click("add-first-source");
    studio.click("kind-text");
    studio.click("add-source-add");
    let settings = |studio: &mut Studio<'_>| {
        studio
            .mirror()
            .sources
            .into_iter()
            .find(|source| source.kind == SourceKind::Text)
            .unwrap()
            .settings
    };
    assert!(studio.bounds("text-font").is_some(), "a font family select");

    studio.click("field-FontSize");
    studio.keys("secondary-a");
    studio.cx.simulate_input("64");
    studio.keys("enter");
    let font = settings(&mut studio)["font"].clone();
    assert_eq!(font["size"].as_f64(), Some(64.));

    studio.click("text-bold");
    let font = settings(&mut studio)["font"].clone();
    assert_eq!(font["flags"].as_u64(), Some(1), "bold, and the size kept");
    assert_eq!(font["size"].as_f64(), Some(64.));

    // shortcut: the colour picker's swatches carry debug selectors only in gpui-component's own
    // tests, so the colour's settings are checked by a unit test in properties.rs.
    assert!(
        studio.bounds("text-source-color").is_some(),
        "a text colour picker"
    );
}

#[gpui::test]
fn a_text_source_reads_a_file_and_takes_an_outline_and_a_shadow(cx: &mut TestAppContext) {
    // The source types of the two systems name the file's settings differently.
    let (from_file, file) = if cfg!(target_os = "windows") {
        ("read_from_file", "file")
    } else {
        ("from_file", "text_file")
    };
    let mut studio = open(cx, "text-file");
    studio.cx.simulate_resize(size(px(1600.), px(1400.)));
    studio.settle();
    studio.click("add-first-source");
    studio.click("kind-text");
    studio.click("add-source-add");
    let settings = |studio: &mut Studio<'_>| {
        studio
            .mirror()
            .sources
            .into_iter()
            .find(|source| source.kind == SourceKind::Text)
            .unwrap()
            .settings
    };

    studio.click("text-from-file");
    assert_eq!(settings(&mut studio)[from_file], true);
    assert!(
        studio.bounds("text-source-text").is_none(),
        "the file's text replaces the typed one"
    );
    studio.click("choose-text-file");
    assert!(studio.cx.did_prompt_for_paths());
    let chosen = std::env::temp_dir().join("now playing.txt");
    let answer = chosen.clone();
    studio
        .cx
        .simulate_path_prompt_response(move |_| Some(vec![answer]));
    studio.settle();
    assert_eq!(settings(&mut studio)[file].as_str(), chosen.to_str());
    assert!(studio.bounds("text-file-path").is_some());

    assert!(
        studio.bounds("field-OutlineWidth").is_none(),
        "no outline, no width"
    );
    studio.click("text-outline");
    let outlined = settings(&mut studio);
    assert_eq!(outlined["outline"], true);
    assert_eq!(
        (
            outlined["outline_color"].as_u64(),
            outlined["outline_opacity"].as_f64()
        ),
        (Some(0), Some(100.)),
        "black, which shows on the white text"
    );
    assert!(studio.bounds("text-outline-color").is_some());
    studio.click("field-OutlineWidth");
    studio.keys("secondary-a");
    studio.cx.simulate_input("6");
    studio.keys("enter");
    assert_eq!(settings(&mut studio)["outline_size"].as_f64(), Some(6.));

    studio.click("text-shadow");
    assert_eq!(settings(&mut studio)["drop_shadow"], true);
    // Back to typed text: the file stays chosen for the next time.
    studio.click("text-from-file");
    let typed = settings(&mut studio);
    assert_eq!(typed[from_file], false);
    assert_eq!(typed[file].as_str(), chosen.to_str());
    assert!(studio.bounds("text-source-text").is_some());
}

#[gpui::test]
fn studio_mode_is_off_until_turned_on_and_sends_the_preview_on_air(cx: &mut TestAppContext) {
    let mut studio = open(cx, "mode");
    let first = studio.program();
    let second = scene_named(&mut studio, "Second");
    studio.navigate(crate::app::Route::Studio(super::Page::Mode));
    studio.click("studio-mode-on");
    assert!(studio.mirror().studio.preview_scene.is_some());
    assert!(
        studio.bounds("transition-current").is_some(),
        "the kind and length under the verb"
    );
    let quick_add = studio.bounds("quick-add").unwrap();
    assert_eq!(quick_add.size, size(px(44.), px(44.)), "a 44px control");

    // Picking a scene in studio mode prepares it; the transition sends it on air.
    studio.click(&format!("scene-{}", second.0));
    assert_eq!(studio.mirror().studio.preview_scene, Some(second));
    assert_eq!(studio.program(), first);
    studio.click("transition-to-program");
    assert_eq!(studio.program(), second);

    // A quick fade is a one-off: the saved transition comes back after it.
    let saved = studio.mirror().studio.transition.clone();
    studio.click(&format!("scene-{}", first.0));
    studio.click("quick-1");
    assert_eq!(studio.program(), first);
    assert_eq!(studio.mirror().studio.transition, saved);

    // The list is the collection's: the plus adds the current transition at the end, and a
    // row's menu changes its kind or removes it.
    let quick = |studio: &mut Studio| studio.mirror().studio.quick_transitions.clone();
    assert_eq!(quick(&mut studio).len(), 3);
    studio.click("quick-add");
    assert_eq!(quick(&mut studio).len(), 4);
    assert_eq!(quick(&mut studio)[3].kind, saved.kind);
    studio.click("quick-menu-0");
    studio.keys("down down down enter");
    assert_eq!(quick(&mut studio)[0].kind, TransitionKind::Fade);
    studio.click("quick-menu-1");
    studio.keys("down enter");
    assert_eq!(
        quick(&mut studio).len(),
        3,
        "the first row of the menu removes it"
    );

    // The bar over the canvas leads out of studio mode, through the engine.
    studio.click("studio-mode-toggle");
    assert!(studio.mirror().studio.preview_scene.is_none());
    assert_eq!(studio.route(), crate::app::Route::HOME);
}

#[gpui::test]
fn a_stinger_takes_its_video_and_point_and_says_when_it_fades(cx: &mut TestAppContext) {
    let mut studio = open(cx, "stinger");
    studio.navigate(crate::app::Route::Studio(super::Page::Mode));
    studio.click("studio-mode-on");
    assert!(studio.bounds("stinger").is_none(), "only for a stinger");
    studio.click("transition-kind-Stinger");
    assert_eq!(
        studio.mirror().studio.transition.kind,
        TransitionKind::Stinger
    );
    assert!(
        studio.bounds("stinger-fades").is_some(),
        "without a video it says it fades"
    );

    // A file the engine cannot play is refused; a video is set.
    studio.click("stinger-choose");
    studio
        .cx
        .simulate_path_prompt_response(|_| Some(vec![PathBuf::from("/clips/notes.txt")]));
    studio.settle();
    assert!(studio.mirror().studio.transition.stinger().is_none());
    studio.click("stinger-choose");
    studio
        .cx
        .simulate_path_prompt_response(|_| Some(vec![PathBuf::from("/clips/sting.webm")]));
    studio.settle();
    let stinger = studio
        .mirror()
        .studio
        .transition
        .stinger()
        .expect("a stinger video");
    assert_eq!(stinger.path, "/clips/sting.webm");
    assert!(studio.bounds("stinger-file").is_some());
    assert!(studio.bounds("stinger-fades").is_none());

    // The transition point goes to the engine on Enter, keeping the video.
    studio.click("stinger-point");
    studio.keys("secondary-a");
    studio.cx.simulate_input("400");
    studio.keys("enter");
    let stinger = studio.mirror().studio.transition.stinger().unwrap();
    assert_eq!(
        (stinger.path.as_str(), stinger.point),
        ("/clips/sting.webm", 400)
    );
    assert_eq!(
        studio.bounds("stinger-choose").unwrap().size.height,
        px(44.)
    );
}

#[gpui::test]
fn the_main_studio_has_one_current_scene_even_after_studio_mode_was_left_on(
    cx: &mut TestAppContext,
) {
    let mut studio = open(cx, "mode-leftover");
    studio.navigate(crate::app::Route::Studio(super::Page::Mode));
    studio.click("studio-mode-on");
    let second = scene_named(&mut studio, "Second");
    studio.click(&format!("scene-{}", second.0));
    assert!(studio.mirror().studio.preview_scene.is_some());

    // Back on the main Studio there is no separate preview: studio mode is off again.
    studio.navigate(crate::app::Route::HOME);
    let mirror = studio.mirror();
    assert!(mirror.studio.preview_scene.is_none());
    assert_eq!(mirror.studio.program_scene, studio.program());

    // Studio mode turned on elsewhere (the Settings toggle, a collection saved in it) while the
    // main Studio shows opens the studio mode page.
    studio.engine(|engine| {
        engine.set_studio_mode(true);
        Ok(())
    });
    assert_eq!(studio.route(), crate::app::Route::Studio(super::Page::Mode));
}

#[gpui::test]
fn dual_output_turns_both_canvases_on_and_off_and_switches_views(cx: &mut TestAppContext) {
    let mut studio = open(cx, "vertical");
    // The vertical page alone turns nothing on and offers no views.
    studio.navigate(crate::app::Route::Studio(super::Page::Vertical));
    assert!(studio.mirror().canvases.vertical.is_none());
    assert!(studio.bounds("view-selector").is_none());
    studio.navigate(crate::app::Route::HOME);

    studio.click("dual-output-toggle");
    assert!(studio.mirror().canvases.vertical.is_some());
    let horizontal = studio.bounds("canvas-horizontal").unwrap();
    let vertical = studio.bounds("canvas-vertical").unwrap();
    assert!(
        (horizontal.size.height - vertical.size.height).abs() < px(2.),
        "one height for both"
    );

    for control in ["view-vertical", "view-horizontal", "view-both"] {
        assert_eq!(
            studio.bounds(control).unwrap().size,
            size(px(44.), px(44.)),
            "{control}"
        );
    }
    studio.click("view-vertical");
    assert!(studio.bounds("canvas-horizontal").is_none());
    studio.click("view-horizontal");
    assert!(studio.bounds("canvas-vertical").is_none());
    // Off and on again leaves the focus on the switch; Tab walks on to the first view.
    studio.click("dual-output-toggle");
    studio.click("dual-output-toggle");
    studio.keys("tab tab tab enter");
    // gpui presses a button when the key comes up.
    studio.cx.simulate_event(gpui::KeyUpEvent {
        keystroke: gpui::Keystroke::parse("enter").unwrap(),
    });
    studio.settle();
    assert!(studio.bounds("canvas-vertical").is_some(), "by keyboard");
    assert!(
        studio.bounds("canvas-horizontal").is_none(),
        "vertical only"
    );

    studio.click("dual-output-toggle");
    assert!(studio.mirror().canvases.vertical.is_none());
    assert!(studio.bounds("view-selector").is_none());
    assert!(studio.bounds("canvas-horizontal").is_some());
    assert!(studio.bounds("canvas-vertical").is_none());
}

#[gpui::test]
fn the_first_frame_of_studio_mode_is_its_own_and_fits(cx: &mut TestAppContext) {
    let mut studio = open(cx, "mode-first-frame");
    for toggle in ["studio-mode-toggle", "dual-output-toggle"] {
        let at = studio.bounds(toggle).unwrap().center();
        // One update draws one frame; nothing the engine sent has arrived yet.
        studio.cx.update(|window, cx| {
            for event in [
                gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                    position: at,
                    button: MouseButton::Left,
                    click_count: 1,
                    ..Default::default()
                }),
                gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                    position: at,
                    button: MouseButton::Left,
                    click_count: 1,
                    ..Default::default()
                }),
            ] {
                window.dispatch_event(event, cx);
            }
        });
        let canvas = studio.cx.debug_bounds("canvas-horizontal").unwrap();
        let (beside, other) = if toggle == "studio-mode-toggle" {
            assert!(studio.cx.debug_bounds("studio-mode-on").is_none());
            ("transition-panel", "program-preview")
        } else {
            ("canvas-vertical", "canvas-vertical")
        };
        let beside = studio.cx.debug_bounds(beside).unwrap();
        assert!(canvas.right() <= beside.left(), "{canvas:?} {beside:?}");
        let (bar, area) = ("view-bar", "canvas-area");
        let [bar, area] = [bar, area].map(|each| studio.cx.debug_bounds(each).unwrap());
        assert!(
            beside.top() >= bar.bottom() && beside.bottom() <= area.bottom(),
            "{beside:?} below {bar:?} in {area:?}"
        );
        let other_bounds = studio.cx.debug_bounds(other).unwrap();
        assert!(other_bounds.size.width > px(50.), "{other_bounds:?}");
        studio.settle();
        // Nothing moves after it.
        assert_eq!(studio.bounds("canvas-horizontal"), Some(canvas));
        assert_eq!(studio.bounds(other), Some(other_bounds));
    }
}

#[gpui::test]
fn dual_output_and_studio_mode_lead_to_each_other(cx: &mut TestAppContext) {
    let mut studio = open(cx, "dual-mode");
    studio.click("studio-mode-toggle");
    assert_eq!(studio.route(), crate::app::Route::Studio(super::Page::Mode));
    // Studio mode shows one canvas, so dual output leads to where both show.
    studio.click("dual-output-toggle");
    assert_eq!(
        studio.route(),
        crate::app::Route::Studio(super::Page::Vertical)
    );
    studio.click("dual-output-toggle");
    assert!(studio.mirror().canvases.vertical.is_none());
}

#[gpui::test]
fn the_docks_stack_in_one_column_in_a_narrow_window(cx: &mut TestAppContext) {
    let mut studio = open(cx, "narrow");
    let side = |studio: &mut Studio<'_>| {
        let scenes = studio.bounds("scenes-dock").unwrap();
        let sources = studio.bounds("sources-dock").unwrap();
        (scenes, sources)
    };
    let (scenes, sources) = side(&mut studio);
    assert_eq!(
        scenes.origin.y, sources.origin.y,
        "side by side at full width"
    );
    studio.cx.simulate_resize(size(px(740.), px(1000.)));
    studio.settle();
    let (scenes, sources) = side(&mut studio);
    assert_eq!(scenes.origin.x, sources.origin.x, "one column");
    assert!(
        sources.origin.y >= scenes.bottom(),
        "{scenes:?} {sources:?}"
    );
}

impl Studio<'_> {
    /// Shows the outputs as the engine would report them while streaming, without a backend.
    fn on_air(&mut self, replay_buffer: bool) {
        use streamgg_engine::OutputState;
        self.cx.update(|_, cx| {
            let outputs = EngineState::global(cx).outputs.clone();
            outputs.update(cx, |mirror, cx| {
                mirror.outputs.stream = OutputState::Active;
                if replay_buffer {
                    mirror.outputs.replay_buffer = OutputState::Active;
                }
                cx.notify();
            })
        });
        self.settle();
    }
}

#[gpui::test]
fn the_live_page_says_how_to_turn_the_clip_buffer_on(cx: &mut TestAppContext) {
    let mut studio = open(cx, "live-buffer");
    studio.on_air(false);
    studio.navigate(crate::app::Route::Studio(super::Page::Live));
    let turn_on = studio
        .bounds("clip-turn-on")
        .expect("the way to turn the replay buffer on");
    assert_eq!(turn_on.size.height, px(44.));
    studio.on_air(true);
    assert!(studio.bounds("clip-turn-on").is_none());
}

#[gpui::test]
fn the_narrow_live_page_scrolls_to_its_stacked_docks(cx: &mut TestAppContext) {
    let mut studio = open(cx, "live-narrow");
    studio.on_air(false);
    studio.navigate(crate::app::Route::Studio(super::Page::Live));
    studio.cx.simulate_resize(size(px(740.), px(600.)));
    studio.settle();
    let before = studio.bounds("mixer-dock").unwrap();
    // Over the clip row: the preview's surface takes no pointer events.
    let at = studio.bounds("clip").unwrap().center();
    studio.cx.simulate_mouse_move(at, None, Modifiers::none());
    studio.cx.simulate_event(gpui::ScrollEvent {
        position: at,
        delta: gpui::ScrollDelta::Pixels(point(px(0.), px(-400.))),
        modifiers: Modifiers::none(),
        touch_phase: gpui::TouchPhase::Moved,
        source: gpui::ScrollSource::default(),
    });
    studio.settle();
    let after = studio.bounds("mixer-dock").unwrap();
    assert!(
        after.origin.y < before.origin.y,
        "{before:?} then {after:?}"
    );
}

#[gpui::test]
fn the_program_preview_stays_inside_the_live_page(cx: &mut TestAppContext) {
    let mut studio = open(cx, "live-fit");
    studio.on_air(false);
    let sizes = [
        size(px(1600.), px(1000.)),
        size(px(1100.), px(640.)),
        size(px(900.), px(560.)),
        size(px(740.), px(600.)),
        size(px(1600.), px(1000.)),
    ];
    for (page, main, preview) in [
        (super::Page::Live, "live-main", "program-preview"),
        (super::Page::Main, "studio-main", "canvas-horizontal"),
        (super::Page::Mode, "program-pane", "program-preview"),
        (super::Page::Live, "live-main", "program-preview"),
    ] {
        if page == super::Page::Mode {
            studio.engine(|engine| {
                engine.set_studio_mode(true);
                Ok(())
            });
        }
        studio.navigate(crate::app::Route::Studio(page));
        for window in sizes {
            studio.cx.simulate_resize(window);
            for _ in 0..5 {
                studio.settle();
            }
            let main = studio.bounds(main).unwrap();
            let preview = studio.bounds(preview).unwrap();
            assert!(
                preview.size.width <= main.size.width
                    && preview.size.height <= main.size.height
                    && main.bottom() <= window.height,
                "{page:?} {window:?}: {preview:?} in {main:?}"
            );
        }
    }
}

#[gpui::test]
fn the_live_page_is_not_available_off_air(cx: &mut TestAppContext) {
    let mut studio = open(cx, "live");
    studio.navigate(crate::app::Route::Studio(super::Page::Live));
    assert!(studio.bounds("live-go-live").is_some());
    assert!(
        studio.bounds("program-preview").is_none(),
        "no invented program while off air"
    );
    studio.click("live-go-live");
    assert_eq!(
        studio.route(),
        crate::app::Route::GoLive(crate::screens::go_live::Page::Setup)
    );
}

#[gpui::test]
fn the_mixer_dock_mutes_through_the_engine_and_opens_the_mixer(cx: &mut TestAppContext) {
    let mut studio = open(cx, "mixer");
    let scene = studio.program();
    // A media source without a file has a mixer channel and opens no device.
    let source = studio.engine(move |engine| {
        engine.create_source(
            Some(scene),
            NewSource {
                kind: SourceKind::Media,
                name: "Clip".into(),
                settings: Settings::new(),
                tipgg_widget: None,
            },
        )
    });
    studio.click(&format!("mute-{}", source.0));
    let muted = studio
        .mirror()
        .sources
        .iter()
        .find(|s| s.id == source)
        .and_then(|s| s.audio)
        .map(|a| a.muted);
    assert_eq!(muted, Some(true));
    studio.click("open-mixer");
    assert_eq!(
        studio.cx.windows().len(),
        2,
        "the full mixer opens in a window of its own"
    );
}

#[gpui::test]
fn the_mixer_dock_volume_takes_a_typed_db_value(cx: &mut TestAppContext) {
    let mut studio = open(cx, "mixer-type");
    let scene = studio.program();
    let source = studio.engine(move |engine| {
        engine.create_source(
            Some(scene),
            NewSource {
                kind: SourceKind::Media,
                name: "Clip".into(),
                settings: Settings::new(),
                tipgg_widget: None,
            },
        )
    });
    let volume = |studio: &mut Studio<'_>| {
        let gain = studio
            .mirror()
            .sources
            .iter()
            .find(|s| s.id == source)
            .and_then(|s| s.audio)
            .map(|a| a.volume)
            .unwrap();
        crate::screens::mixer::gain::gain_to_db(gain)
    };
    studio.click(&format!("volume-{}", source.0));
    assert!(
        studio
            .bounds(&format!("volume-field-{}", source.0))
            .is_some()
    );
    studio.keys("secondary-a");
    studio.cx.simulate_input("-6");
    studio.keys("enter");
    assert!(
        (volume(&mut studio) + 6.).abs() < 0.05,
        "{}",
        volume(&mut studio)
    );
    assert!(
        studio
            .bounds(&format!("volume-field-{}", source.0))
            .is_none(),
        "Enter closes the field"
    );
    // Escape leaves the volume as it was.
    studio.click(&format!("volume-{}", source.0));
    studio.keys("secondary-a");
    studio.cx.simulate_input("-20");
    studio.keys("escape");
    assert!((volume(&mut studio) + 6.).abs() < 0.05);
}

#[gpui::test]
fn drags_a_scene_in_the_dock_to_another_place_and_the_engine_orders_it(cx: &mut TestAppContext) {
    let mut studio = open(cx, "drag-scene");
    studio.engine(|engine| engine.create_scene("Gameplay"));
    studio.engine(|engine| engine.create_scene("Intro"));
    let names = |studio: &mut Studio| {
        studio
            .mirror()
            .scenes
            .iter()
            .map(|scene| scene.name.clone())
            .collect::<Vec<_>>()
    };
    let ids: Vec<SceneId> = studio.mirror().scenes.iter().map(|s| s.id).collect();
    let row = |studio: &mut Studio, id: SceneId| {
        studio
            .bounds(&format!("scene-{}", id.0))
            .expect("the scene row")
            .center()
    };

    let (from, to) = (row(&mut studio, ids[0]), row(&mut studio, ids[2]));
    studio.drag(from, to, false);
    assert_eq!(names(&mut studio), ["Gameplay", "Intro", "Scene"]);
    // Escape during the drag drops nothing.
    let (from, to) = (row(&mut studio, ids[0]), row(&mut studio, ids[1]));
    studio.drag(from, to, true);
    assert_eq!(names(&mut studio), ["Gameplay", "Intro", "Scene"]);
}

#[gpui::test]
fn drags_a_source_in_the_dock_to_another_place_and_the_engine_orders_it(cx: &mut TestAppContext) {
    let mut studio = open(cx, "drag-source");
    for name in ["Backdrop", "Camera", "Alert"] {
        studio.add_box(name, 0., 0., 100., 100.);
    }
    let scene = studio.program();
    let order = |studio: &mut Studio| {
        studio
            .items(scene)
            .iter()
            .map(|item| item.id)
            .collect::<Vec<_>>()
    };
    // The front-most item comes first: Alert, Camera, Backdrop.
    let [alert, camera, backdrop] = order(&mut studio)[..] else {
        panic!("three items")
    };
    let row = |studio: &mut Studio, id: ItemId, lower: bool| {
        let bounds = studio
            .bounds(&format!("source-{}", id.0))
            .expect("the source row");
        // The lower half of a row drops after it, the upper half before it.
        bounds.center() + point(px(0.), if lower { px(8.) } else { px(-8.) })
    };

    let (from, to) = (
        row(&mut studio, alert, false),
        row(&mut studio, backdrop, true),
    );
    studio.drag(from, to, false);
    assert_eq!(order(&mut studio), [camera, backdrop, alert]);
    let (from, to) = (
        row(&mut studio, alert, false),
        row(&mut studio, camera, false),
    );
    studio.drag(from, to, false);
    assert_eq!(order(&mut studio), [alert, camera, backdrop]);
}

#[gpui::test]
fn a_focused_dock_fader_takes_a_db_from_an_arrow_and_six_from_a_page_key(cx: &mut TestAppContext) {
    use crate::screens::mixer::gain::{gain_to_db, step_db};

    let mut studio = open(cx, "dock-fader");
    let scene = studio.program();
    let source = studio.engine(move |engine| {
        engine.create_source(
            Some(scene),
            NewSource {
                kind: SourceKind::Media,
                name: "Clip".into(),
                settings: Settings::new(),
                tipgg_widget: None,
            },
        )
    });
    let volume = |studio: &mut Studio| {
        let id = source;
        studio
            .mirror()
            .sources
            .iter()
            .find(|s| s.id == id)
            .and_then(|s| s.audio)
            .map(|audio| gain_to_db(audio.volume))
            .expect("a channel")
    };
    // A click gives the fader the focus (and sets the volume where it landed).
    studio.click(&format!("fader-{}", source.0));
    let mut expected = volume(&mut studio);
    for (keys, delta) in [
        ("right", 1.),
        ("down", -1.),
        ("pageup", 6.),
        ("pagedown", -6.),
    ] {
        studio.keys(keys);
        expected = step_db(expected, delta);
        assert_eq!(volume(&mut studio), expected, "after {keys}");
    }
}

#[gpui::test]
fn deleting_the_only_scene_says_why_it_cannot(cx: &mut TestAppContext) {
    let mut studio = open(cx, "delete-last");
    let scene = studio.program();
    studio.click(&format!("scene-{}", scene.0));
    studio.keys("delete");
    assert!(studio.bounds("confirm-ok").is_none());
    assert!(
        studio.bounds("scenes-dock-error").is_some(),
        "the reason shows in the dock"
    );
    assert_eq!(studio.mirror().scenes.len(), 1);
}

#[gpui::test]
fn the_side_panel_tabs_stay_put_whether_or_not_a_tab_detaches(cx: &mut TestAppContext) {
    let mut studio = open(cx, "aside-slot");
    let ready = studio
        .bounds("tab-Ready")
        .expect("Get ready while a check fails");
    assert_eq!(ready.size.height, px(44.));
    let tips = studio.bounds("tab-Tips").unwrap();
    assert!(
        studio.bounds("detach-slot").is_some(),
        "an empty slot on Get ready"
    );
    studio.click("tab-Tips");
    assert!(studio.bounds("detach-panel").is_some());
    assert_eq!(
        studio.bounds("tab-Tips").unwrap(),
        tips,
        "the tabs did not shift"
    );
}

/// The setup cards follow the scenes, their button opens Add source on the right kind, and the
/// closed panel leaves a tab at the canvas that opens it again.
#[gpui::test]
fn the_setup_cards_follow_the_scenes_and_close_to_a_tab(cx: &mut TestAppContext) {
    let mut studio = open(cx, "setup");
    for card in ["upload", "microphone", "camera", "screen", "tipgg"] {
        assert!(studio.bounds(&format!("setup-{card}")).is_some(), "{card}");
        assert!(studio.bounds(&format!("setup-done-{card}")).is_none());
    }
    assert!(studio.bounds("setup-tab").is_none(), "the panel is open");

    studio.click("setup-do-camera");
    assert!(studio.bounds("add-source-dialog").is_some());
    studio.click("add-source-add");
    assert_eq!(studio.mirror().sources[0].kind, SourceKind::Camera);
    studio.keys("escape");
    assert!(studio.bounds("setup-done-camera").is_some());
    assert!(studio.bounds("setup-do-camera").is_none(), "nothing to add");

    studio.click("tab-Tips");
    studio.click("aside-fold");
    let tab = studio.bounds("setup-tab").expect("the tab");
    let strip = studio.bounds("aside-folded").unwrap();
    assert_eq!(tab.right(), strip.left(), "at the canvas' edge");
    let last = studio.bounds("studio-shortcuts").unwrap();
    assert!(last.right() <= tab.left(), "beside the view bar");
    studio.click("setup-tab");
    assert!(studio.bounds("setup-camera").is_some(), "on Get ready");
    studio.click("setup-close");
    assert!(studio.bounds("aside-folded").is_some());
}

#[gpui::test]
fn a_muted_microphone_and_a_slow_upload_are_not_done(cx: &mut TestAppContext) {
    use super::setup::Upload;

    let mut studio = open(cx, "setup-state");
    // Tall enough for every card.
    studio.cx.simulate_resize(size(px(1600.), px(1400.)));
    studio.add(SourceKind::AudioInput, "Mic", serde_json::json!({}));
    let mic = studio.mirror().sources[0].id;
    assert!(studio.bounds("setup-done-microphone").is_some());
    studio.engine(move |engine| engine.set_muted(mic, true));
    assert!(studio.bounds("setup-done-microphone").is_none());

    // The default bitrate, 6000 kbps, may take 70% of the upload.
    for (kbps, good) in [(Some(8_000), false), (None, false), (Some(48_830), true)] {
        studio.cx.update(|window, cx| {
            cx.set_global(Upload::Tested(kbps));
            window.refresh();
        });
        studio.settle();
        assert_eq!(
            studio.bounds("setup-done-upload").is_some(),
            good,
            "{kbps:?}"
        );
    }
}

#[gpui::test]
fn the_side_panel_detaches_tips_into_a_window(cx: &mut TestAppContext) {
    let mut studio = open(cx, "aside");
    assert!(studio.bounds("aside").is_some());
    studio.click("tab-Tips");
    studio.click("detach-panel");
    assert_eq!(
        studio.cx.windows().len(),
        2,
        "Tips opened in a window of its own"
    );
    assert!(
        studio.bounds("tab-Tips").is_none(),
        "its tab is left out meanwhile"
    );
}

#[gpui::test]
fn the_side_panel_lists_the_tips_of_a_signed_in_account(cx: &mut TestAppContext) {
    use crate::components::tipgg::TipggSession;
    use crate::services::tipgg_auth::{AccountStatus, TipggAccount};
    use crate::services::tipgg_realtime::{ConnectionState, Money, TipConfirmed};

    let mut studio = open(cx, "aside-tips");
    studio.click("tab-Tips");
    assert!(studio.bounds("aside-tips").is_none(), "no tips yet");
    let session = studio.cx.update(|_, cx| TipggSession::global(cx));
    session.update(studio.cx, |session, cx| {
        session.account = Some(TipggAccount {
            status: AccountStatus::SignedIn,
            handle: Some("raka".into()),
            display_name: None,
            page_url: None,
            page_published: false,
            pairing: None,
            sign_in_failure: None,
            offline: false,
        });
        session.connection = ConnectionState::Online;
        session.tips = vec![TipConfirmed {
            id: "t1".into(),
            occurred_at: "2026-12-11T10:05:00Z".into(),
            display_name: "<b>Ana</b>".into(),
            amount: Money {
                amount: 50_000,
                currency: "IDR".into(),
            },
            message: "GG".into(),
        }];
        cx.notify();
    });
    studio.settle();
    assert!(studio.bounds("aside-tips").is_some());
}

#[gpui::test]
fn opens_the_popup_another_screen_asked_for(cx: &mut TestAppContext) {
    let mut studio = open(cx, "request");
    assert!(studio.bounds("add-source-dialog").is_none());
    studio.navigate(crate::app::Route::Scenes(
        crate::screens::scenes::Page::Scenes,
    ));
    studio
        .cx
        .update(|_, cx| crate::screens::scenes::open_add_source(cx));
    studio.settle();
    assert_eq!(studio.route(), crate::app::Route::HOME);
    assert!(
        studio.bounds("add-source-dialog").is_some(),
        "the add-source popup is up"
    );
}

#[gpui::test]
fn delete_or_backspace_on_the_selected_box_asks_to_remove_it(cx: &mut TestAppContext) {
    let mut studio = open(cx, "canvas-delete");
    let item = studio.add_box("Camera", 0., 0., 960., 540.);
    let scene = studio.program();
    let canvas = studio.bounds("canvas-horizontal").unwrap();
    let at = canvas.origin + point(canvas.size.width / 4., canvas.size.height / 4.);
    for (key, confirm) in [("delete", false), ("backspace", true)] {
        // A press selects the box and focuses it, so its keys act on it.
        studio.cx.simulate_click(at, Modifiers::none());
        studio.settle();
        assert!(studio.bounds("selection-box").is_some());
        studio.keys(key);
        assert!(studio.bounds("confirm-ok").is_some(), "{key} asks first");
        if confirm {
            studio.click("confirm-ok");
        } else {
            studio.keys("escape");
        }
    }
    assert!(studio.items(scene).iter().all(|i| i.id != item), "removed");
    assert!(
        studio.bounds("selection-box").is_none(),
        "nothing selected is left on the canvas"
    );
}

#[gpui::test]
fn the_selection_box_matches_the_item_before_and_during_a_drag(cx: &mut TestAppContext) {
    let mut studio = open(cx, "drag-box");
    let item = studio.add_box("Box", 480., 270., 960., 540.);
    let canvas = studio.bounds("canvas-horizontal").unwrap();
    // The stage is the canvas inside its 1 px border.
    let scale = f64::from(canvas.size.width - px(2.)) / 1920.;
    let expected = |studio: &mut Studio| {
        let transform = studio.transform(item);
        let Sizing::Box { width, height, .. } = transform.sizing else {
            panic!("a box")
        };
        (
            canvas.origin.x + px(1. + (transform.x * scale) as f32),
            px((width * scale) as f32),
            px((height * scale) as f32),
        )
    };
    let near = |a: Pixels, b: Pixels| (a - b).abs() <= px(1.5);
    let check = |studio: &mut Studio, when: &str| {
        let shown = studio.bounds("selection-box").expect("a selection box");
        let (left, width, height) = expected(studio);
        assert!(
            near(shown.origin.x, left)
                && near(shown.size.width, width)
                && near(shown.size.height, height),
            "{when}: box {shown:?}, item left {left:?} {width:?}×{height:?}"
        );
    };
    let at = canvas.origin + point(canvas.size.width / 2., canvas.size.height / 2.);
    studio.cx.simulate_click(at, Modifiers::none());
    studio.settle();
    check(&mut studio, "before");
    studio
        .cx
        .simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
    // Ctrl places freely, so the snap does not hide a wrong size.
    studio.cx.simulate_mouse_move(
        at + point(px(37.), px(11.)),
        MouseButton::Left,
        Modifiers::control(),
    );
    studio.settle();
    check(&mut studio, "during");
    studio.cx.simulate_mouse_up(
        at + point(px(37.), px(11.)),
        MouseButton::Left,
        Modifiers::control(),
    );
    studio.settle();
    check(&mut studio, "after");
}

/// Opens the list of shapes and goes `by` entries down, or up, from the current one.
fn pick_form(studio: &mut Studio<'_>, by: i32) {
    studio.click("shape-form");
    for _ in 0..by.abs() {
        studio.keys(if by < 0 { "up" } else { "down" });
    }
    studio.keys("enter");
}

#[gpui::test]
fn the_shape_card_rounds_frames_and_circles_the_item(cx: &mut TestAppContext) {
    let mut studio = open(cx, "properties-shape");
    // Tall enough that the shape card is not under the popup's footer.
    studio.cx.simulate_resize(size(px(1600.), px(1600.)));
    studio.settle();
    let item = studio.add_box("Box", 10., 20., 100., 50.);
    let scene = studio.program();
    let shape = |studio: &mut Studio<'_>| {
        studio
            .items(scene)
            .into_iter()
            .find(|i| i.id == item)
            .unwrap()
            .shape
    };
    studio.double_click(&format!("source-{}", item.0));
    assert!(studio.bounds("shape-border-color").is_some());
    assert!(studio.bounds("field-CornerRadius").is_none(), "square");
    pick_form(&mut studio, 1);
    assert!(shape(&mut studio).corner_radius > 0.);

    studio.click("field-CornerRadius");
    studio.keys("secondary-a");
    studio.cx.simulate_input("24");
    studio.keys("enter");
    assert_eq!(shape(&mut studio).corner_radius, 24.);

    studio.click("field-BorderWidth");
    studio.keys("secondary-a");
    studio.cx.simulate_input("6");
    studio.keys("enter");
    assert_eq!(shape(&mut studio).border_width, 6.);

    // Each corner its own, from what they all had, and one of them back for all.
    studio.click("shape-corners");
    assert_eq!(shape(&mut studio).corners, Some([24.; 4]));
    assert!(studio.bounds("field-CornerRadius").is_none());
    studio.retype("field-Corner(2)", "60");
    studio.keys("enter");
    assert_eq!(shape(&mut studio).corners, Some([24., 24., 60., 24.]));
    studio.click("shape-corners");
    let same = shape(&mut studio);
    assert_eq!((same.corners, same.corner_radius), (None, 24.));

    // The slider and the number beside it say the same.
    let slider = studio.bounds("feather-slider").unwrap();
    let middle = slider.center();
    let start = point(slider.left() + px(8.), middle.y);
    let none = Modifiers::none();
    studio
        .cx
        .simulate_mouse_down(start, MouseButton::Left, none);
    // The first move starts the drag, the next ones move the thumb.
    for x in [start.x + px(8.), start.x + px(20.), middle.x] {
        let to = point(x, middle.y);
        studio.cx.simulate_mouse_move(to, MouseButton::Left, none);
        studio.settle();
    }
    let dragged = shape(&mut studio).feather;
    assert!(
        (40. ..=60.).contains(&dragged),
        "during the drag: {dragged}"
    );
    studio.cx.simulate_mouse_up(middle, MouseButton::Left, none);
    studio.retype("field-Feather", "30");
    assert_eq!(shape(&mut studio).feather, 30., "as typed");
    studio.keys("up");
    assert_eq!(shape(&mut studio).feather, 31.);
    for step in ["icons/plus.svg", "icons/minus.svg"] {
        let icon = gpui::AssetSource::load(&crate::assets::Assets, step);
        assert!(icon.unwrap().is_some(), "{step} is drawn beside it");
    }

    pick_form(&mut studio, 1);
    let circled = shape(&mut studio);
    assert!(circled.circle, "{circled:?}");
    assert_eq!(circled.border_width, 6., "the border stays");
    assert!(studio.bounds("shape-corners").is_none(), "it has none");
    pick_form(&mut studio, -2);
    let original = shape(&mut studio);
    assert_eq!((original.circle, original.corner_radius), (false, 0.));
}

#[gpui::test]
fn the_view_bar_over_the_canvas_switches_views_and_lists_the_shortcuts(cx: &mut TestAppContext) {
    let mut studio = open(cx, "view-bar");
    let bar = studio.bounds("view-bar").expect("the bar over the canvas");
    for control in [
        "studio-mode-toggle",
        "dual-output-toggle",
        "studio-screenshot",
        "studio-shortcuts",
    ] {
        let bounds = studio
            .bounds(control)
            .unwrap_or_else(|| panic!("{control}"));
        assert!(bar.contains(&bounds.center()), "{control} sits in the bar");
    }

    studio.click("studio-shortcuts");
    let list = studio.bounds("shortcuts").expect("the shortcuts dialog");
    let long = studio.bounds("shortcut-Arrow keys").unwrap();
    assert!(long.right() <= list.right(), "{long:?} in {list:?}");
    studio.click("shortcuts-close");
    assert!(studio.bounds("shortcuts").is_none());

    studio.on_air(false);
    studio.click("dual-output-toggle");
    assert!(
        studio.mirror().canvases.vertical.is_none(),
        "dual output does not change on air"
    );
}

#[gpui::test]
fn the_docks_take_the_height_their_edge_is_dragged_or_stepped_to(cx: &mut TestAppContext) {
    let mut studio = open(cx, "dock-edge");
    let tall = |studio: &mut Studio<'_>| studio.bounds("scenes-dock").unwrap().size.height;
    let before = tall(&mut studio);
    let edge = studio
        .bounds("dock-edge")
        .expect("the docks' edge")
        .center();
    studio.drag(edge, edge - gpui::point(px(0.), px(100.)), false);
    assert_eq!(tall(&mut studio), before + px(100.), "dragged up");

    let edge = studio.bounds("dock-edge").unwrap().center();
    studio.drag(edge, edge, false);
    studio.keys("down");
    assert_eq!(
        tall(&mut studio),
        before + px(100.) - super::layout::DOCK_STEP,
        "a key steps it"
    );

    studio.navigate(crate::app::Route::Clips(
        crate::screens::clips::Page::Library,
    ));
    studio.navigate(crate::app::Route::HOME);
    assert_eq!(
        tall(&mut studio),
        before + px(100.) - super::layout::DOCK_STEP,
        "kept on the way back"
    );
}

#[gpui::test]
fn the_side_panel_folds_to_a_strip_and_starts_folded_in_a_narrow_window(cx: &mut TestAppContext) {
    let mut studio = open(cx, "aside-fold");
    studio.cx.simulate_resize(size(px(700.), px(1000.)));
    studio.settle();
    assert!(
        studio.bounds("aside-folded").is_some(),
        "folded while narrow"
    );
    studio.cx.simulate_resize(size(px(1600.), px(1000.)));
    studio.settle();
    assert!(studio.bounds("aside-folded").is_none());

    studio.click("aside-fold");
    let strip = studio.bounds("aside-folded").expect("the strip");
    assert!(studio.bounds("tab-Tips").is_none());
    assert!(strip.size.width < px(60.), "{strip:?}");
    studio.click("aside-unfold");
    assert!(studio.bounds("aside-folded").is_none());
    assert!(studio.bounds("tab-Tips").is_some());
}

#[gpui::test]
fn the_live_page_has_no_placeholder_tab_and_takes_a_screenshot(cx: &mut TestAppContext) {
    let mut studio = open(cx, "live-tabs");
    studio.on_air(false);
    studio.navigate(crate::app::Route::Studio(super::Page::Live));
    assert!(studio.bounds("tab-Tips").is_some());
    assert!(studio.bounds("tab-Media").is_none(), "no empty Media tab");
    assert!(studio.bounds("live-screenshot").is_some());
}

#[gpui::test]
fn a_browser_source_menu_refreshes_its_page(cx: &mut TestAppContext) {
    let mut studio = open(cx, "browser-refresh");
    let scene = studio.program();
    let source = studio.engine(move |engine| {
        let mut settings = Settings::new();
        settings.insert("url".into(), "https://example.com/".into());
        engine.create_source(
            Some(scene),
            NewSource {
                kind: SourceKind::Browser,
                name: "Page".into(),
                settings,
                tipgg_widget: None,
            },
        )
    });
    studio.settle();
    let item = studio
        .items(scene)
        .into_iter()
        .find(|item| item.source == source)
        .unwrap();
    let row = studio.bounds(&format!("source-{}", item.id.0)).unwrap();
    let revision = studio.engine(|engine| Ok(engine.revision()));
    studio
        .cx
        .simulate_mouse_down(row.center(), MouseButton::Right, Modifiers::none());
    studio
        .cx
        .simulate_mouse_up(row.center(), MouseButton::Right, Modifiers::none());
    studio.settle();
    // Hide, Lock, Edit properties, then Refresh page.
    studio.keys("down down down down enter");
    assert!(
        studio.engine(|engine| Ok(engine.revision())) > revision,
        "the engine reloaded the page"
    );
    let after = studio
        .items(scene)
        .into_iter()
        .find(|item| item.source == source)
        .unwrap();
    assert!(
        !after.locked && after.horizontal.visible,
        "nothing else was picked"
    );
    assert!(studio.bounds("properties").is_none());
}
