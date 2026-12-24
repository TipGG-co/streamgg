//! Control deck queries: paired decks, their profiles and keys, and the master switch.

use rusqlite::{OptionalExtension, params};

use super::{DeckKey, DeckKind, DeckProfile, FoundDeck};
use crate::services::db::Store;
use crate::services::error::ServiceError;
use crate::services::hotkeys::HotkeyAction;

/// A paired deck as stored, without its runtime state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredDeck {
    pub id: u32,
    pub kind: DeckKind,
    pub device: String,
    pub name: String,
    pub model: String,
    pub columns: u8,
    pub rows: u8,
    pub active_profile: u32,
    pub profiles: Vec<DeckProfile>,
}

fn not_found(what: &str) -> ServiceError {
    ServiceError::invalid(format!("no such {what}"))
}

impl Store {
    /// Whether paired decks may run actions. On unless the user turned it off.
    pub fn decks_enabled(&self) -> Result<bool, ServiceError> {
        let conn = self.conn()?;
        let enabled = conn
            .query_row("SELECT enabled FROM deck_options WHERE id = 1", [], |row| {
                row.get::<_, bool>(0)
            })
            .optional()?;
        Ok(enabled.unwrap_or(true))
    }

    pub fn set_decks_enabled(&self, enabled: bool) -> Result<(), ServiceError> {
        self.conn()?.execute(
            "INSERT INTO deck_options (id, enabled) VALUES (1, ?1)
             ON CONFLICT (id) DO UPDATE SET enabled = excluded.enabled",
            [enabled],
        )?;
        Ok(())
    }

    /// Every paired deck with its profiles and keys, in the order they were added.
    pub fn decks(&self) -> Result<Vec<StoredDeck>, ServiceError> {
        let conn = self.conn()?;
        let mut decks = conn
            .prepare(
                "SELECT id, kind, device, name, model, columns, rows, active_profile
                 FROM decks ORDER BY id",
            )?
            .query_map([], |row| {
                let kind: String = row.get(1)?;
                Ok(StoredDeck {
                    id: row.get(0)?,
                    // The CHECK constraint keeps other values out.
                    kind: DeckKind::parse(&kind).unwrap_or(DeckKind::Midi),
                    device: row.get(2)?,
                    name: row.get(3)?,
                    model: row.get(4)?,
                    columns: row.get(5)?,
                    rows: row.get(6)?,
                    active_profile: row.get::<_, Option<u32>>(7)?.unwrap_or_default(),
                    profiles: Vec::new(),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        let mut profiles =
            conn.prepare("SELECT id, name FROM deck_profiles WHERE deck_id = ?1 ORDER BY id")?;
        let mut keys = conn.prepare(
            "SELECT key, action, light, hold FROM deck_keys WHERE profile_id = ?1 ORDER BY key",
        )?;
        for deck in &mut decks {
            let found = profiles
                .query_map([deck.id], |row| {
                    Ok((row.get::<_, u32>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            for (id, name) in found {
                let rows = keys
                    .query_map([id], |row| {
                        Ok((
                            row.get::<_, u16>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, bool>(2)?,
                            row.get::<_, bool>(3)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                // A key whose action an older or newer build wrote differently is skipped, not fatal.
                let keys = rows
                    .into_iter()
                    .filter_map(|(key, action, light, hold)| {
                        let action = serde_json::from_str::<HotkeyAction>(&action).ok()?;
                        Some(DeckKey {
                            key,
                            action,
                            light,
                            hold,
                        })
                    })
                    .collect();
                deck.profiles.push(DeckProfile { id, name, keys });
            }
        }
        Ok(decks)
    }

    /// Pairs a found deck with one empty profile. `secret_hash` is set for Stream Deck plugins.
    pub fn add_deck(
        &self,
        found: &FoundDeck,
        profile: &str,
        secret_hash: Option<&str>,
    ) -> Result<u32, ServiceError> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO decks (kind, device, name, model, columns, rows, secret_hash)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                found.kind.as_str(),
                found.device,
                found.name,
                found.model,
                found.columns,
                found.rows,
                secret_hash
            ],
        )?;
        let deck = u32::try_from(tx.last_insert_rowid())
            .map_err(|_| ServiceError::internal("deck id".into()))?;
        tx.execute(
            "INSERT INTO deck_profiles (deck_id, name) VALUES (?1, ?2)",
            params![deck, profile],
        )?;
        let profile = tx.last_insert_rowid();
        tx.execute(
            "UPDATE decks SET active_profile = ?1 WHERE id = ?2",
            params![profile, deck],
        )?;
        tx.commit()?;
        Ok(deck)
    }

    /// Forgets a deck, its profiles and keys. Returns what it was, for telling its transport.
    pub fn remove_deck(&self, deck: u32) -> Result<(DeckKind, String), ServiceError> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        let (kind, device): (String, String) = tx
            .query_row(
                "SELECT kind, device FROM decks WHERE id = ?1",
                [deck],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .ok_or_else(|| not_found("deck"))?;
        tx.execute(
            "DELETE FROM deck_keys WHERE profile_id IN (SELECT id FROM deck_profiles WHERE deck_id = ?1)",
            [deck],
        )?;
        tx.execute("DELETE FROM deck_profiles WHERE deck_id = ?1", [deck])?;
        tx.execute("DELETE FROM decks WHERE id = ?1", [deck])?;
        tx.commit()?;
        Ok((DeckKind::parse(&kind).unwrap_or(DeckKind::Midi), device))
    }

    /// The paired deck behind a transport's device id.
    pub fn deck_for(&self, kind: DeckKind, device: &str) -> Result<Option<u32>, ServiceError> {
        Ok(self
            .conn()?
            .query_row(
                "SELECT id FROM decks WHERE kind = ?1 AND device = ?2",
                params![kind.as_str(), device],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// The stored pairing-token hash of a deck, if it has one.
    pub fn deck_secret_hash(
        &self,
        kind: DeckKind,
        device: &str,
    ) -> Result<Option<String>, ServiceError> {
        Ok(self
            .conn()?
            .query_row(
                "SELECT secret_hash FROM decks WHERE kind = ?1 AND device = ?2",
                params![kind.as_str(), device],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    pub fn add_deck_profile(&self, deck: u32, name: &str) -> Result<u32, ServiceError> {
        let conn = self.conn()?;
        let exists: Option<u32> = conn
            .query_row("SELECT id FROM decks WHERE id = ?1", [deck], |row| {
                row.get(0)
            })
            .optional()?;
        exists.ok_or_else(|| not_found("deck"))?;
        conn.execute(
            "INSERT INTO deck_profiles (deck_id, name) VALUES (?1, ?2)",
            params![deck, name],
        )?;
        u32::try_from(conn.last_insert_rowid())
            .map_err(|_| ServiceError::internal("profile id".into()))
    }

    pub fn set_active_deck_profile(&self, deck: u32, profile: u32) -> Result<(), ServiceError> {
        let changed = self.conn()?.execute(
            "UPDATE decks SET active_profile = ?1
             WHERE id = ?2 AND EXISTS (SELECT 1 FROM deck_profiles WHERE id = ?1 AND deck_id = ?2)",
            params![profile, deck],
        )?;
        if changed == 0 {
            return Err(not_found("profile on that deck"));
        }
        Ok(())
    }

    /// The deck a profile belongs to, with its key count, for validating a key index.
    pub fn deck_profile_size(&self, profile: u32) -> Result<u16, ServiceError> {
        self.conn()?
            .query_row(
                "SELECT decks.columns * decks.rows FROM deck_profiles
                 JOIN decks ON decks.id = deck_profiles.deck_id WHERE deck_profiles.id = ?1",
                [profile],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| not_found("profile"))
    }

    pub fn set_deck_key(&self, profile: u32, key: &DeckKey) -> Result<(), ServiceError> {
        let action = serde_json::to_string(&key.action)
            .map_err(|error| ServiceError::internal(error.to_string()))?;
        self.conn()?.execute(
            "INSERT INTO deck_keys (profile_id, key, action, light, hold) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (profile_id, key) DO UPDATE
             SET action = excluded.action, light = excluded.light, hold = excluded.hold",
            params![profile, key.key, action, key.light, key.hold],
        )?;
        Ok(())
    }

    pub fn clear_deck_key(&self, profile: u32, key: u16) -> Result<(), ServiceError> {
        self.conn()?.execute(
            "DELETE FROM deck_keys WHERE profile_id = ?1 AND key = ?2",
            params![profile, key],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn found() -> FoundDeck {
        FoundDeck {
            kind: DeckKind::StreamDeck,
            device: "SD-1".into(),
            name: "Stream Deck".into(),
            model: "15 keys".into(),
            columns: 5,
            rows: 3,
            session: 1,
        }
    }

    #[test]
    fn pairs_edits_and_forgets_a_deck() {
        let store = Store::open_in_memory(PathBuf::from("/media"));
        assert!(store.decks_enabled().unwrap());
        store.set_decks_enabled(false).unwrap();
        assert!(!store.decks_enabled().unwrap());

        let deck = store.add_deck(&found(), "Gameplay", Some("hash")).unwrap();
        assert_eq!(
            store.deck_for(DeckKind::StreamDeck, "SD-1").unwrap(),
            Some(deck)
        );
        assert_eq!(
            store
                .deck_secret_hash(DeckKind::StreamDeck, "SD-1")
                .unwrap()
                .as_deref(),
            Some("hash")
        );
        // The same device cannot be paired twice.
        assert!(store.add_deck(&found(), "Again", None).is_err());

        let first = store.decks().unwrap()[0].active_profile;
        let second = store.add_deck_profile(deck, "Just Chatting").unwrap();
        store.set_active_deck_profile(deck, second).unwrap();
        assert!(store.set_active_deck_profile(deck, 999).is_err());
        assert_eq!(store.deck_profile_size(first).unwrap(), 15);

        let key = DeckKey {
            key: 4,
            action: HotkeyAction::ToggleStream,
            light: true,
            hold: true,
        };
        store.set_deck_key(first, &key).unwrap();
        store
            .set_deck_key(
                first,
                &DeckKey {
                    hold: false,
                    ..key.clone()
                },
            )
            .unwrap();
        let decks = store.decks().unwrap();
        assert_eq!(decks[0].active_profile, second);
        assert_eq!(decks[0].profiles.len(), 2);
        assert_eq!(decks[0].profiles[0].keys, [DeckKey { hold: false, ..key }]);

        store.clear_deck_key(first, 4).unwrap();
        assert!(store.decks().unwrap()[0].profiles[0].keys.is_empty());

        assert_eq!(
            store.remove_deck(deck).unwrap(),
            (DeckKind::StreamDeck, "SD-1".to_string())
        );
        assert!(store.decks().unwrap().is_empty());
        assert!(store.deck_profile_size(first).is_err());
    }
}
