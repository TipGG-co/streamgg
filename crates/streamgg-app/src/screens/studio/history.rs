//! Undo history for canvas edits. View state only: an entry is
//! a transform change the engine already accepted, kept so it can be sent back. Undo and redo are
//! ordinary `set_item_transform` calls, and the mirror follows the engine's answer.

use streamgg_engine::{CanvasKind, Error, ItemId, SceneId, Transform};

use crate::state::SceneMirror;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Entry {
    pub scene: SceneId,
    pub item: ItemId,
    pub canvas: CanvasKind,
    pub before: Transform,
    pub after: Transform,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Undo,
    Redo,
}

const LIMIT: usize = 100;

#[derive(Debug, Default)]
pub struct History {
    undo: Vec<Entry>,
    redo: Vec<Entry>,
}

impl History {
    /// Records a committed change. A new change ends the redo line.
    pub fn push(&mut self, entry: Entry) {
        self.undo.push(entry);
        if self.undo.len() > LIMIT {
            self.undo.remove(0);
        }
        self.redo.clear();
    }

    /// Records a change that carries on from the newest one (same item and canvas, starting where
    /// it ended) as part of it: arrow keys held down make one undo step, not one per repeat.
    pub fn extend(&mut self, entry: Entry) {
        match self.undo.last_mut() {
            Some(last)
                if (last.scene, last.item, last.canvas, last.after)
                    == (entry.scene, entry.item, entry.canvas, entry.before) =>
            {
                last.after = entry.after;
                self.redo.clear();
            }
            _ => self.push(entry),
        }
    }

    /// Sends the newest entry of one stack back through `send` and moves it to the other stack
    /// once the engine accepts it. An entry whose item is gone or locked is dropped and the next
    /// one tried. A failed call keeps the entry where it was. The entry applied, or `None`.
    pub fn step(
        &mut self,
        direction: Direction,
        mirror: &SceneMirror,
        mut send: impl FnMut(&Entry, Transform) -> Result<(), Error>,
    ) -> Result<Option<Entry>, Error> {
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
            let transform = match direction {
                Direction::Undo => entry.before,
                Direction::Redo => entry.after,
            };
            send(&entry, transform)?;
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
        let applied = history.step(Direction::Undo, &mirror, |entry, transform| {
            sent.push((entry.item, transform));
            Ok(())
        });
        assert_eq!(applied.unwrap().map(|entry| entry.item), Some(items[1].id));
        assert_eq!(sent, vec![(items[1].id, items[1].horizontal.transform)]);
        assert_eq!(history.len(), (0, 1));
        let redone = history.step(Direction::Redo, &mirror, |_, transform| {
            assert_eq!(transform.x, 10.);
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
        let _ = std::fs::remove_dir_all(dir);
    }
}
