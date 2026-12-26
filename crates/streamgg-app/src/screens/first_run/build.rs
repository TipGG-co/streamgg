//! The starting layouts of first run and how they are built: scenes, then each
//! source created in the first scene that holds it and added to the others, placed in canvas
//! pixels, then the picked TipGG widgets in the main scene, each at its own size and centred as Add
//! source places one. It goes through the engine's own operations, so the engine stays the source
//! of truth.

use streamgg_engine::{
    CanvasKind, CanvasSize, Engine, Error, Fit, NewSource, SceneId, Sizing, SourceId, SourceKind,
    TipggWidget, Transform,
};

use crate::services::tipgg_widgets::placement;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutId {
    Game,
    Chat,
    Phone,
    Blank,
}

#[cfg(test)]
pub const LAYOUTS: [LayoutId; 4] = [
    LayoutId::Game,
    LayoutId::Chat,
    LayoutId::Phone,
    LayoutId::Blank,
];

impl LayoutId {
    pub fn key(self) -> &'static str {
        match self {
            Self::Game => "game",
            Self::Chat => "chat",
            Self::Phone => "phone",
            Self::Blank => "blank",
        }
    }
}

/// A box as fractions of the canvas, so one definition serves the preview drawing and the real
/// canvas size.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Boxed {
    pub l: f64,
    pub t: f64,
    pub w: f64,
    pub h: f64,
}

const FULL: Boxed = Boxed {
    l: 0.,
    t: 0.,
    w: 1.,
    h: 1.,
};
const CORNER_CAM: Boxed = Boxed {
    l: 0.03,
    t: 0.62,
    w: 0.24,
    h: 0.26,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKey {
    Game,
    Camera,
    Phone,
}

impl SourceKey {
    pub fn kind(self) -> SourceKind {
        match self {
            Self::Game => SourceKind::Game,
            Self::Camera => SourceKind::Camera,
            Self::Phone => SourceKind::Window,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Game => "game",
            Self::Camera => "camera",
            Self::Phone => "phone",
        }
    }

    /// The i18n key of the source's name under `firstRun.layout.names`.
    fn name_key(self) -> &'static str {
        match self {
            Self::Phone => "phoneScreen",
            other => other.key(),
        }
    }
}

type Item = (SourceKey, Boxed);

/// A scene to build: its name key under `firstRun.layout.names` and what it holds.
pub struct ScenePlan {
    pub key: &'static str,
    pub items: Vec<Item>,
}

fn scene(key: &'static str, items: &[Item]) -> ScenePlan {
    ScenePlan {
        key,
        items: items.to_vec(),
    }
}

/// The scenes of a layout and what each holds. The first scene with items is the main one.
pub fn plan(id: LayoutId) -> Vec<ScenePlan> {
    let ends = || [scene("brb", &[]), scene("ending", &[])];
    match id {
        LayoutId::Game => [
            scene("starting", &[]),
            scene(
                "gameplay",
                &[(SourceKey::Game, FULL), (SourceKey::Camera, CORNER_CAM)],
            ),
            scene("cameraOnly", &[(SourceKey::Camera, FULL)]),
        ]
        .into_iter()
        .chain(ends())
        .collect(),
        LayoutId::Chat => [
            scene("starting", &[]),
            scene("chatting", &[(SourceKey::Camera, FULL)]),
        ]
        .into_iter()
        .chain(ends())
        .collect(),
        LayoutId::Phone => [
            scene("starting", &[]),
            scene(
                "phoneGame",
                &[
                    (
                        SourceKey::Phone,
                        Boxed {
                            l: 0.36,
                            t: 0.03,
                            w: 0.28,
                            h: 0.94,
                        },
                    ),
                    (
                        SourceKey::Camera,
                        Boxed {
                            l: 0.03,
                            t: 0.55,
                            w: 0.28,
                            h: 0.34,
                        },
                    ),
                ],
            ),
        ]
        .into_iter()
        .chain(ends())
        .collect(),
        LayoutId::Blank => vec![scene("scene", &[])],
    }
}

/// What the layout card draws: its sources, back to front, each once.
pub fn preview_boxes(id: LayoutId) -> Vec<Item> {
    let mut seen: Vec<Item> = Vec::new();
    for item in plan(id).into_iter().flat_map(|scene| scene.items) {
        if !seen.iter().any(|(source, _)| *source == item.0) {
            seen.push(item);
        }
    }
    seen
}

/// A TipGG widget of the account to place: its TipGG id and frame, the engine's widget and the
/// source name to use.
#[derive(Debug, Clone, PartialEq)]
pub struct WidgetPick {
    pub id: String,
    pub frame: Option<(u32, u32)>,
    pub widget: TipggWidget,
    pub name: String,
}

/// The name the engine gives the one scene of a collection it creates itself (`Engine::start`).
const ENGINE_SCENE_NAME: &str = "Scene";

/// The engine's own first scene while nobody has touched it: the only scene, empty, not renamed,
/// and no sources.
fn default_scene(engine: &Engine) -> Option<SceneId> {
    match engine.scenes() {
        [only]
            if engine.sources().is_empty()
                && only.items.is_empty()
                && only.name == ENGINE_SCENE_NAME =>
        {
            Some(only.id)
        }
        _ => None,
    }
}

/// `base`, or `base 2`, `base 3`, … when the name is taken.
fn unique(base: &str, taken: &[String]) -> String {
    crate::components::unique_name(base, taken.iter().map(String::as_str))
}

/// Builds a starting layout through the engine. The engine's untouched default scene becomes the
/// layout's first scene instead of staying beside it. Names are made unique against what exists; a
/// retry after a failure therefore adds numbered copies. `name` words a scene or source key. The
/// error that stopped it leaves what was built so far.
pub fn build_layout(
    engine: &mut Engine,
    id: LayoutId,
    canvas: CanvasSize,
    name: &dyn Fn(&str) -> String,
    widgets: &[WidgetPick],
) -> Result<(), Error> {
    let spare = default_scene(engine);
    let mut used: Vec<String> = engine
        .scenes()
        .iter()
        .map(|scene| (scene.id, scene.name.clone()))
        .filter(|(scene, _)| Some(*scene) != spare)
        .map(|(_, name)| name)
        .chain(engine.sources().iter().map(|source| source.name.clone()))
        .collect();
    let mut fresh = |base: String| {
        let name = unique(&base, &used);
        used.push(name.clone());
        name
    };
    let mut sources: Vec<(SourceKey, SourceId)> = Vec::new();
    let plans = plan(id);
    let main_index = plans
        .iter()
        .position(|plan| !plan.items.is_empty())
        .unwrap_or(0);
    let mut main: Option<SceneId> = None;
    for (index, plan) in plans.iter().enumerate() {
        let scene_name = fresh(name(plan.key));
        let scene = match (index, spare) {
            (0, Some(spare)) => {
                engine.rename_scene(spare, &scene_name)?;
                spare
            }
            _ => engine.create_scene(&scene_name)?,
        };
        if index == main_index {
            main = Some(scene);
        }
        for (source, at) in &plan.items {
            let existing = sources
                .iter()
                .find(|(key, _)| key == source)
                .map(|(_, id)| *id);
            let item = match existing {
                Some(existing) => engine.add_item(scene, existing)?,
                None => {
                    let created = engine.create_source(
                        Some(scene),
                        NewSource {
                            kind: source.kind(),
                            name: fresh(name(source.name_key())),
                            settings: Default::default(),
                            tipgg_widget: None,
                        },
                    )?;
                    sources.push((*source, created));
                    engine
                        .scenes()
                        .iter()
                        .find(|each| each.id == scene)
                        .and_then(|each| each.items.iter().find(|item| item.source == created))
                        .map(|item| item.id)
                        .ok_or_else(|| {
                            Error::Invalid("the new source is not in its scene".into())
                        })?
                }
            };
            engine.set_item_transform(
                scene,
                item,
                CanvasKind::Horizontal,
                Transform {
                    x: (at.l * f64::from(canvas.width)).round(),
                    y: (at.t * f64::from(canvas.height)).round(),
                    rotation: 0.,
                    sizing: Sizing::Box {
                        width: (at.w * f64::from(canvas.width)).round(),
                        height: (at.h * f64::from(canvas.height)).round(),
                        fit: Fit::Contain,
                    },
                    flip_horizontal: false,
                    flip_vertical: false,
                },
            )?;
        }
    }
    if let Some(main) = main {
        for pick in widgets {
            let (settings, at) = placement(&pick.id, pick.frame, canvas);
            let created = engine.create_source(
                Some(main),
                NewSource {
                    kind: SourceKind::Browser,
                    name: fresh(pick.name.clone()),
                    settings,
                    tipgg_widget: Some(pick.widget),
                },
            )?;
            let Some(at) = at else { continue };
            let item = engine
                .scenes()
                .iter()
                .find(|each| each.id == main)
                .and_then(|each| each.items.iter().find(|item| item.source == created))
                .map(|item| item.id);
            if let Some(item) = item {
                engine.set_item_transform(main, item, CanvasKind::Horizontal, at)?;
            }
        }
        // The first scene is current (the reused default one) or not the main one: show the main one.
        engine.set_current_scene(main)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::services::tipgg_widgets::{FRAME_SETTING, WIDGET_ID_SETTING};
    use streamgg_engine::CanvasSize;

    use super::*;

    fn names(key: &str) -> String {
        format!("n:{key}")
    }

    fn open(name: &str) -> (Engine, std::path::PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("streamgg-layout-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        (Engine::open(&dir, |_| {}).unwrap(), dir)
    }

    const CANVAS: CanvasSize = CanvasSize {
        width: 1920,
        height: 1080,
    };

    #[test]
    fn the_game_layout_turns_the_empty_scene_into_the_first_one_and_places_the_sources() {
        let (mut engine, dir) = open("game");
        build_layout(&mut engine, LayoutId::Game, CANVAS, &names, &[]).unwrap();
        let scenes: Vec<_> = engine
            .scenes()
            .iter()
            .map(|scene| scene.name.clone())
            .collect();
        assert_eq!(
            scenes,
            [
                "n:starting",
                "n:gameplay",
                "n:cameraOnly",
                "n:brb",
                "n:ending"
            ]
        );
        let gameplay = &engine.scenes()[1];
        assert_eq!(gameplay.items.len(), 2);
        // The camera is one source in two scenes, sized by each scene's own box.
        assert_eq!(engine.sources().len(), 2);
        let camera_item = &gameplay.items[0];
        match camera_item.horizontal.transform.sizing {
            Sizing::Box { width, height, .. } => assert_eq!((width, height), (461., 281.)),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            engine.snapshot().studio.program_scene,
            gameplay.id,
            "the main scene is on show"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_retry_adds_numbered_copies_and_the_empty_canvas_is_one_scene() {
        let (mut engine, dir) = open("blank");
        build_layout(&mut engine, LayoutId::Blank, CANVAS, &names, &[]).unwrap();
        assert_eq!(engine.scenes().len(), 1);
        assert_eq!(engine.scenes()[0].name, "n:scene");
        build_layout(&mut engine, LayoutId::Blank, CANVAS, &names, &[]).unwrap();
        let scenes: Vec<_> = engine
            .scenes()
            .iter()
            .map(|scene| scene.name.clone())
            .collect();
        assert_eq!(scenes, ["n:scene", "n:scene 2"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn widgets_go_in_the_main_scene_at_their_own_size_centred() {
        let (mut engine, dir) = open("widgets");
        let pick = WidgetPick {
            id: "wgt_a".into(),
            frame: Some((640, 360)),
            widget: TipggWidget::TipAlert,
            name: "Tip Alert".into(),
        };
        build_layout(&mut engine, LayoutId::Chat, CANVAS, &names, &[pick]).unwrap();
        let chatting = engine
            .scenes()
            .iter()
            .find(|scene| scene.name == "n:chatting")
            .unwrap();
        let alert = engine
            .sources()
            .iter()
            .find(|source| source.name == "Tip Alert")
            .unwrap();
        let item = chatting
            .items
            .iter()
            .find(|item| item.source == alert.id)
            .expect("in the main scene");
        assert_eq!(
            (item.horizontal.transform.x, item.horizontal.transform.y),
            (480., 270.)
        );
        match item.horizontal.transform.sizing {
            Sizing::Box { width, height, .. } => assert_eq!((width, height), (960., 540.)),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            alert
                .settings
                .get(WIDGET_ID_SETTING)
                .and_then(|id| id.as_str()),
            Some("wgt_a")
        );
        assert_eq!(
            alert.settings.get(FRAME_SETTING).and_then(|id| id.as_str()),
            Some("widget")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn every_layout_has_a_main_scene_and_the_preview_draws_each_source_once() {
        for id in LAYOUTS {
            let scenes = plan(id);
            assert!(!scenes.is_empty());
            let boxes = preview_boxes(id);
            for (index, (source, _)) in boxes.iter().enumerate() {
                assert!(!boxes[..index].iter().any(|(other, _)| other == source));
            }
        }
        assert_eq!(preview_boxes(LayoutId::Blank).len(), 0);
        assert_eq!(preview_boxes(LayoutId::Game).len(), 2);
    }
}
