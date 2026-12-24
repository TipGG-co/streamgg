//! What the clips tests share: library folders inside a temporary directory, and entries whose
//! files exist there (reconcile forgets any entry whose file is gone or outside the folders).

use gpui::TestAppContext;

use crate::services::db::Store;
use crate::services::handle::AppHandle;

/// Points the library folders into `dir`, so nothing outside it is read or deleted.
pub fn folders(cx: &mut TestAppContext, dir: &std::path::Path) {
    std::fs::create_dir_all(dir.join("recordings")).unwrap();
    std::fs::create_dir_all(dir.join("clips")).unwrap();
    cx.update(|cx| {
        let store = AppHandle::global(cx).state::<Store>();
        let mut output = store.settings().unwrap().output;
        output.recording_folder = dir.join("recordings").to_string_lossy().into();
        output.clips_folder = dir.join("clips").to_string_lossy().into();
        store
            .update_settings(crate::services::settings::SectionSettings::Output(output))
            .unwrap();
    });
}

/// Puts files in the library folders and their entries in the index, as `reconcile_media`
/// does: it forgets an entry whose file is gone.
pub fn index(cx: &mut TestAppContext, dir: &std::path::Path, kind: &str, count: u32) {
    folders(cx, dir);
    let folder = dir.join(if kind == "clip" {
        "clips"
    } else {
        "recordings"
    });
    cx.update(|cx| {
        let store = AppHandle::global(cx).state::<Store>();
        let conn = store.conn().unwrap();
        for n in 1..=count {
            let path = folder.join(format!("{kind}-{n}.mkv"));
            std::fs::write(&path, b"video").unwrap();
            conn.execute(
                "INSERT INTO media (kind, path, name, size_bytes, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![kind, path.to_string_lossy(), format!("{kind} {n}"), 5, 1_700_000_000_000 + i64::from(n) * 1000],
            )
            .unwrap();
        }
    });
}
