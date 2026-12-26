//! The engine's state model. These types are also the IPC types: the shell forwards them unchanged.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use specta::Type;

// Floats are exported as `specta_typescript::Number`: a bare `f64` becomes `number | null` in the
// bindings because NaN has no JSON form, and every float here is validated finite.

/// libobs-style settings: a free-form JSON object whose keys belong to the source, filter or
/// transition type (`obs_data_t`).
pub type Settings = Map<String, Value>;

/// What a [`Settings`] value looks like to TypeScript. `serde_json::Value` itself cannot be
/// exported: its integers are 64-bit, which the bindings refuse to map onto a JS number.
#[derive(Serialize, Type)]
#[serde(untagged)]
pub enum JsonValue {
    Null,
    Bool(bool),
    Number(#[specta(type = specta_typescript::Number)] f64),
    String(String),
    Array(Vec<JsonValue>),
    Object(JsonObject),
}

pub type JsonObject = std::collections::HashMap<String, JsonValue>;

/// A settings patch as a command receives it: keys overwrite, `null` resets a key to its default.
#[derive(Debug, Clone, Deserialize, Type)]
pub struct SettingsPatch(#[specta(type = JsonObject)] pub Settings);

macro_rules! id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
        pub struct $name(pub u32);
    };
}

id!(
    /// Identifies a scene for this session. Ids are never reused, and never survive a restart.
    SceneId
);
id!(
    /// Identifies a source for this session. `0` is reserved for the stream mix in meter frames.
    SourceId
);
id!(
    /// Identifies an item inside its scene (the libobs scene item id). Unique per scene only.
    ItemId
);
id!(
    /// Identifies a filter for this session.
    FilterId
);
id!(
    /// Identifies a folder inside its scene. Unique per scene only; saved with the collection.
    FolderId
);

/// A named folder of a scene's sources list. It only organises the list: the items in it keep
/// their own order, place, visibility and lock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct Folder {
    pub id: FolderId,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub enum SourceKind {
    Display,
    Window,
    Game,
    Camera,
    CaptureCard,
    Image,
    Media,
    Text,
    AudioInput,
    AudioOutput,
    /// Audio of one application.
    AppAudio,
    Browser,
    Color,
    /// A libobs source type StreamGG has no kind for. It is kept as it was loaded (see
    /// [`Source::obs_id`]) and cannot be created through the API.
    Unknown,
}

impl SourceKind {
    /// Whether the kind draws on a canvas, so video filters apply to it.
    pub fn has_video(self) -> bool {
        !matches!(self, Self::AudioInput | Self::AudioOutput | Self::AppAudio)
    }
}

/// The TipGG widgets that can be added as sources (PRD §3G). Each one is a browser source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub enum TipggWidget {
    TipAlert,
    Goal,
    RecentTips,
    LiveChat,
    Mediashare,
    Poll,
    Marathon,
    SpinWheel,
    RunningText,
    Soundboard,
    Leaderboard,
    QrCode,
}

impl TipggWidget {
    /// The widget for a kind TipGG names in its API (`tip_alert`, `live_chat`, ...), if this
    /// build knows it.
    pub fn from_tipgg_kind(kind: &str) -> Option<Self> {
        Some(match kind {
            "tip_alert" => Self::TipAlert,
            "activity_feed" => Self::RecentTips,
            "tip_goal" => Self::Goal,
            "leaderboard" => Self::Leaderboard,
            "mediashare" => Self::Mediashare,
            "poll" => Self::Poll,
            "marathon" => Self::Marathon,
            "spin_wheel" => Self::SpinWheel,
            "running_text" => Self::RunningText,
            "live_chat" => Self::LiveChat,
            "qr" => Self::QrCode,
            "soundboard" => Self::Soundboard,
            _ => return None,
        })
    }

    /// Whether the widget plays sound, so it gets a mixer channel.
    pub fn has_audio(self) -> bool {
        matches!(self, Self::TipAlert | Self::Mediashare | Self::Soundboard)
    }
}

/// A source: one thing that produces video and/or audio. Shared by every scene item that shows it.
#[derive(Debug, Clone, PartialEq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct Source {
    pub id: SourceId,
    /// Identifies the source across restarts and collection switches (the libobs `uuid`, kept on
    /// import). What settings outside the engine, such as hotkeys, refer to.
    pub uuid: String,
    /// Unique among scenes and sources, like in libobs.
    pub name: String,
    pub kind: SourceKind,
    /// The libobs source type id, for example `browser_source`. For an `unknown` kind it is the
    /// only description there is.
    pub obs_id: String,
    /// Set when the source is a TipGG widget, so the UI can tag it.
    pub tipgg_widget: Option<TipggWidget>,
    #[specta(type = JsonObject)]
    pub settings: Settings,
    /// Video and audio filters in processing order.
    pub filters: Vec<Filter>,
    /// The mixer channel, for sources that produce audio.
    pub audio: Option<AudioChannel>,
    /// Set on the source of one of the app's audio devices (Settings › Audio), which is in no
    /// scene and always heard. See [`crate::Engine::set_global_audio`].
    pub global_audio: Option<GlobalAudio>,
    /// libobs fields this model does not interpret, written back unchanged on save.
    #[serde(skip)]
    #[specta(skip)]
    pub(crate) raw: Settings,
}

/// The app-wide audio devices of Settings › Audio. Each is one audio source in no scene, saved
/// where the OBS frontend keeps its global audio devices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub enum GlobalAudio {
    /// What the computer plays (`DesktopAudioDevice1`).
    Desktop,
    /// `AuxAudioDevice1`.
    Microphone,
    /// `AuxAudioDevice2`.
    SecondInput,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct AudioChannel {
    /// Linear gain as libobs stores it: `1.0` is 0 dB, `0.0` is silence.
    #[specta(type = specta_typescript::Number)]
    pub volume: f64,
    pub muted: bool,
    pub monitoring: Monitoring,
    /// Left out of the mixer list. The source still plays and meters; only the UI hides it.
    #[serde(default)]
    pub hidden_in_mixer: bool,
    /// How long the channel's sound is held back, in milliseconds, to line up with the picture:
    /// within [`SYNC_OFFSET_MS`]; negative plays it early. libobs' `sync`.
    #[serde(default)]
    pub sync_offset_ms: i32,
    /// Where the channel sits between the speakers: `-1.0` left, `0.0` centre, `1.0` right. The
    /// side it moves away from fades out; at the centre both sides are as they came in. libobs'
    /// `balance`, which runs from 0 to 1.
    #[serde(default)]
    #[specta(type = specta_typescript::Number)]
    pub balance: f64,
    /// Both sides carry the average of the two, before the balance (libobs' force-mono flag).
    #[serde(default)]
    pub mono: bool,
    /// The recording tracks the channel is mixed into: bit 0 is track 1, bit 5 track 6. Track 1
    /// is the stream mix. libobs' `mixers`.
    #[serde(default = "all_tracks")]
    pub tracks: u8,
}

/// The audio tracks a mixer channel can be in: 1 to 6, like libobs. A new channel is in all six.
pub const ALL_TRACKS: u8 = 0b11_1111;

/// The sync offsets the mixer applies, in milliseconds, libobs' range. A positive offset holds a
/// channel back. Nothing of a device's sound is buffered ahead of what it just delivered, so a
/// negative one plays the channel early by holding every other channel back instead.
pub const SYNC_OFFSET_MS: std::ops::RangeInclusive<i32> = -950..=20_000;

fn all_tracks() -> u8 {
    ALL_TRACKS
}

impl Default for AudioChannel {
    fn default() -> Self {
        Self {
            volume: 1.0,
            muted: false,
            monitoring: Monitoring::Off,
            hidden_in_mixer: false,
            sync_offset_ms: 0,
            balance: 0.0,
            mono: false,
            tracks: ALL_TRACKS,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub enum Monitoring {
    Off,
    /// Heard in the headphones, not in the stream.
    MonitorOnly,
    MonitorAndOutput,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub enum FilterKind {
    ColorCorrection,
    Crop,
    ChromaKey,
    Mask,
    Sharpen,
    Lut,
    /// Holds the video back by `settings.delay_ms` (libobs `async_delay_filter`). Only sources
    /// that deliver frames asynchronously take it: camera, capture card, media.
    VideoDelay,
    NoiseSuppression,
    Gain,
    Compressor,
    Limiter,
    NoiseGate,
    Eq,
    /// Not hosted: the engine keeps the descriptor (`settings.plugin_path`) of an imported one.
    Vst2,
    /// The plugin in the file `settings.plugin_path`, in a process of its own (`media/plugin.rs`):
    /// `settings.class_id` says which one, for a file with several, and `settings.state` is what
    /// the plugin saved.
    Vst3,
    /// Not hosted, as [`FilterKind::Vst2`].
    AudioUnit,
    /// A libobs filter type StreamGG has no kind for; kept as loaded, cannot be created.
    Unknown,
}

impl FilterKind {
    /// `Some(true)` for audio filters, `Some(false)` for video filters, `None` when unknown.
    pub fn is_audio(self) -> Option<bool> {
        match self {
            Self::ColorCorrection
            | Self::Crop
            | Self::ChromaKey
            | Self::Mask
            | Self::Sharpen
            | Self::Lut
            | Self::VideoDelay => Some(false),
            Self::NoiseSuppression
            | Self::Gain
            | Self::Compressor
            | Self::Limiter
            | Self::NoiseGate
            | Self::Eq
            | Self::Vst2
            | Self::Vst3
            | Self::AudioUnit => Some(true),
            Self::Unknown => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct Filter {
    pub id: FilterId,
    /// Unique within its source.
    pub name: String,
    pub kind: FilterKind,
    /// The libobs filter type id, for example `noise_gate_filter`.
    pub obs_id: String,
    pub enabled: bool,
    #[specta(type = JsonObject)]
    pub settings: Settings,
    /// How a [`FilterKind::Vst3`] filter's plugin does; `None` while it does not run: the filter
    /// is off, or nothing listens to its channel.
    pub plugin: Option<PluginStatus>,
    #[serde(skip)]
    #[specta(skip)]
    pub(crate) raw: Settings,
}

/// How a filter's plugin does. Until it runs, and when it failed, its channel is heard without it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub enum PluginStatus {
    Loading,
    Running {
        /// Whether it has a window to show, as far as is known.
        editor: bool,
    },
    /// It stays so until [`crate::Engine::restart_plugin`] or the filter is turned off and on.
    Failed(PluginFailure),
}

/// Why a plugin does not run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub enum PluginFailure {
    /// Its file is not there.
    NotFound,
    /// Its file is in none of the user's plugin folders, and only plugins in those are loaded.
    OutsideFolders,
    /// It could not be loaded; the message says why.
    Unusable(String),
    /// It ended its process.
    Crashed,
    NotResponding,
}

/// A plugin's file in one of the plugin folders. What is in it is not known until it is asked
/// ([`crate::inspect_plugin`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginFile {
    /// The file's name, without its extension.
    pub name: String,
    pub path: PathBuf,
}

/// One plugin in a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginClass {
    /// For `settings.class_id`.
    pub id: String,
    pub name: String,
    pub vendor: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct Scene {
    pub id: SceneId,
    /// Identifies the scene across restarts and collection switches, like [`Source::uuid`].
    pub uuid: String,
    pub name: String,
    /// Front-most item first, the order the sources list shows.
    pub items: Vec<SceneItem>,
    /// The folders of the sources list, in the order they were made.
    pub folders: Vec<Folder>,
    /// The last item id handed out (libobs `id_counter`).
    #[serde(skip)]
    #[specta(skip)]
    pub(crate) item_counter: u32,
    #[serde(skip)]
    #[specta(skip)]
    pub(crate) raw: Settings,
}

/// One appearance of a source in a scene.
#[derive(Debug, Clone, PartialEq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct SceneItem {
    pub id: ItemId,
    pub source: SourceId,
    pub locked: bool,
    /// Where the item sits on the 16:9 canvas.
    pub horizontal: Placement,
    /// Where it sits on the 9:16 canvas. `None` until the vertical canvas has been enabled with
    /// this item in the scene; kept while the canvas is disabled so the layout is not lost.
    pub vertical: Option<Placement>,
    /// The folder the item is listed in, if any.
    pub folder: Option<FolderId>,
    /// Its corners and border, the same on both canvases.
    pub shape: Shape,
    /// What is cut from its source's picture, the same on both canvases.
    pub crop: Crop,
    #[serde(skip)]
    #[specta(skip)]
    pub(crate) raw: Settings,
}

/// Source pixels cut from each side of an item's picture, before it is placed on a canvas. The
/// sides are the source's own: a mirrored item shows its left one on the right.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct Crop {
    pub left: u32,
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
}

/// Where the pixels of an item's source lie on a canvas, the cropped ones included, in canvas
/// pixels: the source pixel `(x, y)` is at `origin + x · across + y · down`. Mirroring, rotation
/// and scale are all in it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SourcePlace {
    /// The source's own top-left corner.
    pub origin: (f64, f64),
    /// One source pixel to the source's right, and one down. They are at right angles.
    pub across: (f64, f64),
    pub down: (f64, f64),
}

impl SourcePlace {
    /// Where the source pixel `(x, y)` lies on the canvas.
    pub fn on_canvas(&self, (x, y): (f64, f64)) -> (f64, f64) {
        (
            self.origin.0 + x * self.across.0 + y * self.down.0,
            self.origin.1 + x * self.across.1 + y * self.down.1,
        )
    }

    /// The source pixel at the canvas pixel `(x, y)`; outside the source it goes on counting.
    pub fn in_source(&self, (x, y): (f64, f64)) -> (f64, f64) {
        let (dx, dy) = (x - self.origin.0, y - self.origin.1);
        let along =
            |axis: (f64, f64)| (dx * axis.0 + dy * axis.1) / (axis.0 * axis.0 + axis.1 * axis.1);
        (along(self.across), along(self.down))
    }
}

/// How an item's picture is cut and framed: rounded corners or a circle, a border, and an edge that
/// fades out. StreamGG's own (`private_settings.streamgg_shape` in the collection file); square and
/// borderless by default.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase", default)]
pub struct Shape {
    /// Canvas pixels; 0 is square corners. More than half the shorter side rounds that side
    /// fully.
    #[specta(type = specta_typescript::Number)]
    pub corner_radius: f64,
    /// A radius for each corner instead of `corner_radius`, clockwise from the top left.
    #[specta(type = Option<[specta_typescript::Number; 4]>)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub corners: Option<[f64; 4]>,
    /// An ellipse that fits the item (a round webcam), whatever `corner_radius` says.
    pub circle: bool,
    /// Canvas pixels inside the edge; 0 is no border.
    #[specta(type = specta_typescript::Number)]
    pub border_width: f64,
    /// `0xAABBGGRR`, as a colour source's `color`.
    pub border_color: u32,
    /// How far the edge fades out inwards, in % of the way to the middle; 0 is a sharp edge.
    #[specta(type = specta_typescript::Number)]
    pub feather: f64,
}

impl Default for Shape {
    fn default() -> Self {
        Self {
            corner_radius: 0.0,
            corners: None,
            circle: false,
            border_width: 0.0,
            border_color: 0xFFFF_FFFF,
            feather: 0.0,
        }
    }
}

impl Shape {
    /// The radius of each corner, clockwise from the top left.
    pub fn radii(&self) -> [f64; 4] {
        self.corners.unwrap_or([self.corner_radius; 4])
    }

    /// Square, borderless and sharp: drawn as a plain picture.
    pub fn is_plain(&self) -> bool {
        self.radii().iter().all(|radius| *radius <= 0.0)
            && !self.circle
            && self.border_width <= 0.0
            && self.feather <= 0.0
    }

    /// The same shape on a picture `by` times as large.
    #[cfg(media)]
    pub(crate) fn scaled(mut self, by: f64) -> Self {
        self.corner_radius *= by;
        self.corners = self
            .corners
            .map(|corners| corners.map(|radius| radius * by));
        self.border_width *= by;
        self
    }
}

/// What the vertical canvas shows. Not part of the collection: the app's settings say, through
/// `Engine::set_vertical_layout`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "mode", rename_all = "camelCase")]
pub enum VerticalLayout {
    /// Every scene's own vertical placements.
    #[default]
    Scenes,
    /// The whole horizontal picture fitted to the width, over a blurred, zoomed copy of itself.
    Blurred,
    /// The horizontal picture cropped into the top half and a camera in the bottom half.
    Split {
        /// The camera's [`Source::uuid`]; one that is not in the collection leaves the bottom
        /// half empty.
        camera: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct Placement {
    pub visible: bool,
    pub transform: Transform,
}

/// Position of an item in canvas pixels. `x`/`y` is the top-left corner unless an imported item
/// carries another libobs alignment.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct Transform {
    #[specta(type = specta_typescript::Number)]
    pub x: f64,
    #[specta(type = specta_typescript::Number)]
    pub y: f64,
    /// Degrees, clockwise.
    #[specta(type = specta_typescript::Number)]
    pub rotation: f64,
    pub sizing: Sizing,
    /// Mirrored left to right inside its box. Only a box can be flipped; a scaled item flips
    /// with a negative `x` scale, as imported.
    #[serde(default)]
    pub flip_horizontal: bool,
    /// Mirrored top to bottom inside its box, as `flip_horizontal` is left to right.
    #[serde(default)]
    pub flip_vertical: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Type)]
#[serde(tag = "mode", rename_all = "camelCase")]
pub enum Sizing {
    /// A box of `width` × `height` canvas pixels that the source fills according to `fit`
    /// (libobs bounds). What StreamGG creates, and what the W/H fields edit.
    Box {
        #[specta(type = specta_typescript::Number)]
        width: f64,
        #[specta(type = specta_typescript::Number)]
        height: f64,
        fit: Fit,
    },
    /// The source's own size times a scale (libobs default, usual in imported collections).
    /// Width and height then depend on the source's size, which only the media backend knows.
    Scale {
        #[specta(type = specta_typescript::Number)]
        x: f64,
        #[specta(type = specta_typescript::Number)]
        y: f64,
    },
}

/// How a source fills its box. The variants are libobs' `obs_bounds_type` values 1 to 6.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub enum Fit {
    Stretch,
    /// Whole source visible, aspect ratio kept.
    Contain,
    /// Box filled, aspect ratio kept, overflow cropped.
    Cover,
    Width,
    Height,
    /// Never scaled up, only down to fit.
    MaxOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub enum CanvasKind {
    Horizontal,
    Vertical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct CanvasSize {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct Canvases {
    pub horizontal: CanvasSize,
    /// `Some` only while the vertical canvas is enabled.
    pub vertical: Option<CanvasSize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct Studio {
    /// The scene that is on air.
    pub program_scene: SceneId,
    /// The scene being prepared. `Some` exactly while studio mode is on.
    pub preview_scene: Option<SceneId>,
    pub transition: Transition,
    /// Studio mode's one-click transitions, in the order they are listed.
    pub quick_transitions: Vec<QuickTransition>,
}

/// A one-click transition of studio mode: it runs once with its own kind and duration, and the
/// current transition stays as it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct QuickTransition {
    pub kind: TransitionKind,
    pub duration_ms: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub enum TransitionKind {
    Cut,
    Fade,
    Stinger,
    Move,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct Transition {
    pub kind: TransitionKind,
    pub duration_ms: u32,
    /// Settings of the libobs transition, for example the stinger's `path`.
    #[specta(type = JsonObject)]
    pub settings: Settings,
}

/// The video a stinger transition plays, read from its settings (`obs_stinger_transition`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stinger {
    pub path: String,
    /// When the scene changes under the video, counted from its start: milliseconds, or frames
    /// of the canvas when `point_in_frames` (`transition_point_type` 1).
    pub point: u32,
    pub point_in_frames: bool,
}

impl Transition {
    /// The stinger's video. `None` for another kind, or a stinger without a file, which plays
    /// as a fade of `duration_ms`: the UI says so with this.
    pub fn stinger(&self) -> Option<Stinger> {
        if self.kind != TransitionKind::Stinger {
            return None;
        }
        let path = self.settings.get("path")?.as_str()?.trim();
        let number = |key: &str| self.settings.get(key).and_then(serde_json::Value::as_u64);
        (!path.is_empty()).then(|| Stinger {
            path: path.to_owned(),
            point: number("transition_point")
                .unwrap_or(0)
                .min(u64::from(u32::MAX)) as u32,
            point_in_frames: number("transition_point_type") == Some(1),
        })
    }
}

/// The state of each output. Where a stream goes is not engine state: destinations live in the
/// app settings and reach the engine as [`crate::StreamTarget`]s when the stream starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct Outputs {
    pub stream: crate::OutputState,
    /// While the stream is `Stopping` with a stream delay: the seconds of it still being sent,
    /// rounded up. The stream is finishing while this is above 0. 0 otherwise.
    pub stream_finishing_seconds: u32,
    pub recording: crate::OutputState,
    /// The recording runs and writes nothing until it resumes; its file has no gap for the time.
    pub recording_paused: bool,
    pub replay_buffer: crate::OutputState,
}

/// What the outputs have to tell the user.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct OutputReport {
    /// What went wrong since each output last started. Starting an output clears its notices.
    pub notices: Vec<OutputNotice>,
    /// The file the replay buffer saved last, for the clip library.
    pub last_clip: Option<String>,
    /// How many clips the replay buffer has saved. It moves with every finished save, also one
    /// that wrote the same file again (two saves within one second share a name).
    pub clips_saved: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum OutputNotice {
    /// A stream destination did not start or lost its connection for good. The other
    /// destinations carry on; the stream is idle only when none is left.
    StreamFailed {
        /// [`crate::StreamTarget::id`].
        destination: u32,
        /// Which of the destination's outputs: one can take both canvases.
        canvas: CanvasKind,
        reason: crate::OutputFailure,
        /// FFmpeg's error code (`AVERROR`, a negated errno of the platform), for support; none
        /// when FFmpeg did not fail.
        code: Option<i32>,
    },
    /// A stream destination lost its connection and is trying again. Gone once it is back or
    /// has ended.
    StreamReconnecting {
        destination: u32,
        canvas: CanvasKind,
    },
    RecordingFailed {
        reason: crate::OutputFailure,
    },
    ReplayBufferFailed {
        reason: crate::OutputFailure,
    },
    /// The video encoder chosen in the settings did not start; `used` (a display name) runs
    /// instead, on the CPU when `software`.
    EncoderFallback {
        used: String,
        software: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct CollectionInfo {
    /// The file stem under the collections directory. Stays the same when the collection is renamed.
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct Collections {
    /// Id of the collection that is loaded.
    pub active: String,
    pub list: Vec<CollectionInfo>,
    /// File names in the collections directory that could not be read as a collection.
    pub unreadable: Vec<String>,
}

/// What the caller provides to create a source.
#[derive(Debug, Clone, PartialEq, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct NewSource {
    pub kind: SourceKind,
    pub name: String,
    /// Initial settings; omitted keys take the source type's defaults.
    #[specta(type = JsonObject)]
    pub settings: Settings,
    /// Marks the source as a TipGG widget. Only valid with [`SourceKind::Browser`].
    pub tipgg_widget: Option<TipggWidget>,
}

/// What the caller provides to add a filter.
#[derive(Debug, Clone, PartialEq, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct NewFilter {
    pub kind: FilterKind,
    pub name: String,
    /// Initial settings. A plugin takes its file in `plugin_path` and, of a file with several, its
    /// `class_id`.
    #[specta(type = JsonObject)]
    pub settings: Settings,
}

/// The whole engine state, for the initial load of the UI mirror.
#[derive(Debug, Clone, PartialEq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    /// The [`ChangeSet::revision`] this snapshot includes. Changes at or below it are already in.
    pub revision: u32,
    /// Whether the media backend runs. False in a build without one, and when it did not start:
    /// every media operation then fails with [`crate::Error::MediaBackendUnavailable`].
    pub media_backend: bool,
    /// Sources the media backend could not create: their type belongs to another OS or to a
    /// module that is not loaded (an imported Windows capture, a browser source). They stay in
    /// the collection with all their settings, and their items show nothing. Always empty while
    /// no media backend runs.
    pub unavailable_sources: Vec<SourceId>,
    pub collections: Collections,
    /// In the order the scenes list shows.
    pub scenes: Vec<Scene>,
    pub sources: Vec<Source>,
    pub studio: Studio,
    pub canvases: Canvases,
    pub outputs: Outputs,
    pub output_report: OutputReport,
    /// Whether the monitor output plays the stream mix: see
    /// [`crate::Engine::set_stream_mix_monitored`].
    pub stream_mix_monitored: bool,
}

/// One state change. Every variant carries the new value, never a delta, so applying a change
/// twice is harmless.
#[derive(Debug, Clone, PartialEq, Serialize, Type)]
#[serde(tag = "type", content = "data", rename_all = "camelCase")]
pub enum Change {
    /// Everything was replaced (collection switched or imported, vertical canvas enabled).
    Snapshot(Box<Snapshot>),
    /// A scene was added or changed. A new scene goes to the end of the list.
    Scene(Scene),
    SceneRemoved(SceneId),
    /// The new order of all scenes.
    SceneOrder(Vec<SceneId>),
    /// A source was added or changed.
    Source(Source),
    SourceRemoved(SourceId),
    /// The new order of all sources, which is the mixer's order of its channels.
    SourceOrder(Vec<SourceId>),
    Studio(Studio),
    Canvases(Canvases),
    /// The new [`Snapshot::unavailable_sources`].
    UnavailableSources(Vec<SourceId>),
    Outputs(Outputs),
    OutputReport(OutputReport),
    Collections(Collections),
    /// The new [`Snapshot::stream_mix_monitored`].
    StreamMixMonitored(bool),
}

/// The changes one operation made, to be applied together and in order.
#[derive(Debug, Clone, PartialEq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct ChangeSet {
    /// Counts change sets since the engine started.
    pub revision: u32,
    pub changes: Vec<Change>,
}

/// Which third-party format [`crate::Engine::import_collection`] reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub enum ImportFormat {
    ObsStudio,
    StreamlabsDesktop,
}

/// A scene collection found in another app's data folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct ImportCandidate {
    pub format: ImportFormat,
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub enum ImportNoteKind {
    /// A source of a type StreamGG has no kind for. Kept with all its settings.
    UnknownSourceKept,
    /// A filter of a type StreamGG has no kind for. Kept with all its settings.
    UnknownFilterKept,
    /// A group was dissolved; its sources were imported as separate items.
    GroupFlattened,
    /// A scene used as a source inside another scene. Not supported; that item was left out.
    NestedSceneSkipped,
    /// An item pointed at a source the file does not contain. That item was left out.
    MissingSourceSkipped,
    /// The transition type is not supported; Fade is used instead.
    TransitionReplaced,
    /// A Streamlabs widget, imported as a plain browser source. Replace it with a TipGG widget.
    StreamlabsWidget,
    /// A TipGG widget source's custom CSS was left out: it would style the page that carries the
    /// overlay token. `detail` is the setting.
    WidgetStyleRemoved,
    /// A path to a file on another machine was left out. `detail` is the setting.
    NetworkPathRemoved,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct ImportNote {
    pub kind: ImportNoteKind,
    /// Name of the source, scene or transition the note is about.
    pub subject: String,
    /// The libobs type id, the widget type or the name of the related object.
    pub detail: String,
}

/// What an import did, including everything it could not map.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct ImportReport {
    /// The collection the import created; it is now the active one.
    pub collection: CollectionInfo,
    pub scenes: u32,
    pub sources: u32,
    pub notes: Vec<ImportNote>,
}

/// A device or window a capture source can use. Listed by the media backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct CaptureDevice {
    /// The value to store in the source's settings.
    pub id: String,
    pub name: String,
    /// It looks like a game. Only ever set in the list for [`SourceKind::Game`], which holds
    /// everything else that is open too: a game nothing gives away can still be chosen.
    pub game: bool,
}

/// A video encoder the media backend can use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct Encoder {
    /// The media backend's id of the encoder.
    pub id: String,
    pub name: String,
    pub hardware: bool,
}
