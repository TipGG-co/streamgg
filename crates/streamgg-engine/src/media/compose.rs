//! From the state model to what the render thread draws: which scenes are shown on which canvas,
//! and where each item's picture lands on it.
//!
//! Nothing here touches a GPU. [`frame_spec`] runs on the main thread whenever the model changes;
//! [`place`] runs on the render thread once per item and frame, because only there is a source's
//! size known. [`switch`] and [`Fade`] decide how the programme changes scene; the render thread
//! counts the frames.

use std::collections::HashMap;

use serde_json::Value;

use super::filters::{self, VideoFilter};
use crate::camera::KEEP_ACTIVE;
use crate::collection::Document;
use crate::{
    CanvasKind, CanvasSize, Crop, Fit, ItemId, Placement, SceneId, SceneItem, Settings, Shape,
    Sizing, Source, SourceId, SourceKind, SourcePlace, Transform, TransitionKind, VerticalLayout,
};

/// A source as the render thread needs it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SourceSpec {
    pub id: SourceId,
    pub kind: SourceKind,
    /// The source type id of the scene collection format, for example `monitor_capture`. It says
    /// which keys `settings` has.
    pub obs_id: String,
    pub settings: Settings,
}

/// How a box positions the picture inside it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Bounds {
    pub fit: Fit,
    pub size: (f64, f64),
    /// Where the picture sits in the box when it does not fill it; the bits of [`Layout::alignment`].
    pub alignment: u32,
    /// Cut off what overflows the box.
    pub crop: bool,
}

/// Where an item sits on its canvas, in the terms of the scene collection format.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Layout {
    pub pos: (f64, f64),
    /// Degrees, clockwise, around `pos`.
    pub rotation: f64,
    /// Used without bounds; with bounds only its signs matter (a negative axis is mirrored).
    pub scale: (f64, f64),
    /// Which point of the item (or of its box) is at `pos`: bit 1 left, 2 right, 4 top, 8 bottom;
    /// neither bit of an axis means its centre.
    pub alignment: u32,
    pub bounds: Option<Bounds>,
    /// Source pixels cut from the left, top, right and bottom.
    pub crop: [u32; 4],
    /// Its corners and border, drawn by the shader that draws it.
    pub shape: Shape,
}

/// One item of a scene, back to front.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Layer {
    pub source: SourceId,
    pub layout: Layout,
}

/// One scene laid out on one canvas.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Picture {
    pub size: CanvasSize,
    /// Back to front. A layer of [`HORIZONTAL`] is the horizontal canvas.
    pub layers: Vec<Layer>,
    /// Behind the layers, a blurred copy of the horizontal canvas that covers this one
    /// ([`VerticalLayout::Blurred`]).
    pub blurred: bool,
}

/// Everything the render thread draws, replaced as a whole when the model changes.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FrameSpec {
    pub fps: u32,
    /// The sources some layer or a preview of its own shows, and those of `keep_active`.
    pub sources: Vec<SourceSpec>,
    /// The cameras and capture cards whose device stays open whatever is shown (the setting
    /// [`KEEP_ACTIVE`]). Apart from `sources`, so that turning it on or off does not restart one
    /// that runs.
    pub keep_active: Vec<SourceId>,
    /// The scene on air, on the horizontal canvas: what the outputs get.
    pub program: Picture,
    /// Studio mode's preview scene on the horizontal canvas. `None` outside studio mode, where
    /// the scene being edited is the one on air.
    pub edit: Option<Picture>,
    /// The scene being edited on the vertical canvas, while that canvas is on.
    pub vertical: Option<Picture>,
    /// The scene on air on the vertical canvas: what a vertical stream gets. `None` outside
    /// studio mode, where it is `vertical`.
    pub vertical_program: Option<Picture>,
    /// What the preview of a canvas shows instead while one of its items is being cropped: the
    /// scene being edited with all of that item's source ([`crate::Engine::show_uncropped`]).
    /// Apart from the pictures above, so that no output ever gets it.
    pub uncropped: Option<(CanvasKind, Picture)>,
    /// The shape the preview of a source has ([`crate::Engine::show_shape`]), its lengths in
    /// widths of the source's picture.
    pub shaped: Option<(SourceId, Shape)>,
    /// The scene `program` shows. When it changes, the programme fades for `fade_ms`.
    pub program_scene: SceneId,
    /// 0 is a cut.
    pub fade_ms: u32,
    /// The enabled video filters of the sources that have any, in order. Apart from
    /// `sources`, so that a filter that changes does not restart a capture.
    pub filters: HashMap<SourceId, Vec<VideoFilter>>,
    /// While the transition is a stinger with a video: the programme changes scene under it.
    pub stinger: Option<StingerSpec>,
}

fn keeps_active(source: &Source) -> bool {
    matches!(source.kind, SourceKind::Camera | SourceKind::CaptureCard)
        && source.settings.get(KEEP_ACTIVE) == Some(&Value::Bool(true))
}

/// The id the stinger's video plays under, as a media source no collection has: ids count up
/// from 1, so this one is never a source's.
pub(crate) const STINGER: SourceId = SourceId(u32::MAX);

/// The id under which a layer of the vertical canvas shows the horizontal canvas, the scene
/// being edited as drawn there: like [`STINGER`], no source's.
pub(crate) const HORIZONTAL: SourceId = SourceId(u32::MAX - 1);

/// A stinger transition: its video, drawn over the whole programme, and when the scene changes
/// under it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StingerSpec {
    /// A media source (`ffmpeg_source`) of the file, played once from its start.
    pub source: SourceSpec,
    /// Media time of the video at which the new scene replaces the old one.
    pub point_nanos: i64,
}

/// The stinger of `transition`, when it is one with a video.
pub(crate) fn stinger(transition: &crate::Transition, fps: u32) -> Option<StingerSpec> {
    let stinger = transition.stinger()?;
    let point_nanos = if stinger.point_in_frames {
        // shortcut: a point in frames is counted in canvas frames, not the video's own; read
        // the video's frame rate if imported stingers switch at the wrong moment.
        i64::from(stinger.point) * 1_000_000_000 / i64::from(fps.max(1))
    } else {
        i64::from(stinger.point) * 1_000_000
    };
    let settings = serde_json::json!({
        "local_file": stinger.path,
        "looping": false,
        "restart_on_activate": true,
        "clear_on_media_end": true,
    });
    Some(StingerSpec {
        source: SourceSpec {
            id: STINGER,
            kind: SourceKind::Media,
            obs_id: super::media_source::SOURCE.into(),
            settings: settings.as_object().cloned().unwrap_or_default(),
        },
        point_nanos,
    })
}

/// The layout of `placement`. What the model does not interpret (the alignments) comes from the
/// item's fields in the collection file, which both canvases share.
pub(crate) fn layout(item: &SceneItem, placement: &Placement) -> Layout {
    let raw = &item.raw;
    let transform = &placement.transform;
    let (bounds, scale) = match transform.sizing {
        Sizing::Box { width, height, fit } => {
            // The box stays where it is and the source is mirrored inside it.
            let sign = |flipped: bool| if flipped { -1.0 } else { 1.0 };
            (
                Some(Bounds {
                    fit,
                    size: (width, height),
                    alignment: raw.get("bounds_align").and_then(Value::as_u64).unwrap_or(0) as u32,
                    crop: raw.get("bounds_crop") == Some(&Value::Bool(true)),
                }),
                (
                    sign(transform.flip_horizontal),
                    sign(transform.flip_vertical),
                ),
            )
        }
        Sizing::Scale { x, y } => (None, (x, y)),
    };
    let Crop {
        left,
        top,
        right,
        bottom,
    } = item.crop;
    Layout {
        pos: (transform.x, transform.y),
        rotation: transform.rotation,
        scale,
        // The format's default is the top-left corner.
        alignment: raw
            .get("align")
            .and_then(Value::as_u64)
            .map_or(5, |align| align as u32),
        bounds,
        crop: [left, top, right, bottom],
        shape: item.shape,
    }
}

/// A box at `pos` of `size` that `fit` fills, cropped to it and centred in it.
fn boxed(pos: (f64, f64), size: (f64, f64), fit: Fit) -> Layout {
    Layout {
        pos,
        rotation: 0.0,
        scale: (1.0, 1.0),
        alignment: 5,
        bounds: Some(Bounds {
            fit,
            size,
            alignment: 0,
            crop: true,
        }),
        crop: [0; 4],
        shape: Shape::default(),
    }
}

/// `source` by itself, whole and in the middle of a picture of `size`: what a preview of one
/// source shows ([`crate::PreviewKind::Source`]).
pub(crate) fn alone(source: SourceId, size: CanvasSize) -> Picture {
    let whole = (f64::from(size.width), f64::from(size.height));
    Picture {
        size,
        layers: vec![Layer {
            source,
            layout: boxed((0.0, 0.0), whole, Fit::Contain),
        }],
        blurred: false,
    }
}

/// The vertical canvas of `size` laid out from the horizontal one (and a camera), for the layouts
/// that are not the scenes' own: `None` for [`VerticalLayout::Scenes`].
fn derived_vertical(
    doc: &Document,
    layout: &VerticalLayout,
    size: CanvasSize,
    drawable: &dyn Fn(&Source) -> bool,
) -> Option<Picture> {
    let (width, height) = (f64::from(size.width), f64::from(size.height));
    let horizontal = |layout| Layer {
        source: HORIZONTAL,
        layout,
    };
    match layout {
        VerticalLayout::Scenes => None,
        VerticalLayout::Blurred => Some(Picture {
            size,
            layers: vec![horizontal(boxed((0.0, 0.0), (width, height), Fit::Contain))],
            blurred: true,
        }),
        VerticalLayout::Split { camera } => {
            let half = (height / 2.0).round();
            let top = horizontal(boxed((0.0, 0.0), (width, half), Fit::Cover));
            let camera = doc
                .sources
                .iter()
                .find(|source| camera.as_deref() == Some(source.uuid.as_str()) && drawable(source));
            let bottom = camera.map(|camera| Layer {
                source: camera.id,
                layout: boxed((0.0, half), (width, height - half), Fit::Cover),
            });
            Some(Picture {
                size,
                layers: std::iter::once(top).chain(bottom).collect(),
                blurred: false,
            })
        }
    }
}

/// `whole` is an item to draw with all of its source, and that source's size.
fn picture(
    doc: &Document,
    scene: SceneId,
    canvas: CanvasKind,
    size: CanvasSize,
    drawable: &dyn Fn(&Source) -> bool,
    whole: Option<(ItemId, (u32, u32))>,
) -> Picture {
    let items = doc.scenes.iter().find(|candidate| candidate.id == scene);
    let items = items.map_or(&[][..], |scene| &scene.items);
    let shown = |id: SourceId| {
        let source = doc.sources.iter().find(|source| source.id == id);
        source.is_some_and(drawable)
    };
    // The model lists the front-most item first.
    let layers = items.iter().rev().filter_map(|item| {
        let placement = match canvas {
            CanvasKind::Horizontal => &item.horizontal,
            CanvasKind::Vertical => item.vertical.as_ref()?,
        };
        (placement.visible && shown(item.source)).then(|| Layer {
            source: item.source,
            layout: whole
                .filter(|(id, _)| *id == item.id)
                .and_then(|(_, size)| uncropped_layout(item, placement, size))
                .unwrap_or_else(|| layout(item, placement)),
        })
    });
    Picture {
        size,
        layers: layers.collect(),
        blurred: false,
    }
}

/// What to draw for `doc`. `drawable` says which sources the backend can show; the others are
/// left out, like an item that is hidden.
pub(crate) fn frame_spec(
    doc: &Document,
    fps: u32,
    vertical_layout: &VerticalLayout,
    drawable: &dyn Fn(&Source) -> bool,
) -> FrameSpec {
    let studio = &doc.studio;
    let horizontal = doc.canvases.horizontal;
    let program = picture(
        doc,
        studio.program_scene,
        CanvasKind::Horizontal,
        horizontal,
        drawable,
        None,
    );
    let edit = studio.preview_scene.map(|scene| {
        picture(
            doc,
            scene,
            CanvasKind::Horizontal,
            horizontal,
            drawable,
            None,
        )
    });
    let edited = studio.preview_scene.unwrap_or(studio.program_scene);
    let on_vertical = |scene| {
        let size = doc.canvases.vertical?;
        let derived = derived_vertical(doc, vertical_layout, size, drawable);
        Some(
            derived
                .unwrap_or_else(|| picture(doc, scene, CanvasKind::Vertical, size, drawable, None)),
        )
    };
    let vertical = on_vertical(edited);
    let vertical_program = edit
        .is_some()
        .then(|| on_vertical(studio.program_scene))
        .flatten();

    let pictures = [
        Some(&program),
        edit.as_ref(),
        vertical.as_ref(),
        vertical_program.as_ref(),
    ];
    let used = |id: SourceId| {
        let mut layers = pictures
            .iter()
            .flatten()
            .flat_map(|picture| &picture.layers);
        layers.any(|layer| layer.source == id)
    };
    let kept = doc.sources.iter();
    let kept = kept.filter(|source| keeps_active(source) && drawable(source));
    let keep_active: Vec<SourceId> = kept.map(|source| source.id).collect();
    let used: Vec<&Source> = doc
        .sources
        .iter()
        .filter(|source| used(source.id) || keep_active.contains(&source.id))
        .collect();
    let transition = &studio.transition;
    let fade_ms = match transition.kind {
        TransitionKind::Cut => 0,
        // A stinger without a video fades (`Transition::stinger`).
        TransitionKind::Fade | TransitionKind::Stinger => transition.duration_ms,
        // shortcut: a move fades (Open in the tech stack); move the items when that is decided.
        TransitionKind::Move => transition.duration_ms,
    };
    let mut spec = FrameSpec {
        fps,
        sources: Vec::new(),
        keep_active,
        program,
        edit,
        vertical,
        vertical_program,
        uncropped: None,
        shaped: None,
        program_scene: studio.program_scene,
        fade_ms,
        filters: HashMap::new(),
        stinger: stinger(transition, fps),
    };
    for source in used {
        spec.add(source);
    }
    spec
}

/// The scene being edited on `canvas` with all of the source of `item`, `source` pixels, as
/// large and in the place its kept part has. `None` when it is no item of that scene, or the
/// canvas does not show the scene's items.
pub(crate) fn uncropped(
    doc: &Document,
    (scene, item, canvas): (SceneId, ItemId, CanvasKind),
    source: (u32, u32),
    vertical_layout: &VerticalLayout,
    drawable: &dyn Fn(&Source) -> bool,
) -> Option<Picture> {
    let studio = &doc.studio;
    let size = match canvas {
        CanvasKind::Horizontal => doc.canvases.horizontal,
        CanvasKind::Vertical => doc
            .canvases
            .vertical
            .filter(|_| *vertical_layout == VerticalLayout::Scenes)?,
    };
    (scene == studio.preview_scene.unwrap_or(studio.program_scene))
        .then(|| picture(doc, scene, canvas, size, drawable, Some((item, source))))
}

impl FrameSpec {
    /// Has `source` drawn when a picture shows it, one of these or a preview's own
    /// ([`alone`]).
    pub(crate) fn add(&mut self, source: &Source) {
        if self.sources.iter().any(|known| known.id == source.id) {
            return;
        }
        let mut settings = source.settings.clone();
        settings.remove(KEEP_ACTIVE);
        self.sources.push(SourceSpec {
            id: source.id,
            kind: source.kind,
            obs_id: source.obs_id.clone(),
            settings,
        });
        let filters = filters::video_filters(&source.filters);
        if !filters.is_empty() {
            self.filters.insert(source.id, filters);
        }
    }
}

/// A fade of the programme from one scene to the next, counted in canvas frames: the frames
/// `start .. start + frames` are blends, the one after is the new scene alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Fade {
    pub start: u64,
    pub frames: u64,
}

impl Fade {
    /// A fade of `duration_ms` at `fps`, from the frame `start` on. `None` when that is less
    /// than a frame: a cut.
    pub(crate) fn new(start: u64, duration_ms: u32, fps: u32) -> Option<Self> {
        let frames = u64::from(duration_ms) * u64::from(fps) / 1000;
        (frames > 0).then_some(Self { start, frames })
    }

    /// How much of the new scene the frame `tick` shows, strictly between 0 and 1, or `None`
    /// once the fade is over. Linear progress `(n + 1) / (frames + 1)` for the `n`th frame of
    /// the fade, eased with smoothstep (`3t² − 2t³`): it leaves the old scene and arrives at the
    /// new one without a jolt.
    pub(crate) fn weight(&self, tick: u64) -> Option<f32> {
        let step = tick.saturating_sub(self.start);
        if step >= self.frames {
            return None;
        }
        let t = (step + 1) as f32 / (self.frames + 1) as f32;
        Some(t * t * (3.0 - 2.0 * t))
    }
}

/// What the programme does when the spec goes from `old` to `new` before the frame `tick`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Switch {
    /// The same scene: a fade that runs goes on.
    Stay,
    /// The new scene at once; a fade that runs ends.
    Cut,
    /// A fade to the new scene. `hold`: a fade was running, and the new one starts from the
    /// picture on screen at this moment, held still, rather than from a scene; that way a
    /// change in the middle of a fade never jumps.
    Fade { fade: Fade, hold: bool },
    /// The stinger's video over the programme, which changes scene at its point.
    Stinger,
}

pub(crate) fn switch(old: &FrameSpec, new: &FrameSpec, tick: u64, fading: bool) -> Switch {
    if old.program_scene == new.program_scene {
        return Switch::Stay;
    }
    if new.stinger.is_some() {
        return Switch::Stinger;
    }
    match Fade::new(tick, new.fade_ms, new.fps) {
        Some(fade) => Switch::Fade { fade, hold: fading },
        None => Switch::Cut,
    }
}

/// Where a picture lands on its canvas.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Placed {
    /// Canvas pixels, y down: the picture's top-left, top-right, bottom-right and bottom-left
    /// corners, after rotation.
    pub corners: [[f32; 2]; 4],
    /// The part of the source shown, as left, top, right and bottom in 0..=1. Left is greater
    /// than right for a mirrored picture.
    pub uv: [f32; 4],
}

/// The offset of the point `alignment` names in something `width` × `height`.
fn anchor(alignment: u32, width: f64, height: f64) -> (f64, f64) {
    let along = |near: u32, far: u32, length: f64| {
        if alignment & near != 0 {
            0.0
        } else if alignment & far != 0 {
            length
        } else {
            length / 2.0
        }
    };
    (along(1, 2, width), along(4, 8, height))
}

/// Cuts the span `start..start + length` down to `0..limit` and the texture span `uv` with it.
fn clip(start: &mut f64, length: &mut f64, limit: f64, uv: (&mut f64, &mut f64)) {
    let per_pixel = (*uv.1 - *uv.0) / *length;
    if *start < 0.0 {
        *uv.0 -= *start * per_pixel;
        *length += *start;
        *start = 0.0;
    }
    let over = *start + *length - limit;
    if over > 0.0 {
        *uv.1 -= over * per_pixel;
        *length -= over;
    }
}

/// The width and height of a source of `source` pixels that `crop` leaves. `None` when it leaves
/// less than a pixel.
fn cropped(source: (u32, u32), crop: [u32; 4]) -> Option<(f64, f64)> {
    let [left, top, right, bottom] = crop.map(f64::from);
    let (width, height) = (
        f64::from(source.0) - left - right,
        f64::from(source.1) - top - bottom,
    );
    (width >= 1.0 && height >= 1.0).then_some((width, height))
}

/// The rectangle a picture of `width` × `height` source pixels gets with `layout`, before the
/// rotation and before its box cuts it: its left, top, width and height in canvas pixels, from
/// `layout.pos`.
fn rectangle(layout: &Layout, (width, height): (f64, f64)) -> [f64; 4] {
    let Some(bounds) = layout.bounds else {
        let (w, h) = (width * layout.scale.0.abs(), height * layout.scale.1.abs());
        let origin = anchor(layout.alignment, w, h);
        return [-origin.0, -origin.1, w, h];
    };
    let (box_width, box_height) = bounds.size;
    let (fill_x, fill_y) = (box_width / width, box_height / height);
    let (scale_x, scale_y) = match bounds.fit {
        Fit::Stretch => (fill_x, fill_y),
        Fit::Contain => (fill_x.min(fill_y), fill_x.min(fill_y)),
        Fit::Cover => (fill_x.max(fill_y), fill_x.max(fill_y)),
        Fit::Width => (fill_x, fill_x),
        Fit::Height => (fill_y, fill_y),
        Fit::MaxOnly => {
            let scale = fill_x.min(fill_y).min(1.0);
            (scale, scale)
        }
    };
    let (w, h) = (width * scale_x, height * scale_y);
    let (x, y) = anchor(bounds.alignment, box_width - w, box_height - h);
    let origin = anchor(layout.alignment, box_width, box_height);
    [x - origin.0, y - origin.1, w, h]
}

/// Moves and sizes `item`, whose crop is about to become `crop`, on both canvases, so that what
/// shows of its `source` pixels before and after stays where it is and as large as it is; see
/// [`crate::Engine::set_item_crop`].
pub(crate) fn keep_place(item: &mut SceneItem, crop: Crop, source: (u32, u32)) {
    let horizontal = kept(item, &item.horizontal, crop, source);
    let vertical = item
        .vertical
        .map(|placement| kept(item, &placement, crop, source));
    item.horizontal.transform = horizontal;
    if let (Some(placement), Some(transform)) = (&mut item.vertical, vertical) {
        placement.transform = transform;
    }
}

fn kept(item: &SceneItem, placement: &Placement, crop: Crop, source: (u32, u32)) -> Transform {
    let mut transform = placement.transform;
    let layout = layout(item, placement);
    let crop = [crop.left, crop.top, crop.right, crop.bottom];
    // A picture that did not show, or will not, has no place to keep.
    let (Some(before), Some(after)) = (cropped(source, layout.crop), cropped(source, crop)) else {
        return transform;
    };
    let [x, y, w, h] = rectangle(&layout, before);
    let overflows = |bounds: Bounds| {
        // A hair of rounding is no overflow.
        bounds.crop && (w > bounds.size.0 + 1e-6 || h > bounds.size.1 + 1e-6)
    };
    if layout.bounds.is_some_and(overflows) {
        return transform;
    }
    let scale = (w / before.0, h / before.1);
    // What is cut more on the side that is at the left, and at the top, on the canvas.
    let cut = |near: usize, far: usize, mirrored: bool| {
        let side = if mirrored { far } else { near };
        f64::from(crop[side]) - f64::from(layout.crop[side])
    };
    let x = x + cut(0, 2, layout.scale.0 < 0.0) * scale.0;
    let y = y + cut(1, 3, layout.scale.1 < 0.0) * scale.1;
    let (w, h) = (after.0 * scale.0, after.1 * scale.1);
    if let Sizing::Box { width, height, .. } = &mut transform.sizing {
        (*width, *height) = (w, h);
    }
    let origin = anchor(layout.alignment, w, h);
    (transform.x, transform.y) = turned(&layout, x + origin.0, y + origin.1);
    transform
}

/// The layout that draws all of `item`'s `source` pixels where its kept part has them now, square
/// cornered. `None` when nothing is kept.
fn uncropped_layout(item: &SceneItem, placement: &Placement, source: (u32, u32)) -> Option<Layout> {
    let layout = layout(item, placement);
    let kept = cropped(source, layout.crop)?;
    let [x, y, w, h] = rectangle(&layout, kept);
    let scale = (w / kept.0, h / kept.1);
    let [left, top, right, bottom] = layout.crop.map(f64::from);
    let near_x = if layout.scale.0 < 0.0 { right } else { left };
    let near_y = if layout.scale.1 < 0.0 { bottom } else { top };
    let pos = turned(&layout, x - near_x * scale.0, y - near_y * scale.1);
    let size = (f64::from(source.0) * scale.0, f64::from(source.1) * scale.1);
    Some(Layout {
        rotation: layout.rotation,
        scale: (layout.scale.0.signum(), layout.scale.1.signum()),
        ..boxed(pos, size, Fit::Stretch)
    })
}

/// Where `item`'s `source` pixels lie on the canvas of `placement`; see
/// [`crate::Engine::source_place`].
pub(crate) fn source_place(
    item: &SceneItem,
    placement: &Placement,
    source: (u32, u32),
) -> Option<SourcePlace> {
    let layout = uncropped_layout(item, placement, source)?;
    let (width, height) = layout.bounds?.size;
    let far = |length: f64, sign: f64| if sign < 0.0 { length } else { 0.0 };
    let origin = turned(
        &layout,
        far(width, layout.scale.0),
        far(height, layout.scale.1),
    );
    let (sin, cos) = layout.rotation.to_radians().sin_cos();
    let across = layout.scale.0 * width / f64::from(source.0);
    let down = layout.scale.1 * height / f64::from(source.1);
    Some(SourcePlace {
        origin,
        across: (across * cos, across * sin),
        down: (-down * sin, down * cos),
    })
}

/// The canvas pixel `(dx, dy)` away from `layout.pos` before the rotation.
fn turned(layout: &Layout, dx: f64, dy: f64) -> (f64, f64) {
    let (sin, cos) = layout.rotation.to_radians().sin_cos();
    // y points down, so this turns clockwise on screen.
    (
        layout.pos.0 + dx * cos - dy * sin,
        layout.pos.1 + dx * sin + dy * cos,
    )
}

/// Where a source of `source` pixels lands with `layout`. `None` when nothing of it shows.
// shortcut: a mirrored item is mirrored in place, where the format mirrors it around `pos`; and
// the scale filter and blend mode of an imported item are not applied (bilinear, alpha blend).
pub(crate) fn place(layout: &Layout, source: (u32, u32)) -> Option<Placed> {
    let visible = cropped(source, layout.crop)?;
    let [left, top, right, bottom] = layout.crop.map(f64::from);
    let (source_width, source_height) = (f64::from(source.0), f64::from(source.1));
    let mut uv = [
        left / source_width,
        top / source_height,
        (source_width - right) / source_width,
        (source_height - bottom) / source_height,
    ];

    let [mut x, mut y, mut w, mut h] = rectangle(layout, visible);
    if let Some(bounds) = layout.bounds.filter(|bounds| bounds.crop) {
        let (box_width, box_height) = bounds.size;
        let origin = anchor(layout.alignment, box_width, box_height);
        (x, y) = (x + origin.0, y + origin.1);
        let [u0, v0, u1, v1] = &mut uv;
        clip(&mut x, &mut w, box_width, (u0, u1));
        clip(&mut y, &mut h, box_height, (v0, v1));
        (x, y) = (x - origin.0, y - origin.1);
    }
    if !(w > 0.0 && h > 0.0) {
        return None;
    }
    if layout.scale.0 < 0.0 {
        uv.swap(0, 2);
    }
    if layout.scale.1 < 0.0 {
        uv.swap(1, 3);
    }

    let corners = [(x, y), (x + w, y), (x + w, y + h), (x, y + h)];
    Some(Placed {
        corners: corners.map(|(dx, dy)| {
            let (x, y) = turned(layout, dx, dy);
            [x as f32, y as f32]
        }),
        uv: uv.map(|part| part as f32),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn boxed(fit: Fit, size: (f64, f64)) -> Layout {
        Layout {
            pos: (100.0, 50.0),
            rotation: 0.0,
            scale: (1.0, 1.0),
            alignment: 5,
            bounds: Some(Bounds {
                fit,
                size,
                alignment: 0,
                crop: false,
            }),
            crop: [0; 4],
            shape: Shape::default(),
        }
    }

    fn close(placed: Placed, corners: [[f32; 2]; 4], uv: [f32; 4]) {
        let near = |a: f32, b: f32| (a - b).abs() < 1e-3;
        let all = placed
            .corners
            .iter()
            .flatten()
            .zip(corners.iter().flatten());
        assert!(all.clone().all(|(a, b)| near(*a, *b)), "{placed:?}");
        assert!(
            placed.uv.iter().zip(uv).all(|(a, b)| near(*a, b)),
            "{placed:?}"
        );
    }

    const WHOLE: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

    #[test]
    fn a_picture_is_fitted_into_its_box_and_centred_there() {
        // 16:9 into a square box: the full width, and bars above and below.
        let placed = place(&boxed(Fit::Contain, (800.0, 800.0)), (1920, 1080)).unwrap();
        let (top, bottom) = (50.0 + 175.0, 50.0 + 625.0);
        close(
            placed,
            [[100.0, top], [900.0, top], [900.0, bottom], [100.0, bottom]],
            WHOLE,
        );
        // Stretched, it is the box.
        let placed = place(&boxed(Fit::Stretch, (800.0, 800.0)), (1920, 1080)).unwrap();
        close(
            placed,
            [[100.0, 50.0], [900.0, 50.0], [900.0, 850.0], [100.0, 850.0]],
            WHOLE,
        );
        // Never scaled up.
        let placed = place(&boxed(Fit::MaxOnly, (800.0, 800.0)), (400, 200)).unwrap();
        close(
            placed,
            [
                [300.0, 350.0],
                [700.0, 350.0],
                [700.0, 550.0],
                [300.0, 550.0],
            ],
            WHOLE,
        );
    }

    #[test]
    fn a_covering_picture_overflows_its_box_unless_the_box_crops() {
        let mut layout = boxed(Fit::Cover, (800.0, 800.0));
        // Scaled to the box's height: 1422 wide, 311 over on each side.
        let placed = place(&layout, (1920, 1080)).unwrap();
        let over = (800.0 * 16.0 / 9.0 - 800.0) / 2.0;
        assert!((placed.corners[0][0] - (100.0 - over)).abs() < 1e-2);
        assert_eq!(placed.uv, WHOLE);

        layout.bounds.as_mut().unwrap().crop = true;
        let placed = place(&layout, (1920, 1080)).unwrap();
        // The box exactly, showing the middle 9/16 of the width.
        let side = (1.0 - 9.0 / 16.0) / 2.0;
        close(
            placed,
            [[100.0, 50.0], [900.0, 50.0], [900.0, 850.0], [100.0, 850.0]],
            [side, 0.0, 1.0 - side, 1.0],
        );
    }

    #[test]
    fn a_flipped_box_mirrors_the_source_inside_it_on_both_canvases_and_stays_put() {
        let transform = crate::Transform {
            x: 100.0,
            y: 50.0,
            rotation: 0.0,
            sizing: Sizing::Box {
                width: 400.0,
                height: 400.0,
                fit: Fit::Contain,
            },
            flip_horizontal: false,
            flip_vertical: false,
        };
        // A scale saved flipped: the model's flags, not these signs, say whether it is.
        let raw = json!({ "scale": { "x": -1.0, "y": -1.0 } });
        let mut item = item(transform, raw);
        let corners = [
            [100.0, 137.5],
            [500.0, 137.5],
            [500.0, 362.5],
            [100.0, 362.5],
        ];
        // The same rectangle, read from right to left, from bottom to top, or both.
        for (horizontal, vertical, uv) in [
            (false, false, WHOLE),
            (true, false, [1.0, 0.0, 0.0, 1.0]),
            (false, true, [0.0, 1.0, 1.0, 0.0]),
            (true, true, [1.0, 1.0, 0.0, 0.0]),
        ] {
            let transform = &mut item.horizontal.transform;
            (transform.flip_horizontal, transform.flip_vertical) = (horizontal, vertical);
            item.vertical = Some(item.horizontal);
            for placement in [item.horizontal, item.vertical.unwrap()] {
                let placed = place(&layout(&item, &placement), (1920, 1080)).unwrap();
                close(placed, corners, uv);
            }
        }
    }

    /// An item placed with `transform` on both canvases; `raw` is its entry in the file.
    fn item(transform: Transform, raw: Value) -> SceneItem {
        let placement = Placement {
            visible: true,
            transform,
        };
        SceneItem {
            id: crate::ItemId(1),
            source: SourceId(1),
            locked: false,
            horizontal: placement,
            vertical: Some(placement),
            folder: None,
            shape: Shape::default(),
            crop: Crop::default(),
            raw: raw.as_object().cloned().unwrap(),
        }
    }

    /// Where the source pixel `(x, y)` of a picture of `source` pixels lands on the canvas.
    fn lands(item: &SceneItem, source: (u32, u32), (x, y): (f32, f32)) -> [f32; 2] {
        let placed = place(&layout(item, &item.horizontal), source).expect("something shows");
        let [u0, v0, u1, v1] = placed.uv;
        let across = (x / source.0 as f32 - u0) / (u1 - u0);
        let down = (y / source.1 as f32 - v0) / (v1 - v0);
        let [origin, right, _, bottom] = placed.corners;
        std::array::from_fn(|axis| {
            origin[axis]
                + across * (right[axis] - origin[axis])
                + down * (bottom[axis] - origin[axis])
        })
    }

    #[test]
    fn what_a_crop_leaves_stays_where_it_is_and_as_large_as_it_is() {
        let source = (1920, 1080);
        let plain = Transform {
            x: 300.0,
            y: 200.0,
            rotation: 0.0,
            sizing: Sizing::Scale { x: 0.5, y: 0.25 },
            flip_horizontal: false,
            flip_vertical: false,
        };
        let boxed = |fit| Sizing::Box {
            width: 800.0,
            height: 700.0,
            fit,
        };
        let fits = [
            Fit::Stretch,
            Fit::Contain,
            Fit::Cover,
            Fit::Width,
            Fit::Height,
            Fit::MaxOnly,
        ];
        let mirrored = Sizing::Scale { x: -0.5, y: -0.25 };
        let sizings = fits.map(boxed).into_iter().chain([plain.sizing, mirrored]);
        // Top left, and bottom right with the picture at the right of its box.
        let aligned = [json!({}), json!({ "align": 10, "bounds_align": 2 })];
        let crops = [
            Crop {
                left: 200,
                top: 100,
                right: 0,
                bottom: 40,
            },
            // From there: less on one side, more on another.
            Crop {
                left: 50,
                top: 100,
                right: 300,
                bottom: 0,
            },
            Crop::default(),
        ];
        for sizing in sizings {
            let scaled = matches!(sizing, Sizing::Scale { .. });
            for (rotation, flip) in [(0.0, false), (0.0, true), (30.0, false), (200.0, true)] {
                for raw in &aligned {
                    let transform = Transform {
                        rotation,
                        sizing,
                        flip_horizontal: flip && !scaled,
                        flip_vertical: flip && !scaled,
                        ..plain
                    };
                    let mut item = item(transform, raw.clone());
                    let points = [(400.0, 300.0), (1500.0, 900.0)];
                    let before = points.map(|point| lands(&item, source, point));
                    for crop in crops {
                        keep_place(&mut item, crop, source);
                        item.crop = crop;
                        // The place of the source says the same of every pixel, cut or not.
                        let place = source_place(&item, &item.horizontal, source).unwrap();
                        for ((x, y), landed) in points.into_iter().zip(before) {
                            let point = (f64::from(x), f64::from(y));
                            let at = place.on_canvas(point);
                            let back = place.in_source(at);
                            assert!((back.0 - point.0).hypot(back.1 - point.1) < 0.01);
                            let [x, y] = landed.map(f64::from);
                            let off = (at.0 - x).hypot(at.1 - y);
                            assert!(off < 0.01, "{transform:?} {raw} {crop:?}: off by {off}");
                        }
                        assert_eq!(Some(item.horizontal), item.vertical);
                        let after = points.map(|point| lands(&item, source, point));
                        let moved = before.iter().flatten().zip(after.iter().flatten());
                        let most = moved.map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
                        assert!(most < 0.01, "{transform:?} {raw} {crop:?}: moved by {most}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_crop_takes_the_bars_off_a_box_and_leaves_one_that_cuts_its_picture() {
        let source = (1920, 1080);
        let sizing = |fit| Sizing::Box {
            width: 960.0,
            height: 960.0,
            fit,
        };
        let transform = |fit| Transform {
            x: 0.0,
            y: 0.0,
            rotation: 0.0,
            sizing: sizing(fit),
            flip_horizontal: false,
            flip_vertical: false,
        };
        let crop = Crop {
            left: 480,
            ..Crop::default()
        };
        // Half size in its box, 210 above and below: a quarter off the left leaves 720 × 540.
        let mut contained = item(transform(Fit::Contain), json!({}));
        keep_place(&mut contained, crop, source);
        let placed = contained.horizontal.transform;
        assert_eq!((placed.x, placed.y), (240.0, 210.0));
        let left = Sizing::Box {
            width: 720.0,
            height: 540.0,
            fit: Fit::Contain,
        };
        assert_eq!(placed.sizing, left);

        // A box that hides what overflows it: its place says what may show.
        let mut covered = item(transform(Fit::Cover), json!({ "bounds_crop": true }));
        keep_place(&mut covered, crop, source);
        assert_eq!(covered.horizontal.transform, transform(Fit::Cover));
        // A crop of all of it has no place to keep.
        let all = Crop {
            left: 1920,
            ..Crop::default()
        };
        keep_place(&mut contained, all, source);
        assert_eq!(contained.horizontal.transform, placed);
    }

    #[test]
    fn a_source_alone_is_fitted_into_any_shape_of_view() {
        let view = CanvasSize {
            width: 300,
            height: 300,
        };
        let picture = alone(SourceId(7), view);
        assert_eq!((picture.size, picture.layers.len()), (view, 1));
        assert_eq!(picture.layers[0].source, SourceId(7));
        let placed = place(&picture.layers[0].layout, (640, 320)).unwrap();
        let (top, bottom) = (75.0, 225.0);
        close(
            placed,
            [[0.0, top], [300.0, top], [300.0, bottom], [0.0, bottom]],
            WHOLE,
        );
    }

    #[test]
    fn without_a_box_the_source_size_times_the_scale_hangs_on_its_alignment() {
        let mut layout = Layout {
            bounds: None,
            scale: (0.5, 0.5),
            ..boxed(Fit::Stretch, (0.0, 0.0))
        };
        let placed = place(&layout, (1920, 1080)).unwrap();
        close(
            placed,
            [
                [100.0, 50.0],
                [1060.0, 50.0],
                [1060.0, 590.0],
                [100.0, 590.0],
            ],
            WHOLE,
        );
        // Centred on its position, and mirrored.
        layout.alignment = 0;
        layout.scale = (-0.5, 0.5);
        let placed = place(&layout, (1920, 1080)).unwrap();
        close(
            placed,
            [
                [-380.0, -220.0],
                [580.0, -220.0],
                [580.0, 320.0],
                [-380.0, 320.0],
            ],
            [1.0, 0.0, 0.0, 1.0],
        );
    }

    #[test]
    fn the_vertical_canvas_laid_out_from_the_horizontal_one_fits_or_splits_it() {
        let dir =
            std::env::temp_dir().join(format!("streamgg-compose-vertical-{}", std::process::id()));
        let mut engine = crate::Engine::open(dir.join("collections"), |_| {}).unwrap();
        engine.set_vertical_canvas(true);
        let scene = engine.program_scene();
        let camera = crate::NewSource {
            kind: SourceKind::Camera,
            name: "Camera".into(),
            settings: Settings::new(),
            tipgg_widget: None,
        };
        let camera = engine.create_source(Some(scene), camera).unwrap();
        let uuid = engine
            .sources()
            .iter()
            .find(|s| s.id == camera)
            .unwrap()
            .uuid
            .clone();
        let vertical = |layout: VerticalLayout| {
            frame_spec(&engine.doc, 30, &layout, &|_| true)
                .vertical
                .expect("the vertical canvas is on")
        };

        // The whole 1920 × 1080 picture across the 1080 pixels' width, in the middle.
        let blurred = vertical(VerticalLayout::Blurred);
        assert!(blurred.blurred);
        assert_eq!(blurred.layers.len(), 1);
        assert_eq!(blurred.layers[0].source, HORIZONTAL);
        let placed = place(&blurred.layers[0].layout, (1920, 1080)).unwrap();
        let (top, bottom) = (656.25, 656.25 + 607.5);
        close(
            placed,
            [[0.0, top], [1080.0, top], [1080.0, bottom], [0.0, bottom]],
            WHOLE,
        );

        // The horizontal picture's middle in the top half, the camera filling the bottom one.
        let split = vertical(VerticalLayout::Split { camera: Some(uuid) });
        assert!(!split.blurred);
        let sources: Vec<SourceId> = split.layers.iter().map(|layer| layer.source).collect();
        assert_eq!(sources, [HORIZONTAL, camera]);
        let placed = place(&split.layers[0].layout, (1920, 1080)).unwrap();
        let shown = 1080.0 / (1920.0 * 960.0 / 1080.0);
        close(
            placed,
            [[0.0, 0.0], [1080.0, 0.0], [1080.0, 960.0], [0.0, 960.0]],
            [0.5 - shown / 2.0, 0.0, 0.5 + shown / 2.0, 1.0],
        );
        let placed = place(&split.layers[1].layout, (1280, 720)).unwrap();
        assert_eq!(placed.corners[0], [0.0, 960.0]);
        assert_eq!(placed.corners[2], [1080.0, 1920.0]);
        // A camera that is not in the collection leaves the bottom half empty.
        let without = vertical(VerticalLayout::Split {
            camera: Some("gone".into()),
        });
        assert_eq!(without.layers.len(), 1);
        // The scenes' own layout has no horizontal canvas in it.
        let own = vertical(VerticalLayout::Scenes);
        assert!(!own.blurred && own.layers.iter().all(|layer| layer.source != HORIZONTAL));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_fade_blends_exactly_its_frames_and_eases_in_and_out() {
        // 500 ms at 30 frames a second: 15 blended frames.
        let fade = Fade::new(100, 500, 30).unwrap();
        assert_eq!(fade.frames, 15);
        let weights: Vec<f32> = (100..116).filter_map(|tick| fade.weight(tick)).collect();
        assert_eq!(weights.len(), 15);
        assert!(weights.iter().all(|weight| *weight > 0.0 && *weight < 1.0));
        assert!(weights.windows(2).all(|pair| pair[0] < pair[1]));
        // The middle frame is half and half; the ends move slowest.
        assert!((weights[7] - 0.5).abs() < 1e-6);
        assert!(weights[1] - weights[0] < weights[8] - weights[7]);
        assert_eq!(
            fade.weight(115),
            None,
            "the frame after is the new scene alone"
        );
        // Less than a frame is a cut.
        assert_eq!(Fade::new(0, 10, 60), None);
        assert_eq!(Fade::new(0, 0, 60), None);
    }

    #[test]
    fn a_new_scene_fades_and_one_during_a_fade_starts_from_the_held_picture() {
        let spec = |scene: u32, fade_ms: u32| FrameSpec {
            fps: 60,
            sources: Vec::new(),
            keep_active: Vec::new(),
            program: Picture {
                size: CanvasSize {
                    width: 16,
                    height: 9,
                },
                layers: Vec::new(),
                blurred: false,
            },
            edit: None,
            vertical: None,
            vertical_program: None,
            uncropped: None,
            shaped: None,
            program_scene: SceneId(scene),
            fade_ms,
            filters: HashMap::new(),
            stinger: None,
        };
        let fade = Fade {
            start: 7,
            frames: 30,
        };
        assert_eq!(switch(&spec(1, 500), &spec(1, 500), 7, true), Switch::Stay);
        assert_eq!(
            switch(&spec(1, 500), &spec(2, 500), 7, false),
            Switch::Fade { fade, hold: false }
        );
        assert_eq!(
            switch(&spec(1, 500), &spec(2, 500), 7, true),
            Switch::Fade { fade, hold: true }
        );
        assert_eq!(switch(&spec(1, 500), &spec(2, 0), 7, true), Switch::Cut);

        // A stinger with a video plays it whatever ran before; the same scene stays.
        let stinging = |scene: u32| FrameSpec {
            stinger: stinger(&stinger_transition(json!({ "path": "/s.webm" })), 60),
            ..spec(scene, 500)
        };
        assert_eq!(
            switch(&spec(1, 500), &stinging(2), 7, true),
            Switch::Stinger
        );
        assert_eq!(switch(&spec(1, 500), &stinging(1), 7, true), Switch::Stay);
    }

    fn stinger_transition(settings: serde_json::Value) -> crate::Transition {
        crate::Transition {
            kind: TransitionKind::Stinger,
            duration_ms: 300,
            settings: settings.as_object().cloned().unwrap(),
        }
    }

    #[test]
    fn a_stinger_plays_its_file_once_and_changes_scene_at_its_point_or_fades_without_one() {
        let at = |settings| stinger(&stinger_transition(settings), 50);
        let played = at(json!({ "path": " /s.webm ", "transition_point": 400 })).unwrap();
        assert_eq!(played.point_nanos, 400_000_000);
        assert_eq!(played.source.id, STINGER);
        assert_eq!(played.source.obs_id, "ffmpeg_source");
        assert_eq!(played.source.settings["local_file"], "/s.webm");
        assert_eq!(played.source.settings["looping"], false);
        // A point in frames, counted at the canvas's rate; none is the start.
        let frames =
            json!({ "path": "/s.webm", "transition_point": 10, "transition_point_type": 1 });
        assert_eq!(at(frames).unwrap().point_nanos, 200_000_000);
        assert_eq!(at(json!({ "path": "/s.webm" })).unwrap().point_nanos, 0);
        // Without a file, or for another kind, there is no stinger: it fades.
        assert_eq!(at(json!({ "path": "  " })), None);
        assert_eq!(at(json!({})), None);
        let fade = crate::Transition {
            kind: TransitionKind::Fade,
            ..stinger_transition(json!({ "path": "/s.webm" }))
        };
        assert_eq!(stinger(&fade, 50), None);
    }

    #[test]
    fn crop_takes_source_pixels_and_rotation_turns_clockwise_around_the_position() {
        let mut layout = Layout {
            bounds: None,
            crop: [192, 0, 0, 108],
            ..boxed(Fit::Stretch, (0.0, 0.0))
        };
        let placed = place(&layout, (1920, 1080)).unwrap();
        assert_eq!(placed.corners[2], [100.0 + 1728.0, 50.0 + 972.0]);
        close(placed, placed.corners, [0.1, 0.0, 1.0, 0.9]);

        layout.crop = [0; 4];
        layout.rotation = 90.0;
        let placed = place(&layout, (200, 100)).unwrap();
        // The top edge now runs down from the position; the picture extends to its left.
        close(
            placed,
            [[100.0, 50.0], [100.0, 250.0], [0.0, 250.0], [0.0, 50.0]],
            WHOLE,
        );

        // Nothing is left of a source cropped away, and an empty box shows nothing.
        layout.crop = [100, 0, 100, 0];
        assert_eq!(place(&layout, (200, 100)), None);
        assert_eq!(place(&boxed(Fit::Contain, (0.0, 100.0)), (200, 100)), None);
    }
}
