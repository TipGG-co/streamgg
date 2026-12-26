//! The app's SQLite database: settings, stream destinations and the clip/recording library.
//!
//! One connection behind a mutex. `settings` and `library` add their queries as `impl Store` blocks.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use crate::services::AppHandle;
use rusqlite::Connection;

use crate::services::error::ServiceError;

/// Schema migrations, oldest first. `PRAGMA user_version` records how many have run.
/// Never edit a shipped migration: append a new one.
const MIGRATIONS: &[&str] = &[
    // 1: settings sections (one JSON document each) and stream destinations.
    "CREATE TABLE settings (
        section TEXT PRIMARY KEY,
        value TEXT NOT NULL
    ) STRICT;
    CREATE TABLE stream_destinations (
        id INTEGER PRIMARY KEY,
        service TEXT NOT NULL,
        server_url TEXT NOT NULL,
        has_key INTEGER NOT NULL DEFAULT 0
    ) STRICT;",
    // 2: clip and recording library index. The files stay on disk.
    "CREATE TABLE media (
        id INTEGER PRIMARY KEY,
        kind TEXT NOT NULL CHECK (kind IN ('clip', 'recording')),
        path TEXT NOT NULL UNIQUE,
        name TEXT NOT NULL,
        size_bytes INTEGER NOT NULL,
        created_at INTEGER NOT NULL
    ) STRICT;
    CREATE INDEX media_by_kind_and_age ON media (kind, created_at DESC);",
    // 3: canvases and studio mode are engine state, not settings; and two settings whose old
    // defaults claimed behaviour nothing implements go back to their new, truthful defaults.
    // Unparseable documents are left alone: reading them already falls back to defaults.
    "UPDATE settings SET value = json_remove(value, '$.value.canvasSize', '$.value.verticalCanvas')
        WHERE section = 'video' AND json_valid(value);
    UPDATE settings SET value = json_remove(value, '$.value.studioMode', '$.value.keepRunningInTray')
        WHERE section = 'general' AND json_valid(value);
    UPDATE settings SET value = json_remove(value, '$.value.processPriority')
        WHERE section = 'advanced' AND json_valid(value);",
    // 4: control decks (ADR 0007): paired decks, their key profiles and what each key does.
    // `secret_hash` is the SHA-256 of a Stream Deck plugin's pairing token, never the token.
    "CREATE TABLE decks (
        id INTEGER PRIMARY KEY,
        kind TEXT NOT NULL CHECK (kind IN ('streamDeck', 'midi')),
        device TEXT NOT NULL,
        name TEXT NOT NULL,
        model TEXT NOT NULL,
        columns INTEGER NOT NULL,
        rows INTEGER NOT NULL,
        active_profile INTEGER,
        secret_hash TEXT,
        UNIQUE (kind, device)
    ) STRICT;
    CREATE TABLE deck_profiles (
        id INTEGER PRIMARY KEY,
        deck_id INTEGER NOT NULL,
        name TEXT NOT NULL
    ) STRICT;
    CREATE TABLE deck_keys (
        profile_id INTEGER NOT NULL,
        key INTEGER NOT NULL,
        action TEXT NOT NULL,
        light INTEGER NOT NULL,
        hold INTEGER NOT NULL,
        PRIMARY KEY (profile_id, key)
    ) STRICT;
    CREATE TABLE deck_options (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        enabled INTEGER NOT NULL
    ) STRICT;",
    // 5: the ingest servers YouTube offers a destination (JSON, never the key) and which one it uses.
    "ALTER TABLE stream_destinations ADD COLUMN ingest_servers TEXT;
    ALTER TABLE stream_destinations ADD COLUMN ingest_choice TEXT NOT NULL DEFAULT 'primary';",
    // 6: a YouTube destination always has a server; one left empty (stream key only) gets the primary RTMPS one.
    "UPDATE stream_destinations SET server_url = 'rtmps://a.rtmps.youtube.com:443/live2'
    WHERE service = 'youtube' AND server_url = '';",
    // 7: stream keys are named per database (`stream-key.<scope>.<id>`), so another data folder (a test profile,
    // a reinstall) whose ids restart at 1 never reads or overwrites this one's keys. `legacy` marks a database whose
    // keys are still under the old `stream-key.<id>` names until `adopt_legacy_stream_keys` moves them.
    "CREATE TABLE keychain_scope (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        scope TEXT NOT NULL,
        legacy INTEGER NOT NULL
    ) STRICT;
    INSERT INTO keychain_scope VALUES (1, lower(hex(randomblob(16))),
        EXISTS (SELECT 1 FROM stream_destinations WHERE has_key = 1));",
    // 8: two plugin settings nothing ever read are gone, and plugin folders that are still the old defaults (which had
    // a VST2 folder and not the user's own) become the new ones. The app ran no plugins before.
    r#"UPDATE settings SET value = json_remove(value, '$.value.scanPluginsOnStart', '$.value.bypassCrashedPlugins')
        WHERE section = 'audio' AND json_valid(value);
    UPDATE settings SET value = json_remove(value, '$.value.vstPluginFolders')
        WHERE section = 'audio' AND json_valid(value) AND json_extract(value, '$.value.vstPluginFolders') IN (
            '["C:\\Program Files\\Common Files\\VST3","C:\\Program Files\\VSTPlugins"]',
            '["/Library/Audio/Plug-Ins/VST3","/Library/Audio/Plug-Ins/VST"]');"#,
    // 9: a destination is on or off and takes the horizontal canvas, the vertical one or both. Those already there stay
    // as they were: on, horizontal only. `has_vertical_key` says the keychain holds a second key, never the key.
    "ALTER TABLE stream_destinations ADD COLUMN enabled INTEGER NOT NULL DEFAULT 1;
    ALTER TABLE stream_destinations ADD COLUMN horizontal INTEGER NOT NULL DEFAULT 1;
    ALTER TABLE stream_destinations ADD COLUMN vertical INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE stream_destinations ADD COLUMN has_vertical_key INTEGER NOT NULL DEFAULT 0;",
];

/// The database handle, managed on the services' [`AppHandle`].
pub struct Store {
    conn: Mutex<Connection>,
    /// This database's part of its stream keys' keychain names (migration 7).
    pub(crate) key_scope: String,
    /// Where recordings and clips go until the user picks a folder.
    pub(crate) media_dir: PathBuf,
}

/// Opens the database in the app data folder and manages it on `app`.
pub fn init(app: &AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    let data_dir = crate::platform::paths::app_data_dir().ok_or("no app data folder")?;
    std::fs::create_dir_all(&data_dir)?;
    let media_dir = crate::platform::paths::media_dir();
    app.manage(Store::open(&data_dir.join("streamgg.db"), media_dir)?);
    Ok(())
}

impl Store {
    /// Opens (creating if needed) the database at `path` and runs pending migrations.
    pub fn open(path: &Path, media_dir: PathBuf) -> Result<Self, ServiceError> {
        Self::with_connection(Connection::open(path)?, media_dir)
    }

    #[cfg(test)]
    pub fn open_in_memory(media_dir: PathBuf) -> Self {
        Self::with_connection(Connection::open_in_memory().unwrap(), media_dir).unwrap()
    }

    fn with_connection(mut conn: Connection, media_dir: PathBuf) -> Result<Self, ServiceError> {
        migrate(&mut conn, MIGRATIONS.len())?;
        let key_scope = conn.query_row("SELECT scope FROM keychain_scope", [], |row| row.get(0))?;
        let store = Self {
            conn: Mutex::new(conn),
            key_scope,
            media_dir,
        };
        // A locked keychain leaves the old names in place; the next start tries again.
        if let Err(error) = store.adopt_legacy_stream_keys() {
            log::warn!("stream keys keep their old keychain names for now: {error}");
        }
        Ok(store)
    }

    pub(crate) fn conn(&self) -> Result<MutexGuard<'_, Connection>, ServiceError> {
        self.conn
            .lock()
            .map_err(|_| ServiceError::internal("database lock poisoned".into()))
    }
}

/// Runs migrations until the schema is at `target`, each in its own transaction.
fn migrate(conn: &mut Connection, target: usize) -> Result<(), ServiceError> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let version = usize::try_from(version).unwrap_or(usize::MAX);
    if version > MIGRATIONS.len() {
        return Err(ServiceError::internal(
            "the settings database is from a newer StreamGG".into(),
        ));
    }
    for (index, sql) in MIGRATIONS.iter().enumerate().take(target).skip(version) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", index as i64 + 1)?;
        tx.commit()?;
    }
    Ok(())
}

impl From<rusqlite::Error> for ServiceError {
    fn from(error: rusqlite::Error) -> Self {
        Self::internal(format!("database: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::keychain;

    #[test]
    fn keys_saved_before_migration_7_move_to_the_databases_names_once() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, 6).unwrap();
        conn.execute_batch(
            "INSERT INTO stream_destinations (id, service, server_url, has_key) VALUES (1, 'twitch', '', 1);
            INSERT INTO stream_destinations (id, service, server_url, has_key) VALUES (2, 'kick', '', 0);",
        )
        .unwrap();
        keychain::set_secret("stream-key.1", "live_saved_key").unwrap();
        keychain::set_secret("stream-key.2", "live_not_ours").unwrap();

        let store = Store::with_connection(conn, PathBuf::new()).unwrap();
        assert_eq!(
            keychain::get_secret(&store.stream_key_name(1))
                .unwrap()
                .as_deref(),
            Some("live_saved_key")
        );
        assert_eq!(keychain::get_secret("stream-key.1").unwrap(), None);
        // Only keys the database says it has move; a destination without one leaves the name alone.
        assert_eq!(
            keychain::get_secret(&store.stream_key_name(2)).unwrap(),
            None
        );

        // Done once: a key under the old name later is another database's, not this one's.
        keychain::set_secret("stream-key.1", "live_other_profile").unwrap();
        store.adopt_legacy_stream_keys().unwrap();
        assert_eq!(
            keychain::get_secret(&store.stream_key_name(1))
                .unwrap()
                .as_deref(),
            Some("live_saved_key")
        );
    }

    #[test]
    fn a_new_database_has_its_own_key_scope_and_nothing_to_adopt() {
        let (a, b) = (
            Store::open_in_memory(PathBuf::new()),
            Store::open_in_memory(PathBuf::new()),
        );
        assert_eq!(a.key_scope.len(), 32);
        assert_ne!(a.key_scope, b.key_scope);
        let legacy: bool = a
            .conn()
            .unwrap()
            .query_row("SELECT legacy FROM keychain_scope", [], |row| row.get(0))
            .unwrap();
        assert!(!legacy);
    }

    fn tables(conn: &Connection) -> Vec<String> {
        let mut statement = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn version(conn: &Connection) -> usize {
        conn.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
            .unwrap() as usize
    }

    #[test]
    fn fresh_database_gets_every_migration() {
        let store = Store::open_in_memory(PathBuf::from("/media"));
        let conn = store.conn().unwrap();
        assert_eq!(version(&conn), MIGRATIONS.len());
        assert_eq!(
            tables(&conn),
            [
                "deck_keys",
                "deck_options",
                "deck_profiles",
                "decks",
                "keychain_scope",
                "media",
                "settings",
                "stream_destinations"
            ]
        );
    }

    #[test]
    fn upgrades_from_every_earlier_version_and_keeps_data() {
        for start in 1..MIGRATIONS.len() {
            let mut conn = Connection::open_in_memory().unwrap();
            migrate(&mut conn, start).unwrap();
            assert_eq!(version(&conn), start);
            conn.execute(
                "INSERT INTO settings (section, value) VALUES ('general', '{}')",
                [],
            )
            .unwrap();

            let store = Store::with_connection(conn, PathBuf::from("/media")).unwrap();
            let conn = store.conn().unwrap();
            assert_eq!(version(&conn), MIGRATIONS.len(), "upgrade from v{start}");
            let kept: String = conn
                .query_row(
                    "SELECT value FROM settings WHERE section = 'general'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(kept, "{}");
        }
    }

    #[test]
    fn migration_9_leaves_saved_destinations_on_and_horizontal_only() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, 8).unwrap();
        conn.execute_batch(
            "INSERT INTO stream_destinations (id, service, server_url, has_key) VALUES
                (1, 'twitch', 'rtmp://live.example.com/app', 1), (2, 'kick', '', 0);",
        )
        .unwrap();
        let store = Store::with_connection(conn, PathBuf::new()).unwrap();
        for (destination, has_key) in store.destinations().unwrap().iter().zip([true, false]) {
            assert_eq!(destination.has_key, has_key);
            assert!(destination.enabled && destination.horizontal);
            assert!(!destination.vertical && !destination.has_vertical_key);
        }
    }

    #[test]
    fn migration_6_gives_stream_key_only_youtube_destinations_the_primary_server() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, 5).unwrap();
        conn.execute_batch(
            "INSERT INTO stream_destinations (id, service, server_url) VALUES
                (1, 'youtube', ''),
                (2, 'youtube', 'rtmp://b.rtmp.youtube.com/live2?backup=1'),
                (3, 'youtube', 'rtmp://x.rtmp.youtube.com/live2'),
                (4, 'twitch', '');",
        )
        .unwrap();
        let store = Store::with_connection(conn, PathBuf::from("/media")).unwrap();
        let destinations = store.destinations().unwrap();
        let summary: Vec<_> = destinations
            .iter()
            .map(|d| {
                (
                    d.server_url.as_str(),
                    d.ingest.as_ref().and_then(|i| i.choice),
                )
            })
            .collect();
        use crate::services::settings::YoutubeIngest;
        assert_eq!(
            summary,
            [
                (
                    "rtmps://a.rtmps.youtube.com:443/live2",
                    Some(YoutubeIngest::Primary)
                ),
                // A typed address that is one of YouTube's maps to that option.
                (
                    "rtmp://b.rtmp.youtube.com/live2?backup=1",
                    Some(YoutubeIngest::BackupRtmp)
                ),
                // Any other one stays as it was.
                ("rtmp://x.rtmp.youtube.com/live2", None),
                ("", None),
            ]
        );
    }

    #[test]
    fn migration_3_drops_engine_state_from_stored_settings() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, 2).unwrap();
        conn.execute_batch(
            r#"INSERT INTO settings VALUES
                ('video', '{"section":"video","value":{"canvasSize":{"width":2560,"height":1440},"verticalCanvas":true,"fps":30}}'),
                ('general', '{"section":"general","value":{"studioMode":true,"keepRunningInTray":true,"snapSources":false}}'),
                ('advanced', 'not json');"#,
        )
        .unwrap();
        migrate(&mut conn, 3).unwrap();
        let value = |section: &str| -> String {
            conn.query_row(
                "SELECT value FROM settings WHERE section = ?1",
                [section],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(value("video"), r#"{"section":"video","value":{"fps":30}}"#);
        assert_eq!(
            value("general"),
            r#"{"section":"general","value":{"snapSources":false}}"#
        );
        assert_eq!(value("advanced"), "not json");
    }

    #[test]
    fn migration_8_gives_the_old_default_plugin_folders_the_new_defaults_and_keeps_the_users_own() {
        let old = [
            r"C:\Program Files\Common Files\VST3",
            r"C:\Program Files\VSTPlugins",
        ];
        let own = ["/Library/Audio/Plug-Ins/VST3", "/my/plugins"];
        for (stored, kept) in [
            (old, None),
            (
                [
                    "/Library/Audio/Plug-Ins/VST3",
                    "/Library/Audio/Plug-Ins/VST",
                ],
                None,
            ),
            (own, Some(serde_json::json!(own))),
        ] {
            let mut conn = Connection::open_in_memory().unwrap();
            migrate(&mut conn, 7).unwrap();
            let document = serde_json::json!({ "section": "audio", "value": {
                "hearAlerts": false, "vstPluginFolders": stored,
                "scanPluginsOnStart": true, "bypassCrashedPlugins": true,
            } });
            conn.execute(
                "INSERT INTO settings VALUES ('audio', ?1)",
                [document.to_string()],
            )
            .unwrap();
            migrate(&mut conn, 8).unwrap();
            let value: String = conn
                .query_row("SELECT value FROM settings", [], |row| row.get(0))
                .unwrap();
            let value: serde_json::Value = serde_json::from_str(&value).unwrap();
            let mut expected = serde_json::json!({ "hearAlerts": false });
            if let Some(folders) = kept {
                expected["vstPluginFolders"] = folders;
            }
            assert_eq!(value["value"], expected);
        }
    }

    #[test]
    fn refuses_a_database_from_a_newer_app() {
        let conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "user_version", MIGRATIONS.len() as i64 + 1)
            .unwrap();
        assert!(Store::with_connection(conn, PathBuf::from("/media")).is_err());
    }
}
