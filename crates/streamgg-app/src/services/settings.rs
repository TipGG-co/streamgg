//! App settings: one typed document per Settings section, stored as JSON in SQLite, plus stream
//! destinations. Stream keys never enter the database: they go to the OS keychain, and only
//! "has a key" ever leaves Rust.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use streamgg_engine::{CanvasKind, ChannelLayout, GlobalAudio};

use crate::services::AppHandle;
use crate::services::db::Store;
use crate::services::error::ServiceError;
use crate::services::hotkeys::{self, HotkeyBinding};
use crate::services::keychain;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SettingsSection {
    General,
    Stream,
    Output,
    Audio,
    Video,
    Hotkeys,
    Advanced,
}

impl SettingsSection {
    const ALL: [Self; 7] = [
        Self::General,
        Self::Stream,
        Self::Output,
        Self::Audio,
        Self::Video,
        Self::Hotkeys,
        Self::Advanced,
    ];

    fn key(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Stream => "stream",
            Self::Output => "output",
            Self::Audio => "audio",
            Self::Video => "video",
            Self::Hotkeys => "hotkeys",
            Self::Advanced => "advanced",
        }
    }
}

/// Every section, as the UI mirrors it.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    pub general: GeneralSettings,
    pub stream: StreamSettings,
    pub output: OutputSettings,
    pub audio: AudioSettings,
    pub video: VideoSettings,
    pub hotkeys: HotkeySettings,
    pub advanced: AdvancedSettings,
}

/// One section with its values: what `updateSettings` takes and `SettingsChanged` carries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "section", content = "value", rename_all = "camelCase")]
pub enum SectionSettings {
    General(GeneralSettings),
    Stream(StreamSettings),
    Output(OutputSettings),
    Audio(AudioSettings),
    Video(VideoSettings),
    Hotkeys(HotkeySettings),
    Advanced(AdvancedSettings),
}

/// Emitted after a section is updated or reset.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SettingsChanged(pub SectionSettings);

impl gpui::EventEmitter<SettingsChanged> for crate::services::ServiceEvents {}

/// What applying a setting costs, so the UI can warn before it applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SettingEffect {
    /// Takes effect after StreamGG restarts.
    RestartRequired,
    /// Applying it while streaming or recording restarts that output (viewers see a drop).
    InterruptsLive,
}

/// Every setting that is not free to change. Exported to the UI as `SETTINGS_EFFECTS`.
const EFFECTS: &[(SettingsSection, &str, SettingEffect)] = {
    use SettingEffect::*;
    use SettingsSection::*;
    &[
        (Stream, "delaySeconds", InterruptsLive),
        (Output, "videoEncoder", InterruptsLive),
        (Output, "rateControl", InterruptsLive),
        (Output, "videoBitrateKbps", InterruptsLive),
        (Output, "keyframeIntervalSeconds", InterruptsLive),
        (Output, "encoderPreset", InterruptsLive),
        (Output, "audioBitrateKbps", InterruptsLive),
        (Output, "recordingFormat", InterruptsLive),
        (Output, "recordingQuality", InterruptsLive),
        (Output, "separateAudioTracks", InterruptsLive),
        (Audio, "sampleRateHz", RestartRequired),
        (Audio, "channels", RestartRequired),
        (Video, "outputSize", InterruptsLive),
        (Video, "fps", InterruptsLive),
        (Video, "downscaleFilter", InterruptsLive),
        (Video, "verticalFps", InterruptsLive),
        (Advanced, "widgetHardwareAcceleration", RestartRequired),
        (Advanced, "colorFormat", InterruptsLive),
        (Advanced, "colorSpace", InterruptsLive),
        (Advanced, "colorRange", InterruptsLive),
        (Advanced, "network", InterruptsLive),
    ]
};

/// `EFFECTS` as `{ section: { field: effect } }`.
pub fn effects() -> BTreeMap<SettingsSection, BTreeMap<&'static str, SettingEffect>> {
    let mut map: BTreeMap<_, BTreeMap<_, _>> = BTreeMap::new();
    for &(section, field, effect) in EFFECTS {
        map.entry(section).or_default().insert(field, effect);
    }
    map
}

// ---------------------------------------------------------------------------------------------
// Sections. `#[serde(default)]` lets documents saved by an older version gain new fields.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Locale {
    En,
    Id,
    Ms,
    Fil,
    Vi,
    Th,
    #[serde(rename = "pt-BR")]
    PtBr,
    Es,
    Ja,
    Ko,
    #[serde(rename = "zh-Hans")]
    ZhHans,
    #[serde(rename = "zh-Hant")]
    ZhHant,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Theme {
    #[default]
    Dark,
    Light,
    System,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GeneralSettings {
    /// Null until the user picks one; the UI then follows the system language.
    pub language: Option<Locale>,
    pub theme: Theme,
    /// Shows the tray icon; closing the main window then hides StreamGG there instead of quitting
    /// (`platform::tray`). Launching at login is no setting: the OS entry is the truth
    /// (`platform::login_item`).
    pub keep_running_in_tray: bool,
    pub snap_sources: bool,
    pub show_safe_area_guides: bool,
    /// The Studio's Mixer dock shows its channels as columns, side by side, instead of rows.
    pub mixer_columns: bool,
    pub confirm_go_live: bool,
    pub confirm_end_stream: bool,
    pub record_every_stream: bool,
    /// 0 (off), 3 or 5.
    pub go_live_countdown_seconds: u8,
    /// Set when the user finishes or skips the first-run welcome; kept by "Reset to defaults".
    pub first_run_completed: bool,
    pub update_channel: UpdateChannel,
    /// Keeps the app's own windows out of screen captures, its own included
    /// (`services::windows::hide_from_capture`).
    pub hide_from_capture: bool,
}

/// Which signed release line the updater follows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdateChannel {
    #[default]
    Stable,
    Beta,
}

impl Default for GeneralSettings {
    fn default() -> Self {
        Self {
            language: None,
            theme: Theme::Dark,
            keep_running_in_tray: false,
            snap_sources: true,
            show_safe_area_guides: true,
            mixer_columns: false,
            confirm_go_live: true,
            confirm_end_stream: true,
            record_every_stream: true,
            go_live_countdown_seconds: 0,
            first_run_completed: false,
            update_channel: UpdateChannel::Stable,
            hide_from_capture: false,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TipLinkSchedule {
    #[default]
    Every15Minutes,
    Every30Minutes,
    OnGoLive,
    Never,
}

// The regional `ingestServer` field is gone (the YouTube destination's ingest server took its place); a
// stored document that still has it loads with the key ignored, and the next save drops it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct StreamSettings {
    pub reconnect_automatically: bool,
    pub lower_bitrate_when_congested: bool,
    /// 0 (off), 5, 15 or 30.
    pub delay_seconds: u8,
    pub same_title_everywhere: bool,
    pub post_tip_link: TipLinkSchedule,
    pub merge_chat: bool,
    /// The YouTube broadcast StreamGG creates when going live (Go Live › YouTube broadcast).
    pub youtube: YoutubeBroadcast,
}

/// Who can watch a YouTube broadcast (`status.privacyStatus`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BroadcastPrivacy {
    #[default]
    Public,
    Unlisted,
    Private,
}

/// YouTube's limits for a broadcast's title and description, in characters.
pub const BROADCAST_TITLE_MAX: usize = 100;
pub const BROADCAST_DESCRIPTION_MAX: usize = 5000;

/// What the next YouTube broadcast is created with. An empty title leaves the broadcast to YouTube.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct YoutubeBroadcast {
    pub title: String,
    pub description: String,
    pub privacy: BroadcastPrivacy,
    pub made_for_kids: bool,
}

impl Default for StreamSettings {
    fn default() -> Self {
        Self {
            reconnect_automatically: true,
            lower_bitrate_when_congested: true,
            delay_seconds: 0,
            same_title_everywhere: true,
            post_tip_link: TipLinkSchedule::Every15Minutes,
            merge_chat: true,
            youtube: YoutubeBroadcast::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VideoEncoder {
    #[default]
    HardwareH264,
    HardwareHevc,
    HardwareAv1,
    X264,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RateControl {
    #[default]
    Cbr,
    Vbr,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EncoderPreset {
    #[default]
    Quality,
    Balanced,
    Performance,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RecordingFormat {
    #[default]
    Mkv,
    Mp4,
    Mov,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RecordingQuality {
    #[default]
    SameAsStream,
    High,
    NearLossless,
}

/// When a recording goes on in a new file; `split_every` says how many minutes or GB.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SplitRecording {
    #[default]
    Off,
    Minutes,
    Gigabytes,
}

/// Which TipGG tips save a clip on their own. Amounts are in rupiah.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AutoClipTips {
    #[default]
    From100000,
    From50000,
    EveryTip,
    Off,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct OutputSettings {
    pub video_encoder: VideoEncoder,
    pub rate_control: RateControl,
    /// 500 to 100000.
    pub video_bitrate_kbps: u32,
    /// 0 (auto), 1 or 2.
    pub keyframe_interval_seconds: u8,
    pub encoder_preset: EncoderPreset,
    /// 128, 160, 192 or 320.
    pub audio_bitrate_kbps: u16,
    /// Absolute path.
    pub recording_folder: String,
    pub recording_format: RecordingFormat,
    pub recording_quality: RecordingQuality,
    pub separate_audio_tracks: bool,
    pub split_recording: SplitRecording,
    /// Minutes or GB per file, by `split_recording`: 1 to 1440.
    pub split_every: u16,
    pub replay_buffer: bool,
    /// 15, 30, 60 or 120.
    pub clip_length_seconds: u8,
    pub auto_clip_tips: AutoClipTips,
    pub auto_clip_mediashare_and_goals: bool,
    /// Absolute path, different from the recording folder.
    pub clips_folder: String,
}

impl Default for OutputSettings {
    fn default() -> Self {
        Self {
            video_encoder: VideoEncoder::HardwareH264,
            rate_control: RateControl::Cbr,
            video_bitrate_kbps: 6000,
            keyframe_interval_seconds: 2,
            encoder_preset: EncoderPreset::Quality,
            audio_bitrate_kbps: 160,
            // Filled from the OS video folder by `Store::read`.
            recording_folder: String::new(),
            recording_format: RecordingFormat::Mkv,
            recording_quality: RecordingQuality::SameAsStream,
            separate_audio_tracks: true,
            split_recording: SplitRecording::Off,
            split_every: 30,
            replay_buffer: true,
            clip_length_seconds: 30,
            auto_clip_tips: AutoClipTips::From100000,
            auto_clip_mediashare_and_goals: true,
            clips_folder: String::new(),
        }
    }
}

impl OutputSettings {
    fn fill_default_folders(&mut self, media_dir: &Path) {
        if self.recording_folder.is_empty() {
            self.recording_folder = media_dir.to_string_lossy().into_owned();
        }
        if self.clips_folder.is_empty() {
            self.clips_folder = media_dir.join("Clips").to_string_lossy().into_owned();
        }
    }
}

/// An audio device slot: the system default, nothing, or a specific device by engine id.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AudioDevice {
    #[default]
    Default,
    Off,
    Device(String),
}

impl AudioDevice {
    /// The engine's id of a chosen device; `None` for the default device and for off.
    pub fn id(&self) -> Option<String> {
        match self {
            Self::Device(id) => Some(id.clone()),
            Self::Default | Self::Off => None,
        }
    }

    /// What a global audio source captures (`Engine::set_global_audio`): `None` for off.
    fn capture(&self) -> Option<&str> {
        match self {
            Self::Default => Some("default"),
            Self::Off => None,
            Self::Device(id) => Some(id),
        }
    }
}

/// Puts Settings › Audio's desktop audio, microphone and second input into the engine's
/// collection as its global audio sources (`Engine::set_global_audio`). Only a save that changes
/// a slot's device (`before` is what it replaced) adds or removes one. Otherwise (another audio
/// setting was saved, start-up, a collection switch) the slots the collection already has take
/// the stored device and the rest stay as they are, so an imported OBS mic and its filters
/// survive the default Off, and no device (nor macOS's microphone prompt) is opened that the
/// user did not turn on.
pub fn apply_global_audio(
    engine: &mut streamgg_engine::Engine,
    audio: &AudioSettings,
    before: Option<&AudioSettings>,
) -> Result<(), streamgg_engine::Error> {
    for slot in [
        GlobalAudio::Desktop,
        GlobalAudio::Microphone,
        GlobalAudio::SecondInput,
    ] {
        let device = audio.global_device(slot);
        let changed = before.is_some_and(|before| before.global_device(slot) != device);
        let present = || {
            engine
                .sources()
                .iter()
                .any(|s| s.global_audio == Some(slot))
        };
        if changed || (device.capture().is_some() && present()) {
            engine.set_global_audio(slot, device.capture())?;
        }
    }
    Ok(())
}

/// [`apply_global_audio`] with the stored settings, while the media backend runs: at its start,
/// after a collection switch and after Settings › Audio is saved (`saved`: the new settings and
/// the ones they replaced). Without a backend nothing would
/// sound, and the collection is left as it is.
pub fn sync_global_audio(saved: Option<(AudioSettings, AudioSettings)>, cx: &gpui::App) {
    let (audio, before) = saved.unzip();
    let audio = audio.unwrap_or_else(|| {
        let stored = AppHandle::try_global(cx).and_then(|app| app.try_state::<Store>());
        let stored = stored.and_then(|store| store.settings().ok());
        stored.unwrap_or_default().audio
    });
    let engine = crate::services::engine::EngineService::global(cx);
    let applied = engine.with(|engine| {
        if engine.media_running() {
            apply_global_audio(engine, &audio, before.as_ref())?;
        }
        Ok(())
    });
    if let Err(error) = applied {
        log::warn!("the audio devices of Settings were not applied: {error}");
    }
}

/// Gives a new collection (first run's, or one made in Scenes) its desktop audio, unless
/// Settings › Audio has it off. The setting is on from the start, so no save ever adds the source
/// ([`apply_global_audio`]), and the game would be silent.
pub fn add_desktop_audio(cx: &gpui::App) -> Result<(), ServiceError> {
    let audio = stored_settings(AppHandle::try_global(cx)).audio;
    if let Some(device) = audio.desktop_device.capture() {
        crate::services::engine::EngineService::global(cx)
            .with(|engine| engine.set_global_audio(GlobalAudio::Desktop, Some(device)))?;
    }
    Ok(())
}

/// Turns the device `slot` off in Settings › Audio and removes its source from the collection.
/// The source goes even when the setting is Off already: an imported OBS mic has one.
pub fn remove_global_audio(slot: GlobalAudio, cx: &gpui::App) -> Result<(), ServiceError> {
    if let Some(app) = AppHandle::try_global(cx)
        && let Some(store) = app.try_state::<Store>()
    {
        let mut audio = store.settings()?.audio;
        if *audio.global_device(slot) != AudioDevice::Off {
            *audio.global_device_mut(slot) = AudioDevice::Off;
            update(app, SectionSettings::Audio(audio))?;
        }
    }
    crate::services::engine::EngineService::global(cx)
        .with(|engine| engine.set_global_audio(slot, None))?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AudioSettings {
    pub desktop_device: AudioDevice,
    pub microphone_device: AudioDevice,
    pub second_input_device: AudioDevice,
    /// Never `off`.
    pub monitor_device: AudioDevice,
    pub noise_suppression: bool,
    pub push_to_talk: bool,
    /// 48000 or 44100.
    pub sample_rate_hz: u32,
    /// Taken when the media backend starts.
    pub channels: ChannelLayout,
    /// 0 to 100.
    pub tip_alert_volume: u8,
    /// 0 to 100.
    pub mediashare_volume: u8,
    /// 0 to 100.
    pub soundboard_volume: u8,
    pub duck_game_during_alerts: bool,
    pub hear_alerts: bool,
    /// Absolute paths, no duplicates. VST3 plugins are loaded from these and nowhere else.
    pub vst_plugin_folders: Vec<String>,
}

impl AudioSettings {
    fn global_device(&self, slot: GlobalAudio) -> &AudioDevice {
        match slot {
            GlobalAudio::Desktop => &self.desktop_device,
            GlobalAudio::Microphone => &self.microphone_device,
            GlobalAudio::SecondInput => &self.second_input_device,
        }
    }

    fn global_device_mut(&mut self, slot: GlobalAudio) -> &mut AudioDevice {
        match slot {
            GlobalAudio::Desktop => &mut self.desktop_device,
            GlobalAudio::Microphone => &mut self.microphone_device,
            GlobalAudio::SecondInput => &mut self.second_input_device,
        }
    }
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self {
            desktop_device: AudioDevice::Default,
            // Off until the user turns a microphone on, so that nothing asks for the microphone
            // permission at start-up. A stored document keeps what it has.
            microphone_device: AudioDevice::Off,
            second_input_device: AudioDevice::Off,
            monitor_device: AudioDevice::Default,
            noise_suppression: true,
            push_to_talk: false,
            sample_rate_hz: 48000,
            channels: ChannelLayout::Stereo,
            tip_alert_volume: 80,
            mediashare_volume: 60,
            soundboard_volume: 70,
            duck_game_during_alerts: true,
            hear_alerts: true,
            vst_plugin_folders: default_vst_folders(),
        }
    }
}

/// Where VST3 plugins are installed, for everyone and for this user.
fn default_vst_folders() -> Vec<String> {
    let (everyone, home, user) = if cfg!(target_os = "windows") {
        let everyone = r"C:\Program Files\Common Files\VST3";
        (everyone, "LOCALAPPDATA", r"Programs\Common\VST3")
    } else if cfg!(target_os = "macos") {
        let everyone = "/Library/Audio/Plug-Ins/VST3";
        (everyone, "HOME", "Library/Audio/Plug-Ins/VST3")
    } else {
        return Vec::new();
    };
    let user = std::env::var_os(home).map(|home| Path::new(&home).join(user));
    let user = user.and_then(|folder| folder.to_str().map(str::to_owned));
    let user = user.filter(|folder| absolute_folder(folder));
    std::iter::once(everyone.to_owned()).chain(user).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DownscaleFilter {
    #[default]
    Lanczos,
    Bicubic,
    Bilinear,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VerticalLayout {
    #[default]
    CropHorizontal,
    SeparateScenes,
    /// The whole horizontal picture across the width, over a blurred copy of itself.
    FitBlurred,
    /// The horizontal picture in the top half, `VideoSettings::vertical_camera` in the bottom.
    SplitCamera,
}

impl VideoSettings {
    /// What the engine's vertical canvas shows for these settings. Cropping the horizontal scenes
    /// and separate scenes are both the scenes' own vertical placements.
    pub fn engine_vertical_layout(&self) -> streamgg_engine::VerticalLayout {
        match self.vertical_layout {
            VerticalLayout::CropHorizontal | VerticalLayout::SeparateScenes => {
                streamgg_engine::VerticalLayout::Scenes
            }
            VerticalLayout::FitBlurred => streamgg_engine::VerticalLayout::Blurred,
            VerticalLayout::SplitCamera => streamgg_engine::VerticalLayout::Split {
                camera: self.vertical_camera.clone(),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
/// The canvases and studio mode are engine state (`set_canvas_size`, `set_vertical_canvas`,
/// `set_studio_mode`), not settings.
pub struct VideoSettings {
    /// Even width and height, 2 to 8192.
    pub output_size: Size,
    /// 30, 48 or 60.
    pub fps: u8,
    pub downscale_filter: DownscaleFilter,
    pub pause_preview_when_minimized: bool,
    pub virtual_camera: bool,
    pub vertical_layout: VerticalLayout,
    pub keep_alerts_in_crop: bool,
    /// 30 or 60.
    pub vertical_fps: u8,
    /// The camera source (its engine `uuid`) in the bottom half of the split vertical layout.
    pub vertical_camera: Option<String>,
}

impl Default for VideoSettings {
    fn default() -> Self {
        Self {
            output_size: Size {
                width: 1920,
                height: 1080,
            },
            fps: 60,
            downscale_filter: DownscaleFilter::Lanczos,
            pause_preview_when_minimized: true,
            virtual_camera: false,
            vertical_layout: VerticalLayout::CropHorizontal,
            keep_alerts_in_crop: true,
            vertical_fps: 30,
            vertical_camera: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HotkeySettings {
    pub bindings: Vec<HotkeyBinding>,
    /// Hotkeys work while another app (the game) is focused; off means only inside StreamGG.
    pub while_game_focused: bool,
    pub ignore_while_typing: bool,
}

impl Default for HotkeySettings {
    fn default() -> Self {
        Self {
            bindings: hotkeys::default_bindings(),
            while_game_focused: true,
            ignore_while_typing: true,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProcessPriority {
    AboveNormal,
    /// The default because priority is not applied yet: the OS keeps StreamGG at normal.
    #[default]
    Normal,
    High,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ColorFormat {
    #[default]
    Nv12,
    P010,
    I444,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ColorSpace {
    #[default]
    Rec709,
    Srgb,
    Rec2100,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ColorRange {
    #[default]
    Limited,
    Full,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum NetworkInterface {
    #[default]
    Default,
    Ethernet,
    Wifi,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AdvancedSettings {
    pub process_priority: ProcessPriority,
    pub widget_hardware_acceleration: bool,
    pub pause_off_air_widgets: bool,
    pub color_format: ColorFormat,
    pub color_space: ColorSpace,
    pub color_range: ColorRange,
    pub network: NetworkInterface,
    pub show_stats: bool,
}

impl Default for AdvancedSettings {
    fn default() -> Self {
        Self {
            process_priority: ProcessPriority::Normal,
            widget_hardware_acceleration: true,
            pause_off_air_widgets: true,
            color_format: ColorFormat::Nv12,
            color_space: ColorSpace::Rec709,
            color_range: ColorRange::Limited,
            network: NetworkInterface::Default,
            show_stats: true,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Validation of what a view hands in.

fn ensure(ok: bool, message: &str) -> Result<(), ServiceError> {
    if ok {
        Ok(())
    } else {
        Err(ServiceError::invalid(message.into()))
    }
}

fn absolute_folder(path: &str) -> bool {
    !path.is_empty() && path.len() <= 1024 && Path::new(path).is_absolute()
}

fn valid_size(size: Size) -> bool {
    [size.width, size.height]
        .iter()
        .all(|&side| (2..=8192).contains(&side) && side % 2 == 0)
}

fn valid_device(device: &AudioDevice) -> bool {
    !matches!(device, AudioDevice::Device(id) if id.is_empty() || id.len() > 512)
}

impl SectionSettings {
    fn section(&self) -> SettingsSection {
        match self {
            Self::General(_) => SettingsSection::General,
            Self::Stream(_) => SettingsSection::Stream,
            Self::Output(_) => SettingsSection::Output,
            Self::Audio(_) => SettingsSection::Audio,
            Self::Video(_) => SettingsSection::Video,
            Self::Hotkeys(_) => SettingsSection::Hotkeys,
            Self::Advanced(_) => SettingsSection::Advanced,
        }
    }

    fn validate(&self) -> Result<(), ServiceError> {
        match self {
            Self::General(general) => ensure(
                [0, 3, 5].contains(&general.go_live_countdown_seconds),
                "countdown must be 0, 3 or 5 seconds",
            ),
            Self::Stream(stream) => {
                ensure(
                    [0, 5, 15, 30].contains(&stream.delay_seconds),
                    "stream delay must be 0, 5, 15 or 30 seconds",
                )?;
                ensure(
                    stream.youtube.title.chars().count() <= BROADCAST_TITLE_MAX,
                    "a YouTube title has at most 100 characters",
                )?;
                ensure(
                    stream.youtube.description.chars().count() <= BROADCAST_DESCRIPTION_MAX,
                    "a YouTube description has at most 5000 characters",
                )
            }
            Self::Output(output) => {
                ensure(
                    (500..=100_000).contains(&output.video_bitrate_kbps),
                    "video bitrate must be 500 to 100000 kbps",
                )?;
                ensure(
                    [0, 1, 2].contains(&output.keyframe_interval_seconds),
                    "keyframe interval must be auto, 1 or 2 seconds",
                )?;
                ensure(
                    [128, 160, 192, 320].contains(&output.audio_bitrate_kbps),
                    "audio bitrate must be 128, 160, 192 or 320 kbps",
                )?;
                ensure(
                    (1..=1440).contains(&output.split_every),
                    "a recording splits every 1 to 1440 minutes or GB",
                )?;
                ensure(
                    [15, 30, 60, 120].contains(&output.clip_length_seconds),
                    "clip length must be 15, 30, 60 or 120 seconds",
                )?;
                ensure(
                    absolute_folder(&output.recording_folder)
                        && absolute_folder(&output.clips_folder),
                    "recording and clips folders must be absolute paths",
                )?;
                ensure(
                    Path::new(&output.recording_folder) != Path::new(&output.clips_folder),
                    "clips need their own folder",
                )
            }
            Self::Audio(audio) => {
                ensure(
                    [
                        &audio.desktop_device,
                        &audio.microphone_device,
                        &audio.second_input_device,
                        &audio.monitor_device,
                    ]
                    .into_iter()
                    .all(valid_device),
                    "audio device id is empty or too long",
                )?;
                ensure(
                    audio.monitor_device != AudioDevice::Off,
                    "monitoring needs a device",
                )?;
                ensure(
                    [44_100, 48_000].contains(&audio.sample_rate_hz),
                    "sample rate must be 44.1 or 48 kHz",
                )?;
                ensure(
                    [
                        audio.tip_alert_volume,
                        audio.mediashare_volume,
                        audio.soundboard_volume,
                    ]
                    .iter()
                    .all(|&volume| volume <= 100),
                    "volume must be 0 to 100",
                )?;
                let folders = &audio.vst_plugin_folders;
                ensure(
                    folders.len() <= 32 && folders.iter().all(|folder| absolute_folder(folder)),
                    "plugin folders must be absolute paths (at most 32)",
                )?;
                ensure(
                    (1..folders.len()).all(|i| !folders[..i].contains(&folders[i])),
                    "a plugin folder is listed twice",
                )
            }
            Self::Video(video) => {
                ensure(
                    valid_size(video.output_size),
                    "the output size must be even, 2 to 8192 pixels",
                )?;
                ensure(
                    [30, 48, 60].contains(&video.fps),
                    "frame rate must be 30, 48 or 60",
                )?;
                ensure(
                    [30, 60].contains(&video.vertical_fps),
                    "vertical frame rate must be 30 or 60",
                )?;
                ensure(
                    video
                        .vertical_camera
                        .as_ref()
                        .is_none_or(|id| id.len() <= 256),
                    "the vertical camera's id is too long",
                )
            }
            Self::Hotkeys(settings) => hotkeys::validate(&settings.bindings),
            Self::Advanced(_) => Ok(()),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Stream destinations.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StreamService {
    Youtube,
    Twitch,
    Tiktok,
    Facebook,
    Kick,
    // Restream.io: one ingest that fans out to the platforms linked on Restream.
    Restream,
    CustomRtmp,
}

/// A destination as the UI sees it. The key itself is never part of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamDestination {
    pub id: u32,
    pub service: StreamService,
    pub server_url: String,
    pub has_key: bool,
    /// Off: the stream leaves it out, and its settings stay.
    pub enabled: bool,
    /// The canvases it takes; at least one.
    pub horizontal: bool,
    pub vertical: bool,
    /// A second key, for the vertical canvas: two streams on one key collide.
    pub has_vertical_key: bool,
    /// The ingest server choice of a YouTube destination; `None` for every other service.
    pub ingest: Option<DestinationIngest>,
}

/// Which of a destination's two keys an output streams with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamKey {
    Main,
    Vertical,
}

impl StreamDestination {
    /// What this destination is sent when the stream starts: each chosen canvas and its key, `None` when that key is
    /// still missing. The vertical canvas has its own key, and may use the main one only when nothing else does.
    pub fn outputs(&self) -> Vec<(CanvasKind, Option<StreamKey>)> {
        let main = self.has_key.then_some(StreamKey::Main);
        let vertical = if self.has_vertical_key {
            Some(StreamKey::Vertical)
        } else if self.horizontal {
            None
        } else {
            main
        };
        [
            (self.horizontal, (CanvasKind::Horizontal, main)),
            (self.vertical, (CanvasKind::Vertical, vertical)),
        ]
        .into_iter()
        .filter_map(|(chosen, output)| (self.enabled && chosen).then_some(output))
        .collect()
    }

    /// Both canvases are chosen and the vertical one has no key of its own, so it is not sent.
    pub fn needs_vertical_key(&self) -> bool {
        self.horizontal && self.vertical && !self.has_vertical_key
    }
}

/// YouTube's ingest servers, named like OBS's list. The RTMPS primary is the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum YoutubeIngest {
    Primary,
    Backup,
    PrimaryRtmp,
    BackupRtmp,
}

impl YoutubeIngest {
    /// Preference order when the chosen server is not offered.
    pub const ALL: [Self; 4] = [
        Self::Primary,
        Self::PrimaryRtmp,
        Self::Backup,
        Self::BackupRtmp,
    ];
}

/// The chosen server and the ones YouTube offers for this stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DestinationIngest {
    /// `None` when the saved server is none of them: an address typed before the choice existed, still used.
    pub choice: Option<YoutubeIngest>,
    pub available: Vec<YoutubeIngest>,
}

/// The four ingest addresses of a YouTube live stream. Not secret: the key is not part of them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IngestServers {
    pub primary: Option<String>,
    pub backup: Option<String>,
    pub primary_rtmp: Option<String>,
    pub backup_rtmp: Option<String>,
}

impl IngestServers {
    /// YouTube's well-known addresses (OBS lists the same), for a destination without addresses from the API.
    pub fn youtube() -> Self {
        Self {
            primary: Some(YOUTUBE_PRIMARY.into()),
            backup: Some("rtmps://b.rtmps.youtube.com:443/live2?backup=1".into()),
            primary_rtmp: Some("rtmp://a.rtmp.youtube.com/live2".into()),
            backup_rtmp: Some("rtmp://b.rtmp.youtube.com/live2?backup=1".into()),
        }
    }

    /// The stored addresses of a linked stream, or the well-known ones.
    fn stored_or_youtube(json: Option<String>) -> Self {
        json.and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_else(Self::youtube)
    }

    /// Which of these servers `url` is, ignoring a default port and a trailing slash.
    pub fn find(&self, url: &str) -> Option<YoutubeIngest> {
        let key = address_key(url)?;
        YoutubeIngest::ALL
            .into_iter()
            .find(|&choice| self.get(choice).and_then(address_key).as_ref() == Some(&key))
    }

    pub fn get(&self, choice: YoutubeIngest) -> Option<&str> {
        match choice {
            YoutubeIngest::Primary => self.primary.as_deref(),
            YoutubeIngest::Backup => self.backup.as_deref(),
            YoutubeIngest::PrimaryRtmp => self.primary_rtmp.as_deref(),
            YoutubeIngest::BackupRtmp => self.backup_rtmp.as_deref(),
        }
    }

    pub fn available(&self) -> Vec<YoutubeIngest> {
        YoutubeIngest::ALL
            .into_iter()
            .filter(|&choice| self.get(choice).is_some())
            .collect()
    }

    /// `choice` when offered, otherwise the first offered server in preference order.
    pub fn pick(&self, choice: YoutubeIngest) -> Option<(YoutubeIngest, &str)> {
        std::iter::once(choice)
            .chain(YoutubeIngest::ALL)
            .find_map(|c| Some((c, self.get(c)?)))
    }
}

/// Where a YouTube destination starts.
const YOUTUBE_PRIMARY: &str = "rtmps://a.rtmps.youtube.com:443/live2";

/// What makes two server addresses the same: scheme, host, port (the protocol default when absent), path
/// without a trailing slash, query.
fn address_key(url: &str) -> Option<(String, String, u16, String, Option<String>)> {
    let url = url::Url::parse(url).ok()?;
    let port = url
        .port()
        .unwrap_or(if url.scheme() == "rtmps" { 443 } else { 1935 });
    Some((
        url.scheme().to_owned(),
        url.host_str()?.to_ascii_lowercase(),
        port,
        url.path().trim_end_matches('/').to_owned(),
        url.query().map(str::to_owned),
    ))
}

/// Adds a destination when `id` is null, otherwise edits that one.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DestinationInput {
    pub id: Option<u32>,
    pub service: StreamService,
    /// `rtmp://` or `rtmps://`; may be empty except for custom RTMP.
    pub server_url: String,
}

/// Emitted with the full list after any destination or key change.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamDestinationsChanged(pub Vec<StreamDestination>);

impl gpui::EventEmitter<StreamDestinationsChanged> for crate::services::ServiceEvents {}

fn service_text(service: StreamService) -> String {
    serde_json::to_value(service)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn ingest_text(choice: YoutubeIngest) -> String {
    serde_json::to_value(choice)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn destination_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<StreamDestination> {
    let service: String = row.get(1)?;
    Ok(StreamDestination {
        id: row.get(0)?,
        service: serde_json::from_value(serde_json::Value::String(service)).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, error.into())
        })?,
        server_url: row.get(2)?,
        has_key: row.get(3)?,
        ingest: ingest_from_row(row)?,
        enabled: row.get(6)?,
        horizontal: row.get(7)?,
        vertical: row.get(8)?,
        has_vertical_key: row.get(9)?,
    })
}

const DESTINATION_COLUMNS: &str = "id, service, server_url, has_key, ingest_servers, ingest_choice, enabled, horizontal, vertical, has_vertical_key";

/// Every YouTube destination has a choice: of the API's addresses when linked, else of the well-known ones. The
/// choice is whichever the saved server is, so the server the output uses and the one shown never disagree.
fn ingest_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Option<DestinationIngest>> {
    if row.get::<_, String>(1)? != service_text(StreamService::Youtube) {
        return Ok(None);
    }
    let server_url: String = row.get(2)?;
    let servers = IngestServers::stored_or_youtube(row.get(4)?);
    Ok(Some(DestinationIngest {
        choice: servers.find(&server_url),
        available: servers.available(),
    }))
}

// ---------------------------------------------------------------------------------------------
// Store.

impl Store {
    /// Keychain entry for a destination's stream key. The outputs read the key through this name.
    pub fn stream_key_name(&self, id: u32) -> String {
        format!("stream-key.{}.{id}", self.key_scope)
    }

    /// Keychain entry for the key a destination's output streams with.
    pub fn output_key_name(&self, id: u32, key: StreamKey) -> String {
        let main = self.stream_key_name(id);
        match key {
            StreamKey::Main => main,
            StreamKey::Vertical => format!("{main}.vertical"),
        }
    }

    /// Moves the keys saved before migration 7 from `stream-key.<id>` to this database's names, once.
    pub(crate) fn adopt_legacy_stream_keys(&self) -> Result<(), ServiceError> {
        let conn = self.conn()?;
        let legacy: bool =
            conn.query_row("SELECT legacy FROM keychain_scope", [], |row| row.get(0))?;
        if !legacy {
            return Ok(());
        }
        let ids = conn
            .prepare("SELECT id FROM stream_destinations WHERE has_key = 1")?
            .query_map([], |row| row.get::<_, u32>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(conn);
        for id in ids {
            let old = format!("stream-key.{id}");
            if let Some(key) = keychain::get_secret(&old)? {
                keychain::set_secret(&self.stream_key_name(id), &key)?;
                keychain::delete_secret(&old)?;
            }
        }
        self.conn()?
            .execute("UPDATE keychain_scope SET legacy = 0", [])?;
        Ok(())
    }

    pub fn settings(&self) -> Result<Settings, ServiceError> {
        let mut all = Settings::default();
        for section in SettingsSection::ALL {
            match self.read(section)? {
                SectionSettings::General(value) => all.general = value,
                SectionSettings::Stream(value) => all.stream = value,
                SectionSettings::Output(value) => all.output = value,
                SectionSettings::Audio(value) => all.audio = value,
                SectionSettings::Video(value) => all.video = value,
                SectionSettings::Hotkeys(value) => all.hotkeys = value,
                SectionSettings::Advanced(value) => all.advanced = value,
            }
        }
        Ok(all)
    }

    pub fn hotkey_settings(&self) -> Result<HotkeySettings, ServiceError> {
        match self.read(SettingsSection::Hotkeys)? {
            SectionSettings::Hotkeys(value) => Ok(value),
            _ => Err(ServiceError::internal("hotkeys section mismatch".into())),
        }
    }

    pub fn output_settings(&self) -> Result<OutputSettings, ServiceError> {
        match self.read(SettingsSection::Output)? {
            SectionSettings::Output(value) => Ok(value),
            _ => Err(ServiceError::internal("output section mismatch".into())),
        }
    }

    fn read(&self, section: SettingsSection) -> Result<SectionSettings, ServiceError> {
        let stored: Option<String> = self
            .conn()?
            .query_row(
                "SELECT value FROM settings WHERE section = ?1",
                [section.key()],
                |row| row.get(0),
            )
            .optional()?;
        // A document this version cannot parse falls back to defaults instead of locking the
        // user out of Settings; the next save replaces it.
        let mut value = stored
            .and_then(|json| serde_json::from_str::<SectionSettings>(&json).ok())
            .filter(|value| value.section() == section)
            .unwrap_or_else(|| Self::defaults(section));
        if let SectionSettings::Output(output) = &mut value {
            output.fill_default_folders(&self.media_dir);
        }
        Ok(value)
    }

    fn defaults(section: SettingsSection) -> SectionSettings {
        match section {
            SettingsSection::General => SectionSettings::General(Default::default()),
            SettingsSection::Stream => SectionSettings::Stream(Default::default()),
            SettingsSection::Output => SectionSettings::Output(Default::default()),
            SettingsSection::Audio => SectionSettings::Audio(Default::default()),
            SettingsSection::Video => SectionSettings::Video(Default::default()),
            SettingsSection::Hotkeys => SectionSettings::Hotkeys(Default::default()),
            SettingsSection::Advanced => SectionSettings::Advanced(Default::default()),
        }
    }

    pub fn update_settings(&self, value: SectionSettings) -> Result<SectionSettings, ServiceError> {
        value.validate()?;
        let json =
            serde_json::to_string(&value).map_err(|e| ServiceError::internal(e.to_string()))?;
        self.conn()?.execute(
            "INSERT INTO settings (section, value) VALUES (?1, ?2)
             ON CONFLICT (section) DO UPDATE SET value = excluded.value",
            params![value.section().key(), json],
        )?;
        Ok(value)
    }

    pub fn reset_settings(
        &self,
        section: SettingsSection,
    ) -> Result<SectionSettings, ServiceError> {
        if let SectionSettings::General(general) = self.read(section)? {
            // Resetting preferences must not send the user back through first run.
            return self.update_settings(SectionSettings::General(GeneralSettings {
                first_run_completed: general.first_run_completed,
                ..Default::default()
            }));
        }
        self.conn()?
            .execute("DELETE FROM settings WHERE section = ?1", [section.key()])?;
        self.read(section)
    }

    pub fn destinations(&self) -> Result<Vec<StreamDestination>, ServiceError> {
        let conn = self.conn()?;
        let mut statement = conn.prepare(&format!(
            "SELECT {DESTINATION_COLUMNS} FROM stream_destinations ORDER BY id"
        ))?;
        let rows = statement.query_map([], destination_from_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    fn destination(&self, id: u32) -> Result<StreamDestination, ServiceError> {
        self.conn()?
            .query_row(
                &format!("SELECT {DESTINATION_COLUMNS} FROM stream_destinations WHERE id = ?1"),
                [id],
                destination_from_row,
            )
            .optional()?
            .ok_or_else(|| ServiceError::invalid(format!("no stream destination {id}")))
    }

    pub fn save_destination(
        &self,
        input: DestinationInput,
    ) -> Result<StreamDestination, ServiceError> {
        let url = input.server_url.trim();
        ensure(
            url.len() <= 2048
                && !url.contains(char::is_whitespace)
                && (url.is_empty() || url.starts_with("rtmp://") || url.starts_with("rtmps://")),
            "server must be an rtmp:// or rtmps:// address",
        )?;
        ensure(
            url.is_empty()
                || url::Url::parse(url)
                    .is_ok_and(|url| url.username().is_empty() && url.password().is_none()),
            "the server address must not contain a user name or password; put the stream key in the key field",
        )?;
        ensure(
            input.service != StreamService::CustomRtmp || !url.is_empty(),
            "custom RTMP needs a server",
        )?;
        ensure(
            input.service != StreamService::Youtube
                || url.is_empty()
                || IngestServers::youtube().find(url).is_some(),
            "a YouTube destination streams to one of YouTube's ingest servers; add a Custom RTMP destination for another server",
        )?;
        let service = service_text(input.service);
        let id = match input.id {
            Some(id) => {
                let current = self.destination(id)?;
                // Saving a YouTube destination without a server keeps the one it streams to.
                let url = match input.service {
                    StreamService::Youtube
                        if url.is_empty() && current.service == input.service =>
                    {
                        current.server_url.as_str()
                    }
                    StreamService::Youtube if url.is_empty() => YOUTUBE_PRIMARY,
                    _ => url,
                };
                self.conn()?.execute(
                    "UPDATE stream_destinations SET service = ?1, server_url = ?2 WHERE id = ?3",
                    params![service, url, id],
                )?;
                id
            }
            None => {
                let url = match input.service {
                    StreamService::Youtube if url.is_empty() => YOUTUBE_PRIMARY,
                    _ => url,
                };
                let conn = self.conn()?;
                conn.execute(
                    "INSERT INTO stream_destinations (service, server_url) VALUES (?1, ?2)",
                    params![service, url],
                )?;
                u32::try_from(conn.last_insert_rowid())
                    .map_err(|_| ServiceError::internal("destination id out of range".into()))?
            }
        };
        self.destination(id)
    }

    /// Deletes the stream keys, then the destination. A key that is already gone counts as deleted. When the keychain
    /// refuses (on macOS it does for an entry a different build of the app made), the destination stays unless
    /// `keep_key` says the user chose to remove it anyway and leave the key behind.
    pub fn remove_destination(&self, id: u32, keep_key: bool) -> Result<(), ServiceError> {
        self.destination(id)?;
        // Keys first: a destination row without a key is harmless, a stray key is not.
        for key in [StreamKey::Main, StreamKey::Vertical] {
            if let Err(error) = self.clear_key(id, key) {
                if !keep_key {
                    return Err(error);
                }
                // Inert: the outputs read a key only for a destination that has one, and a new key under the id replaces it.
                log::warn!(
                    "destination {id} removed; a stream key stayed in the keychain: {error}"
                );
            }
        }
        self.conn()?
            .execute("DELETE FROM stream_destinations WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn set_stream_key(&self, id: u32, key: &str) -> Result<StreamDestination, ServiceError> {
        self.set_key(id, StreamKey::Main, key)
    }

    /// The key the vertical canvas streams with when the destination takes both canvases.
    pub fn set_vertical_key(&self, id: u32, key: &str) -> Result<StreamDestination, ServiceError> {
        self.set_key(id, StreamKey::Vertical, key)
    }

    fn set_key(
        &self,
        id: u32,
        which: StreamKey,
        key: &str,
    ) -> Result<StreamDestination, ServiceError> {
        let current = self.destination(id)?;
        // The message never echoes the key.
        ensure(
            !key.is_empty()
                && key.len() <= 512
                && !key.chars().any(|c| c.is_whitespace() || c.is_control()),
            "stream key is empty, too long or contains spaces",
        )?;
        let (other, has_other) = match which {
            StreamKey::Main => (StreamKey::Vertical, current.has_vertical_key),
            StreamKey::Vertical => (StreamKey::Main, current.has_key),
        };
        ensure(
            !has_other
                || keychain::get_secret(&self.output_key_name(id, other))?.as_deref() != Some(key),
            "the horizontal and the vertical stream need different stream keys",
        )?;
        keychain::set_secret(&self.output_key_name(id, which), key)?;
        self.set_has_key(id, which, true)
    }

    pub fn clear_stream_key(&self, id: u32) -> Result<StreamDestination, ServiceError> {
        self.clear_key(id, StreamKey::Main)
    }

    pub fn clear_vertical_key(&self, id: u32) -> Result<StreamDestination, ServiceError> {
        self.clear_key(id, StreamKey::Vertical)
    }

    fn clear_key(&self, id: u32, which: StreamKey) -> Result<StreamDestination, ServiceError> {
        self.destination(id)?;
        keychain::delete_secret(&self.output_key_name(id, which))?;
        self.set_has_key(id, which, false)
    }

    /// Turns a destination on or off and chooses the canvases it takes.
    pub fn set_destination_output(
        &self,
        id: u32,
        enabled: bool,
        horizontal: bool,
        vertical: bool,
    ) -> Result<StreamDestination, ServiceError> {
        ensure(
            horizontal || vertical,
            "a destination needs the horizontal canvas, the vertical canvas or both",
        )?;
        self.conn()?.execute(
            "UPDATE stream_destinations SET enabled = ?1, horizontal = ?2, vertical = ?3 WHERE id = ?4",
            params![enabled, horizontal, vertical, id],
        )?;
        self.destination(id)
    }

    /// Stores the ingest servers YouTube offers and points the destination at the chosen one, or at the first
    /// offered one when the choice is gone.
    pub fn set_ingest_servers(
        &self,
        id: u32,
        servers: &IngestServers,
    ) -> Result<StreamDestination, ServiceError> {
        let current = self
            .destination(id)?
            .ingest
            .and_then(|ingest| ingest.choice);
        let saved: String = self.conn()?.query_row(
            "SELECT ingest_choice FROM stream_destinations WHERE id = ?1",
            [id],
            |row| row.get(0),
        )?;
        // The server in use wins over the saved choice: a stream-key-only destination never saved one.
        let choice = current
            .or_else(|| serde_json::from_value(serde_json::Value::String(saved)).ok())
            .unwrap_or(YoutubeIngest::Primary);
        let (choice, url) = servers
            .pick(choice)
            .ok_or_else(|| ServiceError::invalid("YouTube offered no ingest server".into()))?;
        let json =
            serde_json::to_string(servers).map_err(|e| ServiceError::internal(e.to_string()))?;
        self.conn()?.execute(
            "UPDATE stream_destinations SET server_url = ?1, ingest_servers = ?2, ingest_choice = ?3 WHERE id = ?4",
            params![url, json, ingest_text(choice), id],
        )?;
        self.destination(id)
    }

    /// Points a YouTube destination at another of its ingest servers.
    pub fn set_destination_ingest(
        &self,
        id: u32,
        choice: YoutubeIngest,
    ) -> Result<StreamDestination, ServiceError> {
        ensure(
            self.destination(id)?.service == StreamService::Youtube,
            "only a YouTube destination has an ingest server choice",
        )?;
        let servers: Option<String> = self.conn()?.query_row(
            "SELECT ingest_servers FROM stream_destinations WHERE id = ?1",
            [id],
            |row| row.get(0),
        )?;
        let servers = IngestServers::stored_or_youtube(servers);
        let url = servers.get(choice).ok_or_else(|| {
            ServiceError::invalid(
                "YouTube does not offer that ingest server for this stream".into(),
            )
        })?;
        self.conn()?.execute(
            "UPDATE stream_destinations SET server_url = ?1, ingest_choice = ?2 WHERE id = ?3",
            params![url, ingest_text(choice), id],
        )?;
        self.destination(id)
    }

    fn set_has_key(
        &self,
        id: u32,
        which: StreamKey,
        has_key: bool,
    ) -> Result<StreamDestination, ServiceError> {
        let column = match which {
            StreamKey::Main => "has_key",
            StreamKey::Vertical => "has_vertical_key",
        };
        self.conn()?.execute(
            &format!("UPDATE stream_destinations SET {column} = ?1 WHERE id = ?2"),
            params![has_key, id],
        )?;
        self.destination(id)
    }
}

/// What the media backend reads from the settings when it starts.
#[cfg_attr(not(media), allow(dead_code))]
pub struct MediaSettings {
    /// Settings › Video.
    pub fps: u8,
    /// Settings › Output.
    pub recording_folder: PathBuf,
    /// Settings › Audio, for [`apply_audio`].
    pub audio: AudioSettings,
    /// Settings › Video: what the vertical canvas shows.
    pub vertical_layout: streamgg_engine::VerticalLayout,
}

/// The settings the media backend starts with: the stored ones, or the defaults when the
/// database is not open or cannot be read.
#[cfg_attr(not(media), allow(dead_code))]
pub fn media_settings(cx: &gpui::App) -> MediaSettings {
    let settings = stored_settings(AppHandle::try_global(cx));
    MediaSettings {
        fps: settings.video.fps,
        recording_folder: settings.output.recording_folder.into(),
        audio: settings.audio,
        vertical_layout: settings.video.engine_vertical_layout(),
    }
}

/// Hands the engine what it does with Settings › Audio: the monitor's device, alert ducking,
/// whether the TipGG widgets that sound are heard in the monitor, and their volumes.
pub fn apply_audio(engine: &mut streamgg_engine::Engine, audio: &AudioSettings) {
    use streamgg_engine::TipggWidget;
    engine.set_monitor_device(audio.monitor_device.id());
    engine.set_duck_alerts(audio.duck_game_during_alerts);
    engine.set_hear_alerts(audio.hear_alerts);
    engine.set_plugin_folders(audio.vst_plugin_folders.iter().map(PathBuf::from).collect());
    for (widget, volume) in [
        (TipggWidget::TipAlert, audio.tip_alert_volume),
        (TipggWidget::Mediashare, audio.mediashare_volume),
        (TipggWidget::Soundboard, audio.soundboard_volume),
    ] {
        engine.set_widget_volume(widget, f64::from(volume) / 100.0);
    }
}

/// Settings › Audio's plugin folders, or the usual ones.
pub fn plugin_folders(app: Option<&AppHandle>) -> Vec<PathBuf> {
    let folders = stored_settings(app).audio.vst_plugin_folders;
    folders.into_iter().map(PathBuf::from).collect()
}

/// Where recordings go: Settings › Output's folder, or the default one.
pub fn recording_folder(app: &AppHandle) -> PathBuf {
    stored_settings(Some(app)).output.recording_folder.into()
}

/// The stored settings, or the defaults without a store, with the default folders filled in.
fn stored_settings(app: Option<&AppHandle>) -> Settings {
    let stored = app.and_then(|app| app.try_state::<Store>()?.settings().ok());
    let mut settings = stored.unwrap_or_default();
    settings
        .output
        .fill_default_folders(&crate::platform::paths::media_dir());
    settings
}

// The steps around the store: save, then tell the views.

/// Validates and saves one section, then announces it.
pub fn update(app: &AppHandle, value: SectionSettings) -> Result<SectionSettings, ServiceError> {
    let store = app.state::<Store>();
    let before = store.read(value.section())?;
    let saved = store.update_settings(value)?;
    Ok(announce(app, saved, before))
}

/// Puts one section back to its defaults, then announces it.
pub fn reset(app: &AppHandle, section: SettingsSection) -> Result<SectionSettings, ServiceError> {
    let store = app.state::<Store>();
    let before = store.read(section)?;
    let saved = store.reset_settings(section)?;
    Ok(announce(app, saved, before))
}

/// Announces a saved section, which replaced `before`. The OS glue follows `SettingsChanged` for what it owns (hotkey
/// registration, hiding windows from capture); the frame rate, the vertical layout and the
/// audio settings go to the engine here.
fn announce(app: &AppHandle, saved: SectionSettings, before: SectionSettings) -> SectionSettings {
    app.emit(SettingsChanged(saved.clone()));
    if let SectionSettings::Video(video) = &saved {
        #[cfg(media)]
        {
            let fps = video.fps;
            app.run_on_ui(move |cx| crate::services::engine::apply_fps(fps, cx));
        }
        let layout = video.engine_vertical_layout();
        app.run_on_ui(move |cx| {
            let engine = crate::services::engine::EngineService::global(cx);
            let _ = engine.with(|engine| {
                engine.set_vertical_layout(layout);
                Ok(())
            });
        });
    }
    if let (SectionSettings::Audio(audio), SectionSettings::Audio(before)) = (&saved, before) {
        let audio = audio.clone();
        app.run_on_ui(move |cx| {
            let engine = crate::services::engine::EngineService::global(cx);
            let _ = engine.with(|engine| {
                apply_audio(engine, &audio);
                Ok(())
            });
            sync_global_audio(Some((audio, before)), cx);
        });
    }
    saved
}

pub fn save_destination(
    app: &AppHandle,
    destination: DestinationInput,
) -> Result<StreamDestination, ServiceError> {
    let store = app.state::<Store>();
    let saved = store.save_destination(destination)?;
    announce_destinations(app, &store)?;
    Ok(saved)
}

/// Points a YouTube destination at another of the ingest servers YouTube offers for its stream.
pub fn set_destination_ingest(
    app: &AppHandle,
    id: u32,
    ingest: YoutubeIngest,
) -> Result<StreamDestination, ServiceError> {
    let store = app.state::<Store>();
    let saved = store.set_destination_ingest(id, ingest)?;
    announce_destinations(app, &store)?;
    Ok(saved)
}

/// Removes the destination and its stream key; with `keep_key`, also when the keychain refuses to delete the key.
pub fn remove_destination(app: &AppHandle, id: u32, keep_key: bool) -> Result<(), ServiceError> {
    let store = app.state::<Store>();
    store.remove_destination(id, keep_key)?;
    announce_destinations(app, &store)
}

/// Stores the key in the OS keychain. It can never be read back by a view.
pub fn set_stream_key(
    app: &AppHandle,
    id: u32,
    key: &str,
) -> Result<StreamDestination, ServiceError> {
    let store = app.state::<Store>();
    let saved = store.set_stream_key(id, key)?;
    announce_destinations(app, &store)?;
    Ok(saved)
}

pub fn clear_stream_key(app: &AppHandle, id: u32) -> Result<StreamDestination, ServiceError> {
    let store = app.state::<Store>();
    let saved = store.clear_stream_key(id)?;
    announce_destinations(app, &store)?;
    Ok(saved)
}

pub fn set_vertical_key(
    app: &AppHandle,
    id: u32,
    key: &str,
) -> Result<StreamDestination, ServiceError> {
    let store = app.state::<Store>();
    let saved = store.set_vertical_key(id, key)?;
    announce_destinations(app, &store)?;
    Ok(saved)
}

pub fn clear_vertical_key(app: &AppHandle, id: u32) -> Result<StreamDestination, ServiceError> {
    let store = app.state::<Store>();
    let saved = store.clear_vertical_key(id)?;
    announce_destinations(app, &store)?;
    Ok(saved)
}

/// Turns a destination on or off and chooses the canvases it takes.
pub fn set_destination_output(
    app: &AppHandle,
    id: u32,
    enabled: bool,
    horizontal: bool,
    vertical: bool,
) -> Result<StreamDestination, ServiceError> {
    let store = app.state::<Store>();
    let saved = store.set_destination_output(id, enabled, horizontal, vertical)?;
    announce_destinations(app, &store)?;
    Ok(saved)
}

fn announce_destinations(app: &AppHandle, store: &Store) -> Result<(), ServiceError> {
    app.emit(StreamDestinationsChanged(store.destinations()?));
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::services::hotkeys::HotkeyAction;

    fn store() -> Store {
        Store::open_in_memory(media_dir())
    }

    fn media_dir() -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(r"C:\Videos\StreamGG")
        } else {
            PathBuf::from("/videos/StreamGG")
        }
    }

    #[test]
    fn fresh_store_returns_valid_defaults_with_folders_under_the_media_dir() {
        let store = store();
        let settings = store.settings().unwrap();
        assert_eq!(settings.general, GeneralSettings::default());
        assert_eq!(settings.general.language, None);
        assert_eq!(
            settings.output.recording_folder,
            media_dir().to_string_lossy()
        );
        assert_eq!(
            settings.output.clips_folder,
            media_dir().join("Clips").to_string_lossy()
        );
        for section in SettingsSection::ALL {
            store.read(section).unwrap().validate().unwrap();
        }
    }

    #[test]
    fn the_microphone_is_off_by_default_and_a_stored_choice_is_kept() {
        let store = store();
        let audio = store.settings().unwrap().audio;
        assert_eq!(
            (audio.desktop_device, audio.microphone_device),
            (AudioDevice::Default, AudioDevice::Off)
        );
        // A document an older version saved with the microphone on keeps it on.
        let saved = r#"{"section":"audio","value":{"microphoneDevice":"default"}}"#;
        let old: SectionSettings = serde_json::from_str(saved).unwrap();
        let SectionSettings::Audio(old) = old else {
            panic!("an audio section");
        };
        assert_eq!(old.microphone_device, AudioDevice::Default);
    }

    #[test]
    fn the_audio_devices_become_the_engine_s_global_sources_and_off_removes_one() {
        use streamgg_engine::Engine;
        let dir = std::env::temp_dir().join(format!("streamgg-globals-{}", std::process::id()));
        let mut engine = Engine::open(&dir, |_| {}).unwrap();
        let slots = |engine: &Engine| {
            let sources = engine.snapshot().sources.into_iter();
            let globals = sources.filter_map(|source| {
                let device = source.settings.get("device_id")?.as_str()?.to_owned();
                Some((source.global_audio?, device))
            });
            globals.collect::<Vec<_>>()
        };
        let mut audio = AudioSettings {
            second_input_device: AudioDevice::Device("usb".into()),
            ..AudioSettings::default()
        };
        let off = AudioSettings {
            desktop_device: AudioDevice::Off,
            ..AudioSettings::default()
        };
        // Start-up adds nothing the collection does not have, nor does saving another setting.
        apply_global_audio(&mut engine, &audio, None).unwrap();
        apply_global_audio(&mut engine, &audio, Some(&audio)).unwrap();
        assert_eq!(slots(&engine), []);
        apply_global_audio(&mut engine, &audio, Some(&off)).unwrap();
        assert_eq!(
            slots(&engine),
            [
                (GlobalAudio::Desktop, "default".to_owned()),
                (GlobalAudio::SecondInput, "usb".to_owned())
            ]
        );
        // Start-up with Off keeps the collection's source (an imported OBS mic stays), and so
        // does saving another setting.
        let before = audio.clone();
        audio.second_input_device = AudioDevice::Off;
        apply_global_audio(&mut engine, &audio, None).unwrap();
        apply_global_audio(&mut engine, &audio, Some(&audio)).unwrap();
        assert_eq!(slots(&engine).len(), 2);
        // Start-up moves an existing one to the stored device.
        audio.desktop_device = AudioDevice::Device("hdmi".into());
        apply_global_audio(&mut engine, &audio, None).unwrap();
        assert_eq!(slots(&engine)[0], (GlobalAudio::Desktop, "hdmi".to_owned()));
        audio.desktop_device = AudioDevice::Default;
        // A save that turns one off and another on; again, it adds none.
        audio.microphone_device = AudioDevice::Default;
        apply_global_audio(&mut engine, &audio, Some(&before)).unwrap();
        apply_global_audio(&mut engine, &audio, Some(&before)).unwrap();
        assert_eq!(
            slots(&engine),
            [
                (GlobalAudio::Desktop, "default".to_owned()),
                (GlobalAudio::Microphone, "default".to_owned())
            ]
        );
        drop(engine);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn update_persists_and_reset_restores_defaults() {
        let store = store();
        let general = GeneralSettings {
            language: Some(Locale::Id),
            snap_sources: false,
            ..Default::default()
        };
        store
            .update_settings(SectionSettings::General(general.clone()))
            .unwrap();
        assert_eq!(store.settings().unwrap().general, general);

        let reset = store.reset_settings(SettingsSection::General).unwrap();
        assert_eq!(reset, SectionSettings::General(GeneralSettings::default()));
        assert_eq!(
            store.settings().unwrap().general,
            GeneralSettings::default()
        );
    }

    #[test]
    fn a_general_section_saved_before_update_channels_follows_stable() {
        let saved = r#"{"section":"general","value":{"snapSources":false}}"#;
        let Ok(SectionSettings::General(general)) = serde_json::from_str(saved) else {
            panic!("an older general section must still load");
        };
        assert_eq!(general.update_channel, UpdateChannel::Stable);
    }

    #[test]
    fn the_app_is_hidden_from_capture_only_when_asked_and_the_choice_is_kept() {
        // Off for a new install and for a section saved before the setting existed.
        assert!(!GeneralSettings::default().hide_from_capture);
        let saved = r#"{"section":"general","value":{"snapSources":false}}"#;
        let Ok(SectionSettings::General(general)) = serde_json::from_str(saved) else {
            panic!("an older general section must still load");
        };
        assert!(!general.hide_from_capture);

        let store = store();
        let hidden = GeneralSettings {
            hide_from_capture: true,
            ..Default::default()
        };
        store
            .update_settings(SectionSettings::General(hidden))
            .unwrap();
        assert!(store.settings().unwrap().general.hide_from_capture);
        // As the UI sends it.
        let json = serde_json::to_value(store.settings().unwrap().general).unwrap();
        assert_eq!(json["hideFromCapture"], true);
        store.reset_settings(SettingsSection::General).unwrap();
        assert!(!store.settings().unwrap().general.hide_from_capture);
    }

    #[test]
    fn older_documents_gain_new_fields_and_unreadable_ones_fall_back_to_defaults() {
        let store = store();
        let conn = store.conn().unwrap();
        conn.execute(
            r#"INSERT INTO settings VALUES ('stream', '{"section":"stream","value":{"delaySeconds":15,"ingestServer":"tokyo"}}'),
                                           ('video', 'not json')"#,
            [],
        )
        .unwrap();
        drop(conn);

        let settings = store.settings().unwrap();
        assert_eq!(settings.stream.delay_seconds, 15);
        assert!(settings.stream.merge_chat);
        assert_eq!(settings.video, VideoSettings::default());
    }

    #[test]
    fn validation_rejects_out_of_range_values() {
        let output = OutputSettings {
            recording_folder: media_dir().to_string_lossy().into(),
            clips_folder: media_dir().join("Clips").to_string_lossy().into(),
            ..Default::default()
        };
        let bad = [
            SectionSettings::General(GeneralSettings {
                go_live_countdown_seconds: 4,
                ..Default::default()
            }),
            SectionSettings::Stream(StreamSettings {
                delay_seconds: 10,
                ..Default::default()
            }),
            SectionSettings::Output(OutputSettings {
                video_bitrate_kbps: 0,
                ..output.clone()
            }),
            SectionSettings::Output(OutputSettings {
                recording_folder: "relative/path".into(),
                ..output.clone()
            }),
            SectionSettings::Output(OutputSettings {
                clips_folder: output.recording_folder.clone(),
                ..output.clone()
            }),
            SectionSettings::Audio(AudioSettings {
                tip_alert_volume: 101,
                ..Default::default()
            }),
            SectionSettings::Audio(AudioSettings {
                monitor_device: AudioDevice::Off,
                ..Default::default()
            }),
            SectionSettings::Audio(AudioSettings {
                sample_rate_hz: 96_000,
                ..Default::default()
            }),
            SectionSettings::Video(VideoSettings {
                fps: 50,
                ..Default::default()
            }),
            SectionSettings::Video(VideoSettings {
                output_size: Size {
                    width: 1921,
                    height: 1080,
                },
                ..Default::default()
            }),
            SectionSettings::Hotkeys(HotkeySettings {
                bindings: vec![HotkeyBinding {
                    action: HotkeyAction::SaveClip,
                    shortcut: "not a key".into(),
                }],
                ..Default::default()
            }),
        ];
        let store = store();
        for value in bad {
            assert!(
                matches!(
                    store.update_settings(value.clone()),
                    Err(ServiceError::Invalid { .. } | ServiceError::Hotkeys { .. })
                ),
                "accepted {value:?}"
            );
        }
        SectionSettings::Output(output).validate().unwrap();
    }

    #[test]
    fn every_flagged_setting_is_a_real_field() {
        let defaults = serde_json::to_value(Settings::default()).unwrap();
        for (section, field, _) in EFFECTS {
            assert!(
                defaults[section.key()].get(field).is_some(),
                "{section:?}.{field} does not exist"
            );
        }
    }

    #[test]
    fn stream_keys_go_to_the_keychain_and_are_never_returned() {
        let store = store();
        let key = "live_123456_SuperSecretKey";
        let destination = store
            .save_destination(DestinationInput {
                id: None,
                service: StreamService::CustomRtmp,
                server_url: "rtmp://live.example.com/app".into(),
            })
            .unwrap();
        assert!(!destination.has_key);

        let with_key = store.set_stream_key(destination.id, key).unwrap();
        assert!(with_key.has_key);
        let name = store.stream_key_name(destination.id);
        assert_eq!(keychain::get_secret(&name).unwrap().as_deref(), Some(key));

        // Nothing the UI can receive, and nothing in the database, contains the key.
        let listed = serde_json::to_string(&store.destinations().unwrap()).unwrap();
        let returned = serde_json::to_string(&with_key).unwrap();
        let conn = store.conn().unwrap();
        let dump: String = conn
            .query_row(
                "SELECT group_concat(service || server_url || has_key) FROM stream_destinations",
                [],
                |row| row.get(0),
            )
            .unwrap();
        drop(conn);
        for text in [listed, returned, dump] {
            assert!(!text.contains(key), "{text}");
        }
        let rejected = store
            .set_stream_key(destination.id, "has a space")
            .unwrap_err();
        assert!(!rejected.to_string().contains("has a space"));

        assert!(!store.clear_stream_key(destination.id).unwrap().has_key);
        assert_eq!(keychain::get_secret(&name).unwrap(), None);

        store.set_stream_key(destination.id, key).unwrap();
        store.remove_destination(destination.id, false).unwrap();
        assert_eq!(keychain::get_secret(&name).unwrap(), None);
        assert!(store.destinations().unwrap().is_empty());
    }

    #[test]
    fn the_vertical_key_is_a_second_secret_that_goes_with_its_destination() {
        let store = store();
        let id = store
            .save_destination(DestinationInput {
                id: None,
                service: StreamService::Youtube,
                server_url: String::new(),
            })
            .unwrap()
            .id;
        store.set_stream_key(id, "live_main_key").unwrap();
        let both = store.set_destination_output(id, true, true, true).unwrap();
        assert!(both.needs_vertical_key());
        assert_eq!(
            both.outputs(),
            [
                (CanvasKind::Horizontal, Some(StreamKey::Main)),
                (CanvasKind::Vertical, None)
            ]
        );
        // Alone, the vertical canvas may use the only key there is.
        let vertical = store.set_destination_output(id, true, false, true).unwrap();
        assert_eq!(
            vertical.outputs(),
            [(CanvasKind::Vertical, Some(StreamKey::Main))]
        );
        assert!(
            store
                .set_destination_output(id, true, false, false)
                .is_err()
        );

        // One key can never serve both, whichever is saved second.
        let refused = store.set_vertical_key(id, "live_main_key").unwrap_err();
        assert!(!refused.to_string().contains("live_main_key"));
        store.set_vertical_key(id, "live_vertical_key").unwrap();
        assert!(store.set_stream_key(id, "live_vertical_key").is_err());

        let both = store.set_destination_output(id, true, true, true).unwrap();
        assert_eq!(
            both.outputs()[1],
            (CanvasKind::Vertical, Some(StreamKey::Vertical))
        );
        assert!(
            !serde_json::to_string(&both)
                .unwrap()
                .contains("live_vertical_key")
        );
        let off = store.set_destination_output(id, false, true, true).unwrap();
        assert!(off.outputs().is_empty());

        store.remove_destination(id, false).unwrap();
        for key in [StreamKey::Main, StreamKey::Vertical] {
            let name = store.output_key_name(id, key);
            assert_eq!(keychain::get_secret(&name).unwrap(), None);
        }
    }

    #[test]
    fn a_destination_goes_without_its_key_and_stays_when_the_keychain_refuses() {
        let store = store();
        let input = || DestinationInput {
            id: None,
            service: StreamService::Youtube,
            server_url: String::new(),
        };
        // No key in the keychain at all (never saved, or deleted by hand): removing still works.
        let gone = store.save_destination(input()).unwrap();
        store.remove_destination(gone.id, false).unwrap();
        assert!(store.destinations().unwrap().is_empty());

        let refused = store.save_destination(input()).unwrap();
        store
            .set_stream_key(refused.id, "live_refused_key")
            .unwrap();
        let name = store.stream_key_name(refused.id);
        keychain::fail_next(&name);
        assert!(matches!(
            store.remove_destination(refused.id, false),
            Err(ServiceError::Keychain { .. })
        ));
        assert_eq!(
            store.destinations().unwrap().len(),
            1,
            "not removed silently"
        );

        // One key went and the other did not: only the one that is left still counts.
        store
            .set_vertical_key(refused.id, "live_vertical_key")
            .unwrap();
        keychain::fail_next(&store.output_key_name(refused.id, StreamKey::Vertical));
        assert!(store.remove_destination(refused.id, false).is_err());
        let left = store.destinations().unwrap().remove(0);
        assert_eq!((left.has_key, left.has_vertical_key), (false, true));

        store
            .set_stream_key(refused.id, "live_refused_key")
            .unwrap();
        keychain::fail_next(&name);
        store.remove_destination(refused.id, true).unwrap();
        assert!(store.destinations().unwrap().is_empty());
    }

    #[test]
    fn reset_keeps_first_run_completed() {
        let store = store();
        store
            .update_settings(SectionSettings::General(GeneralSettings {
                first_run_completed: true,
                snap_sources: false,
                ..Default::default()
            }))
            .unwrap();
        let reset = store.reset_settings(SettingsSection::General).unwrap();
        assert_eq!(
            reset,
            SectionSettings::General(GeneralSettings {
                first_run_completed: true,
                ..Default::default()
            })
        );
    }

    #[test]
    fn another_database_never_reads_or_overwrites_this_ones_stream_keys() {
        // Two data folders on one keychain (the real profile and a test one): both hand out id 1.
        let (real, test) = (store(), store());
        let input = || DestinationInput {
            id: None,
            service: StreamService::Twitch,
            server_url: String::new(),
        };
        let mine = real.save_destination(input()).unwrap();
        real.set_stream_key(mine.id, "live_real_key").unwrap();
        let other = test.save_destination(input()).unwrap();
        assert_eq!(mine.id, other.id);

        assert_ne!(
            real.stream_key_name(mine.id),
            test.stream_key_name(other.id)
        );
        assert_eq!(
            keychain::get_secret(&test.stream_key_name(other.id)).unwrap(),
            None
        );
        test.set_stream_key(other.id, "live_test_key").unwrap();
        test.remove_destination(other.id, false).unwrap();
        assert_eq!(
            keychain::get_secret(&real.stream_key_name(mine.id))
                .unwrap()
                .as_deref(),
            Some("live_real_key")
        );
    }

    fn youtube(store: &Store, server_url: &str) -> StreamDestination {
        store
            .save_destination(DestinationInput {
                id: None,
                service: StreamService::Youtube,
                server_url: server_url.into(),
            })
            .unwrap()
    }

    #[test]
    fn ingest_addresses_match_ignoring_default_port_and_trailing_slash() {
        let servers = IngestServers::youtube();
        for (url, choice) in [
            (
                "rtmps://a.rtmps.youtube.com:443/live2",
                YoutubeIngest::Primary,
            ),
            ("rtmps://a.rtmps.youtube.com/live2/", YoutubeIngest::Primary),
            (
                "rtmps://b.rtmps.youtube.com/live2?backup=1",
                YoutubeIngest::Backup,
            ),
            (
                "rtmp://a.rtmp.youtube.com:1935/live2",
                YoutubeIngest::PrimaryRtmp,
            ),
            (
                "rtmp://b.rtmp.youtube.com/live2?backup=1",
                YoutubeIngest::BackupRtmp,
            ),
        ] {
            assert_eq!(servers.find(url), Some(choice), "{url}");
        }
        // The backup without its query, another host, another scheme: not one of them.
        for url in [
            "rtmps://b.rtmps.youtube.com/live2",
            "rtmp://x.rtmp.youtube.com/live2",
            "rtmp://a.rtmps.youtube.com/live2",
            "not a url",
        ] {
            assert_eq!(servers.find(url), None, "{url}");
        }
    }

    #[test]
    fn a_stream_key_only_youtube_destination_picks_from_the_well_known_servers() {
        let store = store();
        let added = youtube(&store, "");
        assert_eq!(added.server_url, "rtmps://a.rtmps.youtube.com:443/live2");
        assert_eq!(
            added.ingest,
            Some(DestinationIngest {
                choice: Some(YoutubeIngest::Primary),
                available: YoutubeIngest::ALL.to_vec(),
            })
        );
        for (choice, url) in [
            (
                YoutubeIngest::Backup,
                "rtmps://b.rtmps.youtube.com:443/live2?backup=1",
            ),
            (
                YoutubeIngest::PrimaryRtmp,
                "rtmp://a.rtmp.youtube.com/live2",
            ),
            (
                YoutubeIngest::BackupRtmp,
                "rtmp://b.rtmp.youtube.com/live2?backup=1",
            ),
        ] {
            let chosen = store.set_destination_ingest(added.id, choice).unwrap();
            assert_eq!(chosen.server_url, url);
            assert_eq!(chosen.ingest.unwrap().choice, Some(choice));
            // What the output streams to.
            assert_eq!(store.destinations().unwrap()[0].server_url, url);
        }
        // Saving it again without a server keeps the chosen one.
        let saved = store
            .save_destination(DestinationInput {
                id: Some(added.id),
                service: StreamService::Youtube,
                server_url: String::new(),
            })
            .unwrap();
        assert_eq!(saved.server_url, "rtmp://b.rtmp.youtube.com/live2?backup=1");
    }

    #[test]
    fn a_youtube_destination_takes_no_custom_server_and_other_services_no_choice() {
        let store = store();
        assert!(
            store
                .save_destination(DestinationInput {
                    id: None,
                    service: StreamService::Youtube,
                    server_url: "rtmp://live.example/app".into(),
                })
                .is_err()
        );
        assert_eq!(
            youtube(&store, "rtmp://a.rtmp.youtube.com/live2")
                .ingest
                .unwrap()
                .choice,
            Some(YoutubeIngest::PrimaryRtmp)
        );
        let twitch = store
            .save_destination(DestinationInput {
                id: None,
                service: StreamService::Twitch,
                server_url: "rtmp://live.twitch.tv/app".into(),
            })
            .unwrap();
        assert_eq!(twitch.ingest, None);
        assert!(
            store
                .set_destination_ingest(twitch.id, YoutubeIngest::Primary)
                .is_err()
        );
    }

    #[test]
    fn a_saved_youtube_server_that_is_none_of_the_known_ones_keeps_working() {
        let store = store();
        store
            .conn()
            .unwrap()
            .execute(
                "INSERT INTO stream_destinations (id, service, server_url) VALUES (7100, 'youtube', 'rtmp://x.rtmp.youtube.com/live2')",
                [],
            )
            .unwrap();
        let saved = store.destination(7100).unwrap();
        assert_eq!(saved.server_url, "rtmp://x.rtmp.youtube.com/live2");
        assert_eq!(saved.ingest.unwrap().choice, None);
        assert_eq!(
            store
                .set_destination_ingest(7100, YoutubeIngest::Primary)
                .unwrap()
                .server_url,
            "rtmps://a.rtmps.youtube.com:443/live2"
        );
    }

    #[test]
    fn destinations_validate_the_server() {
        let store = store();
        for (service, url) in [
            (StreamService::CustomRtmp, ""),
            (StreamService::Twitch, "https://twitch.tv"),
            (StreamService::Youtube, "rtmp://a b"),
        ] {
            assert!(
                store
                    .save_destination(DestinationInput {
                        id: None,
                        service,
                        server_url: url.into(),
                    })
                    .is_err()
            );
        }
        assert!(
            store
                .save_destination(DestinationInput {
                    id: Some(99),
                    service: StreamService::Twitch,
                    server_url: String::new(),
                })
                .is_err()
        );
    }
}
