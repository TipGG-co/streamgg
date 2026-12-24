//! The scene collection as the engine has it: collections, scenes, sources, the studio and the
//! canvases.

use streamgg_engine::{
    Canvases, Change, ChangeSet, Collections, ItemId, Scene, SceneId, Snapshot, Source, SourceId,
    Studio,
};

#[derive(Debug, Clone)]
pub struct SceneMirror {
    /// The last [`ChangeSet::revision`] applied; older and repeated sets are skipped.
    pub revision: u32,
    pub collections: Collections,
    /// In the order the scenes list shows.
    pub scenes: Vec<Scene>,
    /// In the mixer's order of its channels.
    pub sources: Vec<Source>,
    pub studio: Studio,
    pub canvases: Canvases,
    /// Sources the media backend could not create here (see `Snapshot::unavailable_sources`).
    pub unavailable_sources: Vec<SourceId>,
    /// Whether the monitor output plays the stream mix (`Engine::set_stream_mix_monitored`).
    pub stream_mix_monitored: bool,
    /// Why the last background save of the collection failed; `None` when it was written.
    pub save_error: Option<String>,
}

/// Replaces the item with `item`'s id, or adds it at the end.
fn upsert<T: Clone, K: PartialEq>(list: &mut Vec<T>, item: &T, id: impl Fn(&T) -> K) {
    match list.iter_mut().find(|existing| id(existing) == id(item)) {
        Some(existing) => *existing = item.clone(),
        None => list.push(item.clone()),
    }
}

/// Puts `list` in the order of `order`, by id.
fn reorder<T, K: PartialEq>(list: &mut Vec<T>, order: &[K], id: impl Fn(&T) -> K) {
    let mut old = std::mem::take(list);
    *list = order
        .iter()
        .filter_map(|wanted| {
            let at = old.iter().position(|each| id(each) == *wanted)?;
            Some(old.swap_remove(at))
        })
        .collect();
}

impl SceneMirror {
    pub fn new(snapshot: &Snapshot) -> Self {
        Self {
            revision: snapshot.revision,
            collections: snapshot.collections.clone(),
            scenes: snapshot.scenes.clone(),
            sources: snapshot.sources.clone(),
            studio: snapshot.studio.clone(),
            canvases: snapshot.canvases,
            unavailable_sources: snapshot.unavailable_sources.clone(),
            stream_mix_monitored: snapshot.stream_mix_monitored,
            save_error: None,
        }
    }

    /// Where `scene` stands in the scene list.
    pub fn scene_position(&self, scene: SceneId) -> Option<usize> {
        self.scenes.iter().position(|each| each.id == scene)
    }

    /// Where `item` stands in the items of `scene`, front-most first.
    pub fn item_position(&self, scene: SceneId, item: ItemId) -> Option<usize> {
        let scene = self.scenes.iter().find(|each| each.id == scene)?;
        scene.items.iter().position(|each| each.id == item)
    }

    /// Applies `set` when it is newer than what the mirror has. True when it touched this domain.
    pub fn apply(&mut self, set: &ChangeSet) -> bool {
        if set.revision <= self.revision {
            return false;
        }
        let mut touched = false;
        for change in &set.changes {
            touched |= match change {
                Change::Snapshot(snapshot) => {
                    let save_error = self.save_error.take();
                    *self = Self {
                        save_error,
                        ..Self::new(snapshot)
                    };
                    true
                }
                Change::Scene(scene) => {
                    upsert(&mut self.scenes, scene, |scene| scene.id);
                    true
                }
                Change::SceneRemoved(id) => {
                    self.scenes.retain(|scene| scene.id != *id);
                    true
                }
                Change::SceneOrder(order) => {
                    reorder(&mut self.scenes, order, |scene| scene.id);
                    true
                }
                Change::SourceOrder(order) => {
                    reorder(&mut self.sources, order, |source| source.id);
                    true
                }
                Change::Source(source) => {
                    upsert(&mut self.sources, source, |source| source.id);
                    true
                }
                Change::SourceRemoved(id) => {
                    self.sources.retain(|source| source.id != *id);
                    true
                }
                Change::Studio(studio) => {
                    self.studio = studio.clone();
                    true
                }
                Change::Canvases(canvases) => {
                    self.canvases = *canvases;
                    true
                }
                Change::UnavailableSources(ids) => {
                    self.unavailable_sources = ids.clone();
                    true
                }
                Change::Collections(collections) => {
                    self.collections = collections.clone();
                    true
                }
                Change::StreamMixMonitored(monitored) => {
                    self.stream_mix_monitored = *monitored;
                    true
                }
                Change::Outputs(_) | Change::OutputReport(_) => false,
            };
        }
        self.revision = set.revision;
        touched
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use streamgg_engine::{ChangeSet, Engine};

    use super::SceneMirror;

    #[test]
    fn follows_the_engine_through_its_change_sets_and_skips_old_ones() {
        let dir = std::env::temp_dir().join(format!("streamgg-app-mirror-{}", std::process::id()));
        let sets = Arc::new(Mutex::new(Vec::<ChangeSet>::new()));
        let seen = Arc::clone(&sets);
        let mut engine = Engine::open(&dir, move |set| seen.lock().unwrap().push(set.clone()))
            .expect("the engine opens");
        let mut mirror = SceneMirror::new(&engine.snapshot());

        let second = engine.create_scene("Second").unwrap();
        let third = engine.create_scene("Third").unwrap();
        engine.move_scene(third, 0).unwrap();
        engine.delete_scene(second).unwrap();

        let sets = std::mem::take(&mut *sets.lock().unwrap());
        assert!(sets.iter().all(|set| mirror.apply(set)));
        assert_eq!(mirror.scenes, engine.scenes());
        assert_eq!(mirror.studio, engine.snapshot().studio);
        // A set it already has changes nothing.
        let before = mirror.clone();
        assert!(!mirror.apply(&sets[0]));
        assert_eq!(mirror.scenes, before.scenes);
        let _ = std::fs::remove_dir_all(dir);
    }
}
