//! The source menu's effects and cropping on the canvas, through the real engine.

use streamgg_engine::{Crop, SceneItem, SourcePlace};

use super::*;

/// Where a plain picture source's menu entries are, counted in arrow presses.
const FULL_SCREEN: usize = 4;
const CENTER: usize = 5;
const CROP: usize = 6;
const ROTATE: usize = 7;
const FLIP: usize = 8;
const LAYER: usize = 9;
const SHAPE: usize = 10;
const FILTERS: usize = 11;

impl Studio<'_> {
    fn item(&mut self, item: ItemId) -> SceneItem {
        let scene = self.program();
        let items = self.items(scene);
        items.into_iter().find(|known| known.id == item).unwrap()
    }

    fn right_click(&mut self, at: gpui::Point<Pixels>) {
        self.cx
            .simulate_mouse_down(at, MouseButton::Right, Modifiers::none());
        self.cx
            .simulate_mouse_up(at, MouseButton::Right, Modifiers::none());
        self.settle();
    }

    /// Picks the `entry`th enabled entry of the item's menu in the Sources list, and in its
    /// submenu the `within`th.
    fn pick(&mut self, item: ItemId, entry: usize, within: Option<usize>) {
        let row = self.bounds(&format!("source-{}", item.0)).unwrap().center();
        self.right_click(row);
        self.pick_open(entry, within);
    }

    fn pick_open(&mut self, entry: usize, within: Option<usize>) {
        self.keys(&vec!["down"; entry].join(" "));
        if let Some(within) = within {
            // The way into a submenu takes its first entry.
            self.keys("right");
            for _ in 1..within {
                self.keys("down");
            }
        }
        self.keys("enter");
    }

    fn place(&mut self, item: ItemId, canvas: CanvasKind) -> SourcePlace {
        let scene = self.program();
        self.engine(move |engine| Ok(engine.source_place(scene, item, canvas).unwrap()))
    }

    /// The window point of a source pixel of the item on the horizontal canvas.
    fn window_point(&mut self, place: &SourcePlace, at: (f64, f64)) -> gpui::Point<Pixels> {
        let canvas = self.bounds("canvas-horizontal").unwrap();
        let scale = f64::from(canvas.size.width - px(2.)) / 1920.;
        let (x, y) = place.on_canvas(at);
        canvas.origin + point(px((x * scale) as f32 + 1.), px((y * scale) as f32 + 1.))
    }

    fn set(&mut self, item: ItemId, change: impl FnOnce(&mut Transform)) -> Transform {
        let scene = self.program();
        let mut transform = self.transform(item);
        change(&mut transform);
        self.engine(move |engine| {
            engine.set_item_transform(scene, item, CanvasKind::Horizontal, transform)
        });
        transform
    }
}

fn sized_box(transform: Transform) -> (f64, f64, Fit) {
    let Sizing::Box { width, height, fit } = transform.sizing else {
        panic!("a box")
    };
    (width, height, fit)
}

#[gpui::test]
fn the_menu_places_turns_and_mirrors_an_item_one_undo_step_each(cx: &mut TestAppContext) {
    let mut studio = open(cx, "menu-transform");
    let item = studio.add_box("Box", 100., 50., 400., 300.);
    let start = studio.transform(item);
    // Each entry from the same start, undone and redone.
    let mut check = |entry, within, expected: &dyn Fn(Transform)| {
        studio.pick(item, entry, Some(within));
        let after = studio.transform(item);
        expected(after);
        studio.keys("cmd-z");
        assert_eq!(studio.transform(item), start, "{entry} {within} undone");
        studio.keys("cmd-shift-z");
        assert_eq!(studio.transform(item), after, "{entry} {within} redone");
        studio.keys("cmd-z");
    };
    for (within, fit) in [(1, Fit::Contain), (2, Fit::Cover), (3, Fit::Stretch)] {
        check(FULL_SCREEN, within, &|after| {
            assert_eq!((after.x, after.y), (0., 0.));
            assert_eq!(sized_box(after), (1920., 1080., fit));
        });
    }
    for (within, x, y) in [(1, 760., 390.), (2, 760., 50.), (3, 100., 390.)] {
        check(CENTER, within, &|after| {
            assert_eq!((after.x, after.y), (x, y));
        });
    }
    // The middle, 300 × 200, stays where it is.
    for (within, rotation, x, y) in [
        (1, 90., 450., 0.),
        (2, 270., 150., 400.),
        (3, 180., 500., 350.),
    ] {
        check(ROTATE, within, &|after| {
            assert_eq!((after.rotation, after.x, after.y), (rotation, x, y));
        });
    }
    check(FLIP, 1, &|after| {
        assert!(after.flip_horizontal && !after.flip_vertical);
    });
    check(FLIP, 2, &|after| {
        assert!(!after.flip_horizontal && after.flip_vertical);
    });

    // Upright there is nothing to reset; turned there is.
    studio.pick(item, ROTATE, Some(1));
    studio.pick(item, ROTATE, Some(4));
    assert_eq!(studio.transform(item), start);
}

#[gpui::test]
fn the_menu_orders_shapes_and_opens_the_filters(cx: &mut TestAppContext) {
    let mut studio = open(cx, "menu-layer");
    let bottom = studio.add_box("Bottom", 0., 0., 100., 100.);
    let middle = studio.add_box("Middle", 0., 0., 100., 100.);
    let top = studio.add_box("Top", 0., 0., 100., 100.);
    let scene = studio.program();
    let order = |studio: &mut Studio<'_>| -> Vec<ItemId> {
        studio.items(scene).iter().map(|item| item.id).collect()
    };
    let start = vec![top, middle, bottom];
    assert_eq!(order(&mut studio), start);
    for (within, expected) in [
        (1, [middle, top, bottom]),
        (2, [middle, top, bottom]),
        (3, [top, bottom, middle]),
        (4, [top, bottom, middle]),
    ] {
        studio.pick(middle, LAYER, Some(within));
        assert_eq!(order(&mut studio), expected);
        studio.keys("cmd-z");
        assert_eq!(order(&mut studio), start);
    }
    // In front already: only the two ways back are left.
    studio.pick(top, LAYER, Some(2));
    assert_eq!(order(&mut studio), [middle, bottom, top]);
    studio.keys("cmd-z");

    let square = studio.item(top).shape;
    studio.pick(top, SHAPE, Some(2));
    let rounded = studio.item(top).shape;
    assert!(rounded.corner_radius > 0. && !rounded.circle);
    studio.pick(top, SHAPE, Some(3));
    assert!(studio.item(top).shape.circle);
    studio.keys("cmd-z");
    assert_eq!(studio.item(top).shape, rounded);
    studio.pick(top, SHAPE, Some(1));
    assert_eq!(studio.item(top).shape, square);

    studio.pick(top, FILTERS, None);
    assert!(studio.bounds("properties").is_some(), "the filters open");
}

#[gpui::test]
fn a_locked_or_silent_picture_offers_only_what_applies(cx: &mut TestAppContext) {
    let mut studio = open(cx, "menu-locked");
    let item = studio.add_box("Box", 100., 50., 400., 300.);
    let scene = studio.program();
    let before = studio.transform(item);
    studio.engine(move |engine| engine.set_item_locked(scene, item, true));
    // Hide, Unlock, Edit properties, then the filters: all between is disabled.
    studio.pick(item, 4, None);
    assert!(studio.bounds("properties").is_some());
    assert_eq!(studio.transform(item), before);
    studio.keys("escape");

    // A microphone draws nothing: after Edit properties comes Rename.
    let source = studio.engine(move |engine| {
        let mic = NewSource {
            kind: SourceKind::AudioInput,
            name: "Mic".into(),
            settings: Settings::new(),
            tipgg_widget: None,
        };
        engine.create_source(Some(scene), mic)
    });
    let items = studio.items(scene);
    let mic = items.iter().find(|item| item.source == source).unwrap().id;
    studio.pick(mic, 4, None);
    studio.cx.simulate_input("Voice");
    studio.keys("enter");
    let sources = studio.mirror().sources;
    let mic = sources.iter().find(|known| known.id == source).unwrap();
    assert!(mic.name.contains("Voice"), "{}", mic.name);
}

#[gpui::test]
fn a_right_click_on_the_canvas_picks_the_item_under_it(cx: &mut TestAppContext) {
    let mut studio = open(cx, "menu-canvas");
    let item = studio.add_box("Left", 0., 0., 400., 300.);
    let other = studio.add_box("Right", 1000., 500., 400., 300.);
    let place = studio.place(item, CanvasKind::Horizontal);
    let at = studio.window_point(&place, (960., 540.));
    studio.right_click(at);
    assert!(studio.bounds("selection-box").is_some());
    studio.pick_open(FLIP, Some(1));
    assert!(studio.transform(item).flip_horizontal);
    assert!(!studio.transform(other).flip_horizontal);
    // From the keyboard on the selected box.
    let at = studio.bounds("selection-box").unwrap().center();
    studio.cx.simulate_click(at, Modifiers::none());
    studio.settle();
    studio.keys("shift-f10");
    studio.pick_open(FLIP, Some(1));
    assert!(!studio.transform(item).flip_horizontal);
}

#[gpui::test]
fn crop_mode_changes_the_item_only_when_applied_and_undoes_exactly(cx: &mut TestAppContext) {
    let mut studio = open(cx, "crop-mode");
    let item = studio.add_box("Box", 480., 270., 960., 540.);
    let source = {
        let item = studio.item(item);
        studio.engine(move |engine| Ok(engine.source_size(item.source).unwrap()))
    };
    let start = studio.item(item);
    let place = studio.place(item, CanvasKind::Horizontal);

    studio.pick(item, CROP, None);
    assert!(studio.bounds("crop-mode").is_some());
    assert!(studio.bounds("crop-help").is_some());
    assert!(studio.bounds("selection-box").is_none());
    // The keyboard is on the top edge.
    studio.keys("down shift-down");
    let from = studio.bounds("crop-E").unwrap().center();
    let to = studio.window_point(&place, (f64::from(source.0) * 0.75, 0.));
    studio.drag(from, point(to.x, from.y), false);
    // Who watches keeps the old picture: the engine has not heard of any of it.
    assert_eq!(studio.item(item), start);
    // Undo is not for the canvas while cropping, and Escape leaves everything as it was.
    studio.keys("cmd-z");
    assert!(studio.bounds("crop-mode").is_some());
    studio.keys("escape");
    assert!(studio.bounds("crop-mode").is_none());
    assert_eq!(studio.item(item), start);

    studio.pick(item, CROP, None);
    studio.keys("down shift-down");
    studio.drag(from, point(to.x, from.y), false);
    studio.keys("enter");
    assert!(studio.bounds("crop-mode").is_none());
    let cropped = studio.item(item);
    assert_eq!(
        (cropped.crop.top, cropped.crop.left, cropped.crop.bottom),
        (11, 0, 0)
    );
    let quarter = f64::from(source.0) / 4.;
    let pixel =
        f64::from(source.0) / f64::from(studio.bounds("canvas-horizontal").unwrap().size.width);
    assert!(
        (f64::from(cropped.crop.right) - quarter).abs() < 4. * pixel,
        "{:?}",
        cropped.crop
    );
    assert_eq!(
        studio.place(item, CanvasKind::Horizontal),
        place,
        "what is left stays in place"
    );
    studio.keys("cmd-z");
    assert_eq!(studio.item(item), start);
    studio.keys("cmd-shift-z");
    assert_eq!(studio.item(item), cropped);

    // A press inside the frame keeps it, one outside applies it.
    studio.pick(item, CROP, None);
    studio.keys("down");
    let inside = studio.window_point(&place, (quarter, f64::from(source.1) / 2.));
    studio.cx.simulate_click(inside, Modifiers::none());
    studio.settle();
    studio.keys("down");
    assert!(studio.bounds("crop-mode").is_some());
    let canvas = studio.bounds("canvas-horizontal").unwrap();
    let outside = canvas.origin + point(px(10.), px(10.));
    studio.cx.simulate_click(outside, Modifiers::none());
    studio.settle();
    assert!(studio.bounds("crop-mode").is_none());
    assert_eq!(studio.item(item).crop.top, 13);

    // Reset crop comes after Crop once there is one; it is one step too.
    let before = studio.item(item);
    studio.pick(item, CROP + 1, None);
    assert_eq!(studio.item(item).crop, Crop::default());
    studio.keys("cmd-z");
    assert_eq!(studio.item(item), before);

    // Locked under it, the item keeps its crop.
    studio.pick(item, CROP, None);
    studio.keys("down");
    let scene = studio.program();
    studio.engine(move |engine| engine.set_item_locked(scene, item, true));
    assert!(studio.bounds("crop-mode").is_none());
    assert_eq!(studio.item(item).crop, before.crop);
}

#[gpui::test]
fn another_screen_ends_crop_mode_and_keeps_the_crop(cx: &mut TestAppContext) {
    let mut studio = open(cx, "crop-left");
    let item = studio.add_box("Box", 480., 270., 960., 540.);
    studio.pick(item, CROP, None);
    studio.keys("shift-down");
    studio.navigate(crate::app::Route::Scenes(
        crate::screens::scenes::Page::Scenes,
    ));
    assert_eq!(studio.item(item).crop.top, 10);
    studio.navigate(crate::app::Route::HOME);
    assert!(studio.bounds("crop-mode").is_none());
}

#[gpui::test]
fn the_live_page_offers_no_crop(cx: &mut TestAppContext) {
    let mut studio = open(cx, "crop-live");
    studio.on_air(false);
    let item = studio.add_box("Box", 480., 270., 960., 540.);
    studio.navigate(crate::app::Route::Studio(super::super::Page::Live));
    // Rotate takes Crop's place.
    studio.pick(item, CROP, Some(1));
    assert_ne!(studio.transform(item).rotation, 0.);
}

#[gpui::test]
fn undo_takes_back_a_border_from_the_dialog_before_a_shape_from_the_menu(cx: &mut TestAppContext) {
    let mut studio = open(cx, "shape-undo");
    let item = studio.add_box("Box", 480., 270., 960., 540.);
    studio.pick(item, SHAPE, Some(3));
    assert!(studio.item(item).shape.circle);
    studio.open_dialog(item);
    studio.retype("field-BorderWidth", "5");
    studio.click("apply-properties");
    let shape = studio.item(item).shape;
    assert!(shape.circle && shape.border_width == 5., "{shape:?}");
    studio.click(&format!("source-{}", item.0));
    studio.keys("cmd-z");
    let shape = studio.item(item).shape;
    assert!(shape.circle && shape.border_width == 0., "{shape:?}");
    studio.keys("cmd-z");
    assert!(!studio.item(item).shape.circle);
}

#[gpui::test]
fn crop_handles_fit_a_turned_mirrored_and_a_scaled_item(cx: &mut TestAppContext) {
    let mut studio = open(cx, "crop-turned");
    let item = studio.add_box("Box", 1200., 100., 960., 540.);
    let source = {
        let item = studio.item(item);
        studio.engine(move |engine| Ok(engine.source_size(item.source).unwrap()))
    };
    let (width, height) = (f64::from(source.0), f64::from(source.1));
    for (rotation, sizing) in [
        (90., None),
        (30., None),
        (0., Some(Sizing::Scale { x: -0.4, y: 0.4 })),
    ] {
        studio.set(item, |transform| {
            transform.x = if sizing.is_some() { 900. } else { 1200. };
            transform.rotation = rotation;
            transform.flip_horizontal = sizing.is_none();
            transform.sizing = sizing.unwrap_or(transform.sizing);
        });
        let start = studio.item(item);
        let place = studio.place(item, CanvasKind::Horizontal);
        studio.pick(item, CROP, None);
        // The source's left edge, wherever it is on the canvas, to a third of the source.
        let from = studio.bounds("crop-W").unwrap().center();
        let expected = studio.window_point(&place, (0., height / 2.));
        assert!(
            (from.x - expected.x).abs() < px(2.) && (from.y - expected.y).abs() < px(2.),
            "{rotation}: {from:?} is not {expected:?}"
        );
        let to = studio.window_point(&place, (width / 3., height / 2.));
        studio.drag(from, to, false);
        studio.keys("enter");
        let crop = studio.item(item).crop;
        assert_eq!((crop.top, crop.right, crop.bottom), (0, 0, 0), "{rotation}");
        assert!(
            (f64::from(crop.left) - width / 3.).abs() < 12.,
            "{rotation}: {crop:?}"
        );
        let after = studio.place(item, CanvasKind::Horizontal);
        let (a, b) = (
            place.on_canvas((width, height)),
            after.on_canvas((width, height)),
        );
        assert!(
            (a.0 - b.0).hypot(a.1 - b.1) < 0.01,
            "{rotation}: {a:?} {b:?}"
        );
        studio.keys("cmd-z");
        assert_eq!(studio.item(item), start);
    }
}

#[gpui::test]
fn alt_and_a_selection_handle_crop_without_the_mode(cx: &mut TestAppContext) {
    let mut studio = open(cx, "crop-alt");
    let item = studio.add_box("Box", 480., 270., 960., 540.);
    studio.set(item, |transform| transform.flip_horizontal = true);
    studio.click(&format!("source-{}", item.0));
    let start = studio.item(item);
    let drag = |studio: &mut Studio<'_>, escape: bool| {
        let from = studio.bounds("handle-E").unwrap().center();
        let to = from - point(px(60.), px(0.));
        let alt = Modifiers::alt();
        studio.cx.simulate_mouse_down(from, MouseButton::Left, alt);
        studio.cx.simulate_mouse_move(to, MouseButton::Left, alt);
        studio.settle();
        // The picture follows the pointer.
        assert!(studio.item(item).crop.left > 0);
        if escape {
            studio.keys("escape");
        }
        studio.cx.simulate_mouse_up(to, MouseButton::Left, alt);
        studio.settle();
    };
    drag(&mut studio, true);
    assert_eq!(studio.item(item), start, "Escape puts it back");
    drag(&mut studio, false);
    // Mirrored, the right side of the canvas is the source's left.
    let cropped = studio.item(item);
    assert_eq!((cropped.crop.right, cropped.crop.top), (0, 0));
    let (width, height, _) = sized_box(cropped.horizontal.transform);
    assert!(width < 960. && height == 540. && cropped.horizontal.transform.x == 480.);
    studio.keys("cmd-z");
    assert_eq!(studio.item(item), start);
    studio.keys("cmd-shift-z");
    assert_eq!(studio.item(item), cropped);
}

#[gpui::test]
fn a_quarter_turned_box_resizes_from_the_side_it_shows(cx: &mut TestAppContext) {
    let mut studio = open(cx, "turned-resize");
    let item = studio.add_box("Box", 900., 200., 400., 300.);
    studio.set(item, |transform| transform.rotation = 90.);
    studio.click(&format!("source-{}", item.0));
    // On its side it covers x 600 to 900 and y 200 to 600.
    let shown = studio.bounds("selection-box").unwrap();
    assert!(shown.size.height > shown.size.width);
    let from = studio.bounds("handle-S").unwrap().center();
    studio.drag(from, from + point(px(0.), px(40.)), false);
    let after = studio.transform(item);
    let (width, height, _) = sized_box(after);
    assert!(width > 440. && height == 300., "{width} × {height}");
    assert_eq!((after.x, after.y), (900., 200.));
    // A tilted one says why it has no handles.
    studio.set(item, |transform| transform.rotation = 20.);
    assert!(studio.bounds("handle-S").is_none());
    assert!(studio.bounds("selection-tag").is_some());
}

#[gpui::test]
fn cropping_on_the_vertical_canvas_crops_both_and_a_picture_not_seen_yet_says_so(
    cx: &mut TestAppContext,
) {
    let mut studio = open(cx, "crop-vertical");
    let item = studio.add_box("Box", 480., 270., 960., 540.);
    studio.engine(|engine| {
        engine.set_vertical_canvas(true);
        Ok(())
    });
    let start = studio.item(item);
    let places =
        [CanvasKind::Horizontal, CanvasKind::Vertical].map(|canvas| studio.place(item, canvas));
    // Both canvases show: the list's menu acts on the vertical one.
    studio.pick(item, CROP, None);
    let mode = studio.bounds("crop-mode").unwrap();
    assert!(mode.size.height > mode.size.width, "{mode:?}");
    studio.keys("shift-down enter");
    let cropped = studio.item(item);
    assert_eq!(cropped.crop.top, 10);
    for (canvas, place) in [CanvasKind::Horizontal, CanvasKind::Vertical]
        .into_iter()
        .zip(places)
    {
        let after = studio.place(item, canvas);
        let (a, b) = (place.on_canvas((50., 60.)), after.on_canvas((50., 60.)));
        assert!((a.0 - b.0).hypot(a.1 - b.1) < 0.01);
    }
    studio.keys("cmd-z");
    assert_eq!(studio.item(item), start);
    // Undone also once the vertical canvas is off.
    studio.keys("cmd-shift-z");
    studio.engine(|engine| {
        engine.set_vertical_canvas(false);
        Ok(())
    });
    studio.click(&format!("source-{}", item.0));
    studio.keys("cmd-z");
    assert_eq!(studio.item(item).crop, Crop::default());
    assert_eq!(studio.transform(item), start.horizontal.transform);

    // Without a media backend no image was drawn, so its size is not known.
    let scene = studio.program();
    let source = studio.engine(move |engine| {
        let image = NewSource {
            kind: SourceKind::Image,
            name: "Image".into(),
            settings: Settings::new(),
            tipgg_widget: None,
        };
        engine.create_source(Some(scene), image)
    });
    let items = studio.items(scene);
    let image = items.iter().find(|item| item.source == source).unwrap().id;
    // Crop is passed over: its place in the menu has Rotate.
    studio.pick(image, CROP, Some(1));
    assert!(studio.bounds("crop-mode").is_none());
    assert_eq!(studio.transform(image).rotation, 90.);
}

#[gpui::test]
fn both_canvases_stay_above_the_docks_and_crop_comes_into_view(cx: &mut TestAppContext) {
    let mut studio = open(cx, "dual-fit");
    let item = studio.add_box("Box", 480., 270., 960., 540.);
    studio.engine(|engine| {
        engine.set_vertical_canvas(true);
        Ok(())
    });
    for window in [size(px(1280.), px(800.)), size(px(720.), px(480.))] {
        studio.cx.simulate_resize(window);
        for _ in 0..5 {
            studio.settle();
        }
        let area = studio.bounds("canvas-area").unwrap();
        for canvas in ["canvas-horizontal", "canvas-vertical"] {
            let bounds = studio.bounds(canvas).unwrap();
            assert!(
                bounds.size.height > px(100.) && bounds.bottom() <= area.bottom(),
                "{window:?} {canvas}: {bounds:?} in {area:?}"
            );
        }
    }
    // The Sources list is under the canvas in the narrow window: scrolled to, then left by Crop.
    let ui = studio.cx.read(|cx| cx.global::<Ui>().0.clone());
    let column = studio.cx.read(|cx| ui.read(cx).column.clone());
    column.set_offset(point(px(0.), px(-300.)));
    studio.cx.update(|_, cx| {
        let scene = EngineState::global(cx).scenes.read(cx).studio.program_scene;
        super::super::crop::start(&ui, scene, item, CanvasKind::Vertical, cx);
    });
    studio.settle();
    assert_eq!(column.offset().y, px(0.));
    assert!(studio.bounds("crop-mode").is_some());
}
