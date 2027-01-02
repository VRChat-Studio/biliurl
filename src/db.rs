use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{error, info, warn};

use crate::auth::now_unix_secs;

pub const DEFAULT_LYRICS_TTL: u64 = 7 * 24 * 60 * 60; // 7 days
pub const DEFAULT_SONG_INFO_TTL: u64 = 24 * 60 * 60; // 24 hours

fn default_source_ncm() -> String {
    "ncm".to_string()
}

fn default_bili_page() -> i32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedQueueItem {
    #[serde(default = "default_source_ncm")]
    pub source: String,
    pub song_id: i64,
    #[serde(default)]
    pub mv_id: i64,
    #[serde(default)]
    pub bvid: String,
    #[serde(default)]
    pub bili_cid: i64,
    #[serde(default = "default_bili_page")]
    pub bili_page: i32,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: i64,
    pub pic_url: String,
    pub added_by: String,
    pub added_at: f64,
}

#[derive(Debug, Clone)]
pub struct PersistedUserQueue {
    pub username: String,
    pub pin_hash: Option<String>,
    pub play_mode: u8,
    pub current_index: i32,
    pub rev: u64,
    pub updated_at: f64,
    pub items: Vec<PersistedQueueItem>,
}

#[derive(Debug, Clone)]
pub struct PersistedVrcRoom {
    pub room_id: u16,
    pub comm_slot: Option<u8>,
    pub session_id: String,
    pub username: Option<String>,
    pub audio_level: String,
    pub claimed: bool,
    pub claim_open_until: f64,
    pub play_mode: u8,
    pub current_index: i32,
    pub is_paused: bool,
    pub rev: u64,
    pub created_at: f64,
    pub last_heartbeat: f64,
    pub released_at: Option<f64>,
    pub items: Vec<PersistedQueueItem>,
}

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
             );
             CREATE TABLE IF NOT EXISTS user_queues (
                 username TEXT PRIMARY KEY,
                 pin_hash TEXT,
                 play_mode INTEGER NOT NULL DEFAULT 1,
                 current_index INTEGER NOT NULL DEFAULT -1,
                 rev INTEGER NOT NULL DEFAULT 1,
                 updated_at REAL NOT NULL
             );
             CREATE TABLE IF NOT EXISTS user_queue_items (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 username TEXT NOT NULL,
                 position INTEGER NOT NULL,
                 song_id INTEGER NOT NULL,
                 mv_id INTEGER NOT NULL DEFAULT 0,
                 source TEXT NOT NULL DEFAULT 'ncm',
                 bvid TEXT NOT NULL DEFAULT '',
                 bili_cid INTEGER NOT NULL DEFAULT 0,
                 bili_page INTEGER NOT NULL DEFAULT 1,
                 title TEXT NOT NULL,
                 artist TEXT NOT NULL,
                 album TEXT NOT NULL DEFAULT '',
                 duration_ms INTEGER NOT NULL DEFAULT 0,
                 pic_url TEXT NOT NULL DEFAULT '',
                 added_by TEXT NOT NULL DEFAULT '',
                 added_at REAL NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_uqi_user_pos ON user_queue_items(username, position);
             CREATE TABLE IF NOT EXISTS vrc_rooms (
                 room_id INTEGER PRIMARY KEY,
                 comm_slot INTEGER,
                 session_id TEXT NOT NULL,
                 username TEXT,
                 audio_level TEXT NOT NULL DEFAULT 'standard',
                 claimed INTEGER NOT NULL DEFAULT 0,
                 claim_open_until REAL NOT NULL,
                 play_mode INTEGER NOT NULL DEFAULT 1,
                 current_index INTEGER NOT NULL DEFAULT -1,
                 is_paused INTEGER NOT NULL DEFAULT 0,
                 rev INTEGER NOT NULL DEFAULT 1,
                 created_at REAL NOT NULL,
                 last_heartbeat REAL NOT NULL,
                 released_at REAL
             );
             CREATE TABLE IF NOT EXISTS vrc_room_queue_items (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 room_id INTEGER NOT NULL,
                 position INTEGER NOT NULL,
                 song_id INTEGER NOT NULL,
                 mv_id INTEGER NOT NULL DEFAULT 0,
                 source TEXT NOT NULL DEFAULT 'ncm',
                 bvid TEXT NOT NULL DEFAULT '',
                 bili_cid INTEGER NOT NULL DEFAULT 0,
                 bili_page INTEGER NOT NULL DEFAULT 1,
                 title TEXT NOT NULL,
                 artist TEXT NOT NULL,
                 album TEXT NOT NULL DEFAULT '',
                 duration_ms INTEGER NOT NULL DEFAULT 0,
                 pic_url TEXT NOT NULL DEFAULT '',
                 added_by TEXT NOT NULL DEFAULT '',
                 added_at REAL NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_rqi_room_pos ON vrc_room_queue_items(room_id, position);",
        )?;

        // Safe additive migrations for existing cache.db instances (ignore "duplicate column name")
        let migrations = [
            "ALTER TABLE vrc_rooms ADD COLUMN is_paused INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE user_queue_items ADD COLUMN source TEXT NOT NULL DEFAULT 'ncm'",
            "ALTER TABLE user_queue_items ADD COLUMN mv_id INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE user_queue_items ADD COLUMN bvid TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE user_queue_items ADD COLUMN bili_cid INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE user_queue_items ADD COLUMN bili_page INTEGER NOT NULL DEFAULT 1",
            "ALTER TABLE vrc_room_queue_items ADD COLUMN source TEXT NOT NULL DEFAULT 'ncm'",
            "ALTER TABLE vrc_room_queue_items ADD COLUMN mv_id INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE vrc_room_queue_items ADD COLUMN bvid TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE vrc_room_queue_items ADD COLUMN bili_cid INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE vrc_room_queue_items ADD COLUMN bili_page INTEGER NOT NULL DEFAULT 1",
        ];
        for sql in migrations {
            if let Err(e) = conn.execute(sql, []) {
                let msg = e.to_string().to_lowercase();
                if !msg.contains("duplicate column name") {
                    return Err(e);
                }
            }
        }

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

    // ==================== Persistent User Queues ====================

    pub fn load_user_queue(&self, username: &str) -> Option<PersistedUserQueue> {
        let conn = self.conn.lock().expect("db lock poisoned");
        let meta = conn
            .query_row(
                "SELECT username, pin_hash, play_mode, current_index, rev, updated_at
                 FROM user_queues WHERE username = ?1",
                params![username],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, f64>(5)?,
                    ))
                },
            )
            .optional()
            .ok()??;

        let mut items = Vec::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT source, song_id, mv_id, bvid, bili_cid, bili_page, title, artist, album, duration_ms, pic_url, added_by, added_at
             FROM user_queue_items WHERE username = ?1 ORDER BY position ASC, id ASC",
        ) {
            if let Ok(rows) = stmt.query_map(params![username], |r| {
                Ok(PersistedQueueItem {
                    source: r.get(0)?,
                    song_id: r.get(1)?,
                    mv_id: r.get(2)?,
                    bvid: r.get(3)?,
                    bili_cid: r.get(4)?,
                    bili_page: r.get::<_, i64>(5)?.max(1) as i32,
                    title: r.get(6)?,
                    artist: r.get(7)?,
                    album: r.get(8)?,
                    duration_ms: r.get(9)?,
                    pic_url: r.get(10)?,
                    added_by: r.get(11)?,
                    added_at: r.get(12)?,
                })
            }) {
                for item in rows.flatten() {
                    items.push(item);
                }
            }
        }

        Some(PersistedUserQueue {
            username: meta.0,
            pin_hash: meta.1,
            play_mode: (meta.2.clamp(0, 3)) as u8,
            current_index: meta.3 as i32,
            rev: meta.4.max(1) as u64,
            updated_at: meta.5,
            items,
        })
    }

    pub fn save_user_queue(&self, queue: &PersistedUserQueue) -> bool {
        let conn = self.conn.lock().expect("db lock poisoned");
        let Ok(tx) = conn.unchecked_transaction() else {
            return false;
        };
        let res = (|| -> rusqlite::Result<()> {
            tx.execute(
                "INSERT OR REPLACE INTO user_queues
                 (username, pin_hash, play_mode, current_index, rev, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    queue.username,
                    queue.pin_hash,
                    queue.play_mode as i64,
                    queue.current_index as i64,
                    queue.rev as i64,
                    queue.updated_at,
                ],
            )?;
            tx.execute(
                "DELETE FROM user_queue_items WHERE username = ?1",
                params![queue.username],
            )?;
            let mut stmt = tx.prepare(
                "INSERT INTO user_queue_items
                 (username, position, source, song_id, mv_id, bvid, bili_cid, bili_page, title, artist, album, duration_ms, pic_url, added_by, added_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            )?;
            for (pos, item) in queue.items.iter().enumerate() {
                stmt.execute(params![
                    queue.username,
                    pos as i64,
                    item.source,
                    item.song_id,
                    item.mv_id,
                    item.bvid,
                    item.bili_cid,
                    item.bili_page as i64,
                    item.title,
                    item.artist,
                    item.album,
                    item.duration_ms,
                    item.pic_url,
                    item.added_by,
                    item.added_at,
                ])?;
            }
            drop(stmt);
            tx.commit()?;
            Ok(())
        })();

        match res {
            Ok(()) => true,
            Err(e) => {
                error!("Failed to save user_queue for '{}': {e}", queue.username);
                false
            }
        }
    }

    // ==================== VRC Rooms Persistence ====================

    pub fn save_vrc_room(&self, room: &PersistedVrcRoom, save_items: bool) -> bool {
        let conn = self.conn.lock().expect("db lock poisoned");
        let Ok(tx) = conn.unchecked_transaction() else {
            return false;
        };
        let res = (|| -> rusqlite::Result<()> {
            tx.execute(
                "INSERT OR REPLACE INTO vrc_rooms
                 (room_id, comm_slot, session_id, username, audio_level, claimed, claim_open_until,
                  play_mode, current_index, rev, created_at, last_heartbeat, released_at, is_paused)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                params![
                    room.room_id as i64,
                    room.comm_slot.map(|s| s as i64),
                    room.session_id,
                    room.username,
                    room.audio_level,
                    if room.claimed { 1i64 } else { 0i64 },
                    room.claim_open_until,
                    room.play_mode as i64,
                    room.current_index as i64,
                    room.rev as i64,
                    room.created_at,
                    room.last_heartbeat,
                    room.released_at,
                    room.is_paused,
                ],
            )?;

            if save_items {
                tx.execute(
                    "DELETE FROM vrc_room_queue_items WHERE room_id = ?1",
                    params![room.room_id as i64],
                )?;
                let mut stmt = tx.prepare(
                    "INSERT INTO vrc_room_queue_items
                     (room_id, position, source, song_id, mv_id, bvid, bili_cid, bili_page, title, artist, album, duration_ms, pic_url, added_by, added_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                )?;
                for (pos, item) in room.items.iter().enumerate() {
                    stmt.execute(params![
                        room.room_id as i64,
                        pos as i64,
                        item.source,
                        item.song_id,
                        item.mv_id,
                        item.bvid,
                        item.bili_cid,
                        item.bili_page as i64,
                        item.title,
                        item.artist,
                        item.album,
                        item.duration_ms,
                        item.pic_url,
                        item.added_by,
                        item.added_at,
                    ])?;
                }
            }
            tx.commit()?;
            Ok(())
        })();

        match res {
            Ok(()) => true,
            Err(e) => {
                error!("Failed to save vrc_room {:04}: {e}", room.room_id);
                false
            }
        }
    }

    pub fn clear_vrc_room_queue_items(&self, room_id: u16) -> bool {
        let conn = self.conn.lock().expect("db lock poisoned");
        conn.execute(
            "DELETE FROM vrc_room_queue_items WHERE room_id = ?1",
            params![room_id as i64],
        )
        .is_ok()
    }

    pub fn update_vrc_room_heartbeat(&self, room_id: u16, last_heartbeat: f64) -> bool {
        let conn = self.conn.lock().expect("db lock poisoned");
        conn.execute(
            "UPDATE vrc_rooms SET last_heartbeat = ?1 WHERE room_id = ?2",
            params![last_heartbeat, room_id as i64],
        )
        .is_ok()
    }

    pub fn mark_vrc_room_released(&self, room_id: u16, released_at: f64) -> bool {
        let conn = self.conn.lock().expect("db lock poisoned");
        let Ok(tx) = conn.unchecked_transaction() else {
            return false;
        };
        let res = (|| -> rusqlite::Result<()> {
            tx.execute(
                "UPDATE vrc_rooms SET comm_slot = NULL, released_at = ?1 WHERE room_id = ?2",
                params![released_at, room_id as i64],
            )?;
            tx.execute(
                "DELETE FROM vrc_room_queue_items WHERE room_id = ?1",
                params![room_id as i64],
            )?;
            tx.commit()?;
            Ok(())
        })();
        res.is_ok()
    }

    pub fn delete_vrc_room(&self, room_id: u16) -> bool {
        let conn = self.conn.lock().expect("db lock poisoned");
        let Ok(tx) = conn.unchecked_transaction() else {
            return false;
        };
        let res = (|| -> rusqlite::Result<()> {
            tx.execute(
                "DELETE FROM vrc_room_queue_items WHERE room_id = ?1",
                params![room_id as i64],
            )?;
            tx.execute(
                "DELETE FROM vrc_rooms WHERE room_id = ?1",
                params![room_id as i64],
            )?;
            tx.commit()?;
            Ok(())
        })();
        res.is_ok()
    }

    pub fn load_active_vrc_rooms(&self) -> Vec<PersistedVrcRoom> {
        let conn = self.conn.lock().expect("db lock poisoned");
        let mut rooms = Vec::new();

        let Ok(mut stmt) = conn.prepare(
            "SELECT room_id, comm_slot, session_id, username, audio_level, claimed,
                    claim_open_until, play_mode, current_index, rev, created_at,
                    last_heartbeat, released_at, is_paused
             FROM vrc_rooms WHERE released_at IS NULL",
        ) else {
            return rooms;
        };

        let Ok(rows) = stmt.query_map([], |r| {
            let room_id_i64: i64 = r.get(0)?;
            let comm_slot_opt: Option<i64> = r.get(1)?;
            Ok(PersistedVrcRoom {
                room_id: room_id_i64 as u16,
                comm_slot: comm_slot_opt.and_then(|s| u8::try_from(s).ok()),
                session_id: r.get(2)?,
                username: r.get(3)?,
                audio_level: r.get(4)?,
                claimed: r.get::<_, i64>(5)? != 0,
                claim_open_until: r.get(6)?,
                play_mode: (r.get::<_, i64>(7)?.clamp(0, 3)) as u8,
                current_index: r.get::<_, i64>(8)? as i32,
                rev: r.get::<_, i64>(9)?.max(1) as u64,
                created_at: r.get(10)?,
                last_heartbeat: r.get(11)?,
                released_at: r.get(12)?,
                is_paused: r.get(13)?,
                items: Vec::new(),
            })
        }) else {
            return rooms;
        };

        for room in rows.flatten() {
            rooms.push(room);
        }
        drop(stmt);

        if let Ok(mut item_stmt) = conn.prepare(
            "SELECT source, song_id, mv_id, bvid, bili_cid, bili_page, title, artist, album, duration_ms, pic_url, added_by, added_at
             FROM vrc_room_queue_items WHERE room_id = ?1 ORDER BY position ASC, id ASC",
        ) {
            for room in &mut rooms {
                if let Ok(item_rows) = item_stmt.query_map(params![room.room_id as i64], |r| {
                    Ok(PersistedQueueItem {
                        source: r.get(0)?,
                        song_id: r.get(1)?,
                        mv_id: r.get(2)?,
                        bvid: r.get(3)?,
                        bili_cid: r.get(4)?,
                        bili_page: r.get::<_, i64>(5)?.max(1) as i32,
                        title: r.get(6)?,
                        artist: r.get(7)?,
                        album: r.get(8)?,
                        duration_ms: r.get(9)?,
                        pic_url: r.get(10)?,
                        added_by: r.get(11)?,
                        added_at: r.get(12)?,
                    })
                }) {
                    for item in item_rows.flatten() {
                        room.items.push(item);
                    }
                }
            }
        }

        rooms
    }

    pub fn load_recent_released_room_ids(&self, since_ts: f64) -> Vec<(u16, f64)> {
        let conn = self.conn.lock().expect("db lock poisoned");
        let mut out = Vec::new();
        let Ok(mut stmt) = conn.prepare(
            "SELECT room_id, released_at FROM vrc_rooms
             WHERE released_at IS NOT NULL AND released_at >= ?1",
        ) else {
            return out;
        };
        if let Ok(rows) = stmt.query_map(params![since_ts], |r| {
            Ok((r.get::<_, i64>(0)? as u16, r.get::<_, f64>(1)?))
        }) {
            for row in rows.flatten() {
                out.push(row);
            }
        }
        out
    }
}
