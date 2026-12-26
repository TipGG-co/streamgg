//! Undo history for canvas edits. View state only: an edit is
//! a change to an item the engine already accepted, kept so it can be sent back. Undo and redo are
//! ordinary engine calls, and the mirror follows the engine's answer.

use streamgg_engine::{CanvasKind, Crop, Engine, Error, ItemId, SceneId, Shape, Transform};

use crate::state::SceneMirror;

/// A change of an item's transform on one canvas.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Entry {
    pub scene: SceneId,
    pub item: ItemId,
    pub canvas: CanvasKind,
    pub before: Transform,
    pub after: Transform,
}

/// How an item looks and where it is: what an edit can change. In an [`Edit`], `None` is what
/// the edit left alone.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Look {
    crop: Option<Crop>,
    horizontal: Option<Transform>,
    vertical: Option<Transform>,
    shape: Option<Shape>,
    /// Its position in its scene, 0 in front.
    layer: Option<u32>,
}

impl Look {
    /// All of it, as the engine has it now.
    pub fn of(engine: &Engine, scene: SceneId, item: ItemId) -> Result<Self, Error> {
        let scenes = engine.scenes();
        let items = scenes.iter().find(|known| known.id == scene);
        let mut items = items
            .iter()
            .flat_map(|scene| scene.items.iter().enumerate());
        let (layer, item) = items
            .find(|(_, known)| known.id == item)
            .ok_or_else(|| Error::NotFound(format!("item {}", item.0)))?;
        Ok(Self {
            crop: Some(item.crop),
            horizontal: Some(item.horizontal.transform),
            vertical: item.vertical.map(|placement| placement.transform),
            shape: Some(item.shape),
            layer: Some(layer as u32),
        })
    }

    /// Whether this look has `crop`.
    pub fn crops(&self, crop: Crop) -> bool {
        self.crop == Some(crop)
    }

    /// This look with another place on a canvas and another shape, where given.
    pub fn with(
        mut self,
        transform: Option<(CanvasKind, Transform)>,
        shape: Option<Shape>,
    ) -> Self {
        match transform {
            Some((CanvasKind::Horizontal, transform)) => self.horizontal = Some(transform),
            Some((CanvasKind::Vertical, transform)) => self.vertical = Some(transform),
            None => {}
        }
        self.shape = shape.or(self.shape);
        self
    }

    /// Only what is not the same in `other`.
    fn unlike(self, other: &Self) -> Self {
        fn unlike<T: PartialEq + Copy>(this: Option<T>, other: &Option<T>) -> Option<T> {
            this.filter(|_| this != *other)
        }
        Self {
            crop: unlike(self.crop, &other.crop),
            horizontal: unlike(self.horizontal, &other.horizontal),
            vertical: unlike(self.vertical, &other.vertical),
            shape: unlike(self.shape, &other.shape),
            layer: unlike(self.layer, &other.layer),
        }
    }

    /// Gives the item this look. The crop goes first: it moves the boxes, whose own places are
    /// then put back exactly.
    pub fn apply(&self, engine: &mut Engine, scene: SceneId, item: ItemId) -> Result<(), Error> {
        if let Some(crop) = self.crop {
            engine.set_item_crop(scene, item, crop)?;
        }
        if let Some(transform) = self.horizontal {
            engine.set_item_transform(scene, item, CanvasKind::Horizontal, transform)?;
        }
        if let Some(transform) = self.vertical {
            match engine.set_item_transform(scene, item, CanvasKind::Vertical, transform) {
                // The canvas was turned off since: the rest still goes back (a crop moved the
                // box there already).
                Err(Error::VerticalCanvasDisabled)
                    if self.crop.is_some() || self.shape.is_some() => {}
                result => result?,
            }
        }
        if let Some(shape) = self.shape {
            engine.set_item_shape(scene, item, shape)?;
        }
        if let Some(layer) = self.layer {
            // Items may have been removed since.
            let scenes = engine.scenes();
            let items = scenes.iter().find(|known| known.id == scene);
            let last = items.map_or(0, |scene| scene.items.len().saturating_sub(1));
            engine.move_item(scene, item, layer.min(last as u32))?;
        }
        Ok(())
    }
}

/// One undo step.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Edit {
    pub scene: SceneId,
    pub item: ItemId,
    before: Look,
    after: Look,
}

impl Edit {
    /// What changed between two whole looks; `None` when nothing did.
    pub fn between(scene: SceneId, item: ItemId, before: Look, after: Look) -> Option<Self> {
        (before != after).then(|| Self {
            scene,
            item,
            before: before.unlike(&after),
            after: after.unlike(&before),
        })
    }
}

impl From<Entry> for Edit {
    fn from(entry: Entry) -> Self {
        let look = |transform| match entry.canvas {
            CanvasKind::Horizontal => Look {
                horizontal: Some(transform),
                ..Look::default()
            },
            CanvasKind::Vertical => Look {
                vertical: Some(transform),
                ..Look::default()
            },
        };
        Self {
            scene: entry.scene,
            item: entry.item,
            before: look(entry.before),
            after: look(entry.after),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Undo,
    Redo,
}

const LIMIT: usize = 100;

#[derive(Debug, Default)]
pub struct History {
    undo: Vec<Edit>,
    redo: Vec<Edit>,
}

impl History {
    /// Records a committed change. A new change ends the redo line.
    pub fn push(&mut self, edit: impl Into<Edit>) {
        self.undo.push(edit.into());
        if self.undo.len() > LIMIT {
            self.undo.remove(0);
        }
        self.redo.clear();
    }

    /// Records a change that carries on from the newest one (same item and canvas, starting where
    /// it ended) as part of it: arrow keys held down make one undo step, not one per repeat.
    pub fn extend(&mut self, entry: Entry) {
        let edit = Edit::from(entry);
        match self.undo.last_mut() {
            Some(last)
                if (last.scene, last.item, last.after) == (edit.scene, edit.item, edit.before) =>
            {
                last.after = edit.after;
                self.redo.clear();
            }
            _ => self.push(edit),
        }
    }

    /// Sends the newest entry of one stack back through `send` and moves it to the other stack
    /// once the engine accepts it. An entry whose item is gone or locked, or whose canvas is
    /// off, is dropped and the next one tried. A failed call keeps the entry where it was. The entry applied, or `None`.
    pub fn step(
        &mut self,
        direction: Direction,
        mirror: &SceneMirror,
        mut send: impl FnMut(&Edit, &Look) -> Result<(), Error>,
    ) -> Result<Option<Edit>, Error> {
        let (from, to) = match direction {
            Direction::Undo => (&mut self.undo, &mut self.redo),
            Direction::Redo => (&mut self.redo, &mut self.undo),
        };
        while let Some(entry) = from.last().copied() {
            let usable = mirror
                .scenes
                .iter()
                .find(|scene| scene.id == entry.scene)
                .and_then(|scene| scene.items.iter().find(|item| item.id == entry.item))
                .is_some_and(|item| !item.locked);
            if !usable {
                from.pop();
                continue;
            }
            let look = match direction {
                Direction::Undo => entry.before,
                Direction::Redo => entry.after,
            };
            let sent = send(&entry, &look);
            if matches!(sent, Err(Error::VerticalCanvasDisabled)) {
                from.pop();
                continue;
            }
            sent?;
            from.pop();
            to.push(entry);
            return Ok(Some(entry));
        }
        Ok(None)
    }

    #[cfg(test)]
    pub fn len(&self) -> (usize, usize) {
        (self.undo.len(), self.redo.len())
    }
}

#[cfg(test)]
mod tests {
    use streamgg_engine::{CanvasKind, Engine, Error, NewSource, Settings, SourceKind, Transform};

    use super::{Direction, Entry, History};
    use crate::state::SceneMirror;

    #[test]
    fn undoes_redoes_and_skips_what_it_cannot_send_back() {
        let dir = std::env::temp_dir().join(format!("streamgg-app-history-{}", std::process::id()));
        let mut engine = Engine::open(&dir, |_| {}).expect("the engine opens");
        let scene = engine.program_scene();
        let new = |name: &str| NewSource {
            kind: SourceKind::Color,
            name: name.into(),
            settings: Settings::new(),
            tipgg_widget: None,
        };
        engine.create_source(Some(scene), new("A")).unwrap();
        engine.create_source(Some(scene), new("B")).unwrap();
        let items: Vec<_> = engine
            .scenes()
            .iter()
            .find(|s| s.id == scene)
            .unwrap()
            .items
            .clone();
        let entry = |index: usize, x: f64| {
            let before = items[index].horizontal.transform;
            Entry {
                scene,
                item: items[index].id,
                canvas: CanvasKind::Horizontal,
                before,
                after: Transform { x, ..before },
            }
        };
        let mut history = History::default();
        history.push(entry(1, 10.));
        history.push(entry(0, 20.));
        engine.set_item_locked(scene, items[0].id, true).unwrap();
        let mirror = SceneMirror::new(&engine.snapshot());

        // A failed call keeps the entry; the locked item's entry is dropped for the next one.
        let failed = history.step(Direction::Undo, &mirror, |_, _| Err(Error::LastScene));
        assert!(failed.is_err());
        let mut sent = Vec::new();
        let applied = history.step(Direction::Undo, &mirror, |edit, look| {
            sent.push((edit.item, look.horizontal.unwrap()));
            Ok(())
        });
        assert_eq!(applied.unwrap().map(|entry| entry.item), Some(items[1].id));
        assert_eq!(sent, vec![(items[1].id, items[1].horizontal.transform)]);
        assert_eq!(history.len(), (0, 1));
        let redone = history.step(Direction::Redo, &mirror, |_, look| {
            assert_eq!(look.horizontal.unwrap().x, 10.);
            Ok(())
        });
        assert!(redone.unwrap().is_some());

        // A new edit ends the redo line, and the history is capped.
        history
            .step(Direction::Undo, &mirror, |_, _| Ok(()))
            .unwrap();
        for _ in 0..150 {
            history.push(entry(1, 1.));
        }
        assert_eq!(history.len(), (100, 0));

        // An edit on the vertical canvas is dropped while that canvas is off.
        let vertical = Entry {
            canvas: CanvasKind::Vertical,
            ..entry(1, 5.)
        };
        history.push(vertical);
        let applied = history.step(Direction::Undo, &mirror, |edit, look| {
            look.apply(&mut engine, edit.scene, edit.item)
        });
        assert!(applied.unwrap().is_some(), "the one before it");
        assert_eq!(history.len(), (98, 1));
        let _ = std::fs::remove_dir_all(dir);
    }
}
