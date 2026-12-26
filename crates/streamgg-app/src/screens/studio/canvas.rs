//! The preview rectangle and the editable canvas on it.
//!
//! The preview is a native surface the engine draws (CLAUDE.md, Hard rules): this only reserves its
//! rectangle and draws the guides and the selected item's box over it. No frame goes through here.

use gpui::prelude::FluentBuilder as _;
use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    AnyElement, App, Bounds, Context, CursorStyle, DispatchPhase, Entity, FocusHandle, Hsla,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, Pixels, Point, Render, RenderOnce, SharedString, Styled, Window,
    canvas, div, px, size,
};
use gpui_component::menu::ContextMenuExt as _;
use streamgg_engine::{CanvasKind, CanvasSize, ItemId, PreviewKind, SceneId, Transform};

use super::crop::CropDrag;
use super::dock::plain;
use super::engine;
use super::history::Entry;
use super::resize::{Handle, Rect, outline, resize, square, within};
use super::snap::{Lines, snap};
use super::source_file::draws_nothing;
use super::source_tools::{ask_remove, source_menu};
use super::ui::{StudioUi, item_at, placement, selected, working_scene};
use crate::components::{MonoTag, error_text};
use crate::i18n::{t, t_args};
use crate::preview::native_preview;
use crate::state::EngineState;
use crate::theme::Palette;

/// The size of a `canvas`-shaped rectangle that fits `area`: as wide as it can be, no taller than
/// `area`. The only fitting done anywhere; the engine fills the rectangle.
pub fn fit(area: gpui::Size<Pixels>, canvas: CanvasSize) -> gpui::Size<Pixels> {
    let ratio = canvas.width.max(1) as f32 / canvas.height.max(1) as f32;
    let width = area.width.min(area.height * ratio).max(px(0.));
    size(width, width / ratio)
}

/// Fills its parent and centres what `content` makes of the size it got, in the same frame: a
/// preview is as large as its canvas fits there, which only the layout knows, and one drawn at
/// the size of the frame before shows as a jump when the page changes.
pub fn sized<E: IntoElement>(
    content: impl FnOnce(gpui::Size<Pixels>, &mut Window, &mut App) -> E + 'static,
) -> impl IntoElement {
    canvas(
        move |bounds, window, cx| {
            let content = content(bounds.size, window, cx);
            let mut content = div()
                .relative()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(content)
                .into_any_element();
            content.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
            content
        },
        |_, mut content, window, cx| content.paint(window, cx),
    )
    .size_full()
}

/// Measures the box it fills (its parent must be `relative`) into `area`, and draws the view
/// again on the next frame when that changed: the rectangle a layout gives is only known after it.
pub fn measure(area: &Rc<Cell<gpui::Size<Pixels>>>) -> impl IntoElement {
    let area = area.clone();
    canvas(
        move |bounds, window, _| {
            if area.get() != bounds.size {
                area.set(bounds.size);
                window.request_animation_frame();
            }
        },
        |_, _, _, _| {},
    )
    .absolute()
    .size_full()
}

/// How the rectangle is outlined: on air, studio mode's preview, or the vertical canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Emphasis {
    Live,
    Preview,
    Vertical,
}

/// The reserved rectangle of a preview, `size` big. The engine's native surface fills
/// it (`preview::native_preview`), with the caller's children painted after it, so they are drawn
/// over the picture and get the mouse (the selection box); without a picture it says why. The box inside the border is the
/// canvas: children are placed on it in canvas proportions.
#[derive(IntoElement)]
pub struct PreviewSurface {
    id: &'static str,
    canvas: CanvasSize,
    kind: PreviewKind,
    size: gpui::Size<Pixels>,
    emphasis: Option<Emphasis>,
    label: SharedString,
    children: Vec<AnyElement>,
}

impl PreviewSurface {
    pub fn new(
        id: &'static str,
        canvas: CanvasSize,
        kind: PreviewKind,
        size: gpui::Size<Pixels>,
        label: impl Into<SharedString>,
    ) -> Self {
        Self {
            id,
            canvas,
            kind,
            size,
            emphasis: None,
            label: label.into(),
            children: Vec::new(),
        }
    }

    pub fn emphasis(mut self, emphasis: Option<Emphasis>) -> Self {
        self.emphasis = emphasis;
        self
    }
}

impl ParentElement for PreviewSurface {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

impl RenderOnce for PreviewSurface {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let p = *Palette::global(cx);
        let (border, width) = match self.emphasis {
            Some(Emphasis::Live) => (p.live, 2.),
            Some(Emphasis::Preview) => (p.text, 2.),
            Some(Emphasis::Vertical) => (p.accent, 2.),
            None => (p.border, 1.),
        };
        let id = self.id;
        let dimensions: SharedString =
            format!("{}×{}", self.canvas.width, self.canvas.height).into();
        let safe_area = crate::components::settings_mirror::SettingsMirror::global(cx)
            .read(cx)
            .settings
            .as_ref()
            .is_some_and(|settings| settings.general.show_safe_area_guides);
        // `preview-hatch`: 135° stripes behind a canvas with no picture.
        let no_picture = div()
            .debug_selector(|| "preview-hatch".into())
            .size_full()
            .bg(gpui::rgb(0x121212))
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .bg(gpui::pattern_slash(gpui::rgb(0x171717), 8., 8.)),
            )
            .relative()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(4.))
            .px(px(16.))
            .text_size(px(12.))
            .text_color(p.text_2)
            .child(div().relative().child(t(cx, "studio.preview.noBackend")))
            .child(div().relative().child(dimensions));
        div()
            .id(id)
            .debug_selector(move || id.into())
            .relative()
            .flex_none()
            .w(self.size.width)
            .h(self.size.height)
            .border(px(width))
            .border_color(border)
            .overflow_hidden()
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .child(native_preview(self.kind).fallback(no_picture)),
            )
            // Settings › General: the title-safe area, 5 % in from each edge.
            .when(safe_area, |this| {
                this.child(
                    div()
                        .absolute()
                        .top(gpui::relative(0.05))
                        .bottom(gpui::relative(0.05))
                        .left(gpui::relative(0.05))
                        .right(gpui::relative(0.05))
                        .border_1()
                        .border_dashed()
                        .border_color(p.border_strong)
                        .debug_selector(|| "safe-area".into()),
                )
            })
            // The label names the rectangle for tests and, once gpui exposes it, for assistive tech.
            .child(
                div()
                    .absolute()
                    .size_0()
                    .overflow_hidden()
                    .child(self.label),
            )
            .children(self.children)
    }
}

/// A drag of the selected item's box: moving it (`handle: None`) or resizing it from a handle.
/// The engine takes each step, so the picture follows the pointer; the release records one undo step.
struct Drag {
    scene: SceneId,
    item: ItemId,
    start: Point<Pixels>,
    /// Canvas pixels per window pixel.
    scale: f64,
    handle: Option<Handle>,
    before: Transform,
    base: Rect,
    draft: Rect,
    /// Where a moved box snaps to, and the guides it sits on now.
    lines: Lines,
    guides: Lines,
}

/// How near, in window pixels, a moved box snaps to a guide.
const SNAP_REACH: f64 = 6.;

pub(super) const STEP: f64 = 1.;
pub(super) const BIG_STEP: f64 = 10.;

/// A canvas of the working scene with the selected item's box on it: a press selects the item
/// under the pointer and drags it, the box's handles resize it, the arrow keys nudge it (Shift for
/// 10 px), Escape drops a drag, right-click or Shift+F10 opens the source menu. Cropping on it is
/// in `crop`.
pub struct EditableCanvas {
    pub(super) kind: CanvasKind,
    pub(super) ui: Entity<StudioUi>,
    label_key: &'static str,
    emphasis: Option<Emphasis>,
    /// Where the canvas was last drawn, in window pixels.
    pub(super) stage: Rc<Cell<Bounds<Pixels>>>,
    pub(super) focus: FocusHandle,
    /// The Studio's own focus, for when the canvas has nothing to hold it.
    home: FocusHandle,
    drag: Option<Drag>,
    pub(super) crop_drag: Option<CropDrag>,
    /// The handles of crop mode, and whether it was on in the last frame.
    pub(super) crop_focus: [FocusHandle; 8],
    pub(super) crop_open: bool,
    /// When the arrow keys last nudged the selected box.
    nudged: Option<std::time::Instant>,
}

/// Nudges closer together than this are one undo step.
const NUDGE_MERGE: std::time::Duration = std::time::Duration::from_millis(500);

impl EditableCanvas {
    pub fn new(
        kind: CanvasKind,
        ui: Entity<StudioUi>,
        home: FocusHandle,
        cx: &mut Context<Self>,
    ) -> Self {
        let state = EngineState::global(cx);
        let (scenes, outputs) = (state.scenes.clone(), state.outputs.clone());
        cx.observe(&scenes, |_, _, cx| cx.notify()).detach();
        cx.observe(&outputs, |_, _, cx| cx.notify()).detach();
        cx.observe(&ui, |_, _, cx| cx.notify()).detach();
        Self {
            kind,
            ui,
            label_key: "studio.main.preview",
            emphasis: None,
            stage: Rc::default(),
            // Tab reaches the selected box, whose keys move it.
            focus: cx.focus_handle().tab_stop(true),
            home,
            drag: None,
            crop_drag: None,
            crop_focus: Handle::ALL.map(|_| cx.focus_handle().tab_stop(true)),
            crop_open: false,
            nudged: None,
        }
    }

    /// Sets what the page around it asks for, before it is drawn.
    pub fn configure(&mut self, label_key: &'static str, emphasis: Option<Emphasis>) {
        self.label_key = label_key;
        self.emphasis = emphasis;
    }

    pub(super) fn canvas_size(&self, cx: &App) -> CanvasSize {
        let canvases = EngineState::global(cx).scenes.read(cx).canvases;
        match self.kind {
            CanvasKind::Horizontal => canvases.horizontal,
            CanvasKind::Vertical => canvases.vertical.unwrap_or(CanvasSize {
                width: 1080,
                height: 1920,
            }),
        }
    }

    /// The canvas point under a window point.
    pub(super) fn canvas_point(&self, at: Point<Pixels>, cx: &App) -> Option<(f64, f64)> {
        let stage = self.stage.get();
        if stage.size.width <= px(0.) || stage.size.height <= px(0.) {
            return None;
        }
        let canvas = self.canvas_size(cx);
        let x = f64::from((at.x - stage.origin.x) / stage.size.width) * f64::from(canvas.width);
        let y = f64::from((at.y - stage.origin.y) / stage.size.height) * f64::from(canvas.height);
        Some((x, y))
    }

    /// Selects the item under the pointer for its menu; the selected one's box has its own.
    fn pick(
        &mut self,
        at: Point<Pixels>,
        cx: &mut Context<Self>,
    ) -> Option<(Entity<StudioUi>, CanvasKind, SceneId, ItemId)> {
        if self.ui.read(cx).cropping.is_some() {
            return None;
        }
        let mirror = EngineState::global(cx).scenes.read(cx);
        let scene = working_scene(mirror)?;
        let (x, y) = self.canvas_point(at, cx)?;
        let item = item_at(mirror, scene, self.kind, x, y)?;
        let scene = scene.id;
        self.ui.update(cx, |ui, cx| {
            ui.select(Some((scene, item)));
            cx.notify();
        });
        Some((self.ui.clone(), self.kind, scene, item))
    }

    /// A primary press on the canvas: selects the front-most item under the pointer, or nothing,
    /// and starts moving the item it selected in the same press.
    fn press(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        let mirror = EngineState::global(cx).scenes.read(cx);
        let Some(scene) = working_scene(mirror) else {
            return;
        };
        let hit = self
            .canvas_point(event.position, cx)
            .and_then(|(x, y)| item_at(mirror, scene, self.kind, x, y));
        let scene = scene.id;
        self.ui.update(cx, |ui, cx| {
            ui.select(hit.map(|item| (scene, item)));
            cx.notify();
        });
        if hit.is_some() {
            self.begin(event.position, None, window, cx);
        }
    }

    /// Starts dragging the selected item from `at`, moving it or resizing it from `handle`.
    fn begin(
        &mut self,
        at: Point<Pixels>,
        handle: Option<Handle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mirror = EngineState::global(cx).scenes.read(cx);
        let Some((scene, item, _)) = selected(mirror, self.ui.read(cx)) else {
            return;
        };
        let Some(transform) = placement(item, self.kind).map(|placement| placement.transform)
        else {
            return;
        };
        let Some(base) = outline(&transform) else {
            return;
        };
        let shown = f64::from(self.stage.get().size.width);
        if item.locked || shown <= 0. {
            return;
        }
        // The other boxes shown here, not tilted, that draw something.
        let others = scene.items.iter().filter(|other| other.id != item.id);
        let others = others.filter_map(|other| {
            let placement = placement(other, self.kind).filter(|p| p.visible)?;
            let source = mirror.sources.iter().find(|s| s.id == other.source)?;
            outline(&placement.transform).filter(|_| {
                square(&placement.transform) && !draws_nothing(source.kind, &source.settings)
            })
        });
        let canvas = self.canvas_size(cx);
        let lines = Lines::new(
            (f64::from(canvas.width), f64::from(canvas.height)),
            others.collect::<Vec<_>>(),
        );
        self.drag = Some(Drag {
            scene: scene.id,
            item: item.id,
            start: at,
            scale: f64::from(self.canvas_size(cx).width) / shown,
            handle,
            before: transform,
            base,
            draft: base,
            lines,
            guides: Lines::default(),
        });
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn drag_to(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if self.crop_drag.is_some() {
            return self.crop_to(event, cx);
        }
        // No button is down any more: the release happened where this canvas did not hear it.
        if event.pressed_button != Some(MouseButton::Left) {
            self.release(cx);
            return;
        }
        let Some(drag) = &mut self.drag else { return };
        let dx = f64::from(event.position.x - drag.start.x);
        let dy = f64::from(event.position.y - drag.start.y);
        let base = drag.base;
        drag.draft = match drag.handle {
            Some(handle) => resize(base, handle, dx, dy, drag.scale, event.modifiers.shift),
            None => Rect {
                x: base.x + (dx * drag.scale).round(),
                y: base.y + (dy * drag.scale).round(),
                ..base
            },
        };
        // A move snaps to the guides; Ctrl (⌘ on macOS) places it freely.
        let free = event.modifiers.control || event.modifiers.platform;
        drag.guides = Lines::default();
        if drag.handle.is_none() && !free {
            let (snapped, guides) = snap(drag.draft, &drag.lines, SNAP_REACH * drag.scale);
            drag.draft = snapped;
            drag.guides = guides;
        }
        let (scene, item, before, draft) = (drag.scene, drag.item, drag.before, drag.draft);
        // Errors show on release, where `commit` sends the last step again.
        if let Some(step) = within(before, draft) {
            let canvas = self.kind;
            let _ = engine(cx, |engine| {
                engine.set_item_transform(scene, item, canvas, step)
            });
        }
        cx.notify();
    }

    /// Ends a drag: commits the draft once when it moved anything.
    fn release(&mut self, cx: &mut Context<Self>) {
        if self.crop_drag.is_some() {
            return self.release_crop(cx);
        }
        let Some(drag) = self.drag.take() else { return };
        cx.notify();
        if drag.draft != drag.base {
            self.commit(drag.scene, drag.item, drag.before, drag.draft, false, cx);
        }
    }

    /// Sends `next` as the item's box and records it for undo once the engine took it; `merge`
    /// folds it into the last undo step when it carries on from it.
    fn commit(
        &mut self,
        scene: SceneId,
        item: ItemId,
        before: Transform,
        next: Rect,
        merge: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(after) = within(before, next) else {
            return;
        };
        let canvas = self.kind;
        let result = engine(cx, |engine| {
            engine.set_item_transform(scene, item, canvas, after)
        });
        let error = result.as_ref().err().map(|error| error_text(cx, error));
        self.ui.update(cx, |ui, cx| {
            if error.is_none() {
                let entry = Entry {
                    scene,
                    item,
                    canvas,
                    before,
                    after,
                };
                if merge {
                    ui.history.extend(entry);
                } else {
                    ui.history.push(entry);
                }
            }
            ui.error = error;
            cx.notify();
        });
    }

    fn key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        if keystroke.key == "escape" && self.drop_crop(cx) {
            cx.stop_propagation();
            return;
        }
        if keystroke.key == "escape"
            && let Some(drag) = self.drag.take()
        {
            cx.stop_propagation();
            // The engine took the steps so far: put the item back.
            let canvas = self.kind;
            let _ = engine(cx, |engine| {
                engine.set_item_transform(drag.scene, drag.item, canvas, drag.before)
            });
            cx.notify();
            return;
        }
        // Delete, or the Mac's ⌫ (Backspace), asks to remove the selected item, as in the dock.
        if plain(keystroke, "delete") || plain(keystroke, "backspace") {
            let mirror = EngineState::global(cx).scenes.read(cx);
            if let Some((scene, item, _)) = selected(mirror, self.ui.read(cx)) {
                let (scene, item) = (scene.id, item.id);
                cx.stop_propagation();
                ask_remove(&self.ui, scene, item, cx);
            }
            return;
        }
        let step = if keystroke.modifiers.shift {
            BIG_STEP
        } else {
            STEP
        };
        let (dx, dy) = match keystroke.key.as_str() {
            "left" => (-step, 0.),
            "right" => (step, 0.),
            "up" => (0., -step),
            "down" => (0., step),
            _ => return,
        };
        if keystroke.modifiers.control || keystroke.modifiers.platform || keystroke.modifiers.alt {
            return;
        }
        cx.stop_propagation();
        let mirror = EngineState::global(cx).scenes.read(cx);
        let Some((scene, item, _)) = selected(mirror, self.ui.read(cx)) else {
            return;
        };
        let Some(transform) = placement(item, self.kind).map(|placement| placement.transform)
        else {
            return;
        };
        let Some(base) = outline(&transform) else {
            return;
        };
        if item.locked {
            return;
        }
        let (scene, item) = (scene.id, item.id);
        let next = Rect {
            x: base.x + dx,
            y: base.y + dy,
            ..base
        };
        let merge = self.nudged.is_some_and(|at| at.elapsed() < NUDGE_MERGE);
        self.nudged = Some(std::time::Instant::now());
        self.commit(scene, item, transform, next, merge, cx);
    }

    /// The selected item's box over the canvas, `stage` big, or nothing when it has no box here.
    fn selection_box(
        &self,
        stage: gpui::Size<Pixels>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let p = *Palette::global(cx);
        let mirror = EngineState::global(cx).scenes.read(cx);
        let (scene, item, source) = selected(mirror, self.ui.read(cx))?;
        let transform = placement(item, self.kind)?.transform;
        // An audio source draws nothing, so there is nothing to grab on any canvas.
        if draws_nothing(source.kind, &source.settings) {
            return None;
        }
        let base = outline(&transform)?;
        let shown = self
            .drag
            .as_ref()
            .filter(|drag| drag.item == item.id)
            .map_or(base, |drag| drag.draft);
        let canvas = self.canvas_size(cx);
        let scale_x = f64::from(stage.width) / f64::from(canvas.width.max(1));
        let scale_y = f64::from(stage.height) / f64::from(canvas.height.max(1));
        let locked = item.locked;
        let help = if locked {
            "studio.preview.selectionLocked"
        } else {
            "studio.preview.selectionHelp"
        };
        let label = t_args(cx, "studio.preview.selection", &[("name", &source.name)]);
        let help = t(cx, help);
        let (scene_id, item_id, ui, kind) = (scene.id, item.id, self.ui.clone(), self.kind);
        // The box goes around a tilted item, so its handles would resize something else.
        let rotated = !square(&transform);
        let handles = (!rotated && !locked)
            .then(|| Handle::ALL.map(|handle| self.handle(handle, p.accent, cx)));
        // What the box cannot do, in words on it: locked, or tilted.
        let tag = if locked {
            Some(t(cx, "studio.preview.lockedTag"))
        } else if rotated {
            Some(t(cx, "studio.preview.rotatedTag"))
        } else {
            None
        };
        let tag = tag.map(|text| {
            div()
                .absolute()
                .top_0()
                .left_0()
                .bg(p.ground)
                .debug_selector(|| "selection-tag".into())
                .child(MonoTag::new(text, Some(p.text_2)))
        });
        Some(
            div()
                .id("selection-box")
                .debug_selector(|| "selection-box".into())
                .track_focus(&self.focus)
                .absolute()
                .left(px((shown.x * scale_x) as f32))
                .top(px((shown.y * scale_y) as f32))
                .w(px((shown.width * scale_x) as f32))
                .h(px((shown.height * scale_y) as f32))
                .border_1()
                .border_color(if rotated { p.text_2 } else { p.accent })
                // Not a drop shadow: gpui paints one as a filled quad under the element, and this
                // box is transparent, so the whole picture turned lime.
                .focus_visible(|style| style.border_2())
                .cursor(if locked {
                    CursorStyle::OperationNotAllowed
                } else {
                    CursorStyle::ClosedHand
                })
                .on_key_down(cx.listener(|this, event, _, cx| this.key(event, cx)))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        // A locked box lets the press through to what is under it.
                        if locked {
                            return;
                        }
                        cx.stop_propagation();
                        this.begin(event.position, None, window, cx);
                    }),
                )
                // Names the box for tests and, once gpui exposes it, for assistive tech.
                .child(
                    div()
                        .absolute()
                        .size_0()
                        .overflow_hidden()
                        .child(label)
                        .child(help),
                )
                .children(tag)
                .children(handles.into_iter().flatten())
                .context_menu(move |menu, window, cx| {
                    source_menu(menu, &ui, kind, scene_id, item_id, window, cx)
                })
                .into_any_element(),
        )
    }

    /// The guides the moved box sits on: 1px lines across the stage.
    fn guides(&self, stage: gpui::Size<Pixels>, cx: &App) -> Vec<AnyElement> {
        let Some(drag) = &self.drag else {
            return Vec::new();
        };
        let color = Palette::global(cx).accent;
        let canvas = self.canvas_size(cx);
        let scale_x = f64::from(stage.width) / f64::from(canvas.width.max(1));
        let scale_y = f64::from(stage.height) / f64::from(canvas.height.max(1));
        let line = || div().absolute().bg(color);
        let xs = drag.guides.xs.iter().map(|x| {
            let left = px((x * scale_x) as f32).min(stage.width - px(1.));
            line().top_0().bottom_0().w(px(1.)).left(left)
        });
        let ys = drag.guides.ys.iter().map(|y| {
            let top = px((y * scale_y) as f32).min(stage.height - px(1.));
            line().left_0().right_0().h(px(1.)).top(top)
        });
        xs.chain(ys).map(IntoElement::into_any_element).collect()
    }

    fn handle(&self, handle: Handle, color: Hsla, cx: &mut Context<Self>) -> AnyElement {
        const HALF: f32 = 4.;
        let el = div().absolute().size(px(7.)).bg(color);
        let el = match (handle.west(), handle.east()) {
            (true, _) => el.left(px(-HALF)),
            (_, true) => el.right(px(-HALF)),
            _ => el.left(gpui::relative(0.5)).ml(px(-HALF)),
        };
        let el = match (handle.north(), handle.south()) {
            (true, _) => el.top(px(-HALF)),
            (_, true) => el.bottom(px(-HALF)),
            _ => el.top(gpui::relative(0.5)).mt(px(-HALF)),
        };
        let cursor = match handle {
            Handle::Nw | Handle::Se => CursorStyle::ResizeUpLeftDownRight,
            Handle::Ne | Handle::Sw => CursorStyle::ResizeUpRightDownLeft,
            Handle::N | Handle::S => CursorStyle::ResizeUpDown,
            Handle::E | Handle::W => CursorStyle::ResizeLeftRight,
        };
        el.id(gpui::ElementId::Name(format!("handle-{handle:?}").into()))
            .debug_selector(move || format!("handle-{handle:?}"))
            .cursor(cursor)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    if event.modifiers.alt {
                        this.begin_crop(event.position, handle, window, cx);
                    } else {
                        this.begin(event.position, Some(handle), window, cx);
                    }
                }),
            )
            .into_any_element()
    }
}

impl Render for EditableCanvas {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        sized(move |area, window, cx| {
            this.update(cx, |canvas, cx| {
                canvas.draw(area, window, cx).into_any_element()
            })
        })
    }
}

impl EditableCanvas {
    /// The canvas as large as it fits in `area`, with what is on it.
    fn draw(
        &mut self,
        area: gpui::Size<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let canvas = self.canvas_size(cx);
        let shown = fit(area, canvas);
        // The canvas inside the surface's border.
        let border = if self.emphasis.is_some() { 4. } else { 2. };
        let stage = size(
            (shown.width - px(border)).max(px(0.)),
            (shown.height - px(border)).max(px(0.)),
        );
        // In crop mode the frame of what is kept takes the place of the selection box.
        let cropping = self.crop_overlay(stage, window, cx);
        let ended = cropping.is_none() && std::mem::take(&mut self.crop_open);
        let selection = cropping.or_else(|| self.selection_box(stage, cx));
        // The handle that had the keyboard is gone.
        if ended && self.crop_focus.iter().any(|it| it.is_focused(window)) {
            let next = selection.as_ref().map_or(&self.home, |_| &self.focus);
            window.focus(next, cx);
        }
        let guides = self.guides(stage, cx);
        let preview = match self.kind {
            CanvasKind::Horizontal => PreviewKind::Horizontal,
            CanvasKind::Vertical => PreviewKind::Vertical,
        };
        let id = match self.kind {
            CanvasKind::Horizontal => "canvas-horizontal",
            CanvasKind::Vertical => "canvas-vertical",
        };
        let stage_cell = self.stage.clone();
        let menu_at = cx.entity().downgrade();
        let dragging = (self.drag.is_some() || self.crop_drag.is_some()).then(|| {
            // While dragging, every move and the release count, wherever the pointer is.
            let this = cx.entity().downgrade();
            canvas_listener(move |window| {
                let moving = this.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                    if phase == DispatchPhase::Bubble {
                        moving.update(cx, |this, cx| this.drag_to(event, cx)).ok();
                    }
                });
                let releasing = this.clone();
                window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                    if phase == DispatchPhase::Bubble {
                        releasing.update(cx, |this, cx| this.release(cx)).ok();
                    }
                });
            })
        });
        div()
            .child(
                PreviewSurface::new(id, canvas, preview, shown, t(cx, self.label_key))
                    .emphasis(self.emphasis)
                    .child(
                        div()
                            .id("stage")
                            .absolute()
                            .inset_0()
                            .child(
                                gpui::canvas(
                                    move |bounds, _, _| stage_cell.set(bounds),
                                    |_, _, _, _| {},
                                )
                                .absolute()
                                .size_full(),
                            )
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, event, window, cx| {
                                    this.press(event, window, cx)
                                }),
                            )
                            .children(guides)
                            .children(selection)
                            .context_menu(move |menu, window, cx| {
                                let at = window.mouse_position();
                                match menu_at.update(cx, |this, cx| this.pick(at, cx)) {
                                    Ok(Some((ui, kind, scene, item))) => {
                                        source_menu(menu, &ui, kind, scene, item, window, cx)
                                    }
                                    _ => menu,
                                }
                            }),
                    ),
            )
            .children(dragging)
    }
}

/// An element that registers window-wide listeners while it is painted.
pub(super) fn canvas_listener(register: impl FnOnce(&mut Window) + 'static) -> impl IntoElement {
    canvas(|_, _, _| (), move |_, _, window, _| register(window))
        .absolute()
        .size_0()
}
