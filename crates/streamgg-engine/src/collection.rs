//! Scene collections as libobs-compatible JSON: the format OBS Studio writes, so an OBS scene
//! collection loads here without a separate importer and libobs can load what StreamGG saves.
//!
//! Field names follow `obs_save_source`, `scene_save_item` (libobs) and the OBS frontend's scene
//! collection writer. Every object keeps the fields this model does not interpret (`raw`) and
//! writes them back, so hotkeys, crops, blend modes and plugin data survive a round trip. Scenes
//! and sources keep their libobs `uuid`, and get one when the file has none.
//!
//! StreamGG-only data has no libobs field, so it goes where libobs keeps frontend data:
//! - `private_settings.streamgg_kind` / `streamgg_tipgg_widget` on a source,
//! - `private_settings.streamgg_vertical` on a scene item (its placement on the 9:16 canvas),
//! - `private_settings.streamgg_folders` on a scene and `streamgg_folder` on a scene item (the
//!   folders of the sources list),
//! - a top-level `streamgg` object for the canvases and studio mode.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::Error;
use crate::model::*;

/// The largest canvas side OBS and current GPUs accept.
const MAX_CANVAS_SIDE: u32 = 16384;

/// Whether a canvas of `size` can be used: at least 4 by 2, the smallest size OBS can run (it
/// rounds the width down to a multiple of 4 and the height to a multiple of 2 for its output).
pub(crate) fn canvas_size_usable(size: &CanvasSize) -> bool {
    (4..=MAX_CANVAS_SIDE).contains(&size.width) && (2..=MAX_CANVAS_SIDE).contains(&size.height)
}

pub(crate) const DEFAULT_CANVAS: CanvasSize = CanvasSize {
    width: 1920,
    height: 1080,
};
pub(crate) const DEFAULT_VERTICAL_CANVAS: CanvasSize = CanvasSize {
    width: 1080,
    height: 1920,
};

/// The two desktop and four mic/aux devices the OBS frontend stores outside the `sources` list.
const GLOBAL_AUDIO_KEYS: [&str; 6] = [
    "DesktopAudioDevice1",
    "DesktopAudioDevice2",
    "AuxAudioDevice1",
    "AuxAudioDevice2",
    "AuxAudioDevice3",
    "AuxAudioDevice4",
];

/// Where the slots of [`GlobalAudio`] are saved: the OBS frontend's keys of its first desktop
/// and first two mic/aux devices.
pub(crate) const GLOBAL_AUDIO_SLOTS: [(GlobalAudio, &str); 3] = [
    (GlobalAudio::Desktop, "DesktopAudioDevice1"),
    (GlobalAudio::Microphone, "AuxAudioDevice1"),
    (GlobalAudio::SecondInput, "AuxAudioDevice2"),
];

const FILTER_TYPES: [(FilterKind, &str); 16] = [
    (FilterKind::ColorCorrection, "color_filter"),
    (FilterKind::Crop, "crop_filter"),
    (FilterKind::ChromaKey, "chroma_key_filter"),
    (FilterKind::Mask, "mask_filter"),
    (FilterKind::Sharpen, "sharpness_filter"),
    (FilterKind::Lut, "clut_filter"),
    (FilterKind::VideoDelay, "async_delay_filter"),
    (FilterKind::NoiseSuppression, "noise_suppress_filter"),
    (FilterKind::Gain, "gain_filter"),
    (FilterKind::Compressor, "compressor_filter"),
    (FilterKind::Limiter, "limiter_filter"),
    (FilterKind::NoiseGate, "noise_gate_filter"),
    (FilterKind::Eq, "basic_eq_filter"),
    (FilterKind::Vst2, "vst_filter"),
    // libobs has no VST3 or Audio Unit filter; these ids are StreamGG's own.
    (FilterKind::Vst3, "streamgg_vst3_filter"),
    (FilterKind::AudioUnit, "streamgg_au_filter"),
];

/// Kind, libobs id and the name the transition is saved under.
const TRANSITION_TYPES: [(TransitionKind, &str, &str); 4] = [
    (TransitionKind::Cut, "cut_transition", "Cut"),
    (TransitionKind::Fade, "fade_transition", "Fade"),
    (TransitionKind::Stinger, "obs_stinger_transition", "Stinger"),
    // Not part of libobs: the id of the Move transition plugin.
    (TransitionKind::Move, "move_transition", "Move"),
];

/// `obs_bounds_type` 1 to 6, in order.
const FITS: [Fit; 6] = [
    Fit::Stretch,
    Fit::Contain,
    Fit::Cover,
    Fit::Width,
    Fit::Height,
    Fit::MaxOnly,
];

/// Hands out session ids. One counter for the whole engine, so an id is never reused, even
/// across collections: a late command can then never hit a different object by accident.
#[derive(Debug, Default)]
pub(crate) struct Ids(u32);

impl Ids {
    pub(crate) fn next(&mut self) -> u32 {
        self.0 += 1;
        self.0
    }
}

/// One scene collection in memory.
#[derive(Debug, Clone)]
pub(crate) struct Document {
    pub name: String,
    pub scenes: Vec<Scene>,
    pub sources: Vec<Source>,
    pub studio: Studio,
    pub canvases: Canvases,
    /// Top-level fields of the file this model does not interpret.
    pub raw: Settings,
}

/// Whether a shape's corner radii and border width are numbers from 0 to a canvas' longest side,
/// and its feathering a percentage.
pub(crate) fn valid_shape(shape: &Shape) -> bool {
    let fits = |pixels: f64| (0.0..=f64::from(MAX_CANVAS_SIDE)).contains(&pixels);
    fits(shape.corner_radius)
        && shape.radii().into_iter().all(fits)
        && fits(shape.border_width)
        && (0.0..=100.0).contains(&shape.feather)
}

/// The top-level `streamgg` object.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Extension {
    canvas: Option<CanvasSize>,
    vertical_canvas: Option<CanvasSize>,
    studio_mode: bool,
    /// The uuids of all sources in their order, which is the mixer's. The file's `sources` list
    /// cannot keep it: the global audio sources are stored apart from it.
    source_order: Vec<String>,
}

impl Document {
    /// An empty collection: one scene, nothing in it.
    pub(crate) fn new(name: String, scene_name: String, ids: &mut Ids) -> Self {
        let scene = new_scene(SceneId(ids.next()), scene_name);
        Self {
            name,
            studio: Studio {
                program_scene: scene.id,
                preview_scene: None,
                transition: default_transition(),
                quick_transitions: default_quick_transitions(),
            },
            scenes: vec![scene],
            sources: Vec::new(),
            canvases: Canvases {
                horizontal: DEFAULT_CANVAS,
                vertical: None,
            },
            raw: Map::new(),
        }
    }
}

/// A random version 4 UUID in the form libobs writes. std has no random numbers of its own, but
/// it seeds every `RandomState` from the OS.
pub(crate) fn new_uuid() -> String {
    use std::hash::{BuildHasher, RandomState};
    let half = || u128::from(RandomState::new().hash_one(0u8));
    // Version 4, variant 1 (RFC 9562).
    let bits = (half() << 64 | half()) & !(0xf << 76) & !(0x3 << 62) | 0x4 << 76 | 0x2 << 62;
    let hex = format!("{bits:032x}");
    [
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..],
    ]
    .join("-")
}

/// The `uuid` a loaded scene or source carries, or a new one. Like libobs, only a string of
/// UUID length counts.
fn take_uuid(raw: &mut Settings) -> String {
    take_string(raw, "uuid")
        .filter(|uuid| uuid.len() == 36)
        .unwrap_or_else(new_uuid)
}

/// `uuid`, or a new one when an earlier scene or source of the same file already has it: hotkeys
/// and scene items find their target by uuid, so two holders would make one of them unreachable.
fn unseen_uuid(uuid: String, seen: &mut HashSet<String>) -> String {
    let uuid = if seen.contains(&uuid) {
        new_uuid()
    } else {
        uuid
    };
    seen.insert(uuid.clone());
    uuid
}

pub(crate) fn new_scene(id: SceneId, name: String) -> Scene {
    Scene {
        id,
        uuid: new_uuid(),
        name,
        items: Vec::new(),
        folders: Vec::new(),
        item_counter: 0,
        raw: Map::new(),
    }
}

fn default_transition() -> Transition {
    Transition {
        kind: TransitionKind::Fade,
        duration_ms: 300,
        settings: Map::new(),
    }
}

/// What a new collection lists: a cut and two fades.
fn default_quick_transitions() -> Vec<QuickTransition> {
    [
        (TransitionKind::Cut, 300),
        (TransitionKind::Fade, 300),
        (TransitionKind::Fade, 500),
    ]
    .map(|(kind, duration_ms)| QuickTransition { kind, duration_ms })
    .to_vec()
}

/// `base`, or `base 2`, `base 3`… — the first that `taken` does not reject.
pub(crate) fn unique_name(base: &str, taken: impl Fn(&str) -> bool) -> String {
    if !taken(base) {
        return base.to_owned();
    }
    (2..)
        .map(|n| format!("{base} {n}"))
        .find(|name| !taken(name))
        .expect("an unbounded range always has a free name")
}

/// The starting point of a vertical layout: the horizontal layout scaled to the vertical canvas'
/// width and centred vertically, so nothing is cut off until the user rearranges it.
pub(crate) fn reflow(placement: &Placement, from: CanvasSize, to: CanvasSize) -> Placement {
    let scale = f64::from(to.width) / f64::from(from.width);
    let offset = (f64::from(to.height) - f64::from(from.height) * scale) / 2.0;
    let transform = placement.transform;
    Placement {
        visible: placement.visible,
        transform: Transform {
            x: transform.x * scale,
            y: transform.y * scale + offset,
            rotation: transform.rotation,
            flip_horizontal: transform.flip_horizontal,
            flip_vertical: transform.flip_vertical,
            sizing: match transform.sizing {
                Sizing::Box { width, height, fit } => Sizing::Box {
                    width: width * scale,
                    height: height * scale,
                    fit,
                },
                Sizing::Scale { x, y } => Sizing::Scale {
                    x: x * scale,
                    y: y * scale,
                },
            },
        },
    }
}

/// The libobs source type id a new source of `kind` gets on this OS, with the ScreenCaptureKit
/// `type` setting where one source type covers several kinds. `None` for [`SourceKind::Unknown`].
pub(crate) fn new_source_type(kind: SourceKind) -> Option<(&'static str, Option<i64>)> {
    use SourceKind::*;
    let mac = cfg!(target_os = "macos");
    let id = match kind {
        Display if mac => return Some(("screen_capture", Some(0))),
        Window if mac => return Some(("screen_capture", Some(1))),
        // No game capture hook on either system: ScreenCaptureKit captures the game as an
        // application, Windows Graphics Capture as its window.
        Game if mac => return Some(("screen_capture", Some(2))),
        Display => "monitor_capture",
        Window => "window_capture",
        Game => "game_capture",
        Camera if mac => "macos-avcapture",
        CaptureCard if mac => "macos-avcapture-fast",
        // On Windows cameras and capture cards are both DirectShow devices.
        Camera | CaptureCard => "dshow_input",
        Image => "image_source",
        Media => "ffmpeg_source",
        Text if mac => "text_ft2_source",
        Text => "text_gdiplus",
        AudioInput if mac => "coreaudio_input_capture",
        AudioInput => "wasapi_input_capture",
        AudioOutput if mac => "coreaudio_output_capture",
        AudioOutput => "wasapi_output_capture",
        AppAudio if mac => "sck_audio_capture",
        AppAudio => "wasapi_process_output_capture",
        Browser => "browser_source",
        Color => "color_source",
        Unknown => return None,
    };
    Some((id, None))
}

/// The settings key under which a source of the type `obs_id` names what it captures (a display,
/// a window, a camera, an audio device), as the scene collection format has it. `capture_type` is
/// the `type` setting of the macOS screen capture, which is one source type for three things.
/// `None` for a type that captures nothing one could choose.
pub(crate) fn device_key(obs_id: &str, capture_type: Option<i64>) -> Option<&'static str> {
    Some(match (obs_id, capture_type) {
        ("screen_capture", Some(1)) => "window",
        ("screen_capture", Some(2)) => "application",
        ("screen_capture", _) => "display_uuid",
        ("sck_audio_capture", _) => "application",
        ("macos-avcapture" | "macos-avcapture-fast", _) => "device",
        ("monitor_capture", _) => "monitor_id",
        ("window_capture" | "game_capture" | "wasapi_process_output_capture", _) => "window",
        ("dshow_input", _) => "video_device_id",
        (
            "coreaudio_input_capture"
            | "coreaudio_output_capture"
            | "wasapi_input_capture"
            | "wasapi_output_capture",
            _,
        ) => "device_id",
        _ => return None,
    })
}

/// The settings key that says whether a capture of the type `obs_id` shows the pointer, as the
/// scene collection format has it: on unless it says no. `None` for a type without a pointer.
pub(crate) fn cursor_key(obs_id: &str) -> Option<&'static str> {
    match obs_id {
        "screen_capture" | "display_capture" => Some("show_cursor"),
        // A type of both systems, each with a key of its own.
        "window_capture" if cfg!(target_os = "macos") => Some("show_cursor"),
        "window_capture" => Some("cursor"),
        "monitor_capture" | "game_capture" => Some("capture_cursor"),
        _ => None,
    }
}

/// Whether a capture of the type `obs_id` with these settings shows the pointer.
#[cfg(media)]
pub(crate) fn shows_cursor(obs_id: &str, settings: &Settings) -> bool {
    let value = cursor_key(obs_id).and_then(|key| settings.get(key));
    value.and_then(Value::as_bool).unwrap_or(true)
}

/// The kind of a source that carries no StreamGG marker, from its libobs type id.
fn source_kind(obs_id: &str, settings: &Settings) -> SourceKind {
    use SourceKind::*;
    match obs_id {
        "monitor_capture" | "display_capture" => Display,
        // ScreenCaptureKit: `type` 0 is a display, 1 a window, 2 an application.
        "screen_capture" => match settings.get("type").and_then(Value::as_i64) {
            Some(1 | 2) => Window,
            _ => Display,
        },
        "window_capture" => Window,
        "game_capture" => Game,
        "dshow_input" | "av_capture_input" | "macos-avcapture" => Camera,
        "macos-avcapture-fast" | "decklink-input" => CaptureCard,
        "image_source" => Image,
        "ffmpeg_source" | "vlc_source" => Media,
        "text_gdiplus" | "text_ft2_source" => Text,
        "wasapi_input_capture" | "coreaudio_input_capture" => AudioInput,
        "wasapi_output_capture" | "coreaudio_output_capture" => AudioOutput,
        "wasapi_process_output_capture" | "sck_audio_capture" => AppAudio,
        "browser_source" => Browser,
        "color_source" => Color,
        _ => Unknown,
    }
}

/// Whether a source gets a mixer channel, from its kind. A browser source only has audio the
/// mixer controls when its `reroute_audio` setting is on, a window or game capture the sound of
/// the window's application when its `capture_audio` setting is on.
pub(crate) fn has_audio(kind: SourceKind, settings: &Settings) -> bool {
    use SourceKind::*;
    match kind {
        AudioInput | AudioOutput | AppAudio | Media | CaptureCard => true,
        Browser => settings.get("reroute_audio") == Some(&Value::Bool(true)),
        Window | Game => settings.get("capture_audio") == Some(&Value::Bool(true)),
        _ => false,
    }
}

/// The size of a colour source, which its settings alone decide.
pub(crate) fn color_size(settings: &Settings) -> (u32, u32) {
    let side = |key: &str| {
        let pixels = settings.get(key).and_then(Value::as_u64);
        pixels.unwrap_or(400).clamp(1, 16384) as u32
    };
    (side("width"), side("height"))
}

/// The picture size a camera's settings name, which is the size OBS opened it at and scaled its
/// items against: the resolution set by hand of `dshow_input` (`res_type` 1), or the session
/// preset or format of the macOS capture. `None` when OBS took the device's default.
pub(crate) fn stated_size(obs_id: &str, settings: &Settings) -> Option<(u32, u32)> {
    let text = |key: &str| settings.get(key).and_then(Value::as_str);
    let pair = |text: &str| {
        let (width, height) = text.split_once('x')?;
        Some((width.trim().parse().ok()?, height.trim().parse().ok()?))
    };
    let size = match obs_id {
        "dshow_input" if settings.get("res_type").and_then(Value::as_i64) == Some(1) => {
            pair(text("resolution")?)
        }
        "macos-avcapture" | "macos-avcapture-fast" | "av_capture_input" | "av_capture_input_v2" => {
            if settings.get("use_preset").and_then(Value::as_bool) == Some(false) {
                // A JSON object, which OBS stores as a string.
                let format = settings.get("resolution")?;
                let parsed = format.as_str().and_then(|s| serde_json::from_str(s).ok());
                let format = parsed.as_ref().unwrap_or(format);
                let side = |key: &str| u32::try_from(format.get(key)?.as_u64()?).ok();
                Some((side("width")?, side("height")?))
            } else {
                // `AVCaptureSessionPreset1280x720`; `High` and the like name no size.
                pair(text("preset")?.strip_prefix("AVCaptureSessionPreset")?)
            }
        }
        _ => None,
    };
    size.filter(|(width, height)| *width > 0 && *height > 0)
}

pub(crate) fn filter_obs_id(kind: FilterKind) -> Option<&'static str> {
    FILTER_TYPES
        .iter()
        .find(|(known, _)| *known == kind)
        .map(|(_, id)| *id)
}

fn filter_kind(obs_id: &str) -> FilterKind {
    FILTER_TYPES
        .iter()
        .find(|(_, id)| *id == obs_id)
        .map_or(FilterKind::Unknown, |(kind, _)| *kind)
}

// ---------------------------------------------------------------------------------------------
// Save
// ---------------------------------------------------------------------------------------------

pub(crate) fn to_json(doc: &Document) -> Value {
    let mut root = doc.raw.clone();

    let mut sources = Vec::new();
    for source in &doc.sources {
        let slot = GLOBAL_AUDIO_SLOTS
            .iter()
            .find(|(slot, _)| Some(*slot) == source.global_audio);
        match slot {
            Some((_, key)) => {
                root.insert((*key).into(), save_source(source));
            }
            None => sources.push(save_source(source)),
        }
    }
    sources.extend(
        doc.scenes
            .iter()
            .map(|scene| save_scene(scene, &doc.sources)),
    );
    root.insert("name".into(), json!(doc.name));
    root.insert("sources".into(), Value::Array(sources));
    root.insert(
        "scene_order".into(),
        doc.scenes
            .iter()
            .map(|scene| json!({ "name": scene.name }))
            .collect(),
    );

    let scene_name = |id: SceneId| {
        doc.scenes
            .iter()
            .find(|scene| scene.id == id)
            .map_or("", |scene| scene.name.as_str())
    };
    let studio = &doc.studio;
    root.insert(
        "current_scene".into(),
        json!(scene_name(
            studio.preview_scene.unwrap_or(studio.program_scene)
        )),
    );
    root.insert(
        "current_program_scene".into(),
        json!(scene_name(studio.program_scene)),
    );

    let (_, transition_id, transition_name) = TRANSITION_TYPES
        .iter()
        .find(|(kind, ..)| *kind == studio.transition.kind)
        .expect("every transition kind has a libobs id");
    // Transitions the file had and this model cannot use stay listed.
    let mut transitions: Vec<Value> = match root.remove("transitions") {
        Some(Value::Array(list)) => list
            .into_iter()
            .filter(|entry| entry["name"] != *transition_name)
            .collect(),
        _ => Vec::new(),
    };
    transitions.push(json!({
        "name": transition_name,
        "id": transition_id,
        "settings": studio.transition.settings,
    }));
    root.insert("transitions".into(), Value::Array(transitions));
    root.insert("current_transition".into(), json!(transition_name));
    let quick: Vec<Value> = studio
        .quick_transitions
        .iter()
        .zip(1..)
        .map(|(quick, id)| {
            json!({
                "name": transition_name_of(quick.kind),
                "duration": quick.duration_ms,
                "hotkeys": [],
                "id": id,
                "fade_to_black": false,
            })
        })
        .collect();
    root.insert("quick_transitions".into(), Value::Array(quick));
    root.insert(
        "transition_duration".into(),
        json!(studio.transition.duration_ms),
    );

    let extension = Extension {
        canvas: Some(doc.canvases.horizontal),
        vertical_canvas: doc.canvases.vertical,
        studio_mode: studio.preview_scene.is_some(),
        source_order: doc.sources.iter().map(|s| s.uuid.clone()).collect(),
    };
    root.insert(
        "streamgg".into(),
        serde_json::to_value(extension).expect("plain data serialises"),
    );
    Value::Object(root)
}

fn marker<T: Serialize>(value: T) -> Value {
    serde_json::to_value(value).expect("plain enums serialise")
}

fn private_settings(object: &mut Settings) -> &mut Settings {
    let slot = object
        .entry("private_settings")
        .or_insert_with(|| json!({}));
    if !slot.is_object() {
        *slot = json!({});
    }
    slot.as_object_mut().expect("just made an object")
}

/// libobs' source flag that downmixes a source to mono (`OBS_SOURCE_FLAG_FORCE_MONO`).
const FORCE_MONO: i64 = 1 << 1;

/// The sync offset, balance, mono flag and tracks of a libobs source as the model has them, with
/// libobs' defaults for keys that are missing. An offset the mixer cannot apply is clamped.
fn obs_audio(source: &Settings) -> (i32, f64, bool, u8) {
    let get = |key: &str| source.get(key);
    let nanos = get("sync").and_then(Value::as_i64).unwrap_or(0);
    let (low, high) = (*SYNC_OFFSET_MS.start(), *SYNC_OFFSET_MS.end());
    let sync_offset_ms = (nanos / 1_000_000).clamp(low.into(), high.into()) as i32;
    let balance = get("balance")
        .and_then(Value::as_f64)
        .filter(|b| b.is_finite());
    let balance = balance.unwrap_or(0.5).clamp(0.0, 1.0) * 2.0 - 1.0;
    let mono = get("flags").and_then(Value::as_i64).unwrap_or(0) & FORCE_MONO != 0;
    let mixers = get("mixers").and_then(Value::as_i64);
    let tracks = (mixers.unwrap_or(ALL_TRACKS.into()) & i64::from(ALL_TRACKS)) as u8;
    (sync_offset_ms, balance, mono, tracks)
}

fn save_source(source: &Source) -> Value {
    let mut out = source.raw.clone();
    out.insert("name".into(), json!(source.name));
    out.insert("uuid".into(), json!(source.uuid));
    out.insert("id".into(), json!(source.obs_id));

    let mut settings = source.settings.clone();
    if source.tipgg_widget.is_some() {
        // A TipGG overlay URL embeds the overlay token, and tokens never go to disk (CLAUDE.md, Hard rules).
        settings.remove("url");
    }
    out.insert("settings".into(), Value::Object(settings));

    if let Some(audio) = source.audio {
        let monitoring = match audio.monitoring {
            Monitoring::Off => 0,
            Monitoring::MonitorOnly => 1,
            Monitoring::MonitorAndOutput => 2,
        };
        out.insert("volume".into(), json!(audio.volume));
        out.insert("muted".into(), json!(audio.muted));
        out.insert("monitoring_type".into(), json!(monitoring));
        // libobs 33 reads this flag instead of the type for files it wrote itself.
        out.insert("monitoring_enabled".into(), json!(monitoring != 0));
        // Written only when they changed: what libobs wrote stays as it was (a negative sync
        // offset, which the mixer cannot apply, or flags StreamGG does not know), and a key
        // that was never there stays away, which libobs reads as its default.
        let (sync_offset_ms, balance, mono, tracks) = obs_audio(&out);
        if sync_offset_ms != audio.sync_offset_ms {
            let nanos = i64::from(audio.sync_offset_ms) * 1_000_000;
            out.insert("sync".into(), json!(nanos));
        }
        if balance != audio.balance {
            out.insert("balance".into(), json!((audio.balance + 1.0) / 2.0));
        }
        if mono != audio.mono {
            let flags = out.get("flags").and_then(Value::as_i64).unwrap_or(0);
            out.insert("flags".into(), json!(flags ^ FORCE_MONO));
        }
        if tracks != audio.tracks {
            out.insert("mixers".into(), json!(audio.tracks));
        }
    }
    let hidden = source.audio.is_some_and(|audio| audio.hidden_in_mixer);

    let filters = source.filters.iter().map(|filter| {
        let mut out = filter.raw.clone();
        out.insert("name".into(), json!(filter.name));
        out.insert("id".into(), json!(filter.obs_id));
        out.insert("enabled".into(), json!(filter.enabled));
        out.insert("settings".into(), Value::Object(filter.settings.clone()));
        Value::Object(out)
    });
    out.insert("filters".into(), filters.collect());

    let private = private_settings(&mut out);
    private.insert("streamgg_kind".into(), marker(source.kind));
    match source.tipgg_widget {
        Some(widget) => private.insert("streamgg_tipgg_widget".into(), marker(widget)),
        None => private.remove("streamgg_tipgg_widget"),
    };
    // The key OBS Studio's mixer uses, so the flag survives an import either way.
    if hidden {
        private.insert("mixer_hidden".into(), json!(true));
    } else {
        private.remove("mixer_hidden");
    }
    Value::Object(out)
}

fn save_scene(scene: &Scene, sources: &[Source]) -> Value {
    let mut out = scene.raw.clone();
    out.insert("name".into(), json!(scene.name));
    out.insert("uuid".into(), json!(scene.uuid));
    out.insert("id".into(), json!("scene"));
    let private = private_settings(&mut out);
    if scene.folders.is_empty() {
        private.remove("streamgg_folders");
    } else {
        private.insert("streamgg_folders".into(), json!(scene.folders));
    }

    let mut settings = match out.remove("settings") {
        Some(Value::Object(settings)) => settings,
        _ => Map::new(),
    };
    // libobs lists items back to front.
    let items = scene.items.iter().rev().filter_map(|item| {
        let source = sources.iter().find(|source| source.id == item.source)?;
        Some(save_item(item, source))
    });
    settings.insert("items".into(), items.collect());
    settings.insert("id_counter".into(), json!(scene.item_counter));
    out.insert("settings".into(), Value::Object(settings));
    Value::Object(out)
}

fn save_item(item: &SceneItem, source: &Source) -> Value {
    let mut out = item.raw.clone();
    out.insert("name".into(), json!(source.name));
    out.insert("source_uuid".into(), json!(source.uuid));
    out.insert("id".into(), json!(item.id.0));
    out.insert("locked".into(), json!(item.locked));
    out.insert("crop_left".into(), json!(item.crop.left));
    out.insert("crop_top".into(), json!(item.crop.top));
    out.insert("crop_right".into(), json!(item.crop.right));
    out.insert("crop_bottom".into(), json!(item.crop.bottom));
    write_placement(&mut out, &item.horizontal);

    let private = private_settings(&mut out);
    match &item.vertical {
        Some(placement) => {
            let mut vertical = Map::new();
            write_placement(&mut vertical, placement);
            private.insert("streamgg_vertical".into(), Value::Object(vertical));
        }
        None => {
            private.remove("streamgg_vertical");
        }
    }
    match item.folder {
        Some(folder) => private.insert("streamgg_folder".into(), json!(folder)),
        None => private.remove("streamgg_folder"),
    };
    match item.shape.is_plain() {
        true => private.remove("streamgg_shape"),
        false => private.insert("streamgg_shape".into(), json!(item.shape)),
    };
    Value::Object(out)
}

fn write_placement(out: &mut Settings, placement: &Placement) {
    let transform = &placement.transform;
    out.insert("visible".into(), json!(placement.visible));
    out.insert("pos".into(), json!({ "x": transform.x, "y": transform.y }));
    out.insert("rot".into(), json!(transform.rotation));
    match transform.sizing {
        Sizing::Box { width, height, fit } => {
            let bounds_type = FITS.iter().position(|known| *known == fit).unwrap_or(0) + 1;
            out.insert("bounds_type".into(), json!(bounds_type));
            out.insert("bounds".into(), json!({ "x": width, "y": height }));
            // libobs flips a box in place when its scale is negative; OBS saves a flip so too.
            let axis = |axis: &str, flipped: bool| {
                let saved = out.get("scale").and_then(|s| s.get(axis)?.as_f64());
                let size = saved.unwrap_or(1.0).abs();
                if flipped { -size } else { size }
            };
            let x = axis("x", transform.flip_horizontal);
            let y = axis("y", transform.flip_vertical);
            out.insert("scale".into(), json!({ "x": x, "y": y }));
        }
        Sizing::Scale { x, y } => {
            out.insert("bounds_type".into(), json!(0));
            out.insert("scale".into(), json!({ "x": x, "y": y }));
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Load
// ---------------------------------------------------------------------------------------------

fn take_string(object: &mut Settings, key: &str) -> Option<String> {
    match object.remove(key) {
        Some(Value::String(text)) => Some(text),
        _ => None,
    }
}

fn take_object(object: &mut Settings, key: &str) -> Settings {
    match object.remove(key) {
        Some(Value::Object(inner)) => inner,
        _ => Map::new(),
    }
}

fn take_objects(object: &mut Settings, key: &str) -> Vec<Settings> {
    match object.remove(key) {
        Some(Value::Array(list)) => list
            .into_iter()
            .filter_map(|entry| match entry {
                Value::Object(entry) => Some(entry),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn note(notes: &mut Vec<ImportNote>, kind: ImportNoteKind, subject: &str, detail: &str) {
    notes.push(ImportNote {
        kind,
        subject: subject.to_owned(),
        detail: detail.to_owned(),
    });
}

/// Removes from a collection file someone else wrote what must not be taken on trust: the CSS of a
/// TipGG widget source (it would style the page that carries the overlay token), and paths to
/// another machine (on Windows, opening one sends the user's login to that machine). Each removal
/// gets a note.
pub(crate) fn sanitize_import(doc: &mut Document, notes: &mut Vec<ImportNote>) {
    for source in &mut doc.sources {
        if source.tipgg_widget.is_some()
            && let Some(css) = source.settings.remove("css")
            && css.as_str().is_some_and(|css| !css.trim().is_empty())
        {
            note(
                notes,
                ImportNoteKind::WidgetStyleRemoved,
                &source.name,
                "css",
            );
        }
        let filters = source.filters.iter_mut().map(|filter| &mut filter.settings);
        for settings in std::iter::once(&mut source.settings).chain(filters) {
            for (key, value) in settings.iter_mut() {
                if clear_network_paths(value) {
                    note(notes, ImportNoteKind::NetworkPathRemoved, &source.name, key);
                }
            }
        }
    }
}

/// Empties every string in `value` that names a file on another machine; true if one was found.
fn clear_network_paths(value: &mut Value) -> bool {
    match value {
        Value::String(text) if is_network_path(text) => {
            text.clear();
            true
        }
        Value::Array(items) => items
            .iter_mut()
            .fold(false, |found, item| clear_network_paths(item) | found),
        Value::Object(fields) => fields
            .values_mut()
            .fold(false, |found, item| clear_network_paths(item) | found),
        _ => false,
    }
}

/// A UNC path (`\\host\share`, `//host/share`, `\\?\UNC\…`) or a `file:` URL with a host.
/// `\\?\C:\…` is a long local path and stays.
fn is_network_path(text: &str) -> bool {
    let text = text.trim();
    let is_slash = |c: char| c == '/' || c == '\\';
    if let Some(rest) = text.strip_prefix(['\\', '/'])
        && rest.starts_with(is_slash)
    {
        let long_local = rest[1..].strip_prefix("?\\").is_some_and(|rest| {
            let drive = rest.as_bytes();
            drive.len() >= 2 && drive[0].is_ascii_alphabetic() && drive[1] == b':'
        });
        return !long_local;
    }
    let Some(rest) = text
        .get(..5)
        .filter(|scheme| scheme.eq_ignore_ascii_case("file:"))
        .map(|_| &text[5..])
    else {
        return false;
    };
    let path = rest.trim_start_matches(is_slash);
    match rest.len() - path.len() {
        2 => {
            let host = path.split(is_slash).next().unwrap_or_default();
            let drive = host.len() == 2 && host.ends_with([':', '|']);
            !host.is_empty() && !host.eq_ignore_ascii_case("localhost") && !drive
        }
        slashes => slashes >= 4,
    }
}

/// Reads a scene collection. `notes` receives everything that could not be mapped; a collection
/// StreamGG saved itself produces none.
pub(crate) fn from_json(
    root: Value,
    ids: &mut Ids,
    notes: &mut Vec<ImportNote>,
) -> Result<Document, Error> {
    let Value::Object(mut raw) = root else {
        return Err(Error::Collection("the file is not a JSON object".into()));
    };
    let name = take_string(&mut raw, "name").unwrap_or_else(|| "Untitled".into());
    let extension: Extension = match raw.remove("streamgg") {
        Some(value) => serde_json::from_value(value)
            .map_err(|error| Error::Collection(format!("invalid `streamgg` data: {error}")))?,
        None => Extension::default(),
    };

    let mut entries: Vec<(Settings, Option<GlobalAudio>)> = take_objects(&mut raw, "sources")
        .into_iter()
        .map(|entry| (entry, None))
        .collect();
    for key in GLOBAL_AUDIO_KEYS {
        if let Some(Value::Object(device)) = raw.remove(key) {
            let slot = GLOBAL_AUDIO_SLOTS.iter().find(|(_, known)| *known == key);
            entries.push((device, slot.map(|(slot, _)| *slot)));
        }
    }
    let groups: HashSet<String> = raw
        .get("groups")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|group| group["name"].as_str().map(str::to_owned))
        .collect();

    // Names are unique across scenes and sources, like in OBS. A file that breaks this gets the
    // later duplicates renamed.
    let mut names = HashSet::new();
    let mut sources = Vec::new();
    let mut scene_entries = Vec::new();
    let mut by_uuid = HashMap::new();
    let mut by_name = HashMap::new();
    let mut uuids = HashSet::new();
    for (mut entry, global_audio) in entries {
        let obs_id = take_string(&mut entry, "id")
            .ok_or_else(|| Error::Collection("a source has no type id".into()))?;
        if obs_id == "scene" {
            scene_entries.push(entry);
            continue;
        }
        let original = take_string(&mut entry, "name").unwrap_or_else(|| obs_id.clone());
        let mut source = load_source(obs_id, &original, entry, ids, &mut names, notes);
        source.global_audio = global_audio;
        // The first holder of a uuid keeps it, so the items that name it stay on that source.
        source.uuid = unseen_uuid(source.uuid, &mut uuids);
        by_uuid.insert(source.uuid.clone(), source.id);
        by_name.entry(original).or_insert(source.id);
        sources.push(source);
    }

    let scene_names: HashSet<String> = scene_entries
        .iter()
        .filter_map(|entry| entry.get("name").and_then(Value::as_str))
        .map(str::to_owned)
        .collect();
    let lookup = Lookup {
        by_uuid,
        by_name,
        scene_names,
        groups,
    };
    // Stable, so sources the order does not mention (added by another app) keep theirs at the end.
    if !extension.source_order.is_empty() {
        // First mention wins; an index keeps a long order from a hand-edited file cheap to apply.
        let mut order = std::collections::HashMap::new();
        for (at, uuid) in extension.source_order.iter().enumerate() {
            order.entry(uuid.as_str()).or_insert(at);
        }
        sources.sort_by_key(|source| {
            order
                .get(source.uuid.as_str())
                .copied()
                .unwrap_or(usize::MAX)
        });
    }
    let mut scenes: Vec<Scene> = scene_entries
        .into_iter()
        .map(|entry| {
            let mut scene = load_scene(entry, ids, &mut names, &lookup, notes);
            scene.uuid = unseen_uuid(scene.uuid, &mut uuids);
            scene
        })
        .collect();
    if scenes.is_empty() {
        let name = unique_name("Scene", |name| names.contains(name));
        scenes.push(new_scene(SceneId(ids.next()), name));
    }

    if let Some(Value::Array(order)) = raw.remove("scene_order") {
        // Stable, so scenes the list does not mention keep their order at the end.
        scenes.sort_by_key(|scene| {
            order
                .iter()
                .position(|entry| entry["name"] == scene.name)
                .unwrap_or(usize::MAX)
        });
    }

    let mut scene_named = |key: &str| {
        let name = take_string(&mut raw, key)?;
        scenes.iter().find(|scene| scene.name == name).map(|s| s.id)
    };
    let current = scene_named("current_scene");
    let program_scene = scene_named("current_program_scene")
        .or(current)
        .unwrap_or(scenes[0].id);
    let studio = Studio {
        program_scene,
        preview_scene: extension
            .studio_mode
            .then(|| current.unwrap_or(program_scene)),
        transition: load_transition(&mut raw, notes),
        quick_transitions: load_quick_transitions(&mut raw),
    };

    let resolution = raw.get("resolution").and_then(|size| {
        let side = |key: &str| u32::try_from(size[key].as_u64()?).ok().filter(|n| *n > 0);
        Some(CanvasSize {
            width: side("x")?,
            height: side("y")?,
        })
    });
    // A size from a hand-edited file that cannot be used is not taken: a zero side would also
    // turn every placement into NaN.
    let canvases = Canvases {
        horizontal: extension
            .canvas
            .filter(canvas_size_usable)
            .or(resolution.filter(canvas_size_usable))
            .unwrap_or(DEFAULT_CANVAS),
        vertical: extension.vertical_canvas.filter(canvas_size_usable),
    };
    if let Some(vertical) = canvases.vertical {
        // While the vertical canvas exists every item has a place on it. An item that comes
        // without one (a Streamlabs item that only shows horizontally) starts hidden there.
        for item in scenes.iter_mut().flat_map(|scene| &mut scene.items) {
            item.vertical.get_or_insert_with(|| Placement {
                visible: false,
                ..reflow(&item.horizontal, canvases.horizontal, vertical)
            });
        }
    }
    Ok(Document {
        name,
        scenes,
        sources,
        studio,
        canvases,
        raw,
    })
}

fn load_source(
    obs_id: String,
    original_name: &str,
    mut raw: Settings,
    ids: &mut Ids,
    names: &mut HashSet<String>,
    notes: &mut Vec<ImportNote>,
) -> Source {
    let name = unique_name(original_name, |name| names.contains(name));
    names.insert(name.clone());
    let settings = take_object(&mut raw, "settings");

    let private = raw.get("private_settings").and_then(Value::as_object);
    let marked = |key: &str| private.and_then(|private| private.get(key)).cloned();
    let kind = marked("streamgg_kind")
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_else(|| source_kind(&obs_id, &settings));
    let tipgg_widget =
        marked("streamgg_tipgg_widget").and_then(|value| serde_json::from_value(value).ok());
    let hidden_in_mixer = marked("mixer_hidden") == Some(Value::Bool(true));
    if kind == SourceKind::Unknown {
        note(notes, ImportNoteKind::UnknownSourceKept, &name, &obs_id);
    }

    let filters = take_objects(&mut raw, "filters")
        .into_iter()
        .map(|mut filter| {
            let obs_id = take_string(&mut filter, "id").unwrap_or_default();
            let kind = filter_kind(&obs_id);
            let filter_name = take_string(&mut filter, "name").unwrap_or_else(|| obs_id.clone());
            if kind == FilterKind::Unknown {
                let subject = format!("{name} › {filter_name}");
                note(notes, ImportNoteKind::UnknownFilterKept, &subject, &obs_id);
            }
            Filter {
                id: FilterId(ids.next()),
                name: filter_name,
                kind,
                obs_id,
                enabled: filter.remove("enabled").and_then(|v| v.as_bool()) != Some(false),
                settings: take_object(&mut filter, "settings"),
                plugin: None,
                raw: filter,
            }
        })
        .collect();

    let audio = has_audio(kind, &settings).then(|| {
        let enabled = raw.remove("monitoring_enabled").and_then(|v| v.as_bool());
        let monitoring = match raw.remove("monitoring_type").and_then(|v| v.as_i64()) {
            Some(1) => Monitoring::MonitorOnly,
            Some(2) => Monitoring::MonitorAndOutput,
            Some(_) => Monitoring::Off,
            None if enabled == Some(true) => Monitoring::MonitorAndOutput,
            None => Monitoring::Off,
        };
        // These keys stay in `raw` too: saving compares with them, see `save_source`.
        let (sync_offset_ms, balance, mono, tracks) = obs_audio(&raw);
        AudioChannel {
            volume: raw.remove("volume").and_then(|v| v.as_f64()).unwrap_or(1.0),
            muted: raw.remove("muted").and_then(|v| v.as_bool()) == Some(true),
            monitoring,
            hidden_in_mixer,
            sync_offset_ms,
            balance,
            mono,
            tracks,
        }
    });

    Source {
        id: SourceId(ids.next()),
        uuid: take_uuid(&mut raw),
        name,
        kind,
        obs_id,
        tipgg_widget,
        settings,
        filters,
        audio,
        global_audio: None,
        raw,
    }
}

/// How scene items find what they point at.
struct Lookup {
    by_uuid: HashMap<String, SourceId>,
    by_name: HashMap<String, SourceId>,
    scene_names: HashSet<String>,
    groups: HashSet<String>,
}

fn load_scene(
    mut raw: Settings,
    ids: &mut Ids,
    names: &mut HashSet<String>,
    lookup: &Lookup,
    notes: &mut Vec<ImportNote>,
) -> Scene {
    let original = take_string(&mut raw, "name").unwrap_or_else(|| "Scene".into());
    let name = unique_name(&original, |name| names.contains(name));
    names.insert(name.clone());

    let mut settings = take_object(&mut raw, "settings");
    let entries = take_objects(&mut settings, "items");
    // Folders (`private_settings.streamgg_folders`): unreadable entries and repeated ids are dropped.
    let mut folders: Vec<Folder> = raw
        .get("private_settings")
        .and_then(|private| private.get("streamgg_folders"))
        .and_then(|folders| serde_json::from_value(folders.clone()).ok())
        .unwrap_or_default();
    let mut folder_ids = HashSet::new();
    folders.retain(|folder| folder_ids.insert(folder.id));
    let item_id = |entry: &Settings| {
        entry
            .get("id")
            .and_then(Value::as_u64)
            .and_then(|id| u32::try_from(id).ok())
    };
    let mut item_counter = settings
        .remove("id_counter")
        .and_then(|counter| u32::try_from(counter.as_u64()?).ok())
        .into_iter()
        .chain(entries.iter().filter_map(item_id))
        .max()
        .unwrap_or(0);
    // What is left of the scene's own settings (custom size) goes back as it was.
    raw.insert("settings".into(), Value::Object(settings));

    let mut seen = HashSet::new();
    let mut items = Vec::new();
    for mut entry in entries {
        let item_name = take_string(&mut entry, "name").unwrap_or_default();
        let source = take_string(&mut entry, "source_uuid")
            .and_then(|uuid| lookup.by_uuid.get(&uuid))
            .or_else(|| lookup.by_name.get(&item_name));
        let Some(&source) = source else {
            let (kind, subject, detail) = if lookup.groups.contains(&item_name) {
                (ImportNoteKind::GroupFlattened, &item_name, &name)
            } else if lookup.scene_names.contains(&item_name) {
                (ImportNoteKind::NestedSceneSkipped, &name, &item_name)
            } else {
                (ImportNoteKind::MissingSourceSkipped, &name, &item_name)
            };
            note(notes, kind, subject, detail);
            continue;
        };

        // libobs saves every child of a group a second time, flagged, with its transform already
        // worked out in scene space. Loading those copies as ordinary items dissolves the group.
        entry.remove("group_item_backup");
        // libobs prefers the relative copies of the transform when they exist; this model edits
        // the absolute ones, so the relative ones would go stale.
        for key in ["pos_rel", "scale_rel", "bounds_rel", "scale_ref"] {
            entry.remove(key);
        }

        let id = item_id(&entry)
            .filter(|id| seen.insert(*id))
            .unwrap_or_else(|| {
                item_counter = item_counter.wrapping_add(1);
                seen.insert(item_counter);
                item_counter
            });
        let vertical = entry
            .get("private_settings")
            .and_then(|private| private.get("streamgg_vertical"))
            .and_then(Value::as_object)
            .map(read_placement);
        let folder = entry
            .get("private_settings")
            .and_then(|private| private.get("streamgg_folder"))
            .and_then(|folder| serde_json::from_value::<FolderId>(folder.clone()).ok())
            .filter(|folder| folders.iter().any(|known| known.id == *folder));
        // A shape that does not read, or reads as nonsense, is no shape.
        let shape = entry
            .get("private_settings")
            .and_then(|private| private.get("streamgg_shape"))
            .and_then(|shape| serde_json::from_value::<Shape>(shape.clone()).ok())
            .filter(valid_shape)
            .unwrap_or_default();
        // The cast takes a negative crop, which cuts nothing, as 0.
        let crop = |edge: &str| entry.get(edge).and_then(Value::as_f64).unwrap_or(0.0) as u32;
        let crop = Crop {
            left: crop("crop_left"),
            top: crop("crop_top"),
            right: crop("crop_right"),
            bottom: crop("crop_bottom"),
        };
        items.push(SceneItem {
            id: ItemId(id),
            source,
            locked: entry.get("locked").and_then(Value::as_bool) == Some(true),
            horizontal: read_placement(&entry),
            vertical,
            folder,
            shape,
            crop,
            raw: entry,
        });
    }
    items.reverse();

    Scene {
        id: SceneId(ids.next()),
        uuid: take_uuid(&mut raw),
        name,
        items,
        folders,
        item_counter,
        raw,
    }
}

fn read_placement(object: &Settings) -> Placement {
    let vec2 = |key: &str, default: f64| {
        let axis = |axis: &str| {
            object
                .get(key)
                .and_then(|vec| vec.get(axis))
                .and_then(Value::as_f64)
                .unwrap_or(default)
        };
        (axis("x"), axis("y"))
    };
    let bounds_type = object.get("bounds_type").and_then(Value::as_u64);
    let fit = bounds_type.and_then(|n| FITS.get((n as usize).checked_sub(1)?));
    let scale = vec2("scale", 1.0);
    let (sizing, flipped) = match fit {
        Some(&fit) => {
            let (width, height) = vec2("bounds", 0.0);
            let flipped = (scale.0 < 0.0, scale.1 < 0.0);
            (Sizing::Box { width, height, fit }, flipped)
        }
        None => {
            let (x, y) = scale;
            (Sizing::Scale { x, y }, (false, false))
        }
    };
    let (x, y) = vec2("pos", 0.0);
    Placement {
        visible: object.get("visible").and_then(Value::as_bool) != Some(false),
        transform: Transform {
            x,
            y,
            rotation: object.get("rot").and_then(Value::as_f64).unwrap_or(0.0),
            sizing,
            flip_horizontal: flipped.0,
            flip_vertical: flipped.1,
        },
    }
}

fn transition_name_of(kind: TransitionKind) -> &'static str {
    TRANSITION_TYPES
        .iter()
        .find(|(listed, ..)| *listed == kind)
        .map(|(.., name)| *name)
        .expect("every transition kind has a libobs id")
}

/// The file's quick transitions. Each names a transition: one of the file's `transitions` or a
/// built-in one; those this model has no kind for are left out. A file without the key gets the
/// defaults.
fn load_quick_transitions(raw: &mut Settings) -> Vec<QuickTransition> {
    let Some(Value::Array(listed)) = raw.remove("quick_transitions") else {
        return default_quick_transitions();
    };
    let kind_named = |name: &str| {
        let obs_id = raw
            .get("transitions")
            .and_then(Value::as_array)
            .and_then(|list| list.iter().find(|entry| entry["name"] == name))
            .and_then(|entry| entry["id"].as_str());
        TRANSITION_TYPES
            .iter()
            .find(|(_, id, built_in)| match obs_id {
                Some(obs_id) => *id == obs_id,
                None => *built_in == name,
            })
            .map(|(kind, ..)| *kind)
    };
    listed
        .iter()
        .filter_map(|entry| {
            Some(QuickTransition {
                kind: kind_named(entry["name"].as_str()?)?,
                duration_ms: entry["duration"]
                    .as_u64()
                    .and_then(|ms| u32::try_from(ms).ok())
                    .unwrap_or(default_transition().duration_ms),
            })
        })
        .collect()
}

fn load_transition(raw: &mut Settings, notes: &mut Vec<ImportNote>) -> Transition {
    let current = take_string(raw, "current_transition").unwrap_or_default();
    let duration_ms = raw
        .remove("transition_duration")
        .and_then(|duration| u32::try_from(duration.as_u64()?).ok())
        .unwrap_or(default_transition().duration_ms);

    let listed = raw
        .get("transitions")
        .and_then(Value::as_array)
        .and_then(|list| list.iter().find(|entry| entry["name"] == current.as_str()));
    let (kind, settings) = match listed {
        Some(entry) => {
            let obs_id = entry["id"].as_str().unwrap_or_default();
            match TRANSITION_TYPES.iter().find(|(_, id, _)| *id == obs_id) {
                Some((kind, ..)) => (
                    *kind,
                    entry["settings"].as_object().cloned().unwrap_or_default(),
                ),
                None => {
                    note(notes, ImportNoteKind::TransitionReplaced, &current, obs_id);
                    (TransitionKind::Fade, Map::new())
                }
            }
        }
        // OBS does not list its built-in Cut and Fade, it only names the current one.
        None if current == "Cut" => (TransitionKind::Cut, Map::new()),
        None => (TransitionKind::Fade, Map::new()),
    };
    Transition {
        kind,
        duration_ms,
        settings,
    }
}
