import contextlib
import json
import os
import sqlite3
import time
from typing import Any, Dict, Optional

from ncm import config as ncm_config

DB_FILE = ncm_config.CACHE_DB_FILE
DEFAULT_LYRICS_TTL = 7 * 24 * 60 * 60  # 7 天
DEFAULT_SONG_INFO_TTL = 24 * 60 * 60   # 24 小时


class DatabaseManager:
    def __init__(self, db_file: Optional[str] = None):
        self.db_file = db_file or ncm_config.CACHE_DB_FILE
        self._init_db()

    def _get_connection(self) -> sqlite3.Connection:
        parent = os.path.dirname(os.path.abspath(self.db_file))
        if parent:
            os.makedirs(parent, exist_ok=True)
        conn = sqlite3.connect(self.db_file, timeout=5.0)
        conn.execute("PRAGMA busy_timeout=5000")
        return conn

    def _init_db(self) -> None:
        """初始化数据库表并启用 WAL 模式"""
        try:
            with contextlib.closing(self._get_connection()) as conn:
                with conn:
                    conn.execute("PRAGMA journal_mode=WAL")
                    conn.execute("PRAGMA synchronous=NORMAL")
                    conn.execute("PRAGMA busy_timeout=5000")

                    # 歌词缓存表（统一 /play/vrc 与 /lyric 结构）
                    conn.execute(
                        """
                        CREATE TABLE IF NOT EXISTS lyrics_cache (
                            song_id INTEGER PRIMARY KEY,
                            data TEXT,
                            updated_at REAL
                        )
                        """
                    )

                    # 歌曲详情缓存表（供 /play/vrc 与 /play/vrc/cover 复用）
                    conn.execute(
                        """
                        CREATE TABLE IF NOT EXISTS song_info_cache (
                            song_id INTEGER PRIMARY KEY,
                            data TEXT,
                            updated_at REAL
                        )
                        """
                    )
        except sqlite3.Error as e:
            print(f"❌ [Cache] 初始化 SQLite 失败: {e}")

    @staticmethod
    def _has_non_empty_lyrics(data: Any) -> bool:
        """检查歌词数据结构是否包含非空歌词内容，避免永久缓存空歌词"""
        if not isinstance(data, dict) or data.get("code") != 200:
            return False
        lyrics_data = (data.get("data") or {}).get("lyrics") or {}
        if not isinstance(lyrics_data, dict):
            return False
        lrc = lyrics_data.get("lrc") or {}
        yrc = lyrics_data.get("yrc") or {}
        lrc_text = lrc.get("lyric") if isinstance(lrc, dict) else None
        yrc_text = yrc.get("lyric") if isinstance(yrc, dict) else None
        return bool((isinstance(lrc_text, str) and lrc_text.strip()) or (isinstance(yrc_text, str) and yrc_text.strip()))

    def get_lyrics(self, song_id: int, ttl: int = DEFAULT_LYRICS_TTL) -> Optional[Dict[str, Any]]:
        """获取缓存的歌词（支持 TTL 过期与空歌词过滤）"""
        try:
            with contextlib.closing(self._get_connection()) as conn:
                cursor = conn.execute(
                    "SELECT data, updated_at FROM lyrics_cache WHERE song_id = ?",
                    (int(song_id),),
                )
                row = cursor.fetchone()
        except sqlite3.Error as e:
            print(f"⚠️ [Cache] 读取歌词缓存失败 ID:{song_id}: {e}")
            return None

        if not row:
            return None

        raw_data, updated_at = row
        if ttl > 0 and updated_at is not None and (time.time() - float(updated_at)) > ttl:
            return None

        try:
            parsed = json.loads(raw_data)
            if not self._has_non_empty_lyrics(parsed):
                return None
            return parsed
        except Exception:
            return None

    def save_lyrics(self, song_id: int, data: Dict[str, Any]) -> bool:
        """保存歌词到缓存（不持久化空歌词）"""
        if not self._has_non_empty_lyrics(data):
            return False

        now = time.time()
        json_str = json.dumps(data, ensure_ascii=False)
        try:
            with contextlib.closing(self._get_connection()) as conn:
                with conn:
                    conn.execute(
                        """
                        INSERT OR REPLACE INTO lyrics_cache (song_id, data, updated_at)
                        VALUES (?, ?, ?)
                        """,
                        (int(song_id), json_str, now),
                    )
            print(f"💾 [Cache] 歌词已缓存 ID: {song_id}")
            return True
        except sqlite3.Error as e:
            print(f"⚠️ [Cache] 保存歌词缓存失败 ID:{song_id}: {e}")
            return False

    def get_song_info(self, song_id: int, ttl: int = DEFAULT_SONG_INFO_TTL) -> Optional[Dict[str, Any]]:
        """获取缓存的歌曲详情"""
        try:
            with contextlib.closing(self._get_connection()) as conn:
                cursor = conn.execute(
                    "SELECT data, updated_at FROM song_info_cache WHERE song_id = ?",
                    (int(song_id),),
                )
                row = cursor.fetchone()
        except sqlite3.Error as e:
            print(f"⚠️ [Cache] 读取歌曲详情缓存失败 ID:{song_id}: {e}")
            return None

        if not row:
            return None

        raw_data, updated_at = row
        if ttl > 0 and updated_at is not None and (time.time() - float(updated_at)) > ttl:
            return None

        try:
            parsed = json.loads(raw_data)
            if isinstance(parsed, dict) and parsed.get("songs"):
                return parsed
            return None
        except Exception:
            return None

    def save_song_info(self, song_id: int, data: Dict[str, Any]) -> bool:
        """保存歌曲详情到缓存"""
        if not isinstance(data, dict) or data.get("code") != 200 or not data.get("songs"):
            return False

        now = time.time()
        json_str = json.dumps(data, ensure_ascii=False)
        try:
            with contextlib.closing(self._get_connection()) as conn:
                with conn:
                    conn.execute(
                        """
                        INSERT OR REPLACE INTO song_info_cache (song_id, data, updated_at)
                        VALUES (?, ?, ?)
                        """,
                        (int(song_id), json_str, now),
                    )
            return True
        except sqlite3.Error as e:
            print(f"⚠️ [Cache] 保存歌曲详情缓存失败 ID:{song_id}: {e}")
            return False


# 全局实例
db = DatabaseManager()
