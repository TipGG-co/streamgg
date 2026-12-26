//! View state the Studio's parts share: the selected item, what is
//! being renamed or removed, the open popups, collapsed folders, the vertical layout's view and the
//! undo history. The items themselves belong to the engine: ids here may go stale, and readers
//! look them up in the mirror and treat a stale id as nothing.

use std::collections::HashSet;

use gpui::SharedString;

use streamgg_engine::{
    CanvasKind, FolderId, ItemId, Placement, Scene, SceneId, SceneItem, Sizing, Source, SourceKind,
};

use super::Page;
use super::crop::Cropping;
use super::history::History;
use super::source_file::draws_nothing;
use crate::state::SceneMirror;

/// The vertical layout's view switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VerticalView {
    #[default]
    Both,
    Horizontal,
    Vertical,
}

#[derive(Default)]
pub struct StudioUi {
    /// How far the canvas and the docks are scrolled, where a narrow window stacks them.
    pub column: gpui::ScrollHandle,
    pub selection: Option<(SceneId, ItemId)>,
    /// The item whose removal waits for confirmation.
    pub removing: Option<(SceneId, ItemId)>,
    /// The source row whose name is being edited.
    pub renaming: Option<ItemId>,
    /// The dialog about the selected item: its properties, `Some(true)` for its video filters.
    pub properties: Option<bool>,
    /// The canvas whose menu asked for that dialog; `None` is the edited one. The dialog takes it.
    pub properties_canvas: Option<CanvasKind>,
    /// Where the properties popup was last left in the Studio area; `None` centres it.
    pub properties_at: Option<gpui::Point<gpui::Pixels>>,
    /// The size the properties popup was last resized to; `None` is its first size.
    pub properties_size: Option<gpui::Size<gpui::Pixels>>,
    /// The add-source popup.
    pub adding: bool,
    /// The kind that popup starts on; the popup takes it.
    pub adding_kind: Option<SourceKind>,
    /// Collapsed folders. View state only: every folder opens expanded after a restart.
    pub collapsed: HashSet<(SceneId, FolderId)>,
    pub vertical_view: VerticalView,
    /// The item in crop mode; only `crop` starts and ends it.
    pub cropping: Option<Cropping>,
    pub history: History,
    /// Why the last action on a source (its menu, the canvas, undo) failed, in words.
    pub error: Option<SharedString>,
}

impl StudioUi {
    pub fn select(&mut self, selection: Option<(SceneId, ItemId)>) {
        self.selection = selection;
    }

    /// The canvas the Studio edits on `page`: where both canvases show (the main Studio and the
    /// vertical layout with `dual` output on) the vertical one, unless only the horizontal canvas
    /// is shown; otherwise the horizontal one.
    pub fn edited_canvas(&self, page: Page, dual: bool) -> CanvasKind {
        let both = dual && matches!(page, Page::Main | Page::Vertical);
        if both && self.vertical_view != VerticalView::Horizontal {
            CanvasKind::Vertical
        } else {
            CanvasKind::Horizontal
        }
    }
}

/// The scene the Studio edits: the preview scene in studio mode, otherwise the program scene.
pub fn working_scene(mirror: &SceneMirror) -> Option<&Scene> {
    let id = mirror
        .studio
        .preview_scene
        .unwrap_or(mirror.studio.program_scene);
    mirror.scenes.iter().find(|scene| scene.id == id)
}

/// The selected item, only while it still exists in the working scene.
pub fn selected<'a>(
    mirror: &'a SceneMirror,
    ui: &StudioUi,
) -> Option<(&'a Scene, &'a SceneItem, &'a Source)> {
    let (scene_id, item_id) = ui.selection?;
    let scene = working_scene(mirror).filter(|scene| scene.id == scene_id)?;
    let item = scene.items.iter().find(|item| item.id == item_id)?;
    let source = mirror
        .sources
        .iter()
        .find(|source| source.id == item.source)?;
    Some((scene, item, source))
}

/// Where `item` sits on `canvas`; an item not yet placed on the vertical canvas has no place.
pub fn placement(item: &SceneItem, canvas: CanvasKind) -> Option<&Placement> {
    match canvas {
        CanvasKind::Horizontal => Some(&item.horizontal),
        CanvasKind::Vertical => item.vertical.as_ref(),
    }
}

/// Whether `item` shows on `canvas`.
pub fn shown_on(item: &SceneItem, canvas: CanvasKind) -> bool {
    placement(item, canvas).is_some_and(|placement| placement.visible)
}

/// The front-most item of `scene` under (`x`, `y`) canvas pixels that a press on `canvas` may
/// select: shown there, unlocked, and drawn (not audio only, not a source the engine cannot run).
/// An item hits on its box, turned the way the engine turns it: clockwise around its top-left.
pub fn item_at(
    mirror: &SceneMirror,
    scene: &Scene,
    canvas: CanvasKind,
    x: f64,
    y: f64,
) -> Option<ItemId> {
    let hit = |item: &&SceneItem| {
        let Some(placement) = placement(item, canvas).filter(|placement| placement.visible) else {
            return false;
        };
        let Some(source) = mirror
            .sources
            .iter()
            .find(|source| source.id == item.source)
        else {
            return false;
        };
        if item.locked
            || draws_nothing(source.kind, &source.settings)
            || mirror.unavailable_sources.contains(&source.id)
        {
            return false;
        }
        let transform = placement.transform;
        // shortcut: an item sized by its source has no known box in the UI, so only the Sources
        // list selects it; upgrade once the media backend reports source sizes.
        let Sizing::Box { width, height, .. } = transform.sizing else {
            return false;
        };
        let (sin, cos) = (-transform.rotation).to_radians().sin_cos();
        let (dx, dy) = (x - transform.x, y - transform.y);
        let u = dx * cos - dy * sin;
        let v = dx * sin + dy * cos;
        u >= 0. && v >= 0. && u <= width && v <= height
    };
    scene.items.iter().find(hit).map(|item| item.id)
}

#[cfg(test)]
mod tests {
    use streamgg_engine::{
        CanvasKind, Engine, Fit, NewSource, Settings, Sizing, SourceKind, Transform,
    };

    use super::item_at;
    use crate::state::SceneMirror;

    #[test]
    fn hits_the_front_most_unlocked_box_turned_as_the_engine_turns_it() {
        let dir = std::env::temp_dir().join(format!("streamgg-app-hit-{}", std::process::id()));
        let mut engine = Engine::open(&dir, |_| {}).expect("the engine opens");
        let scene = engine.program_scene();
        let new = |name: &str, kind| NewSource {
            kind,
            name: name.into(),
            settings: Settings::new(),
            tipgg_widget: None,
        };
        engine
            .create_source(Some(scene), new("Back", SourceKind::Color))
            .unwrap();
        engine
            .create_source(Some(scene), new("Front", SourceKind::Color))
            .unwrap();
        engine
            .create_source(Some(scene), new("Mic", SourceKind::AudioInput))
            .unwrap();
        let items = engine
            .scenes()
            .iter()
            .find(|s| s.id == scene)
            .unwrap()
            .items
            .clone();
        let (mic, front, back) = (items[0].id, items[1].id, items[2].id);
        let place = |x, y, width, height, rotation| Transform {
            x,
            y,
            rotation,
            sizing: Sizing::Box {
                width,
                height,
                fit: Fit::Stretch,
            },
            flip_horizontal: false,
            flip_vertical: false,
        };
        engine
            .set_item_transform(
                scene,
                back,
                CanvasKind::Horizontal,
                place(0., 0., 1920., 1080., 0.),
            )
            .unwrap();
        engine
            .set_item_transform(
                scene,
                front,
                CanvasKind::Horizontal,
                place(100., 100., 200., 100., 90.),
            )
            .unwrap();
        let _ = mic;
        let at = |engine: &Engine, x, y| {
            let mirror = SceneMirror::new(&engine.snapshot());
            let scene = mirror
                .scenes
                .iter()
                .find(|s| s.id == scene)
                .unwrap()
                .clone();
            item_at(&mirror, &scene, CanvasKind::Horizontal, x, y)
        };
        // Turned a quarter clockwise, the front box covers x 0..100 and y 100..300.
        assert_eq!(at(&engine, 50., 200.), Some(front));
        assert_eq!(at(&engine, 150., 120.), Some(back));
        // A locked item lets the press through to what is behind it; nothing is outside.
        engine.set_item_locked(scene, front, true).unwrap();
        assert_eq!(at(&engine, 50., 200.), Some(back));
        assert_eq!(at(&engine, 5000., 5000.), None);
        let _ = std::fs::remove_dir_all(dir);
    }
}
