use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

use rand::seq::SliceRandom;
use rand::Rng;
use serde::{Deserialize, Serialize};
use tracing::info;
use uuid::Uuid;

use crate::auth::now_unix_secs;
use crate::db::{DatabaseManager, PersistedQueueItem, PersistedUserQueue, PersistedVrcRoom};

pub const ROOM_ID_COUNT: usize = 10_000;
pub const COMM_SLOT_COUNT: usize = 256;
pub const AUDIO_POOL_SIZE: usize = 2_048;
pub const COVER_POOL_SIZE: usize = 2_048;
pub const MAX_QUEUE_ITEMS: usize = 500;
pub const CLAIM_WINDOW_SECS: f64 = 600.0; // 10 min
pub const ROOM_IDLE_TIMEOUT_SECS: f64 = 1800.0; // 30 min without VRC heartbeat for claimed rooms
pub const UNCLAIMED_ROOM_IDLE_TIMEOUT_SECS: f64 = 6.0 * 3600.0; // 6 hours for unclaimed rooms
pub const ROOM_COOLDOWN_SECS: f64 = 86_400.0; // 24h before reusing released room ID
pub const END_ACTION_IDEMPOTENCY_SECS: f64 = 4.0;

const JOIN_MISS_LIMIT: usize = 12;
const JOIN_MISS_WINDOW_SECS: f64 = 60.0;
const VRC_CONNECTED_WINDOW_SECS: f64 = 30.0;

pub const PLAY_MODE_SEQUENTIAL: u8 = 0;
pub const PLAY_MODE_LIST_LOOP: u8 = 1;
pub const PLAY_MODE_SINGLE_LOOP: u8 = 2;
pub const PLAY_MODE_SHUFFLE: u8 = 3;
pub const MAX_VRC_JUMP_OFFSET: i8 = 6;

fn default_source_ncm() -> String {
    "ncm".to_string()
}

fn default_bili_page() -> i32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueueTrack {
    #[serde(default = "default_source_ncm")]
    pub source: String,
    #[serde(default)]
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
    #[serde(default)]
    pub album: String,
    #[serde(default)]
    pub duration_ms: i64,
    #[serde(default)]
    pub pic_url: String,
}

impl QueueTrack {
    pub fn is_bili(&self) -> bool {
        self.source == "bili"
    }

    pub fn is_mv(&self) -> bool {
        self.source == "ncm_mv"
    }

    pub fn is_video(&self) -> bool {
        self.source == "bili" || self.source == "ncm_mv"
    }

    pub fn media_type(&self) -> &'static str {
        if self.is_video() {
            "video"
        } else {
            "audio"
        }
    }

    pub fn track_key(&self) -> String {
        if self.is_bili() {
            format!("bili:{}:{}:{}", self.bvid, self.bili_cid, self.bili_page)
        } else if self.is_mv() {
            format!("mv:{}:{}", self.mv_id, self.song_id)
        } else {
            format!("ncm:{}", self.song_id)
        }
    }
}

#[derive(Debug, Clone)]
pub struct AudioSlotEntry {
    pub source: String,
    pub song_id: i64,
    pub mv_id: i64,
    pub bvid: String,
    pub bili_cid: i64,
    pub bili_page: i32,
    pub qn: i32,
    pub level: String,
    pub unblock: bool,
    pub title: String,
    pub artist: String,
    pub pic_url: String,
    pub duration_ms: i64,
    pub updated_at: f64,
}

pub type GlobalAudioSlot = AudioSlotEntry;

#[derive(Debug, Clone)]
pub struct CoverSlotEntry {
    pub source: String,
    pub song_id: i64,
    pub pic_url: String,
    pub updated_at: f64,
}

pub type GlobalCoverSlot = CoverSlotEntry;

#[derive(Debug, Clone)]
pub struct PrefetchHint {
    pub source: String,
    pub song_id: i64,
    pub mv_id: i64,
    pub bvid: String,
    pub bili_cid: i64,
    pub bili_page: i32,
    pub qn: i32,
    pub level: String,
    pub unblock: bool,
    pub pic_url: String,
    pub duration_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddMode {
    Append,
    PlayNext,
    PlayNow,
}

/// Counts resolved tracks, not raw query strings. Only capacity-driven tail
/// removals are evictions; replacing a playlist is an explicit user action.
#[derive(Debug, Serialize)]
pub(crate) struct QueueResult {
    limit: usize,
    requested: usize,
    pub(crate) accepted: usize,
    skipped: usize,
    evicted: usize,
    outcome: &'static str,
}

impl QueueResult {
    fn new(requested: usize, accepted: usize, evicted: usize) -> Self {
        let outcome = if requested == 0 {
            "empty"
        } else if accepted == 0 {
            "queue_full"
        } else if evicted > 0 {
            "evicted"
        } else if accepted < requested {
            "partial"
        } else {
            "added"
        };
        Self {
            limit: MAX_QUEUE_ITEMS,
            requested,
            accepted,
            skipped: requested - accepted,
            evicted,
            outcome,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VrcAction {
    Next,
    Prev,
    End,
    Mode,
    Shuffle,
    Clear,
    /// Relative track jump in range -6..=-1 or 1..=6.
    /// Encoded on `/vrc/s/{slot}/x/{action}` as:
    ///   6..=11  => +1..=+6
    ///   12..=17 => -1..=-6
    JumpRel(i8),
    Pause,
    Play,
}

impl VrcAction {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Next),
            1 => Some(Self::Prev),
            2 => Some(Self::End),
            3 => Some(Self::Mode),
            4 => Some(Self::Shuffle),
            5 => Some(Self::Clear),
            6..=11 => Some(Self::JumpRel((v - 5) as i8)),
            12..=17 => Some(Self::JumpRel(-((v - 11) as i8))),
            18 => Some(Self::Pause),
            19 => Some(Self::Play),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum VrcRoomError {
    RoomNotFound,
    RoomClaimed,
    ClaimExpired,
    RateLimited,
    CommSlotsFull,
    SlotInactive,
    InvalidIndex,
    InvalidMode,
    InvalidUsername,
    EmptyItems,
}

#[derive(Debug, Clone, Serialize)]
pub struct WebQueueItem {
    pub index: usize,
    pub source: String,
    pub song_id: i64,
    pub mv_id: i64,
    pub bvid: String,
    pub bili_cid: i64,
    pub bili_page: i32,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: i64,
    pub pic_url: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct WebRoomState {
    pub room_id: u16,
    pub room_code: String,
    pub comm_slot: u8,
    pub session_id: String,
    pub username: Option<String>,
    pub audio_level: String,
    pub claimed: bool,
    pub claim_open_seconds: i64,
    pub vrc_connected: bool,
    pub last_heartbeat_ago_sec: Option<f64>,
    pub rev: u64,
    pub play_mode: u8,
    pub current_index: i32,
    pub is_paused: bool,
    pub current_media_type: String,
    pub audio_slot: i32,
    pub cover_slot: i32,
    pub prefetch_index: i32,
    pub queue: Vec<WebQueueItem>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VrcCompactQueueItem {
    pub i: usize,
    pub id: i64,
    pub src: String,
    pub t: String,
    pub a: String,
    pub d: i64,
}

#[derive(Debug, Clone)]
pub struct VrcRoomSnapshot {
    pub room_id: u16,
    pub room_code: String,
    pub comm_slot: u8,
    pub session_id: String,
    pub username: Option<String>,
    pub rev: u64,
    pub play_mode: u8,
    pub current_index: i32,
    pub is_paused: bool,
    pub current_source: String,
    pub current_bvid: String,
    pub current_bili_cid: i64,
    pub current_media_type: String,
    pub prefetch_media_type: String,
    pub audio_slot: i32,
    pub cover_slot: i32,
    pub prefetch_index: i32,
    pub prefetch_audio_slot: i32,
    pub prefetch_cover_slot: i32,
    pub current_song_id: i64,
    pub current_title: String,
    pub current_artist: String,
    pub current_duration_sec: i64,
    pub include_lyrics: bool,
    pub queue: Vec<VrcCompactQueueItem>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PoolStatus {
    pub active_rooms: usize,
    pub comm_slots_used: usize,
    pub comm_slots_total: usize,
    pub audio_pool_total: usize,
    pub audio_pool_pinned: usize,
    pub cover_pool_total: usize,
    pub cover_pool_pinned: usize,
}

#[derive(Debug, Clone)]
struct VrcRoom {
    room_id: u16,
    comm_slot: u8,
    session_id: String,
    username: Option<String>,
    audio_level: String,
    claimed: bool,
    claim_open_until: f64,
    play_mode: u8,
    current_index: i32,
    is_paused: bool,
    rev: u64,
    created_at: f64,
    last_heartbeat: f64,
    queue: Vec<QueueTrack>,
    audio_slot: i32,
    cover_slot: i32,
    prev_audio_slot: i32,
    prev_cover_slot: i32,
    prefetch_index: i32,
    prefetch_audio_slot: i32,
    prefetch_cover_slot: i32,
    prefetch_track_key: Option<String>,
    last_end_rev: Option<u64>,
    last_end_at: f64,
    last_lyrics_sent_audio_slot: i32,
}

impl VrcRoom {
    /// Start or stop a track. Reordering the same track only adjusts current_index.
    fn set_current_track(&mut self, index: i32) {
        self.current_index = index;
        self.is_paused = false;
    }

    fn bump_rev_preserving_end_guard(&mut self) {
        let just_ended = self.last_end_rev == Some(self.rev);
        self.rev += 1;
        if just_ended {
            self.last_end_rev = Some(self.rev);
        }
    }

    fn room_code(&self) -> String {
        format!("{:04}", self.room_id)
    }

    fn is_expired(&self, now: f64) -> bool {
        let last_active = if self.last_heartbeat > 0.0 {
            self.last_heartbeat
        } else {
            self.created_at
        };
        let timeout = if self.claimed {
            ROOM_IDLE_TIMEOUT_SECS
        } else {
            UNCLAIMED_ROOM_IDLE_TIMEOUT_SECS
        };
        (now - last_active) > timeout
    }

    fn to_web_state(&self, now: f64) -> WebRoomState {
        let claim_open_seconds = if self.claimed {
            0
        } else {
            (self.claim_open_until - now).max(0.0).ceil() as i64
        };
        let last_heartbeat_ago_sec = if self.last_heartbeat > 0.0 {
            let ago = (now - self.last_heartbeat).max(0.0);
            Some((ago * 10.0).round() / 10.0)
        } else {
            None
        };
        let vrc_connected = last_heartbeat_ago_sec
            .is_some_and(|ago| ago <= VRC_CONNECTED_WINDOW_SECS);

        let current_media_type = if self.current_index >= 0 {
            self.queue
                .get(self.current_index as usize)
                .map(QueueTrack::media_type)
                .unwrap_or("audio")
        } else {
            "audio"
        }
        .to_string();

        WebRoomState {
            room_id: self.room_id,
            room_code: self.room_code(),
            comm_slot: self.comm_slot,
            session_id: self.session_id.clone(),
            username: self.username.clone(),
            audio_level: self.audio_level.clone(),
            claimed: self.claimed,
            claim_open_seconds,
            vrc_connected,
            last_heartbeat_ago_sec,
            rev: self.rev,
            play_mode: self.play_mode,
            current_index: self.current_index,
            is_paused: self.is_paused,
            current_media_type,
            audio_slot: self.audio_slot,
            cover_slot: self.cover_slot,
            prefetch_index: self.prefetch_index,
            queue: self
                .queue
                .iter()
                .enumerate()
                .map(|(idx, t)| WebQueueItem {
                    index: idx,
                    source: t.source.clone(),
                    song_id: t.song_id,
                    mv_id: t.mv_id,
                    bvid: t.bvid.clone(),
                    bili_cid: t.bili_cid,
                    bili_page: t.bili_page,
                    title: t.title.clone(),
                    artist: t.artist.clone(),
                    album: t.album.clone(),
                    duration_ms: t.duration_ms,
                    pic_url: t.pic_url.clone(),
                })
                .collect(),
        }
    }

    fn to_vrc_snapshot(&self, include_lyrics: bool) -> VrcRoomSnapshot {
        let current = if self.current_index >= 0 {
            self.queue.get(self.current_index as usize)
        } else {
            None
        };
        let prefetch = if self.prefetch_index >= 0 {
            self.queue.get(self.prefetch_index as usize)
        } else {
            None
        };

        let (
            current_song_id,
            current_source,
            current_bvid,
            current_bili_cid,
            current_title,
            current_artist,
            current_duration_sec,
            current_media_type,
        ) = match current {
            Some(t) => (
                t.song_id,
                t.source.clone(),
                t.bvid.clone(),
                t.bili_cid,
                t.title.clone(),
                t.artist.clone(),
                (t.duration_ms.max(0)) / 1000,
                t.media_type().to_string(),
            ),
            None => (
                0,
                "ncm".to_string(),
                String::new(),
                0,
                String::new(),
                String::new(),
                0,
                "audio".to_string(),
            ),
        };

        let prefetch_media_type = prefetch
            .map(|t| t.media_type().to_string())
            .unwrap_or_else(|| "audio".to_string());

        VrcRoomSnapshot {
            room_id: self.room_id,
            room_code: self.room_code(),
            comm_slot: self.comm_slot,
            session_id: self.session_id.clone(),
            username: self.username.clone(),
            rev: self.rev,
            play_mode: self.play_mode,
            current_index: self.current_index,
            is_paused: self.is_paused,
            current_source,
            current_bvid,
            current_bili_cid,
            current_media_type,
            prefetch_media_type,
            audio_slot: self.audio_slot,
            cover_slot: self.cover_slot,
            prefetch_index: self.prefetch_index,
            prefetch_audio_slot: self.prefetch_audio_slot,
            prefetch_cover_slot: self.prefetch_cover_slot,
            current_song_id,
            current_title,
            current_artist,
            current_duration_sec,
            include_lyrics,
            queue: self
                .queue
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    let display_title = if t.is_mv() && !t.title.starts_with("[MV]") {
                        format!("[MV] {}", t.title)
                    } else {
                        t.title.clone()
                    };
                    VrcCompactQueueItem {
                        i,
                        id: t.song_id,
                        src: t.source.clone(),
                        t: display_title,
                        a: t.artist.clone(),
                        d: (t.duration_ms.max(0)) / 1000,
                    }
                })
                .collect(),
        }
    }

    fn to_persisted_items(&self, now: f64) -> Vec<PersistedQueueItem> {
        let added_by = self.username.clone().unwrap_or_default();
        self.queue
            .iter()
            .map(|t| PersistedQueueItem {
                source: t.source.clone(),
                song_id: t.song_id,
                mv_id: t.mv_id,
                bvid: t.bvid.clone(),
                bili_cid: t.bili_cid,
                bili_page: t.bili_page,
                title: t.title.clone(),
                artist: t.artist.clone(),
                album: t.album.clone(),
                duration_ms: t.duration_ms,
                pic_url: t.pic_url.clone(),
                added_by: added_by.clone(),
                added_at: now,
            })
            .collect()
    }

    fn persist(&self, db: &DatabaseManager, now: f64) {
        let items = self.to_persisted_items(now);
        let persisted_room = PersistedVrcRoom {
            room_id: self.room_id,
            comm_slot: Some(self.comm_slot),
            session_id: self.session_id.clone(),
            username: self.username.clone(),
            audio_level: self.audio_level.clone(),
            claimed: self.claimed,
            claim_open_until: self.claim_open_until,
            play_mode: self.play_mode,
            current_index: self.current_index,
            is_paused: self.is_paused,
            rev: self.rev,
            created_at: self.created_at,
            last_heartbeat: self.last_heartbeat,
            released_at: None,
            items: if self.username.is_none() {
                items.clone()
            } else {
                Vec::new()
            },
        };
        db.save_vrc_room(&persisted_room, self.username.is_none());

        if let Some(ref u) = self.username {
            let user_q = PersistedUserQueue {
                username: u.clone(),
                pin_hash: None,
                play_mode: self.play_mode,
                current_index: self.current_index,
                rev: self.rev,
                updated_at: now,
                items,
            };
            db.save_user_queue(&user_q);
        }
    }
}

struct VrcRoomInner {
    rooms: HashMap<u16, VrcRoom>,
    comm_slot_map: [Option<u16>; COMM_SLOT_COUNT],
    username_map: HashMap<String, u16>,
    released_cooldowns: HashMap<u16, f64>,
    audio_slots: Vec<Option<AudioSlotEntry>>,
    cover_slots: Vec<Option<CoverSlotEntry>>,
    audio_cursor: usize,
    cover_cursor: usize,
    join_miss_tracker: HashMap<String, VecDeque<f64>>,
}

impl VrcRoomInner {
    fn new() -> Self {
        Self {
            rooms: HashMap::new(),
            comm_slot_map: [None; COMM_SLOT_COUNT],
            username_map: HashMap::new(),
            released_cooldowns: HashMap::new(),
            audio_slots: vec![None; AUDIO_POOL_SIZE],
            cover_slots: vec![None; COVER_POOL_SIZE],
            audio_cursor: 0,
            cover_cursor: 0,
            join_miss_tracker: HashMap::new(),
        }
    }

    fn collect_pinned_audio(&self) -> [bool; AUDIO_POOL_SIZE] {
        let mut pinned = [false; AUDIO_POOL_SIZE];
        for r in self.rooms.values() {
            for s in [r.audio_slot, r.prev_audio_slot, r.prefetch_audio_slot] {
                if s >= 0 && (s as usize) < AUDIO_POOL_SIZE {
                    pinned[s as usize] = true;
                }
            }
        }
        pinned
    }

    fn collect_pinned_cover(&self) -> [bool; COVER_POOL_SIZE] {
        let mut pinned = [false; COVER_POOL_SIZE];
        for r in self.rooms.values() {
            for s in [r.cover_slot, r.prev_cover_slot, r.prefetch_cover_slot] {
                if s >= 0 && (s as usize) < COVER_POOL_SIZE {
                    pinned[s as usize] = true;
                }
            }
        }
        pinned
    }

    fn alloc_audio_slot(&mut self, entry: AudioSlotEntry, extra_excludes: &[i32]) -> i32 {
        let mut pinned = self.collect_pinned_audio();
        for &s in extra_excludes {
            if s >= 0 && (s as usize) < AUDIO_POOL_SIZE {
                pinned[s as usize] = true;
            }
        }
        for _ in 0..AUDIO_POOL_SIZE {
            let idx = self.audio_cursor;
            self.audio_cursor = (self.audio_cursor + 1) % AUDIO_POOL_SIZE;
            if !pinned[idx] {
                self.audio_slots[idx] = Some(entry);
                return idx as i32;
            }
        }
        let idx = self.audio_cursor;
        self.audio_cursor = (self.audio_cursor + 1) % AUDIO_POOL_SIZE;
        self.audio_slots[idx] = Some(entry);
        idx as i32
    }

    fn alloc_cover_slot(&mut self, entry: CoverSlotEntry, extra_excludes: &[i32]) -> i32 {
        let mut pinned = self.collect_pinned_cover();
        for &s in extra_excludes {
            if s >= 0 && (s as usize) < COVER_POOL_SIZE {
                pinned[s as usize] = true;
            }
        }
        for _ in 0..COVER_POOL_SIZE {
            let idx = self.cover_cursor;
            self.cover_cursor = (self.cover_cursor + 1) % COVER_POOL_SIZE;
            if !pinned[idx] {
                self.cover_slots[idx] = Some(entry);
                return idx as i32;
            }
        }
        let idx = self.cover_cursor;
        self.cover_cursor = (self.cover_cursor + 1) % COVER_POOL_SIZE;
        self.cover_slots[idx] = Some(entry);
        idx as i32
    }

    fn alloc_comm_slot(&self) -> Option<u8> {
        let free: Vec<u8> = (0..COMM_SLOT_COUNT)
            .filter(|&i| self.comm_slot_map[i].is_none())
            .map(|i| i as u8)
            .collect();
        if free.is_empty() {
            return None;
        }
        let mut rng = rand::thread_rng();
        let pick = rng.gen_range(0..free.len());
        Some(free[pick])
    }

    fn alloc_room_id(&mut self, now: f64) -> Option<u16> {
        self.released_cooldowns
            .retain(|_, ts| (now - *ts) < ROOM_COOLDOWN_SECS);

        let mut rng = rand::thread_rng();
        for _ in 0..256 {
            let cand = rng.gen_range(0..ROOM_ID_COUNT) as u16;
            if !self.rooms.contains_key(&cand) && !self.released_cooldowns.contains_key(&cand) {
                return Some(cand);
            }
        }

        let start = rng.gen_range(0..ROOM_ID_COUNT);
        for offset in 0..ROOM_ID_COUNT {
            let cand = ((start + offset) % ROOM_ID_COUNT) as u16;
            if !self.rooms.contains_key(&cand) && !self.released_cooldowns.contains_key(&cand) {
                return Some(cand);
            }
        }

        // Extreme fallback: pick oldest cooled-down room ID not currently active
        self.released_cooldowns
            .iter()
            .filter(|(id, _)| !self.rooms.contains_key(id))
            .min_by(|a, b| a.1.total_cmp(b.1))
            .map(|(id, _)| *id)
    }

    fn release_room_locked(&mut self, db: &DatabaseManager, room_id: u16, now: f64) -> bool {
        let Some(room) = self.rooms.remove(&room_id) else {
            return false;
        };
        if self.comm_slot_map[room.comm_slot as usize] == Some(room_id) {
            self.comm_slot_map[room.comm_slot as usize] = None;
        }
        if let Some(ref u) = room.username {
            if self.username_map.get(u).copied() == Some(room_id) {
                self.username_map.remove(u);
            }
            // Persist user queue before releasing room
            let user_q = PersistedUserQueue {
                username: u.clone(),
                pin_hash: None,
                play_mode: room.play_mode,
                current_index: room.current_index,
                rev: room.rev,
                updated_at: now,
                items: room.to_persisted_items(now),
            };
            db.save_user_queue(&user_q);
        }
        self.released_cooldowns.insert(room_id, now);
        db.mark_vrc_room_released(room_id, now);
        true
    }

    fn reap_expired_locked(&mut self, db: &DatabaseManager, now: f64) {
        let expired: Vec<u16> = self
            .rooms
            .iter()
            .filter(|(_, r)| r.is_expired(now))
            .map(|(&id, _)| id)
            .collect();
        for id in expired {
            info!("Reaping idle VRC room {:04}", id);
            self.release_room_locked(db, id, now);
        }
        self.released_cooldowns
            .retain(|_, ts| (now - *ts) < ROOM_COOLDOWN_SECS);
    }

    fn set_audio_level_locked(
        &mut self,
        db: &DatabaseManager,
        room_id: u16,
        audio_level: &str,
        now: f64,
    ) -> Result<(WebRoomState, Vec<PrefetchHint>), VrcRoomError> {
        let room = self
            .rooms
            .get_mut(&room_id)
            .ok_or(VrcRoomError::RoomNotFound)?;
        if room.audio_level == audio_level {
            return Ok((room.to_web_state(now), Vec::new()));
        }

        room.audio_level = audio_level.to_owned();
        room.bump_rev_preserving_end_guard();

        // Rebuild both streams without drawing a new shuffle target.
        let hints = if room.current_index >= 0 {
            let next = usize::try_from(room.prefetch_index).ok();
            self.assign_current_and_prefetch(room_id, now, next)
        } else {
            Vec::new()
        };
        let room = &self.rooms[&room_id];
        room.persist(db, now);
        Ok((room.to_web_state(now), hints))
    }

    /// Assign brand-new `audio_slot` & `cover_slot` for the room's `current_index`
    /// (moving old current slots to `prev_*`), then compute and allocate prefetch slots.
    fn assign_current_and_prefetch(
        &mut self,
        room_id: u16,
        now: f64,
        force_prefetch_index: Option<usize>,
    ) -> Vec<PrefetchHint> {
        let mut hints = Vec::new();

        let (cur_track_opt, level, old_a, old_c, old_pa, old_pc, old_pfa, old_pfc) = {
            let Some(room) = self.rooms.get(&room_id) else {
                return hints;
            };
            let track = if room.current_index >= 0 {
                room.queue.get(room.current_index as usize).cloned()
            } else {
                None
            };
            (
                track,
                room.audio_level.clone(),
                room.audio_slot,
                room.cover_slot,
                room.prev_audio_slot,
                room.prev_cover_slot,
                room.prefetch_audio_slot,
                room.prefetch_cover_slot,
            )
        };

        match cur_track_opt {
            Some(track) => {
                let new_a = self.alloc_audio_slot(
                    AudioSlotEntry {
                        source: track.source.clone(),
                        song_id: track.song_id,
                        mv_id: track.mv_id,
                        bvid: track.bvid.clone(),
                        bili_cid: track.bili_cid,
                        bili_page: track.bili_page,
                        qn: 80,
                        level: level.clone(),
                        unblock: false,
                        title: track.title.clone(),
                        artist: track.artist.clone(),
                        pic_url: track.pic_url.clone(),
                        duration_ms: track.duration_ms,
                        updated_at: now,
                    },
                    &[old_a, old_pa, old_pfa],
                );
                let new_c = self.alloc_cover_slot(
                    CoverSlotEntry {
                        source: track.source.clone(),
                        song_id: track.song_id,
                        pic_url: track.pic_url.clone(),
                        updated_at: now,
                    },
                    &[old_c, old_pc, old_pfc],
                );

                if let Some(room) = self.rooms.get_mut(&room_id) {
                    if old_a >= 0 {
                        room.prev_audio_slot = old_a;
                    }
                    if old_c >= 0 {
                        room.prev_cover_slot = old_c;
                    }
                    room.audio_slot = new_a;
                    room.cover_slot = new_c;
                    room.prefetch_index = -1;
                    room.prefetch_audio_slot = -1;
                    room.prefetch_cover_slot = -1;
                    room.prefetch_track_key = None;
                }

                hints.push(PrefetchHint {
                    source: track.source,
                    song_id: track.song_id,
                    mv_id: track.mv_id,
                    bvid: track.bvid,
                    bili_cid: track.bili_cid,
                    bili_page: track.bili_page,
                    qn: 80,
                    level,
                    unblock: false,
                    pic_url: track.pic_url,
                    duration_ms: track.duration_ms,
                });

                if let Some(pf_hint) = self.recompute_prefetch(room_id, now, force_prefetch_index) {
                    hints.push(pf_hint);
                }
            }
            None => {
                if let Some(room) = self.rooms.get_mut(&room_id) {
                    if room.audio_slot >= 0 {
                        room.prev_audio_slot = room.audio_slot;
                    }
                    if room.cover_slot >= 0 {
                        room.prev_cover_slot = room.cover_slot;
                    }
                    room.audio_slot = -1;
                    room.cover_slot = -1;
                    room.prefetch_index = -1;
                    room.prefetch_audio_slot = -1;
                    room.prefetch_cover_slot = -1;
                    room.prefetch_track_key = None;
                }
            }
        }

        hints
    }

    /// Compute deterministic `prefetch_index` and allocate `prefetch_audio_slot` (`!= audio_slot`)
    /// & `prefetch_cover_slot` (`!= cover_slot`) if changed.
    fn recompute_prefetch(
        &mut self,
        room_id: u16,
        now: f64,
        force_prefetch_index: Option<usize>,
    ) -> Option<PrefetchHint> {
        let (
            desired_idx,
            keep_existing,
            level,
            cur_a,
            cur_c,
            prev_a,
            prev_c,
            old_pfa,
            old_pfc,
            track_opt,
        ) = {
            let room = self.rooms.get(&room_id)?;
            let len = room.queue.len();
            if len == 0 || room.current_index < 0 || (room.current_index as usize) >= len {
                return {
                    if let Some(r) = self.rooms.get_mut(&room_id) {
                        r.prefetch_index = -1;
                        r.prefetch_audio_slot = -1;
                        r.prefetch_cover_slot = -1;
                        r.prefetch_track_key = None;
                    }
                    None
                };
            }

            let cur_idx = room.current_index as usize;
            let desired: i32 = if let Some(forced) = force_prefetch_index {
                if forced < len {
                    forced as i32
                } else {
                    -1
                }
            } else {
                match room.play_mode {
                    PLAY_MODE_SEQUENTIAL => {
                        if cur_idx + 1 < len {
                            (cur_idx + 1) as i32
                        } else {
                            -1
                        }
                    }
                    PLAY_MODE_LIST_LOOP => ((cur_idx + 1) % len) as i32,
                    PLAY_MODE_SINGLE_LOOP => cur_idx as i32,
                    PLAY_MODE_SHUFFLE => {
                        if len == 1 {
                            0
                        } else {
                            // Keep existing valid shuffle prefetch if queue item hasn't changed
                            let existing_valid = room.prefetch_index >= 0
                                && (room.prefetch_index as usize) < len
                                && (room.prefetch_index as usize) != cur_idx
                                && room.prefetch_audio_slot >= 0
                                && room.prefetch_audio_slot != room.audio_slot
                                && room.prefetch_cover_slot >= 0
                                && room.prefetch_cover_slot != room.cover_slot
                                && room
                                    .queue
                                    .get(room.prefetch_index as usize)
                                    .map(QueueTrack::track_key)
                                    == room.prefetch_track_key;
                            if existing_valid {
                                room.prefetch_index
                            } else {
                                let mut rng = rand::thread_rng();
                                let r = rng.gen_range(0..(len - 1));
                                let pick = if r >= cur_idx { r + 1 } else { r };
                                pick as i32
                            }
                        }
                    }
                    _ => ((cur_idx + 1) % len) as i32,
                }
            };

            let track = if desired >= 0 {
                room.queue.get(desired as usize).cloned()
            } else {
                None
            };

            let keep = if let Some(ref tr) = track {
                room.prefetch_index == desired
                    && room.prefetch_audio_slot >= 0
                    && room.prefetch_cover_slot >= 0
                    && room.prefetch_audio_slot != room.audio_slot
                    && room.prefetch_cover_slot != room.cover_slot
                    && room.prefetch_track_key.as_deref() == Some(tr.track_key().as_str())
                    && force_prefetch_index.is_none()
            } else {
                false
            };

            (
                desired,
                keep,
                room.audio_level.clone(),
                room.audio_slot,
                room.cover_slot,
                room.prev_audio_slot,
                room.prev_cover_slot,
                room.prefetch_audio_slot,
                room.prefetch_cover_slot,
                track,
            )
        };

        if keep_existing {
            return None;
        }

        let Some(track) = track_opt else {
            if let Some(room) = self.rooms.get_mut(&room_id) {
                room.prefetch_index = -1;
                room.prefetch_audio_slot = -1;
                room.prefetch_cover_slot = -1;
                room.prefetch_track_key = None;
            }
            return None;
        };

        let track_key = track.track_key();
        let new_pfa = self.alloc_audio_slot(
            AudioSlotEntry {
                source: track.source.clone(),
                song_id: track.song_id,
                mv_id: track.mv_id,
                bvid: track.bvid.clone(),
                bili_cid: track.bili_cid,
                bili_page: track.bili_page,
                qn: 80,
                level: level.clone(),
                unblock: false,
                title: track.title.clone(),
                artist: track.artist.clone(),
                pic_url: track.pic_url.clone(),
                duration_ms: track.duration_ms,
                updated_at: now,
            },
            &[cur_a, prev_a, old_pfa],
        );
        let new_pfc = self.alloc_cover_slot(
            CoverSlotEntry {
                source: track.source.clone(),
                song_id: track.song_id,
                pic_url: track.pic_url.clone(),
                updated_at: now,
            },
            &[cur_c, prev_c, old_pfc],
        );

        if let Some(room) = self.rooms.get_mut(&room_id) {
            room.prefetch_index = desired_idx;
            room.prefetch_audio_slot = new_pfa;
            room.prefetch_cover_slot = new_pfc;
            room.prefetch_track_key = Some(track_key);
        }

        Some(PrefetchHint {
            source: track.source,
            song_id: track.song_id,
            mv_id: track.mv_id,
            bvid: track.bvid,
            bili_cid: track.bili_cid,
            bili_page: track.bili_page,
            qn: 80,
            level,
            unblock: false,
            pic_url: track.pic_url,
            duration_ms: track.duration_ms,
        })
    }

    fn execute_action_locked(
        &mut self,
        db: &DatabaseManager,
        room_id: u16,
        action: VrcAction,
        now: f64,
        from_vrc: bool,
    ) -> Result<Vec<PrefetchHint>, VrcRoomError> {
        if !self.rooms.contains_key(&room_id) {
            return Err(VrcRoomError::RoomNotFound);
        }

        if from_vrc {
            if let Some(room) = self.rooms.get_mut(&room_id) {
                room.last_heartbeat = now;
            }
        }

        let mut hints = Vec::new();

        match action {
            VrcAction::Pause | VrcAction::Play => {
                let room = self.rooms.get_mut(&room_id).unwrap();
                let pause = action == VrcAction::Pause;
                if !pause && room.current_index < 0 && !room.queue.is_empty() {
                    room.set_current_track(0);
                    room.rev += 1;
                    hints = self.assign_current_and_prefetch(room_id, now, None);
                } else if room.current_index >= 0 && room.is_paused != pause {
                    room.is_paused = pause;
                    room.bump_rev_preserving_end_guard();
                } else {
                    if from_vrc {
                        db.update_vrc_room_heartbeat(room_id, now);
                    }
                    return Ok(hints);
                }
                self.rooms[&room_id].persist(db, now);
            }
            VrcAction::End => {
                // 4-second idempotency guard
                let is_dup = {
                    let room = self.rooms.get(&room_id).unwrap();
                    room.last_end_rev == Some(room.rev)
                        && (now - room.last_end_at) < END_ACTION_IDEMPOTENCY_SECS
                };
                if is_dup {
                    if from_vrc {
                        db.update_vrc_room_heartbeat(room_id, now);
                    }
                    return Ok(hints);
                }

                let can_promote = {
                    let room = self.rooms.get(&room_id).unwrap();
                    room.prefetch_index >= 0
                        && room.prefetch_audio_slot >= 0
                        && room.prefetch_cover_slot >= 0
                        && room
                            .queue
                            .get(room.prefetch_index as usize)
                            .map(QueueTrack::track_key)
                            == room.prefetch_track_key
                };

                if can_promote {
                    {
                        let room = self.rooms.get_mut(&room_id).unwrap();
                        if room.audio_slot >= 0 {
                            room.prev_audio_slot = room.audio_slot;
                        }
                        if room.cover_slot >= 0 {
                            room.prev_cover_slot = room.cover_slot;
                        }
                        room.set_current_track(room.prefetch_index);
                        room.audio_slot = room.prefetch_audio_slot;
                        room.cover_slot = room.prefetch_cover_slot;
                        room.prefetch_index = -1;
                        room.prefetch_audio_slot = -1;
                        room.prefetch_cover_slot = -1;
                        room.prefetch_track_key = None;
                        room.rev += 1;
                        room.last_end_rev = Some(room.rev);
                        room.last_end_at = now;
                    }
                    if let Some(pf) = self.recompute_prefetch(room_id, now, None) {
                        hints.push(pf);
                    }
                    if let Some(room) = self.rooms.get(&room_id) {
                        room.persist(db, now);
                    }
                    return Ok(hints);
                }

                // Fallback when no valid prefetch is ready
                let next_idx = {
                    let room = self.rooms.get(&room_id).unwrap();
                    let len = room.queue.len();
                    if len == 0 {
                        -1
                    } else if room.current_index < 0 {
                        0
                    } else {
                        let cur = room.current_index as usize;
                        match room.play_mode {
                            PLAY_MODE_SEQUENTIAL => {
                                if cur + 1 < len {
                                    (cur + 1) as i32
                                } else {
                                    -1
                                }
                            }
                            PLAY_MODE_LIST_LOOP => ((cur + 1) % len) as i32,
                            PLAY_MODE_SINGLE_LOOP => cur as i32,
                            PLAY_MODE_SHUFFLE => {
                                if len == 1 {
                                    0
                                } else {
                                    let mut rng = rand::thread_rng();
                                    let r = rng.gen_range(0..(len - 1));
                                    (if r >= cur { r + 1 } else { r }) as i32
                                }
                            }
                            _ => ((cur + 1) % len) as i32,
                        }
                    }
                };

                {
                    let room = self.rooms.get_mut(&room_id).unwrap();
                    room.set_current_track(next_idx);
                    room.rev += 1;
                    room.last_end_rev = Some(room.rev);
                    room.last_end_at = now;
                }
                hints = self.assign_current_and_prefetch(room_id, now, None);
                if let Some(room) = self.rooms.get(&room_id) {
                    room.persist(db, now);
                }
            }
            VrcAction::Next => {
                let (len, play_mode, cur_idx, can_promote) = {
                    let room = self.rooms.get(&room_id).unwrap();
                    let promote = room.play_mode != PLAY_MODE_SINGLE_LOOP
                        && room.prefetch_index >= 0
                        && room.prefetch_audio_slot >= 0
                        && room.prefetch_cover_slot >= 0
                        && room
                            .queue
                            .get(room.prefetch_index as usize)
                            .map(QueueTrack::track_key)
                            == room.prefetch_track_key;
                    (room.queue.len(), room.play_mode, room.current_index, promote)
                };

                if len == 0 {
                    if from_vrc {
                        db.update_vrc_room_heartbeat(room_id, now);
                    }
                    return Ok(hints);
                }

                if can_promote {
                    {
                        let room = self.rooms.get_mut(&room_id).unwrap();
                        if room.audio_slot >= 0 {
                            room.prev_audio_slot = room.audio_slot;
                        }
                        if room.cover_slot >= 0 {
                            room.prev_cover_slot = room.cover_slot;
                        }
                        room.set_current_track(room.prefetch_index);
                        room.audio_slot = room.prefetch_audio_slot;
                        room.cover_slot = room.prefetch_cover_slot;
                        room.prefetch_index = -1;
                        room.prefetch_audio_slot = -1;
                        room.prefetch_cover_slot = -1;
                        room.prefetch_track_key = None;
                        room.rev += 1;
                    }
                    if let Some(pf) = self.recompute_prefetch(room_id, now, None) {
                        hints.push(pf);
                    }
                    if let Some(room) = self.rooms.get(&room_id) {
                        room.persist(db, now);
                    }
                    return Ok(hints);
                }

                let next_idx = if cur_idx < 0 {
                    0
                } else {
                    let cur = cur_idx as usize;
                    if play_mode == PLAY_MODE_SHUFFLE && len > 1 {
                        let mut rng = rand::thread_rng();
                        let r = rng.gen_range(0..(len - 1));
                        (if r >= cur { r + 1 } else { r }) as i32
                    } else {
                        ((cur + 1) % len) as i32
                    }
                };

                {
                    let room = self.rooms.get_mut(&room_id).unwrap();
                    room.set_current_track(next_idx);
                    room.rev += 1;
                }
                hints = self.assign_current_and_prefetch(room_id, now, None);
                if let Some(room) = self.rooms.get(&room_id) {
                    room.persist(db, now);
                }
            }
            VrcAction::Prev => {
                let (len, cur_idx) = {
                    let room = self.rooms.get(&room_id).unwrap();
                    (room.queue.len(), room.current_index)
                };
                if len == 0 {
                    if from_vrc {
                        db.update_vrc_room_heartbeat(room_id, now);
                    }
                    return Ok(hints);
                }

                let prev_idx = if cur_idx <= 0 {
                    (len - 1) as i32
                } else {
                    cur_idx - 1
                };
                {
                    let room = self.rooms.get_mut(&room_id).unwrap();
                    room.set_current_track(prev_idx);
                    room.rev += 1;
                }
                hints = self.assign_current_and_prefetch(room_id, now, None);
                if let Some(room) = self.rooms.get(&room_id) {
                    room.persist(db, now);
                }
            }
            VrcAction::Mode => {
                {
                    let room = self.rooms.get_mut(&room_id).unwrap();
                    room.play_mode = (room.play_mode + 1) % 4;
                    room.rev += 1;
                }
                if let Some(pf) = self.recompute_prefetch(room_id, now, None) {
                    hints.push(pf);
                }
                if let Some(room) = self.rooms.get(&room_id) {
                    room.persist(db, now);
                }
            }
            VrcAction::Shuffle => {
                {
                    let room = self.rooms.get_mut(&room_id).unwrap();
                    let len = room.queue.len();
                    if len > 1 {
                        let cur = room.current_index;
                        let mut tagged: Vec<(bool, QueueTrack)> = room
                            .queue
                            .drain(..)
                            .enumerate()
                            .map(|(i, t)| (cur >= 0 && i == cur as usize, t))
                            .collect();
                        let mut rng = rand::thread_rng();
                        tagged.shuffle(&mut rng);
                        let mut new_cur = -1i32;
                        for (i, (is_cur, t)) in tagged.into_iter().enumerate() {
                            if is_cur {
                                new_cur = i as i32;
                            }
                            room.queue.push(t);
                        }
                        if cur >= 0 {
                            room.current_index = new_cur;
                        }
                    }
                    room.rev += 1;
                }
                if let Some(pf) = self.recompute_prefetch(room_id, now, None) {
                    hints.push(pf);
                }
                if let Some(room) = self.rooms.get(&room_id) {
                    room.persist(db, now);
                }
            }
            VrcAction::Clear => {
                {
                    let room = self.rooms.get_mut(&room_id).unwrap();
                    room.queue.clear();
                    if room.audio_slot >= 0 {
                        room.prev_audio_slot = room.audio_slot;
                    }
                    if room.cover_slot >= 0 {
                        room.prev_cover_slot = room.cover_slot;
                    }
                    room.set_current_track(-1);
                    room.audio_slot = -1;
                    room.cover_slot = -1;
                    room.prefetch_index = -1;
                    room.prefetch_audio_slot = -1;
                    room.prefetch_cover_slot = -1;
                    room.prefetch_track_key = None;
                    room.rev += 1;
                }
                if let Some(room) = self.rooms.get(&room_id) {
                    room.persist(db, now);
                }
            }
            VrcAction::JumpRel(delta) => {
                let (len, cur_idx) = {
                    let room = self.rooms.get(&room_id).unwrap();
                    (room.queue.len(), room.current_index)
                };
                if len == 0 {
                    if from_vrc {
                        db.update_vrc_room_heartbeat(room_id, now);
                    }
                    return Ok(hints);
                }

                let target_idx = if cur_idx < 0 {
                    0usize
                } else {
                    (cur_idx + delta as i32).rem_euclid(len as i32) as usize
                };

                let can_promote = {
                    let room = self.rooms.get(&room_id).unwrap();
                    room.prefetch_index == target_idx as i32
                        && room.prefetch_audio_slot >= 0
                        && room.prefetch_cover_slot >= 0
                        && room
                            .queue
                            .get(target_idx)
                            .map(QueueTrack::track_key)
                            == room.prefetch_track_key
                };

                if can_promote {
                    {
                        let room = self.rooms.get_mut(&room_id).unwrap();
                        if room.audio_slot >= 0 {
                            room.prev_audio_slot = room.audio_slot;
                        }
                        if room.cover_slot >= 0 {
                            room.prev_cover_slot = room.cover_slot;
                        }
                        room.set_current_track(room.prefetch_index);
                        room.audio_slot = room.prefetch_audio_slot;
                        room.cover_slot = room.prefetch_cover_slot;
                        room.prefetch_index = -1;
                        room.prefetch_audio_slot = -1;
                        room.prefetch_cover_slot = -1;
                        room.prefetch_track_key = None;
                        room.rev += 1;
                    }
                    if let Some(pf) = self.recompute_prefetch(room_id, now, None) {
                        hints.push(pf);
                    }
                    if let Some(room) = self.rooms.get(&room_id) {
                        room.persist(db, now);
                    }
                    return Ok(hints);
                }

                {
                    let room = self.rooms.get_mut(&room_id).unwrap();
                    room.set_current_track(target_idx as i32);
                    room.rev += 1;
                }
                hints = self.assign_current_and_prefetch(room_id, now, None);
                if let Some(room) = self.rooms.get(&room_id) {
                    room.persist(db, now);
                }
            }
        }

        Ok(hints)
    }

    fn is_join_rate_limited(&mut self, ip: &str, now: f64) -> bool {
        let cutoff = now - JOIN_MISS_WINDOW_SECS;
        if let Some(dq) = self.join_miss_tracker.get_mut(ip) {
            while dq.front().is_some_and(|&t| t <= cutoff) {
                dq.pop_front();
            }
            dq.len() >= JOIN_MISS_LIMIT
        } else {
            false
        }
    }

    fn record_join_miss(&mut self, ip: &str, now: f64) {
        let cutoff = now - JOIN_MISS_WINDOW_SECS;
        if self.join_miss_tracker.len() > 10_000 {
            self.join_miss_tracker.retain(|_, dq| {
                while dq.front().is_some_and(|&t| t <= cutoff) {
                    dq.pop_front();
                }
                !dq.is_empty()
            });
        }
        let dq = self.join_miss_tracker.entry(ip.to_string()).or_default();
        while dq.front().is_some_and(|&t| t <= cutoff) {
            dq.pop_front();
        }
        dq.push_back(now);
    }
}

pub struct VrcRoomManager {
    inner: Mutex<VrcRoomInner>,
}

impl VrcRoomManager {
    pub fn new(db: &DatabaseManager) -> Self {
        let now = now_unix_secs();
        let mut inner = VrcRoomInner::new();

        // Restore recent released room cooldowns
        for (room_id, released_at) in db.load_recent_released_room_ids(now - ROOM_COOLDOWN_SECS) {
            inner.released_cooldowns.insert(room_id, released_at);
        }

        // Restore active persisted rooms and re-allocate global media pool slots
        let persisted_rooms = db.load_active_vrc_rooms();
        let mut restored_count = 0usize;

        for p in persisted_rooms {
            let last_active = if p.last_heartbeat > 0.0 {
                p.last_heartbeat
            } else {
                p.created_at
            };
            let timeout = if p.claimed {
                ROOM_IDLE_TIMEOUT_SECS
            } else {
                UNCLAIMED_ROOM_IDLE_TIMEOUT_SECS
            };
            if (now - last_active) > timeout {
                db.mark_vrc_room_released(p.room_id, now);
                inner.released_cooldowns.insert(p.room_id, now);
                continue;
            }

            // Enforce single active room per username on restore
            let normalized_user = p
                .username
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if let Some(ref u) = normalized_user {
                if inner.username_map.contains_key(u) {
                    db.mark_vrc_room_released(p.room_id, now);
                    inner.released_cooldowns.insert(p.room_id, now);
                    continue;
                }
            }

            let comm_slot = match p.comm_slot {
                Some(s) if inner.comm_slot_map[s as usize].is_none() => s,
                _ => match inner.alloc_comm_slot() {
                    Some(s) => s,
                    None => continue,
                },
            };

            let (queue_items, play_mode, current_index, rev) = if let Some(ref u) = normalized_user
            {
                if let Some(uq) = db.load_user_queue(u) {
                    (uq.items, uq.play_mode, uq.current_index, uq.rev)
                } else {
                    (p.items, p.play_mode, p.current_index, p.rev)
                }
            } else {
                (p.items, p.play_mode, p.current_index, p.rev)
            };

            let queue: Vec<QueueTrack> = queue_items
                .into_iter()
                .take(MAX_QUEUE_ITEMS)
                .map(|item| QueueTrack {
                    source: item.source,
                    song_id: item.song_id,
                    mv_id: item.mv_id,
                    bvid: item.bvid,
                    bili_cid: item.bili_cid,
                    bili_page: item.bili_page,
                    title: item.title,
                    artist: item.artist,
                    album: item.album,
                    duration_ms: item.duration_ms,
                    pic_url: item.pic_url,
                })
                .collect();

            let clamped_index = if queue.is_empty() || current_index < 0 {
                -1
            } else {
                current_index.min((queue.len() - 1) as i32)
            };

            let room_id = p.room_id;
            let room = VrcRoom {
                room_id,
                comm_slot,
                session_id: p.session_id,
                username: normalized_user.clone(),
                audio_level: p.audio_level,
                claimed: p.claimed,
                claim_open_until: p.claim_open_until,
                play_mode: play_mode.min(3),
                current_index: clamped_index,
                is_paused: clamped_index >= 0 && p.is_paused,
                rev: rev.max(1),
                created_at: p.created_at,
                last_heartbeat: p.last_heartbeat,
                queue,
                audio_slot: -1,
                cover_slot: -1,
                prev_audio_slot: -1,
                prev_cover_slot: -1,
                prefetch_index: -1,
                prefetch_audio_slot: -1,
                prefetch_cover_slot: -1,
                prefetch_track_key: None,
                last_end_rev: None,
                last_end_at: 0.0,
                last_lyrics_sent_audio_slot: -1,
            };

            inner.comm_slot_map[comm_slot as usize] = Some(room_id);
            if let Some(u) = normalized_user {
                inner.username_map.insert(u, room_id);
            }
            inner.rooms.insert(room_id, room);

            if clamped_index >= 0 {
                inner.assign_current_and_prefetch(room_id, now, None);
            }
            restored_count += 1;
        }

        if restored_count > 0 {
            info!("Restored {restored_count} active VRC room(s) from SQLite");
        }

        Self {
            inner: Mutex::new(inner),
        }
    }

    pub fn parse_room_id(raw: &str) -> Option<u16> {
        let s = raw.trim();
        if s.is_empty() || s.len() > 4 || !s.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let val = s.parse::<u16>().ok()?;
        if (val as usize) < ROOM_ID_COUNT {
            Some(val)
        } else {
            None
        }
    }

    fn normalize_username(raw: Option<&str>) -> Result<Option<String>, VrcRoomError> {
        let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        if s.chars().count() > 64 {
            return Err(VrcRoomError::InvalidUsername);
        }
        Ok(Some(s.to_string()))
    }

    pub fn create_room(
        &self,
        db: &DatabaseManager,
        username: Option<&str>,
        force_new: bool,
        audio_level: Option<&str>,
    ) -> Result<(WebRoomState, Vec<PrefetchHint>), VrcRoomError> {
        let norm_user = Self::normalize_username(username)?;
        let now = now_unix_secs();
        let mut inner = self.inner.lock().expect("vrc room lock poisoned");
        inner.reap_expired_locked(db, now);

        // Single-active-room rule per username
        if let Some(ref u) = norm_user {
            if let Some(&existing_id) = inner.username_map.get(u) {
                if !force_new && inner.rooms.contains_key(&existing_id) {
                    if let Some(level) = audio_level {
                        return inner.set_audio_level_locked(db, existing_id, level, now);
                    }
                    return Ok((inner.rooms[&existing_id].to_web_state(now), Vec::new()));
                } else {
                    inner.release_room_locked(db, existing_id, now);
                }
            }
        }

        let comm_slot = inner.alloc_comm_slot().ok_or(VrcRoomError::CommSlotsFull)?;
        let room_id = inner.alloc_room_id(now).ok_or(VrcRoomError::CommSlotsFull)?;
        let level = audio_level.unwrap_or("standard").to_string();
        let session_id = Uuid::new_v4().simple().to_string();

        let (queue, play_mode, current_index, rev) = if let Some(ref u) = norm_user {
            if let Some(uq) = db.load_user_queue(u) {
                let q: Vec<QueueTrack> = uq
                    .items
                    .into_iter()
                    .take(MAX_QUEUE_ITEMS)
                    .map(|item| QueueTrack {
                        source: item.source,
                        song_id: item.song_id,
                        mv_id: item.mv_id,
                        bvid: item.bvid,
                        bili_cid: item.bili_cid,
                        bili_page: item.bili_page,
                        title: item.title,
                        artist: item.artist,
                        album: item.album,
                        duration_ms: item.duration_ms,
                        pic_url: item.pic_url,
                    })
                    .collect();
                let ci = if q.is_empty() || uq.current_index < 0 {
                    -1
                } else {
                    uq.current_index.min((q.len() - 1) as i32)
                };
                (q, uq.play_mode.min(3), ci, uq.rev.max(1))
            } else {
                (Vec::new(), PLAY_MODE_LIST_LOOP, -1, 1)
            }
        } else {
            (Vec::new(), PLAY_MODE_LIST_LOOP, -1, 1)
        };

        let room = VrcRoom {
            room_id,
            comm_slot,
            session_id,
            username: norm_user.clone(),
            audio_level: level,
            claimed: false,
            claim_open_until: now + CLAIM_WINDOW_SECS,
            play_mode,
            current_index,
            is_paused: false,
            rev,
            created_at: now,
            last_heartbeat: 0.0,
            queue,
            audio_slot: -1,
            cover_slot: -1,
            prev_audio_slot: -1,
            prev_cover_slot: -1,
            prefetch_index: -1,
            prefetch_audio_slot: -1,
            prefetch_cover_slot: -1,
            prefetch_track_key: None,
            last_end_rev: None,
            last_end_at: 0.0,
            last_lyrics_sent_audio_slot: -1,
        };

        inner.comm_slot_map[comm_slot as usize] = Some(room_id);
        if let Some(u) = norm_user {
            inner.username_map.insert(u, room_id);
        }
        inner.rooms.insert(room_id, room);

        let hints = if current_index >= 0 {
            inner.assign_current_and_prefetch(room_id, now, None)
        } else {
            Vec::new()
        };

        let web = {
            let room = inner.rooms.get(&room_id).unwrap();
            room.persist(db, now);
            room.to_web_state(now)
        };

        Ok((web, hints))
    }

    pub fn get_room_web(
        &self,
        db: &DatabaseManager,
        room_id: u16,
    ) -> Result<WebRoomState, VrcRoomError> {
        let now = now_unix_secs();
        let mut inner = self.inner.lock().expect("vrc room lock poisoned");
        inner.reap_expired_locked(db, now);
        let room = inner.rooms.get(&room_id).ok_or(VrcRoomError::RoomNotFound)?;
        Ok(room.to_web_state(now))
    }

    pub fn delete_room(&self, db: &DatabaseManager, room_id: u16) -> Result<(), VrcRoomError> {
        let now = now_unix_secs();
        let mut inner = self.inner.lock().expect("vrc room lock poisoned");
        inner.reap_expired_locked(db, now);
        if inner.release_room_locked(db, room_id, now) {
            Ok(())
        } else {
            Err(VrcRoomError::RoomNotFound)
        }
    }

    pub fn reopen_room(
        &self,
        db: &DatabaseManager,
        room_id: u16,
    ) -> Result<WebRoomState, VrcRoomError> {
        let now = now_unix_secs();
        let mut inner = self.inner.lock().expect("vrc room lock poisoned");
        inner.reap_expired_locked(db, now);
        let room = inner
            .rooms
            .get_mut(&room_id)
            .ok_or(VrcRoomError::RoomNotFound)?;
        room.claimed = false;
        room.claim_open_until = now + CLAIM_WINDOW_SECS;
        room.persist(db, now);
        Ok(room.to_web_state(now))
    }

    pub fn set_audio_level(
        &self,
        db: &DatabaseManager,
        room_id: u16,
        audio_level: &str,
    ) -> Result<(WebRoomState, Vec<PrefetchHint>), VrcRoomError> {
        let now = now_unix_secs();
        let mut inner = self.inner.lock().expect("vrc room lock poisoned");
        inner.reap_expired_locked(db, now);
        inner.set_audio_level_locked(db, room_id, audio_level, now)
    }

    pub fn bind_user(
        &self,
        db: &DatabaseManager,
        room_id: u16,
        username: &str,
    ) -> Result<(WebRoomState, Vec<PrefetchHint>), VrcRoomError> {
        let Some(norm_user) = Self::normalize_username(Some(username))? else {
            return Err(VrcRoomError::InvalidUsername);
        };
        let now = now_unix_secs();
        let mut inner = self.inner.lock().expect("vrc room lock poisoned");
        inner.reap_expired_locked(db, now);

        if !inner.rooms.contains_key(&room_id) {
            return Err(VrcRoomError::RoomNotFound);
        }

        // If already bound to this exact user, return as-is
        if inner
            .rooms
            .get(&room_id)
            .and_then(|r| r.username.as_deref())
            == Some(norm_user.as_str())
        {
            return Ok((inner.rooms.get(&room_id).unwrap().to_web_state(now), Vec::new()));
        }

        // Release any OTHER active room currently bound to `norm_user`
        if let Some(&other_id) = inner.username_map.get(&norm_user) {
            if other_id != room_id {
                inner.release_room_locked(db, other_id, now);
            }
        }

        // Unmap old username if this room previously had a different username
        let old_user = inner.rooms.get(&room_id).and_then(|r| r.username.clone());
        if let Some(ref ou) = old_user {
            if inner.username_map.get(ou).copied() == Some(room_id) {
                inner.username_map.remove(ou);
            }
        }

        let saved_user_queue = db.load_user_queue(&norm_user);
        let need_slot_refresh = {
            let room = inner.rooms.get_mut(&room_id).unwrap();
            room.username = Some(norm_user.clone());
            let mut changed_current = false;

            if let Some(uq) = saved_user_queue {
                if !uq.items.is_empty() {
                    let loaded: Vec<QueueTrack> = uq
                        .items
                        .into_iter()
                        .take(MAX_QUEUE_ITEMS)
                        .map(|item| QueueTrack {
                            source: item.source,
                            song_id: item.song_id,
                            mv_id: item.mv_id,
                            bvid: item.bvid,
                            bili_cid: item.bili_cid,
                            bili_page: item.bili_page,
                            title: item.title,
                            artist: item.artist,
                            album: item.album,
                            duration_ms: item.duration_ms,
                            pic_url: item.pic_url,
                        })
                        .collect();
                    let ci = if loaded.is_empty() || uq.current_index < 0 {
                        -1
                    } else {
                        uq.current_index.min((loaded.len() - 1) as i32)
                    };
                    room.queue = loaded;
                    room.play_mode = uq.play_mode.min(3);
                    room.set_current_track(ci);
                    changed_current = true;
                }
            }
            room.rev += 1;
            changed_current
        };

        inner.username_map.insert(norm_user, room_id);
        db.clear_vrc_room_queue_items(room_id);

        let hints = if need_slot_refresh {
            inner.assign_current_and_prefetch(room_id, now, None)
        } else {
            Vec::new()
        };

        let web = {
            let room = inner.rooms.get(&room_id).unwrap();
            room.persist(db, now);
            room.to_web_state(now)
        };
        Ok((web, hints))
    }

    pub fn add_tracks(
        &self,
        db: &DatabaseManager,
        room_id: u16,
        mode: AddMode,
        items: Vec<QueueTrack>,
    ) -> Result<(WebRoomState, Vec<PrefetchHint>), VrcRoomError> {
        self.add_tracks_with_result(db, room_id, mode, items)
            .map(|(_, room, hints)| (room, hints))
    }

    pub(crate) fn add_tracks_with_result(
        &self,
        db: &DatabaseManager,
        room_id: u16,
        mode: AddMode,
        items: Vec<QueueTrack>,
    ) -> Result<(QueueResult, WebRoomState, Vec<PrefetchHint>), VrcRoomError> {
        if items.is_empty() {
            return Err(VrcRoomError::EmptyItems);
        }
        let now = now_unix_secs();
        let mut inner = self.inner.lock().expect("vrc room lock poisoned");
        inner.reap_expired_locked(db, now);
        if !inner.rooms.contains_key(&room_id) {
            return Err(VrcRoomError::RoomNotFound);
        }

        let (result, need_current_alloc, force_prefetch) = {
            let room = inner.rooms.get_mut(&room_id).unwrap();
            let requested = items.len();
            let mut evicted = 0;
            let mut need_cur = false;
            let avail = MAX_QUEUE_ITEMS.saturating_sub(room.queue.len());
            let mut to_add: Vec<QueueTrack> = if avail == 0 {
                // If full and user asks play_now or play_next, drop from tail to make room
                match mode {
                    AddMode::Append => Vec::new(),
                    AddMode::PlayNext | AddMode::PlayNow => {
                        let take_n = items.len().min(MAX_QUEUE_ITEMS);
                        evicted = take_n.min(room.queue.len());
                        let new_len = room.queue.len() - evicted;
                        room.queue.truncate(new_len);
                        if room.current_index >= room.queue.len() as i32 {
                            room.set_current_track(room.queue.len() as i32 - 1);
                            need_cur = true; // The active slots still point to the evicted track.
                        }
                        items.into_iter().take(take_n).collect()
                    }
                }
            } else {
                items.into_iter().take(avail).collect()
            };

            let result = QueueResult::new(requested, to_add.len(), evicted);
            if to_add.is_empty() {
                return Ok((result, room.to_web_state(now), Vec::new()));
            }

            let mut force_pf: Option<usize> = None;

            match mode {
                AddMode::Append => {
                    let was_idle = room.current_index < 0 || room.queue.is_empty();
                    room.queue.append(&mut to_add);
                    if was_idle && !room.queue.is_empty() {
                        room.set_current_track(0);
                        need_cur = true;
                    }
                }
                AddMode::PlayNext => {
                    if room.queue.is_empty() || room.current_index < 0 {
                        room.queue = to_add;
                        room.set_current_track(0);
                        need_cur = true;
                    } else {
                        let insert_pos = ((room.current_index as usize) + 1).min(room.queue.len());
                        room.queue.splice(insert_pos..insert_pos, to_add);
                        if room.play_mode != PLAY_MODE_SINGLE_LOOP {
                            force_pf = Some(insert_pos);
                        }
                    }
                }
                AddMode::PlayNow => {
                    if room.queue.is_empty() || room.current_index < 0 {
                        room.queue = to_add;
                        room.set_current_track(0);
                    } else {
                        let insert_pos = ((room.current_index as usize) + 1).min(room.queue.len());
                        room.queue.splice(insert_pos..insert_pos, to_add);
                        room.set_current_track(insert_pos as i32);
                    }
                    need_cur = true;
                }
            }

            room.rev += 1;
            (result, need_cur, force_pf)
        };

        let hints = if need_current_alloc {
            inner.assign_current_and_prefetch(room_id, now, force_prefetch)
        } else {
            inner
                .recompute_prefetch(room_id, now, force_prefetch)
                .into_iter()
                .collect()
        };

        let web = {
            let room = inner.rooms.get(&room_id).unwrap();
            room.persist(db, now);
            room.to_web_state(now)
        };
        Ok((result, web, hints))
    }

    pub fn import_tracks(
        &self,
        db: &DatabaseManager,
        room_id: u16,
        items: Vec<QueueTrack>,
        replace: bool,
        play_now: bool,
    ) -> Result<(usize, WebRoomState, Vec<PrefetchHint>), VrcRoomError> {
        self.import_tracks_with_result(db, room_id, items, replace, play_now)
            .map(|(result, room, hints)| (result.accepted, room, hints))
    }

    pub(crate) fn import_tracks_with_result(
        &self,
        db: &DatabaseManager,
        room_id: u16,
        items: Vec<QueueTrack>,
        replace: bool,
        play_now: bool,
    ) -> Result<(QueueResult, WebRoomState, Vec<PrefetchHint>), VrcRoomError> {
        let now = now_unix_secs();
        let mut inner = self.inner.lock().expect("vrc room lock poisoned");
        inner.reap_expired_locked(db, now);
        if !inner.rooms.contains_key(&room_id) {
            return Err(VrcRoomError::RoomNotFound);
        }

        let (result, need_cur_alloc) = {
            let room = inner.rooms.get_mut(&room_id).unwrap();
            if replace && items.is_empty() {
                return Err(VrcRoomError::EmptyItems);
            }
            let avail = if replace {
                MAX_QUEUE_ITEMS
            } else {
                MAX_QUEUE_ITEMS.saturating_sub(room.queue.len())
            };
            let requested = items.len();
            let to_add: Vec<_> = items.into_iter().take(avail).collect();
            let count = to_add.len();
            let first_new_idx = if replace { 0 } else { room.queue.len() };
            if replace {
                room.queue = to_add;
                if room.audio_slot >= 0 {
                    room.prev_audio_slot = room.audio_slot;
                }
                if room.cover_slot >= 0 {
                    room.prev_cover_slot = room.cover_slot;
                }
                room.set_current_track(-1);
                room.audio_slot = -1;
                room.cover_slot = -1;
                room.prefetch_index = -1;
                room.prefetch_audio_slot = -1;
                room.prefetch_cover_slot = -1;
                room.prefetch_track_key = None;
            } else {
                room.queue.extend(to_add);
            }

            let need_cur = count > 0 && (play_now || room.current_index < 0);
            if need_cur {
                room.set_current_track(first_new_idx as i32);
            }

            room.rev += 1;
            (QueueResult::new(requested, count, 0), need_cur)
        };

        let hints = if need_cur_alloc {
            inner.assign_current_and_prefetch(room_id, now, None)
        } else {
            inner
                .recompute_prefetch(room_id, now, None)
                .into_iter()
                .collect()
        };

        let web = {
            let room = inner.rooms.get(&room_id).unwrap();
            room.persist(db, now);
            room.to_web_state(now)
        };
        Ok((result, web, hints))
    }

    pub fn remove_track(
        &self,
        db: &DatabaseManager,
        room_id: u16,
        index: usize,
    ) -> Result<(WebRoomState, Vec<PrefetchHint>), VrcRoomError> {
        let now = now_unix_secs();
        let mut inner = self.inner.lock().expect("vrc room lock poisoned");
        inner.reap_expired_locked(db, now);
        if !inner.rooms.contains_key(&room_id) {
            return Err(VrcRoomError::RoomNotFound);
        }

        let need_cur_alloc = {
            let room = inner.rooms.get_mut(&room_id).unwrap();
            if index >= room.queue.len() {
                return Err(VrcRoomError::InvalidIndex);
            }
            room.queue.remove(index);

            let mut need_cur = false;
            if room.queue.is_empty() {
                room.set_current_track(-1);
                need_cur = true;
            } else if room.current_index >= 0 {
                let cur = room.current_index as usize;
                if index < cur {
                    room.current_index -= 1;
                    if room.prefetch_index > index as i32 {
                        room.prefetch_index -= 1;
                    }
                } else if index == cur {
                    if index < room.queue.len() {
                        room.set_current_track(index as i32);
                    } else if room.play_mode == PLAY_MODE_SEQUENTIAL {
                        room.set_current_track(-1);
                    } else {
                        room.set_current_track(0);
                    }
                    need_cur = true;
                } else if room.prefetch_index == index as i32 {
                    room.prefetch_index = -1;
                    room.prefetch_track_key = None;
                } else if room.prefetch_index > index as i32 {
                    room.prefetch_index -= 1;
                }
            }

            room.rev += 1;
            need_cur
        };

        let hints = if need_cur_alloc {
            inner.assign_current_and_prefetch(room_id, now, None)
        } else {
            inner
                .recompute_prefetch(room_id, now, None)
                .into_iter()
                .collect()
        };

        let web = {
            let room = inner.rooms.get(&room_id).unwrap();
            room.persist(db, now);
            room.to_web_state(now)
        };
        Ok((web, hints))
    }

    pub fn move_track(
        &self,
        db: &DatabaseManager,
        room_id: u16,
        from: usize,
        to: usize,
    ) -> Result<(WebRoomState, Vec<PrefetchHint>), VrcRoomError> {
        let now = now_unix_secs();
        let mut inner = self.inner.lock().expect("vrc room lock poisoned");
        inner.reap_expired_locked(db, now);
        if !inner.rooms.contains_key(&room_id) {
            return Err(VrcRoomError::RoomNotFound);
        }

        {
            let room = inner.rooms.get_mut(&room_id).unwrap();
            if from >= room.queue.len() || to >= room.queue.len() {
                return Err(VrcRoomError::InvalidIndex);
            }
            if from == to {
                return Ok((room.to_web_state(now), Vec::new()));
            }
            let item = room.queue.remove(from);
            room.queue.insert(to, item);

            if room.current_index >= 0 {
                let cur = room.current_index as usize;
                if cur == from {
                    room.current_index = to as i32;
                } else if from < cur && cur <= to {
                    room.current_index -= 1;
                } else if to <= cur && cur < from {
                    room.current_index += 1;
                }
            }
            room.rev += 1;
        }

        let hints: Vec<PrefetchHint> = inner
            .recompute_prefetch(room_id, now, None)
            .into_iter()
            .collect();

        let web = {
            let room = inner.rooms.get(&room_id).unwrap();
            room.persist(db, now);
            room.to_web_state(now)
        };
        Ok((web, hints))
    }

    pub fn jump_track(
        &self,
        db: &DatabaseManager,
        room_id: u16,
        index: usize,
    ) -> Result<(WebRoomState, Vec<PrefetchHint>), VrcRoomError> {
        let now = now_unix_secs();
        let mut inner = self.inner.lock().expect("vrc room lock poisoned");
        inner.reap_expired_locked(db, now);
        {
            let room = inner
                .rooms
                .get_mut(&room_id)
                .ok_or(VrcRoomError::RoomNotFound)?;
            if index >= room.queue.len() {
                return Err(VrcRoomError::InvalidIndex);
            }
            room.set_current_track(index as i32);
            room.rev += 1;
        }

        let hints = inner.assign_current_and_prefetch(room_id, now, None);
        let web = {
            let room = inner.rooms.get(&room_id).unwrap();
            room.persist(db, now);
            room.to_web_state(now)
        };
        Ok((web, hints))
    }

    pub fn control_room(
        &self,
        db: &DatabaseManager,
        room_id: u16,
        action: &str,
        play_mode: Option<u8>,
    ) -> Result<(WebRoomState, Vec<PrefetchHint>), VrcRoomError> {
        let now = now_unix_secs();
        let mut inner = self.inner.lock().expect("vrc room lock poisoned");
        inner.reap_expired_locked(db, now);
        if !inner.rooms.contains_key(&room_id) {
            return Err(VrcRoomError::RoomNotFound);
        }

        let hints = match action {
            "pause" => inner.execute_action_locked(db, room_id, VrcAction::Pause, now, false)?,
            "play" => inner.execute_action_locked(db, room_id, VrcAction::Play, now, false)?,
            "toggle_pause" => {
                let room = &inner.rooms[&room_id];
                let action = if room.current_index >= 0 && !room.is_paused {
                    VrcAction::Pause
                } else {
                    VrcAction::Play
                };
                inner.execute_action_locked(db, room_id, action, now, false)?
            }
            "next" => inner.execute_action_locked(db, room_id, VrcAction::Next, now, false)?,
            "prev" => inner.execute_action_locked(db, room_id, VrcAction::Prev, now, false)?,
            "shuffle" => {
                inner.execute_action_locked(db, room_id, VrcAction::Shuffle, now, false)?
            }
            "clear" => inner.execute_action_locked(db, room_id, VrcAction::Clear, now, false)?,
            "mode" => inner.execute_action_locked(db, room_id, VrcAction::Mode, now, false)?,
            "set_mode" => {
                let mode = play_mode.ok_or(VrcRoomError::InvalidMode)?;
                if mode > 3 {
                    return Err(VrcRoomError::InvalidMode);
                }
                {
                    let room = inner.rooms.get_mut(&room_id).unwrap();
                    room.play_mode = mode;
                    room.rev += 1;
                }
                let pf: Vec<PrefetchHint> = inner
                    .recompute_prefetch(room_id, now, None)
                    .into_iter()
                    .collect();
                if let Some(room) = inner.rooms.get(&room_id) {
                    room.persist(db, now);
                }
                pf
            }
            _ => return Err(VrcRoomError::InvalidMode),
        };

        let web = inner.rooms.get(&room_id).unwrap().to_web_state(now);
        Ok((web, hints))
    }

    // ==================== Public VRC Client Endpoints ====================

    pub fn claim_room_vrc(
        &self,
        db: &DatabaseManager,
        raw_room_id: &str,
        client_ip: &str,
    ) -> Result<VrcRoomSnapshot, VrcRoomError> {
        let now = now_unix_secs();
        let mut inner = self.inner.lock().expect("vrc room lock poisoned");
        inner.reap_expired_locked(db, now);

        if inner.is_join_rate_limited(client_ip, now) {
            return Err(VrcRoomError::RateLimited);
        }

        let Some(room_id) = Self::parse_room_id(raw_room_id) else {
            inner.record_join_miss(client_ip, now);
            return Err(VrcRoomError::RoomNotFound);
        };

        let Some(room) = inner.rooms.get_mut(&room_id) else {
            inner.record_join_miss(client_ip, now);
            return Err(VrcRoomError::RoomNotFound);
        };

        if room.claimed {
            return Err(VrcRoomError::RoomClaimed);
        }
        if now > room.claim_open_until {
            return Err(VrcRoomError::ClaimExpired);
        }

        room.claimed = true;
        room.last_heartbeat = now;
        room.last_lyrics_sent_audio_slot = room.audio_slot;
        room.persist(db, now);
        Ok(room.to_vrc_snapshot(true))
    }

    pub fn poll_slot_vrc(
        &self,
        db: &DatabaseManager,
        slot: u8,
    ) -> Result<VrcRoomSnapshot, VrcRoomError> {
        let now = now_unix_secs();
        let mut inner = self.inner.lock().expect("vrc room lock poisoned");
        inner.reap_expired_locked(db, now);

        let room_id = inner.comm_slot_map[slot as usize].ok_or(VrcRoomError::SlotInactive)?;
        let room = inner
            .rooms
            .get_mut(&room_id)
            .ok_or(VrcRoomError::SlotInactive)?;
        room.last_heartbeat = now;
        let include_lyrics = if room.audio_slot >= 0
            && room.audio_slot != room.last_lyrics_sent_audio_slot
        {
            room.last_lyrics_sent_audio_slot = room.audio_slot;
            true
        } else {
            if room.audio_slot < 0 {
                room.last_lyrics_sent_audio_slot = -1;
            }
            false
        };
        db.update_vrc_room_heartbeat(room_id, now);
        Ok(room.to_vrc_snapshot(include_lyrics))
    }

    pub fn action_slot_vrc(
        &self,
        db: &DatabaseManager,
        slot: u8,
        action: VrcAction,
    ) -> Result<(VrcRoomSnapshot, Vec<PrefetchHint>), VrcRoomError> {
        let now = now_unix_secs();
        let mut inner = self.inner.lock().expect("vrc room lock poisoned");
        inner.reap_expired_locked(db, now);

        let room_id = inner.comm_slot_map[slot as usize].ok_or(VrcRoomError::SlotInactive)?;
        let was_idle = inner
            .rooms
            .get(&room_id)
            .is_some_and(|r| r.current_index < 0);
        let hints = inner.execute_action_locked(db, room_id, action, now, true)?;
        let room = inner
            .rooms
            .get_mut(&room_id)
            .ok_or(VrcRoomError::SlotInactive)?;
        let include_lyrics = match action {
            VrcAction::Pause => false,
            VrcAction::Play => was_idle && room.current_index >= 0,
            _ => true,
        };
        // Leave any new slot from a Web track change pending for the next poll.
        if include_lyrics {
            room.last_lyrics_sent_audio_slot = room.audio_slot;
        }
        let snap = room.to_vrc_snapshot(include_lyrics);
        Ok((snap, hints))
    }

    pub fn get_audio_slot(&self, slot: usize) -> Option<AudioSlotEntry> {
        if slot >= AUDIO_POOL_SIZE {
            return None;
        }
        let inner = self.inner.lock().expect("vrc room lock poisoned");
        inner.audio_slots[slot].clone()
    }

    pub fn get_cover_slot(&self, slot: usize) -> Option<CoverSlotEntry> {
        if slot >= COVER_POOL_SIZE {
            return None;
        }
        let inner = self.inner.lock().expect("vrc room lock poisoned");
        inner.cover_slots[slot].clone()
    }

    pub fn pool_status(&self, db: &DatabaseManager) -> PoolStatus {
        let now = now_unix_secs();
        let mut inner = self.inner.lock().expect("vrc room lock poisoned");
        inner.reap_expired_locked(db, now);

        let active_rooms = inner.rooms.len();
        let comm_slots_used = inner
            .comm_slot_map
            .iter()
            .filter(|s| s.is_some())
            .count();
        let audio_pinned = inner
            .collect_pinned_audio()
            .iter()
            .filter(|&&b| b)
            .count();
        let cover_pinned = inner
            .collect_pinned_cover()
            .iter()
            .filter(|&&b| b)
            .count();

        PoolStatus {
            active_rooms,
            comm_slots_used,
            comm_slots_total: COMM_SLOT_COUNT,
            audio_pool_total: AUDIO_POOL_SIZE,
            audio_pool_pinned: audio_pinned,
            cover_pool_total: COVER_POOL_SIZE,
            cover_pool_pinned: cover_pinned,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(song_id: i64) -> QueueTrack {
        serde_json::from_value(serde_json::json!({
            "song_id": song_id, "title": "Track", "artist": "Artist"
        }))
        .unwrap()
    }

    fn room_with_tracks(count: i64) -> (DatabaseManager, VrcRoomManager, WebRoomState) {
        let db = DatabaseManager::new(":memory:".into()).unwrap();
        let rooms = VrcRoomManager::new(&db);
        let (mut room, _) = rooms.create_room(&db, None, false, None).unwrap();
        if count > 0 {
            let tracks = (1..=count).map(track).collect();
            room = rooms
                .add_tracks(&db, room.room_id, AddMode::Append, tracks)
                .unwrap()
                .0;
        }
        (db, rooms, room)
    }

    #[test]
    fn action_codes_preserve_relative_jumps_and_reserve_pause_and_play() {
        use VrcAction::*;
        for (code, action) in [Next, Prev, End, Mode, Shuffle, Clear]
            .into_iter()
            .enumerate()
        {
            assert_eq!(VrcAction::from_u8(code as u8), Some(action));
        }
        for offset in 1..=MAX_VRC_JUMP_OFFSET {
            assert_eq!(VrcAction::from_u8(5 + offset as u8), Some(JumpRel(offset)));
            assert_eq!(
                VrcAction::from_u8(11 + offset as u8),
                Some(JumpRel(-offset))
            );
        }
        assert_eq!(VrcAction::from_u8(18), Some(Pause));
        assert_eq!(VrcAction::from_u8(19), Some(Play));
        assert!((20..=u8::MAX).all(|code| VrcAction::from_u8(code).is_none()));
    }

    #[test]
    fn empty_playback_controls_only_refresh_vrc_heartbeat() {
        let (db, rooms, room) = room_with_tracks(0);
        assert!(!room.is_paused);
        for action in ["pause", "play", "toggle_pause"] {
            let (web, hints) = rooms.control_room(&db, room.room_id, action, None).unwrap();
            assert!(!web.is_paused && hints.is_empty());
            assert_eq!(
                (web.rev, web.current_index, web.audio_slot),
                (room.rev, -1, -1)
            );
            assert!(!web.vrc_connected);
        }
        for action in [VrcAction::Pause, VrcAction::Play] {
            let (snap, hints) = rooms.action_slot_vrc(&db, room.comm_slot, action).unwrap();
            assert!(!snap.is_paused && !snap.include_lyrics && hints.is_empty());
            assert_eq!(
                (snap.rev, snap.current_index, snap.audio_slot),
                (room.rev, -1, -1)
            );
        }
        assert!(rooms.get_room_web(&db, room.room_id).unwrap().vrc_connected);
        assert!(db.load_active_vrc_rooms()[0].last_heartbeat > 0.0);
    }

    #[test]
    fn pause_and_resume_preserve_shuffle_slots_and_duplicate_end_guard() {
        use VrcAction::{End, Pause, Play};
        let (db, rooms, room) = room_with_tracks(4);
        let id = room.room_id;
        let slot = room.comm_slot;
        rooms
            .control_room(&db, id, "set_mode", Some(PLAY_MODE_SHUFFLE))
            .unwrap();
        let (before, _) = rooms.action_slot_vrc(&db, slot, End).unwrap();
        let end_at = rooms.inner.lock().unwrap().rooms[&id].last_end_at;
        for (action, paused, delta) in [
            (Pause, true, 1),
            (Pause, true, 1),
            (Play, false, 2),
            (Play, false, 2),
        ] {
            let (snap, hints) = rooms.action_slot_vrc(&db, slot, action).unwrap();
            assert_eq!(snap.is_paused, paused);
            assert_eq!(snap.rev, before.rev + delta);
            assert!(!snap.include_lyrics && hints.is_empty());
            assert_eq!(snap.current_index, before.current_index);
            assert_eq!(snap.audio_slot, before.audio_slot);
            assert_eq!(snap.cover_slot, before.cover_slot);
            assert_eq!(snap.prefetch_index, before.prefetch_index);
            assert_eq!(snap.prefetch_audio_slot, before.prefetch_audio_slot);
            assert_eq!(snap.prefetch_cover_slot, before.prefetch_cover_slot);

            // Replay an End inside the original guard window without a wall-clock race.
            let mut inner = rooms.inner.lock().unwrap();
            assert_eq!(inner.rooms[&id].last_end_at, end_at);
            inner
                .execute_action_locked(&db, id, End, end_at + 1.0, true)
                .unwrap();
            assert_eq!(inner.rooms[&id].rev, snap.rev);
            assert_eq!(inner.rooms[&id].is_paused, paused);
            assert_eq!(inner.rooms[&id].audio_slot, before.audio_slot);
        }
    }

    #[test]
    fn vrc_track_changes_clear_pause_on_promotion_and_reallocation() {
        use VrcAction::*;
        let (db, rooms, room) = room_with_tracks(3);
        let slot = room.comm_slot;
        for action in [Next, Prev, End, JumpRel(1), JumpRel(-1), Clear] {
            let (paused, _) = rooms.action_slot_vrc(&db, slot, Pause).unwrap();
            assert!(paused.is_paused);
            let (changed, _) = rooms.action_slot_vrc(&db, slot, action).unwrap();
            assert!(!changed.is_paused, "{action:?}");
            assert_eq!(changed.rev, paused.rev + 1);
            assert_ne!(changed.audio_slot, paused.audio_slot);
            if matches!(action, Next | End | JumpRel(1)) {
                assert_eq!(changed.audio_slot, paused.prefetch_audio_slot);
            }
        }
        let (first, _) = rooms
            .add_tracks(&db, room.room_id, AddMode::PlayNext, vec![track(4)])
            .unwrap();
        assert!(!first.is_paused);
        assert_eq!(first.current_index, 0);
    }

    #[test]
    fn sequential_end_goes_idle_and_play_starts_with_fresh_slots_and_lyrics() {
        let (db, rooms, room) = room_with_tracks(2);
        let id = room.room_id;
        let slot = room.comm_slot;
        rooms
            .control_room(&db, id, "set_mode", Some(PLAY_MODE_SEQUENTIAL))
            .unwrap();
        rooms.jump_track(&db, id, 1).unwrap();
        rooms.control_room(&db, id, "pause", None).unwrap();
        let (idle, _) = rooms.action_slot_vrc(&db, slot, VrcAction::End).unwrap();
        assert_eq!(
            (idle.current_index, idle.audio_slot, idle.cover_slot),
            (-1, -1, -1)
        );
        assert!(!idle.is_paused);
        let (unchanged, _) = rooms.control_room(&db, id, "pause", None).unwrap();
        assert_eq!(unchanged.rev, idle.rev);
        assert!(!unchanged.is_paused);
        let (started, hints) = rooms.action_slot_vrc(&db, slot, VrcAction::Play).unwrap();
        assert_eq!((started.current_index, started.prefetch_index), (0, 1));
        assert_eq!(started.rev, idle.rev + 1);
        assert!(started.audio_slot >= 0 && started.cover_slot >= 0);
        assert!(started.include_lyrics && !started.is_paused);
        assert_eq!(hints.len(), 2);
        assert!(!rooms.poll_slot_vrc(&db, slot).unwrap().include_lyrics);
    }

    #[test]
    fn pause_follows_the_current_track_through_queue_edits() {
        let (db, rooms, room) = room_with_tracks(3);
        let id = room.room_id;
        let pause = || {
            let (web, _) = rooms.control_room(&db, id, "pause", None).unwrap();
            assert!(web.is_paused);
        };
        pause();
        for mode in [AddMode::Append, AddMode::PlayNext] {
            let (web, _) = rooms.add_tracks(&db, id, mode, vec![track(4)]).unwrap();
            assert!(web.is_paused);
            assert_eq!(web.audio_slot, room.audio_slot);
        }
        let (moved, _) = rooms.move_track(&db, id, 0, 2).unwrap();
        assert!(moved.is_paused);
        for index in [0, 2] {
            let (removed, _) = rooms.remove_track(&db, id, index).unwrap();
            assert!(removed.is_paused);
            assert_eq!(removed.queue[removed.current_index as usize].song_id, 1);
        }
        let (_, appended, _) = rooms
            .import_tracks(&db, id, vec![track(5)], false, false)
            .unwrap();
        assert!(appended.is_paused);
        let (removed, _) = rooms
            .remove_track(&db, id, appended.current_index as usize)
            .unwrap();
        assert!(!removed.is_paused);
        assert_ne!(removed.audio_slot, room.audio_slot);

        pause();
        let (now, _) = rooms
            .add_tracks(&db, id, AddMode::PlayNow, vec![track(6)])
            .unwrap();
        assert!(!now.is_paused);
        pause();
        let (replay, _) = rooms
            .jump_track(&db, id, now.current_index as usize)
            .unwrap();
        assert!(!replay.is_paused);
        for (replace, play_now) in [(false, true), (true, false)] {
            pause();
            let (_, imported, _) = rooms
                .import_tracks(&db, id, vec![track(7)], replace, play_now)
                .unwrap();
            assert!(!imported.is_paused);
        }
        pause();
        let (empty, _) = rooms.remove_track(&db, id, 0).unwrap();
        assert!(!empty.is_paused && empty.queue.is_empty());
        assert_eq!(empty.current_index, -1);
    }

    #[test]
    fn binding_resets_pause_only_when_loading_a_saved_queue() {
        let (db, rooms, room) = room_with_tracks(2);
        let id = room.room_id;
        rooms.control_room(&db, id, "pause", None).unwrap();
        let (bound, _) = rooms.bind_user(&db, id, "new_user").unwrap();
        assert!(bound.is_paused);
        let (other, _) = rooms.create_room(&db, Some("other"), false, None).unwrap();
        let (added, _) = rooms
            .add_tracks(&db, other.room_id, AddMode::Append, vec![track(3)])
            .unwrap();
        assert!(!added.is_paused);
        assert!(rooms.get_room_web(&db, id).unwrap().is_paused);
        rooms
            .control_room(&db, other.room_id, "pause", None)
            .unwrap();
        let (loaded, _) = rooms.bind_user(&db, id, "other").unwrap();
        assert!(!loaded.is_paused);
        assert_eq!(loaded.queue[0].song_id, 3);
        rooms.control_room(&db, id, "pause", None).unwrap();
        let (reused, _) = rooms
            .create_room(&db, Some("other"), false, Some("higher"))
            .unwrap();
        assert!(reused.is_paused);
        let (fresh, _) = rooms.create_room(&db, Some("other"), true, None).unwrap();
        assert!(!fresh.is_paused);
        assert_ne!(fresh.session_id, reused.session_id);
        assert_eq!(fresh.queue[0].song_id, 3);
    }

    #[test]
    fn pause_and_play_leave_unpolled_web_track_pending() {
        let (db, rooms, room) = room_with_tracks(2);
        let slot = room.comm_slot;
        let first = rooms.poll_slot_vrc(&db, slot).unwrap();
        assert!(first.include_lyrics);
        rooms.jump_track(&db, room.room_id, 1).unwrap();
        for action in [VrcAction::Pause, VrcAction::Play] {
            let (snap, _) = rooms.action_slot_vrc(&db, slot, action).unwrap();
            assert!(!snap.include_lyrics);
            let inner = rooms.inner.lock().unwrap();
            assert_eq!(
                inner.rooms[&room.room_id].last_lyrics_sent_audio_slot,
                first.audio_slot
            );
        }
        let next = rooms.poll_slot_vrc(&db, slot).unwrap();
        assert!(next.include_lyrics);
        assert_eq!(next.current_song_id, 2);
        assert!(!rooms.poll_slot_vrc(&db, slot).unwrap().include_lyrics);
    }

    #[test]
    fn audio_level_preserves_shuffle_target_and_end_guard() {
        let dir = tempfile::tempdir().unwrap();
        let db = DatabaseManager::new(dir.path().join("rooms.db")).unwrap();
        let rooms = VrcRoomManager::new(&db);
        let (room, _) = rooms.create_room(&db, Some("alice"), false, None).unwrap();
        let id = room.room_id;
        let (empty, hints) = rooms.set_audio_level(&db, id, "higher").unwrap();
        assert!(hints.is_empty());
        assert_eq!(empty.audio_slot, -1);
        assert_eq!(empty.rev, room.rev + 1);

        let tracks = (1..=4).map(track).collect();
        rooms.add_tracks(&db, id, AddMode::Append, tracks).unwrap();
        rooms
            .control_room(&db, id, "set_mode", Some(PLAY_MODE_SHUFFLE))
            .unwrap();
        let (before, _) = rooms
            .action_slot_vrc(&db, room.comm_slot, VrcAction::End)
            .unwrap();
        let (after, hints) = rooms.set_audio_level(&db, id, "lossless").unwrap();
        assert_eq!(after.rev, before.rev + 1);
        assert_eq!(after.current_index, before.current_index);
        assert_eq!(after.prefetch_index, before.prefetch_index);
        assert_ne!(after.audio_slot, before.audio_slot);
        assert_eq!(hints.len(), 2);
        assert!(hints.iter().all(|hint| hint.level == "lossless"));
        let (same, hints) = rooms.set_audio_level(&db, id, "lossless").unwrap();
        assert_eq!(same.rev, after.rev);
        assert_eq!(same.audio_slot, after.audio_slot);
        assert!(hints.is_empty());

        let next_slot = {
            let inner = rooms.inner.lock().unwrap();
            let current = &inner.rooms[&id];
            assert_eq!(current.last_end_rev, Some(after.rev));
            current.prefetch_audio_slot
        };
        assert_ne!(next_slot, before.prefetch_audio_slot);
        for slot in [after.audio_slot, next_slot] {
            assert_eq!(
                rooms.get_audio_slot(slot as usize).unwrap().level,
                "lossless"
            );
        }
        let restored = VrcRoomManager::new(&db).get_room_web(&db, id).unwrap();
        assert_eq!(restored.rev, after.rev);
        assert_eq!(restored.audio_level, "lossless");
    }
}
