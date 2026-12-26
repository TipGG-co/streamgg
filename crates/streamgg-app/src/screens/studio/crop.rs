//! Cropping an item on the canvas: crop mode, and dragging a selection handle with Option or Alt.
//!
//! In crop mode the engine shows all of the item's source on this preview alone
//! (`Engine::show_uncropped`), and the frame, the dim over what is cut and the crop itself are
//! only drawn here. The item keeps its old crop, so whoever watches the programme, until the mode
//! ends and the engine gets the new one as one undoable edit.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, Context, CursorStyle, Entity, InteractiveElement, IntoElement, KeyDownEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, ParentElement, PathBuilder, Pixels, Point,
    SharedString, StatefulInteractiveElement, Styled, Window, canvas, div, point, px,
};
use streamgg_engine::{CanvasKind, Crop, Engine, ItemId, SceneId, SourcePlace};

use super::canvas::{BIG_STEP, EditableCanvas, STEP};
use super::dock::plain;
use super::history::{Edit, Look};
use super::resize::Handle;
use super::source_tools::{act, edit};
use super::ui::{StudioUi, VerticalView, selected, working_scene};
use super::{Page, dual_output, engine};
use crate::components::MonoTag;
use crate::i18n::{t, t_args};
use crate::state::EngineState;
use crate::theme::Palette;

/// The item in crop mode. `crop` is the frame on the canvas, `before` what the engine has.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cropping {
    scene: SceneId,
    item: ItemId,
    canvas: CanvasKind,
    /// The source's size the crop is counted in.
    size: (u32, u32),
    before: Crop,
    pub crop: Crop,
}

/// What the engine says about an item to crop: its source's size, its crop, and where its source
/// lies on `canvas`. `None` while the size is not known, and for a locked item.
fn cropable(
    engine: &Engine,
    scene: SceneId,
    item: ItemId,
    canvas: CanvasKind,
) -> Option<((u32, u32), Crop, SourcePlace)> {
    let place = engine.source_place(scene, item, canvas)?;
    let scene = engine.scenes().iter().find(|known| known.id == scene)?;
    let item = scene.items.iter().find(|known| known.id == item)?;
    let size = engine.source_size(item.source)?;
    (!item.locked).then_some((size, item.crop, place))
}

/// Starts crop mode for `item` on `canvas`, or says why it cannot.
pub fn start(
    ui: &Entity<StudioUi>,
    scene: SceneId,
    item: ItemId,
    canvas: CanvasKind,
    cx: &mut App,
) {
    finish(ui, true, cx);
    let found = engine(cx, |engine| Ok(cropable(engine, scene, item, canvas)));
    let Some((size, crop, _)) = found.ok().flatten() else {
        return refuse(ui, cx);
    };
    let _ = engine(cx, |engine| {
        engine.show_uncropped(Some((scene, item, canvas)));
        Ok(())
    });
    ui.update(cx, |ui, cx| {
        ui.select(Some((scene, item)));
        ui.error = None;
        // Asked for from the Sources list of a narrow window, the canvas can be out of view.
        ui.column.set_offset(point(px(0.), px(0.)));
        ui.cropping = Some(Cropping {
            scene,
            item,
            canvas,
            size,
            before: crop,
            crop,
        });
        cx.notify();
    });
}

fn refuse(ui: &Entity<StudioUi>, cx: &mut App) {
    let reason = t(cx, "studio.crop.unknown");
    ui.update(cx, |ui, cx| {
        ui.error = Some(reason);
        cx.notify();
    });
}

/// Ends crop mode, if it is on. `apply` gives the item its new crop as one undo step, unless the
/// item changed under it; otherwise nothing was changed and nothing is.
pub fn finish(ui: &Entity<StudioUi>, apply: bool, cx: &mut App) {
    let Some(it) = ui.read(cx).cropping else {
        return;
    };
    ui.update(cx, |ui, cx| {
        ui.cropping = None;
        cx.notify();
    });
    if apply && it.crop != it.before && place(&it, cx).is_some() {
        edit(ui, it.scene, it.item, cx, |engine| {
            engine.set_item_crop(it.scene, it.item, it.crop)
        });
    }
    let _ = engine(cx, |engine| {
        engine.show_uncropped(None);
        Ok(())
    });
}

/// Where the source of the item in crop mode lies; `None` once the item is not the one crop mode
/// started with: removed, locked, cropped by something else, or its source has another size.
fn place(it: &Cropping, cx: &App) -> Option<SourcePlace> {
    let found = engine(cx, |engine| {
        Ok(cropable(engine, it.scene, it.item, it.canvas))
    });
    let (size, crop, place) = found.ok()??;
    ((size, crop) == (it.size, it.before)).then_some(place)
}

/// Ends crop mode when its item is not selected any more, changed under it, or its canvas is not
/// on `page`.
pub fn check(ui: &Entity<StudioUi>, page: Page, cx: &mut App) {
    let state = ui.read(cx);
    let Some(it) = state.cropping else {
        return;
    };
    let both = matches!(page, Page::Main | Page::Vertical) && dual_output(cx);
    let shown = match it.canvas {
        CanvasKind::Horizontal => {
            page != Page::Live && !(both && state.vertical_view == VerticalView::Vertical)
        }
        CanvasKind::Vertical => both && state.vertical_view != VerticalView::Horizontal,
    };
    let scene = working_scene(EngineState::global(cx).scenes.read(cx)).map(|scene| scene.id);
    let current = state.selection == Some((it.scene, it.item)) && scene == Some(it.scene);
    if !(shown && current && place(&it, cx).is_some()) {
        finish(ui, true, cx);
    }
}

/// The part of a source of `size` that `crop` keeps: its left, top, right and bottom edges.
fn edges(crop: Crop, (width, height): (u32, u32)) -> [f64; 4] {
    [
        f64::from(crop.left),
        f64::from(crop.top),
        f64::from(width) - f64::from(crop.right),
        f64::from(height) - f64::from(crop.bottom),
    ]
}

/// Where `handle` sits on the kept part, in source pixels. The handles are named by the source's
/// own sides, whatever its item does to them.
fn spot(handle: Handle, crop: Crop, size: (u32, u32)) -> (f64, f64) {
    let [left, top, right, bottom] = edges(crop, size);
    let along = |near: bool, far: bool, from: f64, to: f64| match (near, far) {
        (true, _) => from,
        (_, true) => to,
        _ => (from + to) / 2.,
    };
    (
        along(handle.west(), handle.east(), left, right),
        along(handle.north(), handle.south(), top, bottom),
    )
}

/// `crop` with the edges of `handle` at the source pixel `(x, y)`: whole pixels, inside the
/// source, and at least one pixel from the opposite edge.
fn moved(crop: Crop, handle: Handle, (x, y): (f64, f64), (width, height): (u32, u32)) -> Crop {
    let cut = |pixels: f64, side: u32, opposite: u32| {
        let most = side.saturating_sub(opposite).saturating_sub(1);
        pixels.round().clamp(0., f64::from(most)) as u32
    };
    let mut moved = crop;
    if handle.west() {
        moved.left = cut(x, width, crop.right);
    }
    if handle.east() {
        moved.right = cut(f64::from(width) - x, width, crop.left);
    }
    if handle.north() {
        moved.top = cut(y, height, crop.bottom);
    }
    if handle.south() {
        moved.bottom = cut(f64::from(height) - y, height, crop.top);
    }
    moved
}

/// The handle that lies in the direction of `handle` when its right is `across` and its down is
/// `down`; the nearest of the eight.
fn towards(handle: Handle, across: (f64, f64), down: (f64, f64)) -> Handle {
    use Handle::*;
    let sign = |far: bool, near: bool| f64::from(i8::from(far) - i8::from(near));
    let (h, v) = (
        sign(handle.east(), handle.west()) / across.0.hypot(across.1),
        sign(handle.south(), handle.north()) / down.0.hypot(down.1),
    );
    let (x, y) = (h * across.0 + v * down.0, h * across.1 + v * down.1);
    let eighths = (y.atan2(x).to_degrees() / 45.).round().rem_euclid(8.);
    [E, Se, S, Sw, W, Nw, N, Ne][eighths as usize % 8]
}

/// The side of the canvas a handle of the source faces.
fn facing(handle: Handle, place: &SourcePlace) -> Handle {
    towards(handle, place.across, place.down)
}

/// The handle of the source on the side of the canvas `handle` is on.
fn source_side(handle: Handle, place: &SourcePlace) -> Handle {
    // The inverse of a turn (and a mirroring) is its transpose, once the axes are of one length.
    let unit = |(x, y): (f64, f64)| (x / x.hypot(y), y / x.hypot(y));
    let (across, down) = (unit(place.across), unit(place.down));
    towards(handle, (across.0, down.0), (across.1, down.1))
}

/// A drag of an edge or a corner of the kept part.
pub struct CropDrag {
    handle: Handle,
    /// From the pointer to the edges it drags, in source pixels.
    grab: (f64, f64),
    place: SourcePlace,
    size: (u32, u32),
    /// Without crop mode: the item, how it was, and the crop it has now.
    direct: Option<(SceneId, ItemId, Look, Crop)>,
}

/// How near, in window pixels, a press is to an edge to take hold of it where it is. From
/// farther away (the bars of a box, an edge beyond the canvas) the edge comes to the pointer.
const HOLD: f64 = 12.;

/// Half of a crop handle's side, and of the larger square around it that takes the press.
const HALF: f32 = 5.;
const REACH: f32 = 12.;

impl EditableCanvas {
    /// Crops the selected item from the selection handle `handle`, without crop mode.
    pub(super) fn begin_crop(
        &mut self,
        at: Point<Pixels>,
        handle: Handle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mirror = EngineState::global(cx).scenes.read(cx);
        let Some((scene, item, _)) = selected(mirror, self.ui.read(cx)) else {
            return;
        };
        let (scene, item, canvas) = (scene.id, item.id, self.kind);
        let found = engine(cx, |engine| {
            let look = Look::of(engine, scene, item)?;
            Ok(cropable(engine, scene, item, canvas).map(|found| (look, found)))
        });
        let Some((look, (size, crop, place))) = found.ok().flatten() else {
            return refuse(&self.ui, cx);
        };
        window.focus(&self.focus, cx);
        let handle = source_side(handle, &place);
        self.hold(at, handle, place, size, crop, cx);
        if let Some(drag) = &mut self.crop_drag {
            drag.direct = Some((scene, item, look, crop));
        }
    }

    /// Takes hold of `handle` of what `crop` keeps.
    fn hold(
        &mut self,
        at: Point<Pixels>,
        handle: Handle,
        place: SourcePlace,
        size: (u32, u32),
        crop: Crop,
        cx: &mut Context<Self>,
    ) {
        let Some(pointer) = self.canvas_point(at, cx) else {
            return;
        };
        let pointer = place.in_source(pointer);
        let spot = spot(handle, crop, size);
        let shown = f64::from(self.stage.get().size.width);
        let hold = HOLD * f64::from(self.canvas_size(cx).width) / shown;
        let grab = |edge: f64, pointer: f64, axis: (f64, f64)| {
            let away = edge - pointer;
            if away.abs() * axis.0.hypot(axis.1) <= hold {
                away
            } else {
                0.
            }
        };
        self.crop_drag = Some(CropDrag {
            handle,
            grab: (
                grab(spot.0, pointer.0, place.across),
                grab(spot.1, pointer.1, place.down),
            ),
            place,
            size,
            direct: None,
        });
        cx.notify();
    }

    pub(super) fn crop_to(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        // As in `drag_to`: the release happened where this canvas did not hear it.
        if event.pressed_button != Some(MouseButton::Left) {
            self.release_crop(cx);
            return;
        }
        let Some(pointer) = self.canvas_point(event.position, cx) else {
            return;
        };
        let Some(drag) = &mut self.crop_drag else {
            return;
        };
        let pointer = drag.place.in_source(pointer);
        let to = (pointer.0 + drag.grab.0, pointer.1 + drag.grab.1);
        let (handle, size) = (drag.handle, drag.size);
        if let Some((scene, item, _, crop)) = &mut drag.direct {
            // The picture follows the pointer, as when resizing; errors show on release.
            let next = moved(*crop, handle, to, size);
            if next != *crop {
                *crop = next;
                let (scene, item) = (*scene, *item);
                let _ = engine(cx, |engine| engine.set_item_crop(scene, item, next));
            }
        } else {
            self.recrop(|crop, size| moved(crop, handle, to, size), cx);
        }
        cx.notify();
    }

    /// Changes the frame of crop mode.
    fn recrop(&mut self, to: impl FnOnce(Crop, (u32, u32)) -> Crop, cx: &mut Context<Self>) {
        self.ui.update(cx, |ui, cx| {
            if let Some(it) = &mut ui.cropping {
                it.crop = to(it.crop, it.size);
                cx.notify();
            }
        });
    }

    /// Ends a drag of an edge; one without crop mode is an edit of its own.
    pub(super) fn release_crop(&mut self, cx: &mut Context<Self>) {
        cx.notify();
        let drag = self.crop_drag.take();
        let Some((scene, item, before, crop)) = drag.and_then(|drag| drag.direct) else {
            return;
        };
        let done = act(&self.ui, cx, |engine| {
            engine.set_item_crop(scene, item, crop)?;
            if before.crops(crop) {
                // Back where it started: the box is too, with the bars a crop takes off it.
                before.apply(engine, scene, item)?;
            }
            Look::of(engine, scene, item)
        });
        if let Some(edit) = done.and_then(|after| Edit::between(scene, item, before, after)) {
            self.ui.update(cx, |ui, _| ui.history.push(edit));
        }
    }

    /// Escape during a drag without crop mode puts the item back. Whether there was one.
    pub(super) fn drop_crop(&mut self, cx: &mut Context<Self>) -> bool {
        let drag = self.crop_drag.take();
        let Some((scene, item, before, _)) = drag.and_then(|drag| drag.direct) else {
            return false;
        };
        act(&self.ui, cx, |engine| before.apply(engine, scene, item));
        cx.notify();
        true
    }

    /// An arrow key on `handle`: its edges move that way on the canvas, one source pixel or ten.
    fn nudge_crop(
        &mut self,
        handle: Handle,
        place: &SourcePlace,
        event: &KeyDownEvent,
        cx: &mut Context<Self>,
    ) {
        let modifiers = event.keystroke.modifiers;
        let arrow = match event.keystroke.key.as_str() {
            "left" => Handle::W,
            "right" => Handle::E,
            "up" => Handle::N,
            "down" => Handle::S,
            _ => return,
        };
        if modifiers.control || modifiers.platform || modifiers.alt {
            return;
        }
        cx.stop_propagation();
        let step = if modifiers.shift { BIG_STEP } else { STEP };
        // A tilted item may turn an arrow into a corner: its first axis counts.
        let (dx, dy) = match source_side(arrow, place) {
            Handle::W | Handle::Nw | Handle::Sw => (-step, 0.),
            Handle::E | Handle::Ne | Handle::Se => (step, 0.),
            Handle::N => (0., -step),
            Handle::S => (0., step),
        };
        self.recrop(
            |crop, size| {
                let (x, y) = spot(handle, crop, size);
                moved(crop, handle, (x + dx, y + dy), size)
            },
            cx,
        );
    }

    /// Crop mode over the canvas, `stage` big: the dim over what is cut, the dashed frame around
    /// what is kept, and its handles.
    pub(super) fn crop_overlay(
        &mut self,
        stage: gpui::Size<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let cropping = self.ui.read(cx).cropping;
        let it = cropping.filter(|it| it.canvas == self.kind)?;
        let place = place(&it, cx)?;
        if !std::mem::replace(&mut self.crop_open, true) {
            // The keyboard starts on the first edge.
            window.focus(&self.crop_focus[0], cx);
        }
        let p = *Palette::global(cx);
        let size = self.canvas_size(cx);
        let scale = (
            f64::from(stage.width) / f64::from(size.width.max(1)),
            f64::from(stage.height) / f64::from(size.height.max(1)),
        );
        let on_stage = move |at: (f64, f64)| {
            let (x, y) = place.on_canvas(at);
            point(px((x * scale.0) as f32), px((y * scale.1) as f32))
        };
        let corners = |[left, top, right, bottom]: [f64; 4]| {
            [(left, top), (right, top), (right, bottom), (left, bottom)].map(on_stage)
        };
        let kept = corners(edges(it.crop, it.size));
        let whole = corners(edges(Crop::default(), it.size));
        let (dim, line, ground) = (p.ground.opacity(0.7), p.accent, p.ground);
        // A fast drag leaves the handle behind for a frame: the pointer keeps its look.
        let dragged = self.crop_drag.as_ref();
        let dragged = dragged.map(|drag| cursor(facing(drag.handle, &place)));
        let frame = canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                if let Some(dragged) = dragged {
                    window.set_window_cursor_style(dragged);
                }
                let trace = |mut path: PathBuilder, shapes: &[[Point<Pixels>; 4]]| {
                    for shape in shapes {
                        path.move_to(bounds.origin + shape[0]);
                        for corner in &shape[1..] {
                            path.line_to(bounds.origin + *corner);
                        }
                        path.close();
                    }
                    path.build().ok()
                };
                // The kept part is a hole in the dim: a fill is even-odd.
                let dimmed = trace(PathBuilder::fill(), &[whole, kept]);
                // A dark line under the dashes, so they show on any picture.
                let under = trace(PathBuilder::stroke(px(1.)), &[kept]);
                let dashes = PathBuilder::stroke(px(1.)).dash_array(&[px(6.), px(4.)]);
                let dashes = trace(dashes, &[kept]);
                for (path, color) in [(dimmed, dim), (under, ground), (dashes, line)] {
                    if let Some(path) = path {
                        window.paint_path(path, color);
                    }
                }
            },
        )
        .absolute()
        .size_full();

        // The edges first, so that Tab reaches those before the corners.
        let order = Handle::ALL[4..].iter().chain(&Handle::ALL[..4]);
        let handles = order.zip(&self.crop_focus).map(|(&handle, focus)| {
            let at = on_stage(spot(handle, it.crop, it.size));
            // An edge beyond the canvas is taken from the canvas' own edge.
            let within = |at: Pixels, length: Pixels| {
                at.max(px(HALF)).min((length - px(HALF)).max(px(HALF))) - px(HALF)
            };
            let side = facing(handle, &place);
            let focus = focus.clone();
            let taken = focus.clone();
            div()
                .id(gpui::ElementId::Name(format!("crop-{handle:?}").into()))
                .debug_selector(move || format!("crop-{handle:?}"))
                .role(gpui::Role::Button)
                .aria_label(side_label(side, cx))
                .track_focus(&focus)
                .absolute()
                .left(within(at.x, stage.width) - px(REACH - HALF))
                .top(within(at.y, stage.height) - px(REACH - HALF))
                .size(px(2. * REACH))
                .cursor(cursor(side))
                .child(
                    div()
                        .absolute()
                        .left(px(REACH - HALF))
                        .top(px(REACH - HALF))
                        .size(px(2. * HALF))
                        .bg(p.accent)
                        .border_1()
                        .border_color(p.ground)
                        .when(focus.is_focused(window), |this| {
                            this.border_2().border_color(p.text)
                        }),
                )
                .on_key_down(cx.listener(move |this, event, _, cx| {
                    this.nudge_crop(handle, &place, event, cx);
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        window.focus(&taken, cx);
                        this.hold(event.position, handle, place, it.size, it.crop, cx);
                    }),
                )
        });
        let handles: Vec<_> = handles.collect();
        let help = div()
            .absolute()
            .bottom_0()
            .left_0()
            .max_w_full()
            .bg(p.ground)
            .px(px(8.))
            .debug_selector(|| "crop-help".into())
            .child(MonoTag::new(t(cx, "studio.crop.help"), Some(p.text)));
        Some(
            div()
                .id("crop-mode")
                .debug_selector(|| "crop-mode".into())
                .absolute()
                .inset_0()
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    let apply = plain(&event.keystroke, "enter");
                    if apply || plain(&event.keystroke, "escape") {
                        cx.stop_propagation();
                        this.crop_drag = None;
                        finish(&this.ui, apply, cx);
                    }
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        let inside = this.canvas_point(event.position, cx).is_some_and(|at| {
                            let (x, y) = place.in_source(at);
                            let [left, top, right, bottom] = edges(it.crop, it.size);
                            (left..=right).contains(&x) && (top..=bottom).contains(&y)
                        });
                        if inside {
                            // The focus stays on the edge it is on.
                            window.prevent_default();
                        } else {
                            finish(&this.ui, true, cx);
                        }
                    }),
                )
                .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                .on_mouse_down_out(cx.listener(|this, _, _, cx| finish(&this.ui, true, cx)))
                .child(frame)
                .child(help)
                .children(handles)
                .into_any_element(),
        )
    }
}

fn cursor(side: Handle) -> CursorStyle {
    match side {
        Handle::Nw | Handle::Se => CursorStyle::ResizeUpLeftDownRight,
        Handle::Ne | Handle::Sw => CursorStyle::ResizeUpRightDownLeft,
        Handle::N | Handle::S => CursorStyle::ResizeUpDown,
        Handle::E | Handle::W => CursorStyle::ResizeLeftRight,
    }
}

/// A handle's name by the sides of the canvas it faces: "Crop handle: top, left".
fn side_label(side: Handle, cx: &App) -> SharedString {
    let sides = [
        (side.north(), "studio.crop.top"),
        (side.south(), "studio.crop.bottom"),
        (side.west(), "studio.crop.left"),
        (side.east(), "studio.crop.right"),
    ];
    let sides = sides.into_iter().filter(|(on, _)| *on);
    let sides: Vec<String> = sides.map(|(_, key)| t(cx, key).to_string()).collect();
    t_args(cx, "studio.crop.handle", &[("side", &sides.join(", "))])
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: (u32, u32) = (400, 200);

    /// A source of [`SIZE`] at half size, turned clockwise by `degrees` and mirrored.
    fn placed(degrees: f64, mirrored: bool, upside_down: bool) -> SourcePlace {
        let (sin, cos) = f64::to_radians(degrees).sin_cos();
        let across = if mirrored { -0.5 } else { 0.5 };
        let down = if upside_down { -0.5 } else { 0.5 };
        SourcePlace {
            origin: (300., 100.),
            across: (across * cos, across * sin),
            down: (-down * sin, down * cos),
        }
    }

    #[test]
    fn a_dragged_edge_follows_the_pointer_however_the_item_is_turned_and_mirrored() {
        for degrees in [0., 90., 180., 270., 33.] {
            for (mirrored, upside_down) in [(false, false), (true, false), (true, true)] {
                let place = placed(degrees, mirrored, upside_down);
                let start = Crop {
                    left: 10,
                    top: 20,
                    right: 30,
                    bottom: 40,
                };
                // The right edge, 60 source pixels inwards on the canvas.
                let (x, y) = spot(Handle::E, start, SIZE);
                assert_eq!((x, y), (370., 90.));
                let (x, y) = place.on_canvas((x, y));
                let pointer = (x - 60. * place.across.0, y - 60. * place.across.1);
                let to = place.in_source(pointer);
                let expected = Crop { right: 90, ..start };
                assert_eq!(moved(start, Handle::E, to, SIZE), expected);
                // The top left corner to a pixel of the source.
                let to = place.in_source(place.on_canvas((55., 66.)));
                let expected = Crop {
                    left: 55,
                    top: 66,
                    ..start
                };
                assert_eq!(moved(start, Handle::Nw, to, SIZE), expected);
            }
        }
    }

    #[test]
    fn a_crop_stays_inside_the_source_and_leaves_a_pixel() {
        let start = Crop {
            left: 100,
            top: 50,
            ..Crop::default()
        };
        let out = moved(start, Handle::Nw, (-20., -5.), SIZE);
        assert_eq!(out, Crop::default());
        let past = moved(start, Handle::Se, (-20., -5.), SIZE);
        assert_eq!((past.right, past.bottom), (299, 149));
        // An edge handle leaves the others alone.
        let left = moved(start, Handle::W, (7.4, 150.), SIZE);
        assert_eq!(left, Crop { left: 7, ..start });
    }

    #[test]
    fn handles_know_their_side_of_the_canvas_and_of_the_source() {
        // On its side, the source's top is at the right; mirrored too, its left is at the bottom.
        let turned = placed(90., false, false);
        assert_eq!(facing(Handle::N, &turned), Handle::E);
        assert_eq!(facing(Handle::W, &turned), Handle::N);
        assert_eq!(facing(Handle::Nw, &turned), Handle::Ne);
        assert_eq!(facing(Handle::W, &placed(90., true, false)), Handle::S);
        assert_eq!(facing(Handle::W, &placed(0., true, false)), Handle::E);
        assert_eq!(facing(Handle::N, &placed(0., false, true)), Handle::S);
        for degrees in [0., 90., 180., 270.] {
            for mirrored in [false, true] {
                let place = placed(degrees, mirrored, false);
                for handle in Handle::ALL {
                    assert_eq!(source_side(facing(handle, &place), &place), handle);
                }
            }
        }
    }
}
