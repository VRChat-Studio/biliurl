use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use tracing::{error, info, warn};

use crate::auth::now_unix_secs;

pub const DEFAULT_LYRICS_TTL: u64 = 7 * 24 * 60 * 60; // 7 days
pub const DEFAULT_SONG_INFO_TTL: u64 = 24 * 60 * 60; // 24 hours

pub struct DatabaseManager {
    db_file: PathBuf,
    conn: Mutex<Connection>,
}

impl DatabaseManager {
    pub fn new(db_file: PathBuf) -> Result<Self, rusqlite::Error> {
        if let Some(parent) = db_file.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let conn = Connection::open(&db_file)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA busy_timeout=5000;
             CREATE TABLE IF NOT EXISTS lyrics_cache (
                 song_id INTEGER PRIMARY KEY,
                 data TEXT,
                 updated_at REAL
             );
             CREATE TABLE IF NOT EXISTS song_info_cache (
                 song_id INTEGER PRIMARY KEY,
                 data TEXT,
                 updated_at REAL
             );",
        )?;
        Ok(Self {
            db_file,
            conn: Mutex::new(conn),
        })
    }

    pub fn db_file(&self) -> &PathBuf {
        &self.db_file
    }

    /// Guard against permanently caching empty lyrics payloads.
    pub fn has_non_empty_lyrics(data: &Value) -> bool {
        if data.get("code").and_then(Value::as_i64) != Some(200) {
            return false;
        }
        let Some(lyrics_obj) = data
            .get("data")
            .and_then(|d| d.get("lyrics"))
            .and_then(Value::as_object)
        else {
            return false;
        };

        let lrc_non_empty = lyrics_obj
            .get("lrc")
            .and_then(|o| o.get("lyric"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        let yrc_non_empty = lyrics_obj
            .get("yrc")
            .and_then(|o| o.get("lyric"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());

        lrc_non_empty || yrc_non_empty
    }

    pub fn get_lyrics(&self, song_id: i64, ttl: u64) -> Option<Value> {
        let row: Option<(String, Option<f64>)> = {
            let conn = self.conn.lock().expect("db lock poisoned");
            match conn
                .query_row(
                    "SELECT data, updated_at FROM lyrics_cache WHERE song_id = ?1",
                    params![song_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
            {
                Ok(v) => v,
                Err(e) => {
                    warn!("Failed to read lyrics cache for ID {song_id}: {e}");
                    return None;
                }
            }
        };

        let (raw_data, updated_at) = row?;
        if ttl > 0 {
            if let Some(ts) = updated_at {
                if (now_unix_secs() - ts) > ttl as f64 {
                    return None;
                }
            }
        }

        let parsed: Value = serde_json::from_str(&raw_data).ok()?;
        if !Self::has_non_empty_lyrics(&parsed) {
            return None;
        }
        Some(parsed)
    }

    pub fn save_lyrics(&self, song_id: i64, data: &Value) -> bool {
        if !Self::has_non_empty_lyrics(data) {
            return false;
        }
        let Ok(json_str) = serde_json::to_string(data) else {
            return false;
        };
        let now = now_unix_secs();
        let conn = self.conn.lock().expect("db lock poisoned");
        match conn.execute(
            "INSERT OR REPLACE INTO lyrics_cache (song_id, data, updated_at) VALUES (?1, ?2, ?3)",
            params![song_id, json_str, now],
        ) {
            Ok(_) => {
                info!("Cached lyrics for ID: {song_id}");
                true
            }
            Err(e) => {
                error!("Failed to save lyrics cache for ID {song_id}: {e}");
                false
            }
        }
    }

    pub fn get_song_info(&self, song_id: i64, ttl: u64) -> Option<Value> {
        let row: Option<(String, Option<f64>)> = {
            let conn = self.conn.lock().expect("db lock poisoned");
            match conn
                .query_row(
                    "SELECT data, updated_at FROM song_info_cache WHERE song_id = ?1",
                    params![song_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
            {
                Ok(v) => v,
                Err(e) => {
                    warn!("Failed to read song_info_cache for ID {song_id}: {e}");
                    return None;
                }
            }
        };

        let (raw_data, updated_at) = row?;
        if ttl > 0 {
            if let Some(ts) = updated_at {
                if (now_unix_secs() - ts) > ttl as f64 {
                    return None;
                }
            }
        }

        let parsed: Value = serde_json::from_str(&raw_data).ok()?;
        if parsed
            .get("songs")
            .and_then(Value::as_array)
            .is_some_and(|arr| !arr.is_empty())
        {
            Some(parsed)
        } else {
            None
        }
    }

    pub fn save_song_info(&self, song_id: i64, data: &Value) -> bool {
        let valid = data.get("code").and_then(Value::as_i64) == Some(200)
            && data
                .get("songs")
                .and_then(Value::as_array)
                .is_some_and(|arr| !arr.is_empty());
        if !valid {
            return false;
        }
        let Ok(json_str) = serde_json::to_string(data) else {
            return false;
        };
        let now = now_unix_secs();
        let conn = self.conn.lock().expect("db lock poisoned");
        match conn.execute(
            "INSERT OR REPLACE INTO song_info_cache (song_id, data, updated_at) VALUES (?1, ?2, ?3)",
            params![song_id, json_str, now],
        ) {
            Ok(_) => true,
            Err(e) => {
                error!("Failed to save song_info_cache for ID {song_id}: {e}");
                false
            }
        }
    }
}
