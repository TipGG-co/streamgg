//! What a file source plays, and the files the engine can open.

use std::path::Path;

use streamgg_engine::{Settings, SourceKind};

/// What a file source starts from: a picture, a video or audio file, or audio only (Music: a
/// media source limited to audio files, looping by default).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Image,
    Media,
    Music,
    /// The text a text source shows: any file, whatever its extension.
    Text,
}

// What the engine decodes: ImageIO / WIC for pictures, and the demuxers of the pinned FFmpeg build
// (`scripts/fetch-ffmpeg.sh`: mov, matroska, mp3, wav, flac, ogg) for media. No raw ADTS `.aac`.
const AUDIO: &[&str] = &["mp3", "m4a", "wav", "flac", "ogg", "opus"];
const IMAGE: &[&str] = &["png", "jpg", "jpeg", "gif", "bmp", "webp"];
const VIDEO: &[&str] = &["mp4", "m4v", "mov", "mkv", "webm"];

/// The kinds that play sound only: they draw nothing on a canvas.
pub const AUDIO_ONLY: [SourceKind; 3] = [
    SourceKind::AudioInput,
    SourceKind::AudioOutput,
    SourceKind::AppAudio,
];

fn extension(path: &str) -> String {
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

impl FileKind {
    /// Whether the engine opens `path` for this kind, by its extension.
    pub fn accepts(self, path: &str) -> bool {
        let extension = extension(path);
        let ok = |list: &[&str]| list.contains(&extension.as_str());
        match self {
            Self::Image => ok(IMAGE),
            Self::Media => ok(VIDEO) || ok(AUDIO),
            Self::Music => ok(AUDIO),
            Self::Text => true,
        }
    }
}

/// Draws nothing on a canvas: an audio kind, or a media source playing an audio file (Music).
pub fn draws_nothing(kind: SourceKind, settings: &Settings) -> bool {
    AUDIO_ONLY.contains(&kind)
        || (kind == SourceKind::Media
            && settings
                .get("local_file")
                .and_then(|file| file.as_str())
                .is_some_and(|file| AUDIO.contains(&extension(file).as_str())))
}

/// The engine's settings key for the file: `file` of an image source, `local_file` of a media one.
pub fn file_key(kind: SourceKind) -> &'static str {
    if kind == SourceKind::Image {
        "file"
    } else {
        "local_file"
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use streamgg_engine::{Settings, SourceKind};

    use super::{FileKind, draws_nothing};

    fn settings(value: serde_json::Value) -> Settings {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn audio_kinds_and_music_draw_nothing() {
        assert!(draws_nothing(SourceKind::AudioInput, &Settings::new()));
        assert!(draws_nothing(
            SourceKind::Media,
            &settings(json!({ "local_file": "/Music/Lofi.MP3" }))
        ));
        assert!(!draws_nothing(
            SourceKind::Media,
            &settings(json!({ "local_file": "/clip.mp4" }))
        ));
        assert!(!draws_nothing(SourceKind::Media, &Settings::new()));
        assert!(!draws_nothing(
            SourceKind::Image,
            &settings(json!({ "file": "/a.mp3" }))
        ));
    }

    #[test]
    fn accepts_the_files_the_engine_opens() {
        assert!(FileKind::Image.accepts("/a/B.PNG"));
        assert!(!FileKind::Image.accepts("/a/b.mp4"));
        assert!(FileKind::Media.accepts("/a/b.mkv") && FileKind::Media.accepts("/a/b.mp3"));
        assert!(!FileKind::Music.accepts("/a/b.mp4") && !FileKind::Media.accepts("/a/b.aac"));
    }
}
