//! The engine: the single owner of scene, source, canvas, audio and output state.
//!
//! Every operation validates first, then changes the state, then reports what changed as one
//! [`ChangeSet`]. A failed operation changes nothing and reports nothing.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::collection::{
    self, DEFAULT_VERTICAL_CANVAS, Document, Ids, has_audio, new_scene, new_source_type, reflow,
    unique_name,
};
use crate::model::*;
use crate::{Error, OutputState, streamlabs};

/// Names the active collection, so the next start opens it again.
const ACTIVE_FILE: &str = "active";

/// The limit of OBS: up to +26 dB (2000 %) on a source.
const MAX_VOLUME: f64 = 20.0;

/// The item setting that says its crop and scale were moved to the pixels StreamGG's source has,
/// so that they are not moved again; see [`Engine::box_scaled_items`].
#[cfg(media)]
const REBASED: &str = "streamgg_rebased";

pub struct Engine {
    dir: PathBuf,
    /// Id of the loaded collection.
    active: String,
    collections: Collections,
    pub(crate) doc: Document,
    ids: Ids,
    pub(crate) stream: OutputState,
    /// See [`Outputs::stream_finishing_seconds`].
    pub(crate) stream_finishing_seconds: u32,
    pub(crate) recording: OutputState,
    /// The recording runs and writes nothing: see [`Engine::pause_recording`].
    pub(crate) recording_paused: bool,
    pub(crate) replay_buffer: OutputState,
    pub(crate) report: OutputReport,
    /// The media backend, while it runs. See `media.rs`.
    #[cfg(media)]
    pub(crate) media: Option<crate::media::Media>,
    /// The output device the monitor plays on; `None` is the system's default. Kept while the
    /// backend stops and starts: see [`Engine::set_monitor_device`].
    #[cfg(media)]
    pub(crate) monitor_device: Option<String>,
    /// The plugins of the VST3 filters: see `media/plugin.rs`.
    #[cfg(media)]
    pub(crate) plugins: crate::media::plugin::Plugins,
    /// Whether alerts duck the game: see [`Engine::set_duck_alerts`].
    #[cfg(media)]
    pub(crate) duck_alerts: bool,
    /// Whether the monitor output plays the stream mix: see
    /// [`Engine::set_stream_mix_monitored`]. Not saved.
    pub(crate) stream_mix_monitored: bool,
    /// Whether the TipGG widgets that sound are heard in the monitor output: see
    /// [`Engine::set_hear_alerts`]. `None` until the app says.
    pub(crate) hear_alerts: Option<bool>,
    /// The app's volume per TipGG widget, linear: see [`Engine::set_widget_volume`].
    pub(crate) widget_volumes: HashMap<TipggWidget, f64>,
    /// What the vertical canvas shows: see [`Engine::set_vertical_layout`]. Not saved.
    pub(crate) vertical_layout: VerticalLayout,
    revision: u32,
    on_change: Box<dyn Fn(&ChangeSet) + Send>,
    /// Page addresses set at run time, per browser source. Never saved: a TipGG overlay address
    /// carries the widget's overlay token. See [`Engine::set_browser_url`].
    browser_urls: HashMap<SourceId, String>,
    /// The item a preview shows with all of its source: see [`Engine::show_uncropped`].
    pub(crate) uncropped: Option<(SceneId, ItemId, CanvasKind)>,
    /// The item whose shape the preview of its source has: see [`Engine::show_shape`].
    pub(crate) shaped: Option<(SceneId, ItemId, CanvasKind)>,
    /// The size of each source's picture when it was last drawn: see [`Engine::source_size`].
    #[cfg(media)]
    pub(crate) source_sizes: HashMap<SourceId, (u32, u32)>,
    /// How often each browser source's page was reloaded ([`Engine::reload_browser`]). Not saved.
    pub(crate) browser_reloads: HashMap<SourceId, u32>,
}

fn invalid(reason: &str) -> Error {
    Error::Invalid(reason.to_owned())
}

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> Error {
    let path = path.to_owned();
    move |source| Error::Io { path, source }
}

/// Collection ids become file names, and they arrive over IPC: nothing but these characters.
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// An id that survives restarts and that `taken` does not reject. Time-based, so ids made on
/// different days or machines do not collide either.
fn fresh_id(taken: impl Fn(&str) -> bool) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis());
    (now..)
        .map(|n| format!("{n:x}"))
        .find(|id| !taken(id))
        .expect("an unbounded range always has a free id")
}

fn collection_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.json"))
}

/// Larger than any real scene collection; a bigger "collection" is not read into memory.
const MAX_JSON_BYTES: u64 = 32 * 1024 * 1024;

/// Reads a file of at most [`MAX_JSON_BYTES`]. The paths come from the user and from other
/// apps' folders, so the size is checked while reading, not trusted from the metadata.
fn read_capped(path: &Path) -> Result<String, Error> {
    use std::io::Read;
    let mut text = String::new();
    fs::File::open(path)
        .and_then(|file| file.take(MAX_JSON_BYTES + 1).read_to_string(&mut text))
        .map_err(io(path))?;
    if text.len() as u64 > MAX_JSON_BYTES {
        return Err(Error::Collection("the file is larger than 32 MB".into()));
    }
    Ok(text)
}

fn read_json(path: &Path) -> Result<Value, Error> {
    let text = read_capped(path)?;
    serde_json::from_str(&text).map_err(|error| Error::Collection(error.to_string()))
}

/// Writes through a temporary file, so a crash mid-write never leaves half a collection.
fn write_json(path: &Path, value: &Value) -> Result<(), Error> {
    let text = serde_json::to_string_pretty(value).expect("a JSON value serialises");
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, text)
        .and_then(|()| fs::rename(&temporary, path))
        .map_err(io(path))
}

/// The `name` of a collection file, without reading the rest into memory structures.
fn read_name(path: &Path) -> Option<String> {
    #[derive(Deserialize)]
    struct Header {
        name: String,
    }
    let text = read_capped(path).ok()?;
    Some(serde_json::from_str::<Header>(&text).ok()?.name)
}

fn json_files(dir: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
}

fn clean_name(name: &str) -> Result<String, Error> {
    let name = name.trim();
    if name.is_empty() {
        return Err(invalid("a name cannot be empty"));
    }
    if name.chars().count() > 128 {
        return Err(invalid("a name cannot be longer than 128 characters"));
    }
    Ok(name.to_owned())
}

fn move_within<T>(list: &mut Vec<T>, from: usize, to: u32) -> Result<(), Error> {
    let to = to as usize;
    if to >= list.len() {
        return Err(invalid("the position is past the end of the list"));
    }
    let moved = list.remove(from);
    list.insert(to, moved);
    Ok(())
}

/// Applies a settings patch the way libobs updates settings: keys overwrite, `null` unsets.
fn merge(settings: &mut Settings, patch: Settings) {
    for (key, value) in patch {
        if value.is_null() {
            settings.remove(&key);
        } else {
            settings.insert(key, value);
        }
    }
}

fn validate_transform(transform: &Transform) -> Result<(), Error> {
    let flipped = transform.flip_horizontal || transform.flip_vertical;
    if flipped && matches!(transform.sizing, Sizing::Scale { .. }) {
        return Err(invalid(
            "only an item with a box can be flipped; a scaled item flips with a negative scale",
        ));
    }
    let (a, b, positive) = match transform.sizing {
        Sizing::Box { width, height, .. } => (width, height, width > 0.0 && height > 0.0),
        // A negative scale flips the source.
        Sizing::Scale { x, y } => (x, y, x != 0.0 && y != 0.0),
    };
    let finite = [transform.x, transform.y, transform.rotation, a, b]
        .iter()
        .all(|number| number.is_finite());
    if finite && positive {
        Ok(())
    } else {
        Err(invalid(
            "a transform needs finite numbers and a size that is not zero",
        ))
    }
}

fn validate_size(size: CanvasSize) -> Result<(), Error> {
    if collection::canvas_size_usable(&size) {
        Ok(())
    } else {
        Err(invalid(
            "a canvas must be at least 4 by 2 pixels and at most 16384 on a side",
        ))
    }
}

/// A new item fills the canvas, keeping the source's aspect ratio.
fn full_canvas(canvas: CanvasSize) -> Placement {
    Placement {
        visible: true,
        transform: Transform {
            x: 0.0,
            y: 0.0,
            rotation: 0.0,
            sizing: Sizing::Box {
                width: f64::from(canvas.width),
                height: f64::from(canvas.height),
                fit: Fit::Contain,
            },
            flip_horizontal: false,
            flip_vertical: false,
        },
    }
}

impl Engine {
    /// Opens the engine on the scene collections stored in `dir` and loads the collection that was
    /// active last time. An empty directory gets a first collection.
    ///
    /// `on_change` is called once per operation that changed something, with every change it made.
    pub fn open(
        dir: impl Into<PathBuf>,
        on_change: impl Fn(&ChangeSet) + Send + 'static,
    ) -> Result<Self, Error> {
        let dir = dir.into();
        fs::create_dir_all(&dir).map_err(io(&dir))?;
        let mut ids = Ids::default();

        // The remembered collection first; if it is gone or broken, any collection that loads.
        let remembered = fs::read_to_string(dir.join(ACTIVE_FILE)).ok();
        let stems = json_files(&dir)
            .filter_map(|path| Some(path.file_stem()?.to_str()?.to_owned()))
            .collect::<Vec<_>>();
        let loaded = remembered
            .iter()
            .map(|id| id.trim().to_owned())
            .chain(stems)
            .filter(|id| valid_id(id))
            .find_map(|id| {
                let root = read_json(&collection_path(&dir, &id)).ok()?;
                let doc = collection::from_json(root, &mut ids, &mut Vec::new()).ok()?;
                Some((id, doc))
            });
        let (active, doc) = match loaded {
            Some(loaded) => loaded,
            None => {
                let id = fresh_id(|id| collection_path(&dir, id).exists());
                // shortcut: English names because no UI exists yet at first start, pass them in once first run creates the collection
                let doc = Document::new("Untitled".into(), "Scene".into(), &mut ids);
                write_json(&collection_path(&dir, &id), &collection::to_json(&doc))?;
                (id, doc)
            }
        };
        fs::write(dir.join(ACTIVE_FILE), &active).map_err(io(&dir))?;

        let mut engine = Self {
            dir,
            active,
            collections: Collections {
                active: String::new(),
                list: Vec::new(),
                unreadable: Vec::new(),
            },
            doc,
            ids,
            stream: OutputState::Idle,
            stream_finishing_seconds: 0,
            recording: OutputState::Idle,
            recording_paused: false,
            replay_buffer: OutputState::Idle,
            report: OutputReport::default(),
            #[cfg(media)]
            media: None,
            #[cfg(media)]
            monitor_device: None,
            #[cfg(media)]
            plugins: Default::default(),
            #[cfg(media)]
            duck_alerts: false,
            stream_mix_monitored: false,
            hear_alerts: None,
            widget_volumes: HashMap::new(),
            vertical_layout: VerticalLayout::Scenes,
            revision: 0,
            on_change: Box::new(on_change),
            browser_urls: HashMap::new(),
            uncropped: None,
            shaped: None,
            #[cfg(media)]
            source_sizes: HashMap::new(),
            browser_reloads: HashMap::new(),
        };
        engine.refresh_collections();
        Ok(engine)
    }

    /// The whole state, for the UI's first load.
    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            revision: self.revision,
            media_backend: self.media_running(),
            unavailable_sources: self.unavailable_sources(),
            collections: self.collections.clone(),
            scenes: self.doc.scenes.clone(),
            sources: self.doc.sources.clone(),
            studio: self.doc.studio.clone(),
            canvases: self.doc.canvases,
            outputs: self.outputs(),
            output_report: self.report.clone(),
            stream_mix_monitored: self.stream_mix_monitored,
        }
    }

    /// Counts the change sets so far; it moves exactly when an operation changed something.
    pub fn revision(&self) -> u32 {
        self.revision
    }

    /// The scenes of the loaded collection, in list order, without copying them.
    pub fn scenes(&self) -> &[Scene] {
        &self.doc.scenes
    }

    /// The sources of the loaded collection, without copying them.
    pub fn sources(&self) -> &[Source] {
        &self.doc.sources
    }

    /// The scene on air.
    pub fn program_scene(&self) -> SceneId {
        self.doc.studio.program_scene
    }

    /// Writes the active collection to disk.
    pub fn save(&self) -> Result<(), Error> {
        write_json(
            &collection_path(&self.dir, &self.active),
            &collection::to_json(&self.doc),
        )
    }

    // -----------------------------------------------------------------------------------------
    // Plumbing
    // -----------------------------------------------------------------------------------------

    pub(crate) fn emit(&mut self, changes: Vec<Change>) {
        // The one place every change passes: where the media backend follows the model.
        #[cfg(media)]
        let changes = self.mirror_changes(changes);
        // shortcut: wraps after 4 billion change sets in one session (years at 60 a second), and
        // the UI mirror would then ignore changes; count in a wider type if sessions get that long.
        self.revision = self.revision.wrapping_add(1);
        (self.on_change)(&ChangeSet {
            revision: self.revision,
            changes,
        });
    }

    pub(crate) fn emit_snapshot(&mut self) {
        // Before the snapshot is taken: it says which sources the backend could not create.
        #[cfg(media)]
        self.rebuild_mirror();
        self.revision = self.revision.wrapping_add(1);
        let snapshot = Box::new(self.snapshot());
        (self.on_change)(&ChangeSet {
            revision: self.revision,
            changes: vec![Change::Snapshot(snapshot)],
        });
    }

    fn emit_scene(&mut self, index: usize) {
        let scene = self.doc.scenes[index].clone();
        self.emit(vec![Change::Scene(scene)]);
    }

    fn emit_source(&mut self, index: usize) {
        let source = self.doc.sources[index].clone();
        self.emit(vec![Change::Source(source)]);
    }

    fn emit_studio(&mut self) {
        let studio = self.doc.studio.clone();
        self.emit(vec![Change::Studio(studio)]);
    }

    pub(crate) fn outputs(&self) -> Outputs {
        Outputs {
            stream: self.stream,
            stream_finishing_seconds: self.stream_finishing_seconds,
            recording: self.recording,
            recording_paused: self.recording_paused,
            replay_buffer: self.replay_buffer,
        }
    }

    fn scene_order(&self) -> Change {
        Change::SceneOrder(self.doc.scenes.iter().map(|scene| scene.id).collect())
    }

    fn scene_index(&self, id: SceneId) -> Result<usize, Error> {
        let found = self.doc.scenes.iter().position(|scene| scene.id == id);
        found.ok_or_else(|| Error::NotFound(format!("scene {}", id.0)))
    }

    fn source_index(&self, id: SourceId) -> Result<usize, Error> {
        let found = self.doc.sources.iter().position(|source| source.id == id);
        found.ok_or_else(|| Error::NotFound(format!("source {}", id.0)))
    }

    fn item_mut(&mut self, scene: SceneId, item: ItemId) -> Result<(usize, &mut SceneItem), Error> {
        let index = self.scene_index(scene)?;
        let items = &mut self.doc.scenes[index].items;
        let found = items.iter_mut().find(|candidate| candidate.id == item);
        let found = found.ok_or_else(|| Error::NotFound(format!("item {}", item.0)))?;
        Ok((index, found))
    }

    fn filter_index(&self, source: usize, filter: FilterId) -> Result<usize, Error> {
        let filters = &self.doc.sources[source].filters;
        let found = filters.iter().position(|candidate| candidate.id == filter);
        found.ok_or_else(|| Error::NotFound(format!("filter {}", filter.0)))
    }

    /// Scene and source names share one namespace, like in libobs, because items and the current
    /// scene are stored by name.
    fn name_taken(&self, name: &str) -> bool {
        self.doc.scenes.iter().any(|scene| scene.name == name)
            || self.doc.sources.iter().any(|source| source.name == name)
    }

    fn free_name(&self, name: &str) -> Result<String, Error> {
        let name = clean_name(name)?;
        if self.name_taken(&name) {
            return Err(Error::NameTaken(name));
        }
        Ok(name)
    }

    /// Outputs must be stopped before anything that would pull the scenes out from under them.
    pub(crate) fn require_idle(&self) -> Result<(), Error> {
        let states = [self.stream, self.recording, self.replay_buffer];
        if states.iter().all(|state| *state == OutputState::Idle) {
            Ok(())
        } else {
            Err(Error::OutputActive)
        }
    }

    /// Removes the `candidates` that no scene shows any more, like libobs releases a source with
    /// its last scene item.
    fn drop_unreferenced(&mut self, candidates: impl IntoIterator<Item = SourceId>) -> Vec<Change> {
        let mut changes = Vec::new();
        for id in candidates {
            let shown = |scene: &Scene| scene.items.iter().any(|item| item.source == id);
            if self.doc.scenes.iter().any(shown) {
                continue;
            }
            if let Some(index) = self.doc.sources.iter().position(|source| source.id == id) {
                self.doc.sources.remove(index);
                changes.push(Change::SourceRemoved(id));
            }
        }
        changes
    }

    fn insert_item(&mut self, scene: usize, source: SourceId) -> ItemId {
        let canvases = self.doc.canvases;
        let horizontal = full_canvas(canvases.horizontal);
        let vertical = canvases
            .vertical
            .map(|vertical| reflow(&horizontal, canvases.horizontal, vertical));
        let scene = &mut self.doc.scenes[scene];
        scene.item_counter = scene.item_counter.wrapping_add(1);
        let id = ItemId(scene.item_counter);
        scene.items.insert(
            0,
            SceneItem {
                id,
                source,
                locked: false,
                horizontal,
                vertical,
                folder: None,
                shape: Shape::default(),
                crop: Crop::default(),
                raw: Map::new(),
            },
        );
        id
    }

    // -----------------------------------------------------------------------------------------
    // Scenes and studio mode
    // -----------------------------------------------------------------------------------------

    pub fn create_scene(&mut self, name: &str) -> Result<SceneId, Error> {
        let scene = new_scene(SceneId(self.ids.next()), self.free_name(name)?);
        let id = scene.id;
        self.doc.scenes.push(scene.clone());
        self.emit(vec![Change::Scene(scene)]);
        Ok(id)
    }

    pub fn rename_scene(&mut self, id: SceneId, name: &str) -> Result<(), Error> {
        let index = self.scene_index(id)?;
        if self.doc.scenes[index].name == name.trim() {
            return Ok(());
        }
        self.doc.scenes[index].name = self.free_name(name)?;
        self.emit_scene(index);
        Ok(())
    }

    /// Moves a source to position `to` among all sources. That order is the mixer's order of its
    /// channels, and it is saved with the collection.
    pub fn move_source(&mut self, id: SourceId, to: u32) -> Result<(), Error> {
        let from = self.source_index(id)?;
        move_within(&mut self.doc.sources, from, to)?;
        let order = self.doc.sources.iter().map(|source| source.id).collect();
        self.emit(vec![Change::SourceOrder(order)]);
        Ok(())
    }

    /// Moves a scene to position `to` in the scenes list.
    pub fn move_scene(&mut self, id: SceneId, to: u32) -> Result<(), Error> {
        let from = self.scene_index(id)?;
        move_within(&mut self.doc.scenes, from, to)?;
        let order = self.scene_order();
        self.emit(vec![order]);
        Ok(())
    }

    /// Copies a scene. The copy shows the same sources (they are shared, not cloned) and sits
    /// right after the original.
    pub fn duplicate_scene(&mut self, id: SceneId) -> Result<SceneId, Error> {
        let index = self.scene_index(id)?;
        let mut copy = self.doc.scenes[index].clone();
        copy.id = SceneId(self.ids.next());
        copy.name = unique_name(&copy.name, |name| self.name_taken(name));
        // The copy is a new object; it cannot share the original's identity or hotkeys.
        copy.uuid = collection::new_uuid();
        copy.raw.remove("hotkeys");
        self.doc.scenes.insert(index + 1, copy.clone());
        let order = self.scene_order();
        self.emit(vec![Change::Scene(copy.clone()), order]);
        Ok(copy.id)
    }

    /// Deletes a scene and the sources only it showed. The last scene cannot be deleted; a
    /// deleted program or preview scene hands over to its neighbour.
    pub fn delete_scene(&mut self, id: SceneId) -> Result<(), Error> {
        let index = self.scene_index(id)?;
        if self.doc.scenes.len() == 1 {
            return Err(Error::LastScene);
        }
        let scene = self.doc.scenes.remove(index);
        let neighbour = self.doc.scenes[index.min(self.doc.scenes.len() - 1)].id;

        let mut changes = Vec::new();
        let studio = &mut self.doc.studio;
        if studio.program_scene == id || studio.preview_scene == Some(id) {
            if studio.program_scene == id {
                studio.program_scene = neighbour;
            }
            if studio.preview_scene == Some(id) {
                studio.preview_scene = Some(neighbour);
            }
            changes.push(Change::Studio(studio.clone()));
        }
        changes.push(Change::SceneRemoved(id));
        changes.extend(self.drop_unreferenced(scene.items.iter().map(|item| item.source)));
        self.emit(changes);
        Ok(())
    }

    /// Selects a scene: in studio mode it becomes the preview, otherwise it goes on air.
    pub fn set_current_scene(&mut self, id: SceneId) -> Result<(), Error> {
        self.scene_index(id)?;
        let studio = &mut self.doc.studio;
        match &mut studio.preview_scene {
            Some(preview) => *preview = id,
            None => studio.program_scene = id,
        }
        self.emit_studio();
        Ok(())
    }

    /// Turns studio mode on (the preview starts on the program scene) or off.
    pub fn set_studio_mode(&mut self, enabled: bool) {
        let studio = &mut self.doc.studio;
        if enabled == studio.preview_scene.is_some() {
            return;
        }
        studio.preview_scene = enabled.then_some(studio.program_scene);
        self.emit_studio();
    }

    /// Studio mode's "Transition": puts the preview scene on air.
    pub fn transition(&mut self) -> Result<(), Error> {
        let studio = &mut self.doc.studio;
        studio.program_scene = studio.preview_scene.ok_or(Error::NotInStudioMode)?;
        self.emit_studio();
        Ok(())
    }

    pub fn set_transition(&mut self, transition: Transition) {
        self.doc.studio.transition = transition;
        self.emit_studio();
    }

    /// Sets the stinger's video (`None` or an empty path clears it: a stinger then fades) and
    /// the moment, in milliseconds from the video's start, the scene changes under it. Kept in
    /// the transition's settings whatever its kind, and saved with the collection.
    pub fn set_stinger(&mut self, path: Option<&str>, transition_point_ms: u32) {
        let settings = &mut self.doc.studio.transition.settings;
        let path = path.map(str::trim).unwrap_or_default();
        settings.insert("path".into(), path.into());
        settings.insert("transition_point".into(), transition_point_ms.into());
        settings.insert("transition_point_type".into(), 0.into());
        self.emit_studio();
    }

    /// Replaces studio mode's quick transitions with `list`, in that order.
    pub fn set_quick_transitions(&mut self, list: Vec<QuickTransition>) {
        self.doc.studio.quick_transitions = list;
        self.emit_studio();
    }

    // -----------------------------------------------------------------------------------------
    // Sources and scene items
    // -----------------------------------------------------------------------------------------

    /// Creates a source and puts it at the front of `scene`. Audio-only sources may be created
    /// with no scene: they are then always on, like a mic or the desktop audio.
    pub fn create_source(
        &mut self,
        scene: Option<SceneId>,
        new: NewSource,
    ) -> Result<SourceId, Error> {
        let scene = scene.map(|id| self.scene_index(id)).transpose()?;
        let (obs_id, capture_type) = new_source_type(new.kind)
            .ok_or_else(|| invalid("a source of an unknown kind cannot be created"))?;
        if new.tipgg_widget.is_some() && new.kind != SourceKind::Browser {
            return Err(invalid("a TipGG widget is a browser source"));
        }
        if scene.is_none() && new.kind.has_video() {
            return Err(invalid("only audio sources can exist outside a scene"));
        }
        let name = self.free_name(&new.name)?;

        let mut settings = Map::new();
        if let Some(capture_type) = capture_type {
            settings.insert("type".into(), json!(capture_type));
        }
        if new.tipgg_widget.is_some_and(TipggWidget::has_audio) {
            // Without this the browser plays through the desktop and the mixer cannot control it.
            settings.insert("reroute_audio".into(), json!(true));
        }
        merge(&mut settings, new.settings);
        if new.kind == SourceKind::Color {
            // Like OBS: a new colour is the canvas's size, so its full-canvas item fills it.
            let canvas = self.doc.canvases.horizontal;
            settings.entry("width").or_insert(json!(canvas.width));
            settings.entry("height").or_insert(json!(canvas.height));
        }

        let source = Source {
            id: SourceId(self.ids.next()),
            uuid: collection::new_uuid(),
            name,
            kind: new.kind,
            obs_id: obs_id.to_owned(),
            tipgg_widget: new.tipgg_widget,
            audio: has_audio(new.kind, &settings).then(AudioChannel::default),
            settings,
            filters: Vec::new(),
            global_audio: None,
            raw: Map::new(),
        };
        let id = source.id;
        self.doc.sources.push(source.clone());
        let mut changes = vec![Change::Source(source)];
        if let Some(scene) = scene {
            self.insert_item(scene, id);
            changes.push(Change::Scene(self.doc.scenes[scene].clone()));
        }
        self.emit(changes);
        Ok(id)
    }

    /// Shows an existing source in (another) scene. The source is shared: its settings and
    /// filters are the same everywhere.
    pub fn add_item(&mut self, scene: SceneId, source: SourceId) -> Result<ItemId, Error> {
        let scene = self.scene_index(scene)?;
        self.source_index(source)?;
        let id = self.insert_item(scene, source);
        self.emit_scene(scene);
        Ok(id)
    }

    /// Copies the source an item shows into a new, independent source (settings, filters and
    /// mixer channel copied, a free name such as "Camera 2") and puts it in `scene` right in
    /// front of the original item, placed the same on both canvases.
    pub fn duplicate_source(&mut self, scene: SceneId, item: ItemId) -> Result<ItemId, Error> {
        let (scene, original) = self.item_mut(scene, item)?;
        let mut copy_item = original.clone();
        let source = self.source_index(copy_item.source)?;
        let mut copy = self.doc.sources[source].clone();
        copy.id = SourceId(self.ids.next());
        copy.name = unique_name(&copy.name, |name| self.name_taken(name));
        // A new libobs object: it cannot share the original's identity or hotkeys.
        copy.uuid = collection::new_uuid();
        copy.global_audio = None;
        copy.raw.remove("hotkeys");
        for filter in &mut copy.filters {
            filter.id = FilterId(self.ids.next());
            filter.raw.remove("hotkeys");
        }
        self.doc.sources.push(copy.clone());

        let scene_ref = &mut self.doc.scenes[scene];
        scene_ref.item_counter = scene_ref.item_counter.wrapping_add(1);
        copy_item.id = ItemId(scene_ref.item_counter);
        copy_item.source = copy.id;
        let position = scene_ref
            .items
            .iter()
            .position(|candidate| candidate.id == item)
            .expect("the item was just found");
        scene_ref.items.insert(position, copy_item);
        let id = scene_ref.items[position].id;
        let scene = scene_ref.clone();
        self.emit(vec![Change::Source(copy), Change::Scene(scene)]);
        Ok(id)
    }

    pub fn rename_source(&mut self, id: SourceId, name: &str) -> Result<(), Error> {
        let index = self.source_index(id)?;
        if self.doc.sources[index].name == name.trim() {
            return Ok(());
        }
        self.doc.sources[index].name = self.free_name(name)?;
        self.emit_source(index);
        Ok(())
    }

    /// Keeps the app's audio device `slot` (Settings › Audio) in the collection: `None` is Off
    /// and removes its source; otherwise `device` is what it captures, by the `id` of a
    /// [`CaptureDevice`] or `"default"`, in one audio source in no scene (always heard, a mixer
    /// channel) marked [`Source::global_audio`]. The collection's own global device of that slot
    /// (one imported from OBS) is that source. Changes nothing when it already is so.
    pub fn set_global_audio(
        &mut self,
        slot: GlobalAudio,
        device: Option<&str>,
    ) -> Result<(), Error> {
        let found = (self.doc.sources.iter()).position(|source| source.global_audio == Some(slot));
        let Some(device) = device else {
            return match found {
                Some(index) => self.remove_source(self.doc.sources[index].id),
                None => Ok(()),
            };
        };
        let (kind, name) = match slot {
            GlobalAudio::Desktop => (SourceKind::AudioOutput, "Desktop Audio"),
            GlobalAudio::Microphone => (SourceKind::AudioInput, "Mic/Aux"),
            GlobalAudio::SecondInput => (SourceKind::AudioInput, "Mic/Aux 2"),
        };
        if let Some(index) = found {
            let source = &self.doc.sources[index];
            let id = source.id;
            let Some(key) = self.capture_device_key(source.kind, Some(id))? else {
                return Ok(());
            };
            let now = source.settings.get(key).and_then(Value::as_str);
            if now.unwrap_or("default") != device {
                let patch = json!({ key: device });
                self.update_source_settings(id, patch.as_object().cloned().unwrap_or_default())?;
            }
            return Ok(());
        }
        let key = self.capture_device_key(kind, None)?.unwrap_or("device_id");
        let new = NewSource {
            kind,
            name: name.into(),
            settings: json!({ key: device })
                .as_object()
                .cloned()
                .unwrap_or_default(),
            tipgg_widget: None,
        };
        let id = self.create_source(None, new)?;
        let index = self.source_index(id)?;
        self.doc.sources[index].global_audio = Some(slot);
        self.emit_source(index);
        Ok(())
    }

    /// Removes a source from every scene and deletes it.
    pub fn remove_source(&mut self, id: SourceId) -> Result<(), Error> {
        let index = self.source_index(id)?;
        self.doc.sources.remove(index);
        self.browser_urls.remove(&id);
        self.browser_reloads.remove(&id);
        let mut changes = Vec::new();
        for scene in &mut self.doc.scenes {
            let before = scene.items.len();
            scene.items.retain(|item| item.source != id);
            if scene.items.len() != before {
                changes.push(Change::Scene(scene.clone()));
            }
        }
        changes.push(Change::SourceRemoved(id));
        self.emit(changes);
        Ok(())
    }

    /// The settings key that says what a capture source captures: the `id` of a
    /// [`CaptureDevice`] goes there, and removing the key goes back to the default (the main
    /// display, the default audio device). With `source` it is that source's own key, which an
    /// imported source of an older type may spell differently; without, the key of a new source
    /// of `kind`. `None` for a kind with nothing to choose.
    pub fn capture_device_key(
        &self,
        kind: SourceKind,
        source: Option<SourceId>,
    ) -> Result<Option<&'static str>, Error> {
        let Some(id) = source else {
            let new = new_source_type(kind);
            return Ok(new.and_then(|(obs_id, capture)| collection::device_key(obs_id, capture)));
        };
        let source = &self.doc.sources[self.source_index(id)?];
        let capture = source.settings.get("type").and_then(Value::as_i64);
        Ok(collection::device_key(&source.obs_id, capture))
    }

    /// The settings key that says whether a display, window or game capture shows the pointer: a
    /// boolean, on when it is missing. `source` as in [`Engine::capture_device_key`]. `None` for
    /// a kind without a pointer.
    pub fn capture_cursor_key(
        &self,
        kind: SourceKind,
        source: Option<SourceId>,
    ) -> Result<Option<&'static str>, Error> {
        let obs_id = match source {
            Some(id) => Some(self.doc.sources[self.source_index(id)?].obs_id.as_str()),
            None => new_source_type(kind).map(|(obs_id, _)| obs_id),
        };
        Ok(obs_id.and_then(collection::cursor_key))
    }

    /// Sets the page a browser source shows for this run only, or with `None` goes back to its
    /// saved `url` setting. The address is kept in memory and never written to the collection,
    /// so it may carry a credential (a TipGG overlay token). Reports the source as changed so the
    /// media backend reloads the page; read it back with [`Engine::browser_url`].
    pub fn set_browser_url(&mut self, id: SourceId, url: Option<String>) -> Result<(), Error> {
        let index = self.source_index(id)?;
        if self.doc.sources[index].kind != SourceKind::Browser {
            return Err(invalid("only a browser source has a page address"));
        }
        if self.browser_urls.get(&id) == url.as_ref() {
            return Ok(());
        }
        match url {
            Some(url) => self.browser_urls.insert(id, url),
            None => self.browser_urls.remove(&id),
        };
        self.emit_source(index);
        Ok(())
    }

    /// Loads a browser source's page again, as a browser's Refresh does: the media backend opens
    /// it anew, so a TipGG widget or a page that stopped updating starts over.
    pub fn reload_browser(&mut self, id: SourceId) -> Result<(), Error> {
        let index = self.source_index(id)?;
        if self.doc.sources[index].kind != SourceKind::Browser {
            return Err(invalid("only a browser source has a page to reload"));
        }
        let count = self.browser_reloads.entry(id).or_default();
        *count = count.wrapping_add(1);
        self.emit_source(index);
        Ok(())
    }

    /// The page a browser source shows: the address set with [`Engine::set_browser_url`], else
    /// its saved `url` setting (a plain OBS-style browser source).
    pub fn browser_url(&self, id: SourceId) -> Option<&str> {
        if let Some(url) = self.browser_urls.get(&id) {
            return Some(url);
        }
        let source = self.doc.sources.iter().find(|source| source.id == id)?;
        source.settings.get("url")?.as_str()
    }

    /// Changes a source's settings: keys in `patch` overwrite, `null` resets a key to its default.
    pub fn update_source_settings(&mut self, id: SourceId, patch: Settings) -> Result<(), Error> {
        let index = self.source_index(id)?;
        let source = &mut self.doc.sources[index];
        merge(&mut source.settings, patch);
        // A browser source gains or loses its mixer channel with `reroute_audio`, a window or
        // game capture with `capture_audio`.
        source.audio =
            has_audio(source.kind, &source.settings).then(|| source.audio.unwrap_or_default());
        self.emit_source(index);
        Ok(())
    }

    /// Puts a source back to `before`, a copy that [`Engine::sources`] gave earlier, in one change:
    /// its name, its settings, its filters (one removed since comes back as it was) and its mixer
    /// channel, which it only has while its settings give it one.
    pub fn restore_source(&mut self, before: Source) -> Result<(), Error> {
        let index = self.source_index(before.id)?;
        if self.doc.sources[index].name != before.name {
            self.free_name(&before.name)?;
        }
        let source = &mut self.doc.sources[index];
        source.audio =
            has_audio(source.kind, &before.settings).then(|| before.audio.unwrap_or_default());
        source.name = before.name;
        source.settings = before.settings;
        source.filters = before.filters;
        self.emit_source(index);
        Ok(())
    }

    /// Takes an item out of its scene. A source no scene shows any more is deleted with it.
    pub fn remove_item(&mut self, scene: SceneId, item: ItemId) -> Result<(), Error> {
        let (index, found) = self.item_mut(scene, item)?;
        let source = found.source;
        let scene = &mut self.doc.scenes[index];
        scene.items.retain(|candidate| candidate.id != item);
        let mut changes = vec![Change::Scene(scene.clone())];
        changes.extend(self.drop_unreferenced([source]));
        self.emit(changes);
        Ok(())
    }

    /// Moves an item to position `to` in its scene; position 0 is the front.
    pub fn move_item(&mut self, scene: SceneId, item: ItemId, to: u32) -> Result<(), Error> {
        self.item_mut(scene, item)?;
        let index = self.scene_index(scene)?;
        let items = &mut self.doc.scenes[index].items;
        let from = items.iter().position(|candidate| candidate.id == item);
        move_within(items, from.expect("the item was just found"), to)?;
        self.emit_scene(index);
        Ok(())
    }

    pub fn set_item_locked(
        &mut self,
        scene: SceneId,
        item: ItemId,
        locked: bool,
    ) -> Result<(), Error> {
        let (index, item) = self.item_mut(scene, item)?;
        item.locked = locked;
        self.emit_scene(index);
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Folders of the sources list
    // -----------------------------------------------------------------------------------------

    fn folder_index(&self, scene: usize, folder: FolderId) -> Result<usize, Error> {
        let found = self.doc.scenes[scene]
            .folders
            .iter()
            .position(|each| each.id == folder);
        found.ok_or_else(|| Error::NotFound(format!("folder {}", folder.0)))
    }

    /// Adds an empty folder to a scene's sources list. Folder names need not be unique.
    pub fn add_folder(&mut self, scene: SceneId, name: &str) -> Result<FolderId, Error> {
        let index = self.scene_index(scene)?;
        let name = clean_name(name)?;
        let folders = &mut self.doc.scenes[index].folders;
        let id = FolderId(folders.iter().map(|folder| folder.id.0).max().unwrap_or(0) + 1);
        folders.push(Folder { id, name });
        self.emit_scene(index);
        Ok(id)
    }

    pub fn rename_folder(
        &mut self,
        scene: SceneId,
        folder: FolderId,
        name: &str,
    ) -> Result<(), Error> {
        let index = self.scene_index(scene)?;
        let at = self.folder_index(index, folder)?;
        self.doc.scenes[index].folders[at].name = clean_name(name)?;
        self.emit_scene(index);
        Ok(())
    }

    /// Removes a folder. Its items stay in the scene, out of any folder.
    pub fn remove_folder(&mut self, scene: SceneId, folder: FolderId) -> Result<(), Error> {
        let index = self.scene_index(scene)?;
        let at = self.folder_index(index, folder)?;
        let scene = &mut self.doc.scenes[index];
        scene.folders.remove(at);
        for item in scene
            .items
            .iter_mut()
            .filter(|item| item.folder == Some(folder))
        {
            item.folder = None;
        }
        self.emit_scene(index);
        Ok(())
    }

    /// Puts an item in a folder, or takes it out with `None`. An item joining a folder that
    /// already has items moves right behind them, so a folder's items stay together in the list.
    pub fn set_item_folder(
        &mut self,
        scene: SceneId,
        item: ItemId,
        folder: Option<FolderId>,
    ) -> Result<(), Error> {
        let index = self.scene_index(scene)?;
        if let Some(folder) = folder {
            self.folder_index(index, folder)?;
        }
        let items = &mut self.doc.scenes[index].items;
        let from = items.iter().position(|each| each.id == item);
        let from = from.ok_or_else(|| Error::NotFound(format!("item {}", item.0)))?;
        if items[from].folder == folder {
            return Ok(());
        }
        let mut moved = items.remove(from);
        moved.folder = folder;
        let last =
            folder.and_then(|folder| items.iter().rposition(|each| each.folder == Some(folder)));
        items.insert(last.map_or(from, |last| last + 1), moved);
        self.emit_scene(index);
        Ok(())
    }

    /// Turns the items of `source` sized by a scale (as imported collections are) into the box
    /// they are drawn in, once the media backend knows the source's `size`: the box is the
    /// cropped size times the scale, filled by stretching, which draws the same picture and can be
    /// moved and resized like any item StreamGG makes. A mirrored item (a negative scale, which
    /// libobs mirrors around its anchor, not in place like a box) keeps its scale.
    ///
    /// The scale was set against the size OBS opened the source at, which for a camera can differ
    /// from `size` (StreamGG opens at most 1080p): the resolution the settings name, or else
    /// `default`, the device's own format, which is what OBS opens a camera at when none is named.
    /// Against that size the item keeps the place it had in OBS; its crop and a kept scale are
    /// then moved to the pixels of `size`, once (`private_settings.streamgg_rebased`).
    #[cfg(media)]
    pub(crate) fn box_scaled_items(
        &mut self,
        source: SourceId,
        size: (u32, u32),
        default: Option<(u32, u32)>,
    ) {
        let Ok(at) = self.source_index(source) else {
            return;
        };
        let stated =
            collection::stated_size(&self.doc.sources[at].obs_id, &self.doc.sources[at].settings);
        let basis = stated.or(default).unwrap_or(size);
        let ratio = (
            f64::from(size.0) / f64::from(basis.0),
            f64::from(size.1) / f64::from(basis.1),
        );
        for index in 0..self.doc.scenes.len() {
            let mut changed = false;
            let items = self.doc.scenes[index].items.iter_mut();
            for item in items.filter(|item| item.source == source) {
                let mut placements = std::iter::once(&item.horizontal).chain(&item.vertical);
                if !placements.any(|p| matches!(p.transform.sizing, Sizing::Scale { .. })) {
                    continue;
                }
                let rebased = item
                    .raw
                    .get("private_settings")
                    .and_then(|p| p.get(REBASED));
                let (basis, ratio) = match rebased {
                    Some(Value::Bool(true)) => (size, (1.0, 1.0)),
                    _ => (basis, ratio),
                };
                let crop = &mut item.crop;
                let width = f64::from(basis.0) - f64::from(crop.left) - f64::from(crop.right);
                let height = f64::from(basis.1) - f64::from(crop.top) - f64::from(crop.bottom);
                for placement in std::iter::once(&mut item.horizontal).chain(item.vertical.as_mut())
                {
                    let transform = &mut placement.transform;
                    let Sizing::Scale { x, y } = transform.sizing else {
                        continue;
                    };
                    let (width, height) = (width * x, height * y);
                    if x > 0.0 && y > 0.0 && width >= 1.0 && height >= 1.0 {
                        transform.sizing = Sizing::Box {
                            width,
                            height,
                            fit: Fit::Stretch,
                        };
                        changed = true;
                    } else if ratio != (1.0, 1.0) {
                        // Kept: the same picture at the pixels of `size`.
                        transform.sizing = Sizing::Scale {
                            x: x / ratio.0,
                            y: y / ratio.1,
                        };
                        changed = true;
                    }
                }
                if ratio != (1.0, 1.0) {
                    for (pixels, ratio) in [
                        (&mut crop.left, ratio.0),
                        (&mut crop.right, ratio.0),
                        (&mut crop.top, ratio.1),
                        (&mut crop.bottom, ratio.1),
                    ] {
                        *pixels = (f64::from(*pixels) * ratio).round() as u32;
                    }
                    let private = item
                        .raw
                        .entry("private_settings")
                        .or_insert_with(|| json!({}));
                    if let Some(private) = private.as_object_mut() {
                        private.insert(REBASED.into(), Value::Bool(true));
                    }
                }
            }
            if changed {
                self.emit_scene(index);
            }
        }
    }

    fn placement_mut(
        &mut self,
        scene: SceneId,
        item: ItemId,
        canvas: CanvasKind,
    ) -> Result<(usize, &mut Placement), Error> {
        let vertical_enabled = self.doc.canvases.vertical.is_some();
        let (index, item) = self.item_mut(scene, item)?;
        let placement = match canvas {
            CanvasKind::Horizontal => &mut item.horizontal,
            CanvasKind::Vertical => item
                .vertical
                .as_mut()
                .filter(|_| vertical_enabled)
                .ok_or(Error::VerticalCanvasDisabled)?,
        };
        Ok((index, placement))
    }

    pub fn set_item_visible(
        &mut self,
        scene: SceneId,
        item: ItemId,
        canvas: CanvasKind,
        visible: bool,
    ) -> Result<(), Error> {
        let (index, placement) = self.placement_mut(scene, item, canvas)?;
        placement.visible = visible;
        self.emit_scene(index);
        Ok(())
    }

    pub fn set_item_transform(
        &mut self,
        scene: SceneId,
        item: ItemId,
        canvas: CanvasKind,
        transform: Transform,
    ) -> Result<(), Error> {
        validate_transform(&transform)?;
        let (index, placement) = self.placement_mut(scene, item, canvas)?;
        placement.transform = transform;
        self.emit_scene(index);
        Ok(())
    }

    /// Cuts `crop` from an item's picture, on both canvases. What stays visible keeps its place and
    /// its size on each of them: the item's box becomes the rectangle of the cropped picture, so
    /// a box the picture did not fill (its bars) shrinks to it. A box of an imported item that
    /// cuts off what overflows it stays, and the picture fills it anew.
    ///
    /// At least one pixel of [`Engine::source_size`] has to stay in each direction. While that is
    /// not known the crop is taken as it is and the boxes stay, the picture fitted into them.
    pub fn set_item_crop(&mut self, scene: SceneId, item: ItemId, crop: Crop) -> Result<(), Error> {
        let source = self.item_mut(scene, item)?.1.source;
        let size = self.source_size(source);
        // No source is larger than the largest texture.
        let (width, height) = size.unwrap_or((16384, 16384));
        let leaves =
            |near: u32, far: u32, side: u32| u64::from(near) + u64::from(far) < u64::from(side);
        let leaves = leaves(crop.left, crop.right, width) && leaves(crop.top, crop.bottom, height);
        // Taking the crop away always works, whatever became of the source.
        if !leaves && crop != Crop::default() {
            return Err(invalid("a crop has to leave a part of the source"));
        }
        let (index, item) = self.item_mut(scene, item)?;
        if item.crop == crop {
            return Ok(());
        }
        #[cfg(media)]
        if let Some(size) = size {
            crate::media::keep_place(item, crop, size);
        }
        item.crop = crop;
        self.emit_scene(index);
        Ok(())
    }

    /// Has the preview of a canvas show all of an item's source, what its crop cuts and its
    /// corners hide included, while the user crops it; `None` ends that. Only the preview of the
    /// scene being edited does: the outputs, the Program preview and screenshots keep the crop.
    pub fn show_uncropped(&mut self, item: Option<(SceneId, ItemId, CanvasKind)>) {
        if self.uncropped != item {
            self.uncropped = item;
            #[cfg(media)]
            self.follow_shown();
        }
    }

    /// Has the preview of an item's source ([`crate::PreviewKind::Source`]) show the item's shape
    /// as it is on `canvas`, while the user sets it; `None` ends that.
    pub fn show_shape(&mut self, item: Option<(SceneId, ItemId, CanvasKind)>) {
        if self.shaped != item {
            self.shaped = item;
            #[cfg(media)]
            self.follow_shown();
        }
    }

    /// Where the pixels of an item's source lie on `canvas`, the ones its crop cuts included:
    /// what stays visible of them keeps its place when the crop changes. `None` while
    /// [`Engine::source_size`] is not known, and for an item without a place on that canvas.
    pub fn source_place(
        &self,
        scene: SceneId,
        item: ItemId,
        canvas: CanvasKind,
    ) -> Option<SourcePlace> {
        let scene = self.doc.scenes.iter().find(|known| known.id == scene)?;
        let item = scene.items.iter().find(|known| known.id == item)?;
        let placement = match canvas {
            CanvasKind::Horizontal => &item.horizontal,
            CanvasKind::Vertical => item.vertical.as_ref()?,
        };
        let size = self.source_size(item.source)?;
        #[cfg(media)]
        return crate::media::source_place(item, placement, size);
        #[cfg(not(media))]
        {
            let _ = (placement, size);
            None
        }
    }

    /// Sets an item's corners and border, which it has on both canvases.
    pub fn set_item_shape(
        &mut self,
        scene: SceneId,
        item: ItemId,
        shape: Shape,
    ) -> Result<(), Error> {
        if !collection::valid_shape(&shape) {
            return Err(invalid(
                "a corner radius and a border width are canvas pixels from 0 to the canvas' size, \
                 and feathering is a percentage",
            ));
        }
        let (index, item) = self.item_mut(scene, item)?;
        item.shape = shape;
        self.emit_scene(index);
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Filters (video and audio)
    // -----------------------------------------------------------------------------------------

    /// Adds a filter at the end of the source's chain.
    pub fn add_filter(&mut self, source: SourceId, new: NewFilter) -> Result<FilterId, Error> {
        let index = self.source_index(source)?;
        let source = &self.doc.sources[index];
        let obs_id = collection::filter_obs_id(new.kind)
            .ok_or_else(|| invalid("a filter of an unknown kind cannot be created"))?;
        match new.kind.is_audio() {
            Some(true) if source.audio.is_none() => {
                return Err(Error::NoAudio(source.name.clone()));
            }
            Some(false) if !source.kind.has_video() => {
                return Err(invalid("a video filter needs a source with video"));
            }
            _ => {}
        }
        let is_plugin = matches!(
            new.kind,
            FilterKind::Vst2 | FilterKind::Vst3 | FilterKind::AudioUnit
        );
        let has_path = new.settings.get("plugin_path").and_then(Value::as_str);
        if is_plugin && has_path.is_none_or(str::is_empty) {
            return Err(invalid(
                "a plugin slot needs the plugin file in `plugin_path`",
            ));
        }
        let asynchronous = matches!(
            source.kind,
            SourceKind::Camera | SourceKind::CaptureCard | SourceKind::Media
        );
        if new.kind == FilterKind::VideoDelay && !asynchronous {
            return Err(invalid(
                "a video delay needs a camera, capture card or media source",
            ));
        }
        let name = clean_name(&new.name)?;
        if source.filters.iter().any(|filter| filter.name == name) {
            return Err(Error::NameTaken(name));
        }

        let id = FilterId(self.ids.next());
        self.doc.sources[index].filters.push(Filter {
            id,
            name,
            kind: new.kind,
            obs_id: obs_id.to_owned(),
            enabled: true,
            settings: new.settings,
            plugin: None,
            raw: Map::new(),
        });
        self.emit_source(index);
        Ok(id)
    }

    pub fn remove_filter(&mut self, source: SourceId, filter: FilterId) -> Result<(), Error> {
        let index = self.source_index(source)?;
        let position = self.filter_index(index, filter)?;
        self.doc.sources[index].filters.remove(position);
        self.emit_source(index);
        Ok(())
    }

    /// Moves a filter to position `to` in the source's chain; position 0 runs first.
    pub fn move_filter(
        &mut self,
        source: SourceId,
        filter: FilterId,
        to: u32,
    ) -> Result<(), Error> {
        let index = self.source_index(source)?;
        let from = self.filter_index(index, filter)?;
        move_within(&mut self.doc.sources[index].filters, from, to)?;
        self.emit_source(index);
        Ok(())
    }

    pub fn set_filter_enabled(
        &mut self,
        source: SourceId,
        filter: FilterId,
        enabled: bool,
    ) -> Result<(), Error> {
        let index = self.source_index(source)?;
        let position = self.filter_index(index, filter)?;
        self.doc.sources[index].filters[position].enabled = enabled;
        self.emit_source(index);
        Ok(())
    }

    /// Changes a filter's settings: keys in `patch` overwrite, `null` resets a key to its default.
    pub fn update_filter_settings(
        &mut self,
        source: SourceId,
        filter: FilterId,
        patch: Settings,
    ) -> Result<(), Error> {
        let index = self.source_index(source)?;
        let position = self.filter_index(index, filter)?;
        merge(
            &mut self.doc.sources[index].filters[position].settings,
            patch,
        );
        self.emit_source(index);
        Ok(())
    }

    /// Takes what the plugins did since the last call into their filters: how they do, and what
    /// they saved.
    #[cfg(media)]
    pub(crate) fn follow_plugins(&mut self) {
        let filters = self.doc.sources.iter().flat_map(|source| &source.filters);
        let filters: Vec<&Filter> = filters
            .filter(|filter| filter.kind == FilterKind::Vst3)
            .collect();
        for change in self.plugins.changes(&filters) {
            let mut sources = self.doc.sources.iter_mut().enumerate();
            let found = sources.find_map(|(index, source)| {
                let mut filters = source.filters.iter_mut();
                let filter = filters.find(|filter| filter.id == change.filter)?;
                Some((index, filter))
            });
            if let Some((index, filter)) = found {
                filter.plugin = change.status;
                if let Some((key, state)) = change.state {
                    filter.settings.insert(key.to_owned(), state.into());
                }
                self.emit_source(index);
            }
        }
    }

    /// The VST3 filter `filter` of `source`.
    #[cfg(media)]
    fn plugin_filter(&self, source: SourceId, filter: FilterId) -> Result<(usize, &Filter), Error> {
        let index = self.source_index(source)?;
        let filter = &self.doc.sources[index].filters[self.filter_index(index, filter)?];
        if filter.kind != FilterKind::Vst3 {
            return Err(invalid("only a VST3 filter has a plugin"));
        }
        Ok((index, filter))
    }

    /// Opens the window of a filter's plugin, or brings it forward. It is the plugin's own, in the
    /// plugin's process; `hidden_from_capture` keeps it out of screen captures. The plugin is
    /// loaded for it when nothing listens to its channel. One without a window says so in
    /// [`Filter::plugin`].
    pub fn open_plugin_editor(
        &mut self,
        source: SourceId,
        filter: FilterId,
        hidden_from_capture: bool,
    ) -> Result<(), Error> {
        #[cfg(media)]
        {
            if self.media.is_none() {
                return Err(Error::MediaBackendUnavailable);
            }
            let filter = self.plugin_filter(source, filter)?.1.clone();
            let shown = self.plugins.show_editor(&filter, hidden_from_capture);
            shown.map_err(Error::Media)
        }
        #[cfg(not(media))]
        {
            let _ = (source, filter, hidden_from_capture);
            Err(Error::MediaBackendUnavailable)
        }
    }

    /// Starts a filter's plugin again, with what it saved last, after it failed.
    pub fn restart_plugin(&mut self, source: SourceId, filter: FilterId) -> Result<(), Error> {
        #[cfg(media)]
        {
            self.follow_plugins();
            let (index, _) = self.plugin_filter(source, filter)?;
            self.plugins.forget(filter);
            self.emit_source(index);
            Ok(())
        }
        #[cfg(not(media))]
        {
            let _ = (source, filter);
            Err(Error::MediaBackendUnavailable)
        }
    }

    // -----------------------------------------------------------------------------------------
    // Audio
    // -----------------------------------------------------------------------------------------

    fn update_channel(
        &mut self,
        source: SourceId,
        update: impl FnOnce(&mut AudioChannel),
    ) -> Result<(), Error> {
        let index = self.source_index(source)?;
        let source = &mut self.doc.sources[index];
        let Some(channel) = &mut source.audio else {
            return Err(Error::NoAudio(source.name.clone()));
        };
        update(channel);
        self.emit_source(index);
        Ok(())
    }

    /// Sets a channel's linear gain: `1.0` is 0 dB.
    pub fn set_volume(&mut self, source: SourceId, volume: f64) -> Result<(), Error> {
        if !(0.0..=MAX_VOLUME).contains(&volume) {
            return Err(invalid("the volume must be between 0 and 20 (+26 dB)"));
        }
        self.update_channel(source, |channel| channel.volume = volume)
    }

    pub fn set_muted(&mut self, source: SourceId, muted: bool) -> Result<(), Error> {
        self.update_channel(source, |channel| channel.muted = muted)
    }

    /// Hides a channel from the mixer list, or shows it again. Audio and meters are unaffected.
    pub fn set_channel_hidden(&mut self, source: SourceId, hidden: bool) -> Result<(), Error> {
        self.update_channel(source, |channel| channel.hidden_in_mixer = hidden)
    }

    /// Holds a channel's sound back by `ms` milliseconds, within [`SYNC_OFFSET_MS`].
    pub fn set_sync_offset(&mut self, source: SourceId, ms: i32) -> Result<(), Error> {
        if !SYNC_OFFSET_MS.contains(&ms) {
            return Err(invalid("the sync offset must be between -950 and 20000 ms"));
        }
        self.update_channel(source, |channel| channel.sync_offset_ms = ms)
    }

    /// Places a channel between the speakers: `-1.0` left, `0.0` centre, `1.0` right.
    pub fn set_balance(&mut self, source: SourceId, balance: f64) -> Result<(), Error> {
        if !(-1.0..=1.0).contains(&balance) {
            return Err(invalid(
                "the balance must be between -1 (left) and 1 (right)",
            ));
        }
        self.update_channel(source, |channel| channel.balance = balance)
    }

    /// Downmixes a channel to mono, or plays it as it comes again.
    pub fn set_mono(&mut self, source: SourceId, mono: bool) -> Result<(), Error> {
        self.update_channel(source, |channel| channel.mono = mono)
    }

    /// Sets the recording tracks a channel is mixed into: bit 0 is track 1, bit 5 track 6.
    pub fn set_audio_tracks(&mut self, source: SourceId, tracks: u8) -> Result<(), Error> {
        if tracks & !ALL_TRACKS != 0 {
            return Err(invalid("there are six audio tracks: bits 0 to 5"));
        }
        self.update_channel(source, |channel| channel.tracks = tracks)
    }

    /// Lets the monitor output play the stream mix, what viewers hear, in place of the channels'
    /// own monitoring: while it is on, a monitored channel is not heard twice and a monitor-only
    /// channel (which is not in the mix) is not heard. The monitor plays on the device of
    /// [`Engine::set_monitor_device`], and only while something is heard there.
    ///
    /// An app session's setting, like the monitor device: it outlives a collection switch and a
    /// restart of the backend, and is off again when the app starts. Never saved, so that no
    /// output device opens and nothing plays in the headphones at start-up unasked.
    pub fn set_stream_mix_monitored(&mut self, monitored: bool) {
        if self.stream_mix_monitored == monitored {
            return;
        }
        self.stream_mix_monitored = monitored;
        #[cfg(media)]
        crate::media::follow_monitor(self);
        self.emit(vec![Change::StreamMixMonitored(monitored)]);
    }

    pub fn set_monitoring(
        &mut self,
        source: SourceId,
        monitoring: Monitoring,
    ) -> Result<(), Error> {
        self.update_channel(source, |channel| channel.monitoring = monitoring)
    }

    // -----------------------------------------------------------------------------------------
    // Canvases
    // -----------------------------------------------------------------------------------------

    /// Creates or drops the vertical 9:16 canvas. Enabling it gives every item that has no
    /// vertical placement yet one derived from its horizontal placement; disabling it keeps the
    /// placements, so the layout is back when the canvas is enabled again. It stays on while a
    /// stream takes it.
    pub fn set_vertical_canvas(&mut self, enabled: bool) {
        #[cfg(media)]
        if !enabled && crate::media::streams_vertical(self) {
            log::warn!("the vertical canvas stays on: it is being streamed");
            return;
        }
        let canvases = &mut self.doc.canvases;
        if enabled == canvases.vertical.is_some() {
            return;
        }
        if !enabled {
            canvases.vertical = None;
            let canvases = *canvases;
            self.emit(vec![Change::Canvases(canvases)]);
            return;
        }
        let (horizontal, vertical) = (canvases.horizontal, DEFAULT_VERTICAL_CANVAS);
        canvases.vertical = Some(vertical);
        for item in self
            .doc
            .scenes
            .iter_mut()
            .flat_map(|scene| &mut scene.items)
        {
            item.vertical
                .get_or_insert_with(|| reflow(&item.horizontal, horizontal, vertical));
        }
        self.emit_snapshot();
    }

    /// Changes a canvas' resolution. Items keep their pixel positions.
    pub fn set_canvas_size(&mut self, canvas: CanvasKind, size: CanvasSize) -> Result<(), Error> {
        self.require_idle()?;
        validate_size(size)?;
        let mut canvases = self.doc.canvases;
        match canvas {
            CanvasKind::Horizontal => canvases.horizontal = size,
            CanvasKind::Vertical => {
                *canvases
                    .vertical
                    .as_mut()
                    .ok_or(Error::VerticalCanvasDisabled)? = size;
            }
        }
        self.doc.canvases = canvases;
        self.emit(vec![Change::Canvases(canvases)]);
        Ok(())
    }

    /// What the vertical canvas shows while it is enabled. Off until the app says (the scenes'
    /// own vertical placements); works with or without the backend running and is kept until
    /// changed. Not part of the collection: the app's settings hold it.
    pub fn set_vertical_layout(&mut self, layout: VerticalLayout) {
        if self.vertical_layout != layout {
            self.vertical_layout = layout;
            #[cfg(media)]
            self.follow_shown();
        }
    }

    /// What the vertical canvas shows; see [`Engine::set_vertical_layout`].
    pub fn vertical_layout(&self) -> &VerticalLayout {
        &self.vertical_layout
    }

    /// Rebuilds a scene's vertical layout from its horizontal one.
    pub fn reflow_vertical(&mut self, scene: SceneId) -> Result<(), Error> {
        let index = self.scene_index(scene)?;
        let canvases = self.doc.canvases;
        let vertical = canvases.vertical.ok_or(Error::VerticalCanvasDisabled)?;
        for item in &mut self.doc.scenes[index].items {
            item.vertical = Some(reflow(&item.horizontal, canvases.horizontal, vertical));
        }
        self.emit_scene(index);
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Scene collections
    // -----------------------------------------------------------------------------------------

    fn refresh_collections(&mut self) {
        let mut list = Vec::new();
        let mut unreadable = Vec::new();
        for path in json_files(&self.dir) {
            let id = path.file_stem().and_then(|stem| stem.to_str());
            let name = id.filter(|id| valid_id(id)).and_then(|id| {
                if id == self.active {
                    Some(self.doc.name.clone())
                } else {
                    read_name(&path)
                }
            });
            match (id, name) {
                (Some(id), Some(name)) => list.push(CollectionInfo {
                    id: id.to_owned(),
                    name,
                }),
                _ => unreadable.extend(
                    path.file_name()
                        .map(|name| name.to_string_lossy().into_owned()),
                ),
            }
        }
        list.sort_by(|a, b| (a.name.to_lowercase(), &a.id).cmp(&(b.name.to_lowercase(), &b.id)));
        unreadable.sort();
        self.collections = Collections {
            active: self.active.clone(),
            list,
            unreadable,
        };
    }

    fn emit_collections(&mut self) {
        self.refresh_collections();
        let collections = self.collections.clone();
        self.emit(vec![Change::Collections(collections)]);
    }

    /// The path of a collection that exists, for an id that came from outside.
    fn existing_collection(&self, id: &str) -> Result<PathBuf, Error> {
        let path = collection_path(&self.dir, id);
        if valid_id(id) && path.is_file() {
            Ok(path)
        } else {
            Err(Error::NotFound(format!("scene collection {id}")))
        }
    }

    /// Makes `doc` the loaded collection under `id`. All disk writes happen before the state
    /// changes, so a failure leaves the engine on the collection it had.
    fn activate(&mut self, id: String, doc: Document) -> Result<(), Error> {
        write_json(&collection_path(&self.dir, &id), &collection::to_json(&doc))?;
        fs::write(self.dir.join(ACTIVE_FILE), &id).map_err(io(&self.dir))?;
        self.active = id;
        self.doc = doc;
        self.browser_urls.clear();
        self.browser_reloads.clear();
        self.uncropped = None;
        self.shaped = None;
        self.refresh_collections();
        self.emit_snapshot();
        Ok(())
    }

    fn active_info(&self) -> CollectionInfo {
        CollectionInfo {
            id: self.active.clone(),
            name: self.doc.name.clone(),
        }
    }

    fn new_collection_id(&self) -> String {
        fresh_id(|id| collection_path(&self.dir, id).exists())
    }

    /// Creates a collection with one empty scene called `scene_name` and switches to it.
    pub fn create_collection(
        &mut self,
        name: &str,
        scene_name: &str,
    ) -> Result<CollectionInfo, Error> {
        self.require_idle()?;
        let name = clean_name(name)?;
        let scene_name = clean_name(scene_name)?;
        self.save()?;
        let doc = Document::new(name, scene_name, &mut self.ids);
        self.activate(self.new_collection_id(), doc)?;
        Ok(self.active_info())
    }

    /// Saves the loaded collection and loads another one.
    pub fn switch_collection(&mut self, id: &str) -> Result<(), Error> {
        self.require_idle()?;
        if id == self.active {
            return Ok(());
        }
        let path = self.existing_collection(id)?;
        self.save()?;
        let doc = collection::from_json(read_json(&path)?, &mut self.ids, &mut Vec::new())?;
        self.activate(id.to_owned(), doc)
    }

    /// Renames a collection. Its id and file stay the same.
    pub fn rename_collection(&mut self, id: &str, name: &str) -> Result<(), Error> {
        let name = clean_name(name)?;
        if id == self.active {
            let previous = std::mem::replace(&mut self.doc.name, name);
            // A failed save keeps the old name, so the engine and the file never disagree.
            if let Err(error) = self.save() {
                self.doc.name = previous;
                return Err(error);
            }
        } else {
            let path = self.existing_collection(id)?;
            let Value::Object(mut root) = read_json(&path)? else {
                return Err(Error::Collection("the file is not a JSON object".into()));
            };
            root.insert("name".into(), json!(name));
            write_json(&path, &Value::Object(root))?;
        }
        self.emit_collections();
        Ok(())
    }

    /// Deletes a collection's file for good. The loaded collection cannot be deleted.
    pub fn delete_collection(&mut self, id: &str) -> Result<(), Error> {
        if id == self.active {
            return Err(Error::CollectionInUse);
        }
        let path = self.existing_collection(id)?;
        fs::remove_file(&path).map_err(io(&path))?;
        self.emit_collections();
        Ok(())
    }

    /// Imports a scene collection file from OBS Studio or Streamlabs Desktop as a new collection
    /// and switches to it. The source file is only read. The report lists what could not be
    /// mapped; nothing is left out without a note. A file that does not say its name becomes
    /// `fallback_name`.
    pub fn import_collection(
        &mut self,
        path: &Path,
        format: ImportFormat,
        fallback_name: &str,
    ) -> Result<ImportReport, Error> {
        self.require_idle()?;
        let fallback_name = clean_name(fallback_name)?;
        let mut notes = Vec::new();
        let mut root = match format {
            ImportFormat::ObsStudio => read_json(path)?,
            ImportFormat::StreamlabsDesktop => {
                let name = streamlabs_names(path.parent().unwrap_or(Path::new("")))
                    .into_iter()
                    .find(|(id, _)| path.file_stem().is_some_and(|stem| stem == id.as_str()))
                    .map_or_else(|| fallback_name.clone(), |(_, name)| name);
                streamlabs::to_obs_json(&read_json(path)?, &name, &mut notes)?
            }
        };
        if let Value::Object(root) = &mut root
            && !root.get("name").is_some_and(Value::is_string)
        {
            root.insert("name".into(), json!(fallback_name));
        }
        let mut doc = collection::from_json(root, &mut self.ids, &mut notes)?;
        collection::sanitize_import(&mut doc, &mut notes);
        let (scenes, sources) = (doc.scenes.len() as u32, doc.sources.len() as u32);
        self.save()?;
        self.activate(self.new_collection_id(), doc)?;
        Ok(ImportReport {
            collection: self.active_info(),
            scenes,
            sources,
            notes,
        })
    }
}

/// Collection file stem → name, from the `manifest.json` Streamlabs Desktop keeps next to its
/// collection files.
fn streamlabs_names(dir: &Path) -> Vec<(String, String)> {
    let Ok(manifest) = read_json(&dir.join("manifest.json")) else {
        return Vec::new();
    };
    let collections = manifest["collections"].as_array();
    collections
        .into_iter()
        .flatten()
        .filter(|collection| collection["deleted"] != true)
        .filter_map(|collection| {
            // The id becomes a file name next to the manifest; anything else could leave the folder.
            let id = collection["id"].as_str().filter(|id| valid_id(id))?;
            Some((id.to_owned(), collection["name"].as_str()?.to_owned()))
        })
        .collect()
}

/// Finds the scene collections OBS Studio and Streamlabs Desktop keep under the OS data directory
/// (`%APPDATA%` on Windows, `~/Library/Application Support` on macOS).
pub fn find_importable(data_dir: &Path) -> Vec<ImportCandidate> {
    let candidate = |format, name, path: &Path| ImportCandidate {
        format,
        name,
        path: path.to_string_lossy().into_owned(),
    };

    let mut found: Vec<ImportCandidate> = json_files(&data_dir.join("obs-studio/basic/scenes"))
        .filter_map(|path| Some(candidate(ImportFormat::ObsStudio, read_name(&path)?, &path)))
        .collect();

    let streamlabs = data_dir.join("slobs-client/SceneCollections");
    for (id, name) in streamlabs_names(&streamlabs) {
        let path = streamlabs.join(format!("{id}.json"));
        if path.is_file() {
            found.push(candidate(ImportFormat::StreamlabsDesktop, name, &path));
        }
    }
    found.sort_by_key(|candidate| candidate.name.to_lowercase());
    found
}
