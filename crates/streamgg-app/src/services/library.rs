//! Clip and recording library: an SQLite index over the video files in the configured clips and
//! recordings folders. The files are the truth; `reconcile_media` brings the index back in line.

use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::services::AppHandle;
use crate::services::db::Store;
use crate::services::error::ServiceError;
pub use streamgg_engine::clip::Still;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MediaKind {
    Clip,
    Recording,
}

impl MediaKind {
    fn key(self) -> &'static str {
        match self {
            Self::Clip => "clip",
            Self::Recording => "recording",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaItem {
    pub id: u32,
    pub kind: MediaKind,
    pub path: String,
    /// Display name; renaming never touches the file.
    pub name: String,
    pub size_bytes: i64,
    /// Unix time in milliseconds.
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaPage {
    /// Newest first.
    pub items: Vec<MediaItem>,
    pub total: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReconcileReport {
    pub added: u32,
    pub removed: u32,
}

/// Emitted after the index changes; the views read the page they show again.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaLibraryChanged;

impl gpui::EventEmitter<MediaLibraryChanged> for crate::services::ServiceEvents {}

pub const MAX_PAGE: u32 = 100;
pub(crate) const VIDEO_EXTENSIONS: [&str; 3] = ["mkv", "mp4", "mov"];

fn item_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MediaItem> {
    let kind: String = row.get(1)?;
    Ok(MediaItem {
        id: row.get(0)?,
        kind: if kind == "clip" {
            MediaKind::Clip
        } else {
            MediaKind::Recording
        },
        path: row.get(2)?,
        name: row.get(3)?,
        size_bytes: row.get(4)?,
        created_at: row.get(5)?,
    })
}

const COLUMNS: &str = "id, kind, path, name, size_bytes, created_at";

/// The canonical `file` if it is a regular file strictly inside one of `folders`.
/// Canonicalising first means `..` and symlinks cannot escape a folder.
fn inside_folders(file: &Path, folders: &[PathBuf]) -> Result<PathBuf, ServiceError> {
    let outside =
        || ServiceError::invalid("the file is outside the clips and recordings folders".into());
    let file = file.canonicalize().map_err(|_| outside())?;
    let inside = folders
        .iter()
        .filter_map(|folder| folder.canonicalize().ok())
        .any(|folder| file.starts_with(&folder) && file != folder);
    if inside && file.is_file() {
        Ok(file)
    } else {
        Err(outside())
    }
}

impl Store {
    fn media_folders(&self) -> Result<[(MediaKind, PathBuf); 2], ServiceError> {
        let output = self.output_settings()?;
        Ok([
            (MediaKind::Recording, output.recording_folder.into()),
            (MediaKind::Clip, output.clips_folder.into()),
        ])
    }

    pub fn list_media(
        &self,
        kind: MediaKind,
        offset: u32,
        limit: u32,
    ) -> Result<MediaPage, ServiceError> {
        if !(1..=MAX_PAGE).contains(&limit) {
            return Err(ServiceError::invalid(format!(
                "page size must be 1 to {MAX_PAGE}"
            )));
        }
        let conn = self.conn()?;
        let total = conn.query_row(
            "SELECT count(*) FROM media WHERE kind = ?1",
            [kind.key()],
            |row| row.get(0),
        )?;
        let mut statement = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM media WHERE kind = ?1
             ORDER BY created_at DESC, id DESC LIMIT ?2 OFFSET ?3"
        ))?;
        let items = statement
            .query_map(params![kind.key(), limit, offset], item_from_row)?
            .collect::<Result<_, _>>()?;
        Ok(MediaPage { items, total })
    }

    fn media(&self, id: u32) -> Result<MediaItem, ServiceError> {
        self.conn()?
            .query_row(
                &format!("SELECT {COLUMNS} FROM media WHERE id = ?1"),
                [id],
                item_from_row,
            )
            .optional()?
            .ok_or_else(|| ServiceError::invalid(format!("no clip or recording {id}")))
    }

    pub fn rename_media(&self, id: u32, name: &str) -> Result<MediaItem, ServiceError> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 200 || name.chars().any(char::is_control) {
            return Err(ServiceError::invalid(
                "name must be 1 to 200 characters".into(),
            ));
        }
        self.media(id)?;
        self.conn()?.execute(
            "UPDATE media SET name = ?1 WHERE id = ?2",
            params![name, id],
        )?;
        self.media(id)
    }

    /// Removes an item from the index. While its file exists that needs `delete_file`, which
    /// deletes the file for good, and only inside the configured folders.
    pub fn delete_media(&self, id: u32, delete_file: bool) -> Result<(), ServiceError> {
        let item = self.media(id)?;
        let path = Path::new(&item.path);
        if path.exists() {
            if !delete_file {
                return Err(ServiceError::invalid(
                    "the file still exists; deleting it must be confirmed".into(),
                ));
            }
            let folders = self.media_folders()?.map(|(_, folder)| folder);
            let file = inside_folders(path, &folders)?;
            std::fs::remove_file(file).map_err(|error| {
                ServiceError::internal(format!("could not delete the file: {error}"))
            })?;
        }
        self.conn()?
            .execute("DELETE FROM media WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Where an export of item `id` reads and writes: its file, which must be inside the clips or
    /// recordings folder, and a new file in the clips folder named after it that does not exist
    /// yet (`<name>-clip.<ext>`, then `-clip-2` and on).
    fn export_paths(&self, id: u32) -> Result<(PathBuf, PathBuf), ServiceError> {
        let item = self.media(id)?;
        let folders = self.media_folders()?;
        let paths = folders.clone().map(|(_, folder)| folder);
        let source = inside_folders(Path::new(&item.path), &paths)?;
        let clips = &folders[1].1;
        std::fs::create_dir_all(clips).map_err(|error| {
            ServiceError::internal(format!("could not make the clips folder: {error}"))
        })?;
        let stem = source
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("clip");
        let extension = source
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("mkv");
        let target = (1..1000)
            .map(|n| match n {
                1 => clips.join(format!("{stem}-clip.{extension}")),
                n => clips.join(format!("{stem}-clip-{n}.{extension}")),
            })
            .find(|path| !path.exists())
            .ok_or_else(|| ServiceError::internal("no free name for the clip".into()))?;
        Ok((source, target))
    }

    /// Indexes new video files in the two folders (not their subfolders) and forgets entries
    /// whose file is gone.
    pub fn reconcile_media(&self) -> Result<ReconcileReport, ServiceError> {
        let folders = self.media_folders()?;
        let conn = self.conn()?;
        let mut added = 0;
        for (kind, folder) in &folders {
            // A folder that does not exist yet simply has nothing in it.
            let Ok(entries) = std::fs::read_dir(folder) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let is_video = path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| {
                        VIDEO_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
                    });
                let (Ok(metadata), Some(path_text), Some(stem)) = (
                    entry.metadata(),
                    path.to_str(),
                    path.file_stem().and_then(|stem| stem.to_str()),
                ) else {
                    continue;
                };
                // A hidden file is a recording's copy being written (`recording.rs` in the engine).
                if !is_video || !metadata.is_file() || stem.starts_with('.') {
                    continue;
                }
                let created_at = metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |age| age.as_millis() as i64);
                added += conn.execute(
                    "INSERT INTO media (kind, path, name, size_bytes, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT (path) DO NOTHING",
                    params![
                        kind.key(),
                        path_text,
                        stem,
                        metadata.len() as i64,
                        created_at
                    ],
                )? as u32;
            }
        }

        let mut statement = conn.prepare("SELECT id, path FROM media")?;
        let gone: Vec<u32> = statement
            .query_map([], |row| {
                Ok((row.get::<_, u32>(0)?, row.get::<_, String>(1)?))
            })?
            .filter_map(Result::ok)
            // Also forget files left behind in a folder that is no longer configured: the app
            // can neither show nor delete them, so listing them is a dead end.
            .filter(|(_, path)| {
                let path = Path::new(path);
                !path.exists()
                    || !folders
                        .iter()
                        .any(|(_, folder)| path.parent() == Some(folder))
            })
            .map(|(id, _)| id)
            .collect();
        for id in &gone {
            conn.execute("DELETE FROM media WHERE id = ?1", [id])?;
        }
        Ok(ReconcileReport {
            added,
            removed: gone.len() as u32,
        })
    }
}

// The steps around the store: change the index, then tell the views.

/// Changes the display name only; the file keeps its name.
pub fn rename(app: &AppHandle, id: u32, name: &str) -> Result<MediaItem, ServiceError> {
    let item = app.state::<Store>().rename_media(id, name)?;
    app.emit(MediaLibraryChanged);
    Ok(item)
}

/// Removes an item. While its file exists, `delete_file` must be true and the file is deleted for
/// good, and only if it is inside the clips or recordings folder.
pub fn delete(app: &AppHandle, id: u32, delete_file: bool) -> Result<(), ServiceError> {
    app.state::<Store>().delete_media(id, delete_file)?;
    app.emit(MediaLibraryChanged);
    Ok(())
}

/// The picture of `item`'s file at `at_nanos`, no wider than `max_width`, for the editor and the
/// library cards. It decodes the file: call it off the UI thread (`handle::spawn_blocking`).
pub fn still(item: &MediaItem, at_nanos: i64, max_width: u32) -> Result<Still, ServiceError> {
    Ok(streamgg_engine::clip::still(
        Path::new(&item.path),
        at_nanos,
        max_width,
    )?)
}

/// Copies `start_nanos..end_nanos` of item `id`'s file, without re-encoding, into a new clip in
/// the clips folder and indexes it; returns the new file. It reads and writes the file: call it
/// off the UI thread (`handle::spawn_blocking`).
pub fn export(
    app: &AppHandle,
    id: u32,
    start_nanos: i64,
    end_nanos: i64,
) -> Result<PathBuf, ServiceError> {
    let (source, target) = app.state::<Store>().export_paths(id)?;
    streamgg_engine::clip::trim(&source, &target, start_nanos, end_nanos)?;
    reconcile(app)?;
    Ok(target)
}

/// Indexes new files in the clips and recordings folders and forgets entries whose file is gone.
/// It reads the folders: call it off the UI thread (`handle::spawn_blocking`).
pub fn reconcile(app: &AppHandle) -> Result<ReconcileReport, ServiceError> {
    let report = app.state::<Store>().reconcile_media()?;
    if report.added + report.removed > 0 {
        app.emit(MediaLibraryChanged);
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;
    use crate::services::settings::SectionSettings;

    /// A fresh directory under the system temp dir, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "streamgg-library-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).unwrap();
            // Without Windows' `\\?\` prefix, which joining `..` would resolve, like settings hold.
            let dir = dir.canonicalize().unwrap();
            Self(PathBuf::from(
                dir.to_str().unwrap().trim_start_matches(r"\\?\"),
            ))
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A store whose recordings go to `<tmp>/media` and clips to `<tmp>/media/Clips`.
    fn setup() -> (TempDir, Store, PathBuf) {
        let tmp = TempDir::new();
        let media = tmp.0.join("media");
        fs::create_dir_all(media.join("Clips")).unwrap();
        let store = Store::open_in_memory(media.clone());
        (tmp, store, media)
    }

    fn insert(store: &Store, kind: MediaKind, path: &Path) -> u32 {
        let conn = store.conn().unwrap();
        conn.execute(
            "INSERT INTO media (kind, path, name, size_bytes, created_at) VALUES (?1, ?2, 'x', 1, 0)",
            params![kind.key(), path.to_str().unwrap()],
        )
        .unwrap();
        conn.last_insert_rowid() as u32
    }

    #[test]
    fn reconcile_indexes_videos_per_folder_and_forgets_missing_files() {
        let (_tmp, store, media) = setup();
        fs::write(media.join("Ranked Night #42.mkv"), b"rec").unwrap();
        fs::write(media.join("notes.txt"), b"not video").unwrap();
        fs::write(media.join("Clips").join("Savage.MP4"), b"clip").unwrap();

        assert_eq!(
            store.reconcile_media().unwrap(),
            ReconcileReport {
                added: 2,
                removed: 0
            }
        );
        let recordings = store.list_media(MediaKind::Recording, 0, 10).unwrap();
        assert_eq!(recordings.total, 1);
        assert_eq!(recordings.items[0].name, "Ranked Night #42");
        assert_eq!(recordings.items[0].size_bytes, 3);
        let clips = store.list_media(MediaKind::Clip, 0, 10).unwrap();
        assert_eq!(clips.items[0].name, "Savage");

        // Idempotent, then a file removed outside the app drops out.
        assert_eq!(
            store.reconcile_media().unwrap(),
            ReconcileReport {
                added: 0,
                removed: 0
            }
        );
        fs::remove_file(media.join("Ranked Night #42.mkv")).unwrap();
        assert_eq!(
            store.reconcile_media().unwrap(),
            ReconcileReport {
                added: 0,
                removed: 1
            }
        );
    }

    #[test]
    fn reconcile_forgets_files_outside_the_configured_folders() {
        let (tmp, store, _media) = setup();
        let old = tmp.0.join("old-folder").join("stream.mkv");
        fs::create_dir_all(old.parent().unwrap()).unwrap();
        fs::write(&old, b"rec").unwrap();
        insert(&store, MediaKind::Recording, &old);

        assert_eq!(store.reconcile_media().unwrap().removed, 1);
        assert!(old.exists(), "the file itself is left alone");
    }

    #[test]
    fn lists_in_pages_newest_first() {
        let (_tmp, store, media) = setup();
        for (i, name) in ["a", "b", "c"].iter().enumerate() {
            let id = insert(&store, MediaKind::Clip, &media.join(format!("{name}.mp4")));
            store
                .conn()
                .unwrap()
                .execute(
                    "UPDATE media SET created_at = ?1 WHERE id = ?2",
                    params![i as i64, id],
                )
                .unwrap();
        }
        let page = store.list_media(MediaKind::Clip, 1, 1).unwrap();
        assert_eq!(page.total, 3);
        assert!(page.items[0].path.ends_with("b.mp4"));
        assert!(store.list_media(MediaKind::Clip, 0, 0).is_err());
        assert!(store.list_media(MediaKind::Clip, 0, MAX_PAGE + 1).is_err());
    }

    #[test]
    fn rename_changes_only_the_display_name() {
        let (_tmp, store, media) = setup();
        let file = media.join("clip.mp4");
        fs::write(&file, b"x").unwrap();
        let id = insert(&store, MediaKind::Clip, &file);

        assert_eq!(
            store.rename_media(id, "  Comeback  ").unwrap().name,
            "Comeback"
        );
        assert!(file.exists());
        assert!(store.rename_media(id, "   ").is_err());
        assert!(store.rename_media(id, &"x".repeat(201)).is_err());
    }

    #[test]
    fn delete_needs_the_flag_while_the_file_exists() {
        let (_tmp, store, media) = setup();
        let file = media.join("Clips").join("clip.mp4");
        fs::write(&file, b"x").unwrap();
        let id = insert(&store, MediaKind::Clip, &file);

        assert!(store.delete_media(id, false).is_err());
        assert!(file.exists());
        store.delete_media(id, true).unwrap();
        assert!(!file.exists());
        assert!(store.media(id).is_err());

        // A file that is already gone only leaves the index.
        let missing = insert(&store, MediaKind::Clip, &media.join("gone.mp4"));
        store.delete_media(missing, false).unwrap();
    }

    #[test]
    fn an_export_goes_to_a_free_name_in_the_clips_folder_and_reads_only_inside_the_folders() {
        let (tmp, store, media) = setup();
        let recording = media.join("Ranked.mkv");
        fs::write(&recording, b"rec").unwrap();
        let id = insert(&store, MediaKind::Recording, &recording);
        // As the settings give it: `canonicalize` adds `\\?\` on Windows.
        let clips = store.media_folders().unwrap()[1].1.clone();

        let (source, target) = store.export_paths(id).unwrap();
        assert_eq!(source, recording.canonicalize().unwrap());
        assert_eq!(target, clips.join("Ranked-clip.mkv"));
        fs::write(&target, b"taken").unwrap();
        let (_, next) = store.export_paths(id).unwrap();
        assert_eq!(next, clips.join("Ranked-clip-2.mkv"));

        let outside = tmp.0.join("outside.mkv");
        fs::write(&outside, b"x").unwrap();
        let outside = insert(&store, MediaKind::Recording, &outside);
        assert!(matches!(
            store.export_paths(outside),
            Err(ServiceError::Invalid { .. })
        ));
    }

    #[test]
    fn never_deletes_outside_the_configured_folders() {
        let (tmp, store, media) = setup();
        let outside = tmp.0.join("outside.mkv");
        fs::write(&outside, b"keep me").unwrap();

        let direct = insert(&store, MediaKind::Recording, &outside);
        let dotdot = insert(
            &store,
            MediaKind::Recording,
            &media.join("..").join("outside.mkv"),
        );
        for id in [direct, dotdot] {
            assert!(matches!(
                store.delete_media(id, true),
                Err(ServiceError::Invalid { .. })
            ));
        }
        #[cfg(unix)]
        {
            let link = media.join("link.mkv");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            let linked = insert(&store, MediaKind::Recording, &link);
            assert!(store.delete_media(linked, true).is_err());
        }
        assert!(outside.exists());

        // Moving the recording folder elsewhere stops old files from being deletable.
        let inside = media.join("old.mkv");
        fs::write(&inside, b"x").unwrap();
        let id = insert(&store, MediaKind::Recording, &inside);
        let mut output = store.output_settings().unwrap();
        output.recording_folder = tmp.0.join("elsewhere").to_string_lossy().into();
        output.clips_folder = tmp.0.join("elsewhere-clips").to_string_lossy().into();
        store
            .update_settings(SectionSettings::Output(output))
            .unwrap();
        assert!(store.delete_media(id, true).is_err());
        assert!(inside.exists());
    }
}
