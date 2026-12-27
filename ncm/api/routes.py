import asyncio
import base64
from collections import deque
from concurrent.futures import Executor, ThreadPoolExecutor
from datetime import datetime
from io import BytesIO
import os
import re
import shutil
import threading
import time
from typing import Any, Deque, Dict, Optional, Tuple
from urllib.parse import parse_qsl, urlencode, urlparse

from fastapi import APIRouter, BackgroundTasks, Depends, HTTPException, Query, Request, Response
from fastapi.responses import FileResponse, HTMLResponse, JSONResponse, RedirectResponse, StreamingResponse
import requests

from core.bili import BiliLogin, BiliVideo
from core.bili_cookie import BiliCookieManager
from ncm import config as ncm_config
from ncm.api.web_ui import STATIC_DIR, get_login_page_html, get_web_ui_html
from ncm.core.login import LoginProtocol
from ncm.core.lyrics import process_lyrics_matching
from ncm.core.music import UserInteractive
from ncm.core.video import VideoGenerator
from ncm.utils.access_password import AccessPasswordManager
from ncm.utils.cookie import CookieManager, load_cookie, save_cookie
from ncm.utils.database import db

router = APIRouter()
login_handler: Optional[LoginProtocol] = None
bili_login_handler: Optional[BiliLogin] = None
bili_video_handler: Optional[BiliVideo] = None

STATIC_FILES_DIR = STATIC_DIR

SESSION_COOKIE_NAME = "access_token"
LEGACY_COOKIE_NAME = "access_password"

# ==================== 内存状态缓存（线程安全 + 上限 + TTL） ====================
MAX_CACHE_ENTRIES = 10_000
IP_SESSION_TTL = 600          # 10 分钟
USER_BINDING_TTL = 24 * 3600  # 24 小时

_user_binding_lock = threading.Lock()
# 格式: {"user": {"id": 123, "mv": True, "time": 1700000000.0}}
user_id_bindings: Dict[str, Dict[str, Any]] = {}

_ip_session_lock = threading.Lock()
# 格式: {"1.2.3.4": {"id": 123456, "time": 1700000000.0}}
ip_session_cache: Dict[str, Dict[str, Any]] = {}

# VRChat / 移动端 / 播放器 User-Agent 关键词
PLAYER_UA_KEYWORDS = (
    "nsplayer",
    "wmfsdk",
    "lav",
    "lavf",
    "altstream",
    "unityvideo",
    "exoplayer",
    "avpro",
    "vlc",
    "stagefright",
    "ffmpeg",
    "yt-dlp",
    "gstreamer",
    "mpv",
    "applecoremedia",
)

# 带签名/鉴权参数的查询键，命中时不附加 _t 防缓存参数
SIGNATURE_QUERY_KEYS = frozenset({
    "sign",
    "sig",
    "signature",
    "token",
    "expires",
    "expire",
    "auth_key",
    "wssecret",
    "wstime",
    "x-amz-signature",
    "x-oss-signature",
    "x-cos-signature",
    "key",
    "e",
    "h",
})

BVID_PATTERN = re.compile(r"\b(BV[0-9A-Za-z]{10})\b")
B23_SHORT_URL_PATTERN = re.compile(r"(?:https?://)?(?:www\.)?b23\.tv/[0-9A-Za-z]+", re.IGNORECASE)


# ==================== 内存限流器 ====================
class InMemoryRateLimiter:
    """线程安全的滑动窗口 IP 限流器"""

    def __init__(self, max_keys: int = 10_000):
        self._lock = threading.Lock()
        self._records: Dict[Tuple[str, str], Deque[float]] = {}
        self._max_keys = max_keys

    def allow(self, scope: str, key: str, limit: int, window_seconds: int) -> bool:
        now = time.time()
        cutoff = now - window_seconds
        bucket_key = (scope, key)
        with self._lock:
            if len(self._records) > self._max_keys:
                # 清理过期空桶或最旧桶
                for k in list(self._records.keys()):
                    dq = self._records[k]
                    while dq and dq[0] <= cutoff:
                        dq.popleft()
                    if not dq:
                        del self._records[k]
                if len(self._records) > self._max_keys:
                    for k in list(self._records.keys())[: len(self._records) - self._max_keys]:
                        del self._records[k]

            dq = self._records.setdefault(bucket_key, deque())
            while dq and dq[0] <= cutoff:
                dq.popleft()
            if len(dq) >= limit:
                return False
            dq.append(now)
            return True

    def reset(self) -> None:
        with self._lock:
            self._records.clear()


rate_limiter = InMemoryRateLimiter()


# ==================== 有界线程池管理器 ====================
class BoundedVideoExecutor(Executor):
    """有界线程池封装（替代失控的动态换池实现）"""

    def __init__(self, max_workers: Optional[int] = None):
        self.max_workers = max(1, max_workers or ncm_config.VIDEO_MAX_WORKERS)
        self._executor = ThreadPoolExecutor(max_workers=self.max_workers, thread_name_prefix="VideoGen")
        self._lock = threading.Lock()
        self._active_tasks = 0
        self._total_submitted = 0
        self._last_activity_time = datetime.now()

    def submit(self, fn, *args, **kwargs):
        with self._lock:
            self._active_tasks += 1
            self._total_submitted += 1
            self._last_activity_time = datetime.now()

        def wrapped():
            try:
                return fn(*args, **kwargs)
            finally:
                with self._lock:
                    self._active_tasks -= 1
                    self._last_activity_time = datetime.now()

        return self._executor.submit(wrapped)

    def get_status(self) -> Dict[str, Any]:
        with self._lock:
            idle_seconds = (datetime.now() - self._last_activity_time).total_seconds()
            return {
                "max_workers": self.max_workers,
                "active_tasks": self._active_tasks,
                "total_submitted": self._total_submitted,
                "idle_seconds": round(idle_seconds, 2),
            }

    def shutdown(self, wait: bool = True, *, cancel_futures: bool = False):
        self._executor.shutdown(wait=wait, cancel_futures=cancel_futures)


video_executor = BoundedVideoExecutor()


def init_login_handler():
    global login_handler, bili_login_handler, bili_video_handler
    login_handler = LoginProtocol()
    bili_login_handler = BiliLogin()
    bili_video_handler = BiliVideo()


def _ensure_login_handler() -> LoginProtocol:
    global login_handler
    if login_handler is None:
        login_handler = LoginProtocol()
    return login_handler


def _ensure_bili_login_handler() -> BiliLogin:
    global bili_login_handler
    if bili_login_handler is None:
        bili_login_handler = BiliLogin()
    return bili_login_handler


def _ensure_bili_video_handler() -> BiliVideo:
    global bili_video_handler
    if bili_video_handler is None:
        bili_video_handler = BiliVideo()
    return bili_video_handler


# ==================== 通用安全与校验工具 ====================
def get_real_ip(request: Request) -> str:
    """统一的 IP 提取逻辑，防止 request.client 为 None 崩溃"""
    headers = request.headers
    cf_ip = headers.get("cf-connecting-ip")
    if cf_ip and cf_ip.strip():
        return cf_ip.strip()[:64]
    xff = headers.get("x-forwarded-for")
    if xff and xff.strip():
        return xff.split(",")[0].strip()[:64]
    if request.client and request.client.host:
        return request.client.host
    return "unknown"


def _is_cookie_secure(request: Request) -> bool:
    cfg = ncm_config.NCM_COOKIE_SECURE
    if cfg in ("1", "true", "yes"):
        return True
    if cfg in ("0", "false", "no"):
        return False
    forwarded_proto = request.headers.get("x-forwarded-proto", "").split(",")[0].strip().lower()
    return request.url.scheme == "https" or forwarded_proto == "https"


def _extract_session_token(request: Request) -> Optional[str]:
    """从 Authorization Header / Query(access_token, access_hash) / Cookie 提取会话令牌"""
    auth_header = request.headers.get("authorization", "")
    if auth_header.lower().startswith("bearer "):
        tok = auth_header[7:].strip()
        if tok:
            return tok

    query_tok = request.query_params.get("access_token") or request.query_params.get("access_hash")
    if query_tok:
        return query_tok.strip()

    cookie_tok = request.cookies.get(SESSION_COOKIE_NAME) or request.cookies.get(LEGACY_COOKIE_NAME)
    if cookie_tok:
        return cookie_tok.strip()

    return None


def verify_access_session(request: Request) -> bool:
    token = _extract_session_token(request)
    return AccessPasswordManager.verify_session(token)


async def require_admin(request: Request) -> str:
    """管理接口强制鉴权依赖"""
    token = _extract_session_token(request)
    if not token or not AccessPasswordManager.verify_session(token):
        raise HTTPException(status_code=401, detail="未授权，请先登录")
    return token


def validate_level(level: str) -> str:
    if level not in ncm_config.ALLOWED_AUDIO_LEVELS:
        raise HTTPException(
            status_code=400,
            detail=f"无效的音质等级 '{level}'，允许值: {', '.join(sorted(ncm_config.ALLOWED_AUDIO_LEVELS))}",
        )
    return level


def validate_gpu_device(gpu_device: Optional[str]) -> Optional[str]:
    if gpu_device is None or gpu_device == "":
        return None
    if not ncm_config.GPU_DEVICE_PATTERN.match(gpu_device):
        raise HTTPException(status_code=400, detail="非法的 gpu_device 参数，必须符合 /dev/dri/renderD<数字>")
    return gpu_device


async def _extract_body_fields(request: Request, *fields: str) -> Dict[str, Optional[str]]:
    """同时支持 JSON Body 与 Form Body（拒绝从 URL Query 读取敏感凭据）"""
    content_type = (request.headers.get("content-type") or "").lower()
    data: Dict[str, Any] = {}
    if "application/json" in content_type:
        try:
            parsed = await request.json()
            if isinstance(parsed, dict):
                data = parsed
        except Exception:
            raise HTTPException(status_code=400, detail="无效的 JSON 请求体")
    else:
        try:
            form = await request.form()
            data = dict(form)
        except Exception:
            raise HTTPException(status_code=400, detail="无效的表单请求体")

    result: Dict[str, Optional[str]] = {}
    for field in fields:
        val = data.get(field)
        result[field] = str(val) if val is not None else None
    return result


def create_json_response(content: Any, status_code: int = 200) -> JSONResponse:
    response = JSONResponse(content=content, status_code=status_code)
    if "content-length" in response.headers:
        del response.headers["content-length"]
    return response


# ==================== 线程安全缓存操作 ====================
def _prune_timed_dict(store: Dict[str, Dict[str, Any]], ttl: int) -> None:
    now = time.time()
    expired = [k for k, v in store.items() if now - float(v.get("time", 0)) > ttl]
    for k in expired:
        del store[k]
    if len(store) > MAX_CACHE_ENTRIES:
        oldest = sorted(store.items(), key=lambda kv: float(kv[1].get("time", 0)))
        for k, _ in oldest[: len(store) - MAX_CACHE_ENTRIES]:
            del store[k]


def set_ip_session(client_ip: str, song_id: int) -> None:
    with _ip_session_lock:
        _prune_timed_dict(ip_session_cache, IP_SESSION_TTL)
        ip_session_cache[client_ip] = {"id": int(song_id), "time": time.time()}


def clear_ip_session(client_ip: str) -> None:
    with _ip_session_lock:
        ip_session_cache.pop(client_ip, None)


def get_song_id_by_ip(request: Request) -> Optional[int]:
    client_ip = get_real_ip(request)
    with _ip_session_lock:
        session = ip_session_cache.get(client_ip)
        if not session:
            return None
        if time.time() - float(session.get("time", 0)) > IP_SESSION_TTL:
            ip_session_cache.pop(client_ip, None)
            return None
        return session.get("id")


def set_user_binding_record(user: str, song_id: Any, mv: bool) -> None:
    with _user_binding_lock:
        _prune_timed_dict(user_id_bindings, USER_BINDING_TTL)
        user_id_bindings[user] = {"id": song_id, "mv": bool(mv), "time": time.time()}


def get_user_binding_record(user: str) -> Optional[Dict[str, Any]]:
    with _user_binding_lock:
        rec = user_id_bindings.get(user)
        if not rec:
            return None
        if time.time() - float(rec.get("time", 0)) > USER_BINDING_TTL:
            user_id_bindings.pop(user, None)
            return None
        return dict(rec)


def delete_user_binding_record(user: str) -> bool:
    with _user_binding_lock:
        return user_id_bindings.pop(user, None) is not None


# ==================== 异步重试与上游数据封装 ====================
async def async_retry_request(func, *args, max_retries: int = 3, timeout: int = 10, **kwargs):
    """非阻塞重试包装器：使用 asyncio.to_thread 与 asyncio.sleep"""
    last_error = None
    for attempt in range(max_retries):
        try:
            if attempt > 0:
                wait_time = min(2 ** attempt, 5)
                await asyncio.sleep(wait_time)

            call_kwargs = dict(kwargs)
            if func in (requests.get, requests.post, requests.head):
                call_kwargs.setdefault("timeout", timeout)

            return await asyncio.to_thread(func, *args, **call_kwargs)
        except (requests.Timeout, requests.ConnectionError, requests.RequestException) as e:
            last_error = e
            print(f"⚠️ 请求失败 (尝试 {attempt + 1}/{max_retries}): {type(e).__name__} - {str(e)[:100]}")
            if attempt == max_retries - 1:
                raise RuntimeError(f"请求失败，已重试 {max_retries} 次: {last_error}") from e
        except Exception:
            raise


def extract_song_id_from_url(url_or_id: str) -> str:
    """从网易云音乐链接或纯数字 ID 提取歌曲 ID"""
    if not url_or_id:
        return ""
    raw = url_or_id.strip()
    if raw.isdigit():
        return raw

    try:
        match = re.search(r"[?&]id=(\d+)", raw)
        if match:
            return match.group(1)

        path_match = re.search(r"/song/(\d+)", raw)
        if path_match:
            return path_match.group(1)

        if "://" in raw or raw.startswith("music.163.com"):
            normalized = raw if raw.startswith("http") else f"https://{raw}"
            normalized = normalized.replace("/#/", "/")
            parsed = urlparse(normalized)
            for k, v in parse_qsl(parsed.query):
                if k == "id" and v.isdigit():
                    return v
    except Exception as e:
        print(f"⚠️ [URL解析] 解析失败: {e}")

    return raw


def _resolve_b23_short_url(short_url: str) -> Optional[str]:
    """安全解析 b23.tv 短链（严格白名单防 SSRF）"""
    normalized = short_url if short_url.lower().startswith(("http://", "https://")) else f"https://{short_url}"
    parsed = urlparse(normalized)
    if (parsed.hostname or "").lower() not in ("b23.tv", "www.b23.tv"):
        return None
    try:
        resp = requests.get(
            normalized,
            allow_redirects=False,
            timeout=5,
            headers={"User-Agent": "Mozilla/5.0"},
        )
        location = resp.headers.get("location") or ""
        if location:
            match = BVID_PATTERN.search(location)
            if match:
                return match.group(1)
    except Exception as e:
        print(f"⚠️ [B站短链] 解析失败: {e}")
    return None


async def detect_bvid_async(raw_input: Optional[str]) -> Tuple[bool, Optional[str]]:
    """
    识别输入是否为 B站视频请求。
    返回 (is_bili_intent, valid_bvid_or_none)
    """
    if not raw_input or not raw_input.strip():
        return False, None

    text = raw_input.strip()
    lower = text.lower()

    # 直接匹配合法 BV 号（纯 BV 号或完整 bilibili.com/video/BV... 链接）
    bv_match = BVID_PATTERN.search(text)
    if bv_match:
        return True, bv_match.group(1)

    # b23.tv 短链解析
    b23_match = B23_SHORT_URL_PATTERN.search(text)
    if b23_match:
        resolved = await asyncio.to_thread(_resolve_b23_short_url, b23_match.group(0))
        return True, resolved

    # 看起来是 B 站链接或 BV 前缀，但格式非法
    if "bilibili.com" in lower or "b23.tv" in lower or lower.startswith("bv"):
        return True, None

    return False, None


def _append_cache_buster_if_safe(url: str) -> str:
    """仅当直链不含签名校验参数时追加 _t 防缓存时间戳"""
    if not url:
        return url
    try:
        parsed = urlparse(url)
        query_keys = {k.lower() for k, _ in parse_qsl(parsed.query, keep_blank_values=True)}
        if query_keys & SIGNATURE_QUERY_KEYS:
            return url
    except Exception:
        return url

    separator = "&" if "?" in url else "?"
    return f"{url}{separator}_t={int(time.time())}"


async def get_song_detail_cached_async(song_id: int) -> Optional[Dict[str, Any]]:
    """优先读 SQLite song_info_cache，未命中时请求上游并回填"""
    cached = await asyncio.to_thread(db.get_song_info, song_id)
    if cached:
        return cached

    detail = await asyncio.to_thread(UserInteractive.getSongDetail, str(song_id))
    if isinstance(detail, dict) and detail.get("code") == 200 and detail.get("songs"):
        await asyncio.to_thread(db.save_song_info, song_id, detail)
    return detail


def _normalize_lyrics_payload(raw_data: Dict[str, Any]) -> Optional[Dict[str, Any]]:
    """
    将外部歌词 API 或本地 NeteaseCloudMusicApi /lyric 返回值统一为标准结构：
    {"code": 200, "data": {"lyrics": {"lrc": ..., "tlyric": ..., "yrc": ..., "processed": ...}}}
    """
    if not isinstance(raw_data, dict) or raw_data.get("code") != 200:
        return None

    if isinstance(raw_data.get("data"), dict) and isinstance(raw_data["data"].get("lyrics"), dict):
        lyrics_obj = dict(raw_data["data"]["lyrics"])
        normalized = dict(raw_data)
        normalized["data"] = dict(raw_data["data"])
        normalized["data"]["lyrics"] = lyrics_obj
    else:
        # 本地 NeteaseCloudMusicApi /lyric 返回格式: {code: 200, lrc: {lyric: ...}, tlyric: {...}, yrc: {...}}
        lyrics_obj = {}
        for key in ("lrc", "tlyric", "klyric", "romalrc", "yrc", "ytlrc"):
            if key in raw_data and isinstance(raw_data[key], dict):
                lyrics_obj[key] = raw_data[key]
        normalized = {"code": 200, "data": {"lyrics": lyrics_obj}}

    yrc = lyrics_obj.get("yrc")
    tlyric = lyrics_obj.get("tlyric")
    if (
        isinstance(yrc, dict)
        and isinstance(yrc.get("lyric"), str)
        and yrc["lyric"].strip()
        and isinstance(tlyric, dict)
        and isinstance(tlyric.get("lyric"), str)
        and tlyric["lyric"].strip()
        and "processed" not in lyrics_obj
    ):
        lyrics_obj["processed"] = process_lyrics_matching(yrc["lyric"], tlyric["lyric"])

    return normalized


async def fetch_lyrics_payload_async(song_id: int, max_retries: int = 2, timeout: int = 8) -> Tuple[bool, Optional[Dict[str, Any]], Optional[str]]:
    """
    异步获取统一格式歌词数据：
    1. 查 SQLite 缓存（含 TTL 与非空校验）
    2. 请求主源 lyrics.0061226.xyz（非阻塞退避重试）
    3. 失败或无有效歌词时自动回退本地 NeteaseCloudMusicApi ({API_BASE_URL}lyric)
    """
    cached = await asyncio.to_thread(db.get_lyrics, song_id)
    if cached:
        print(f"💾 [Cache] 命中歌词缓存 ID: {song_id}")
        return True, cached, None

    last_error: Optional[str] = None

    # 1. 主源：lyrics.0061226.xyz
    for attempt in range(max_retries):
        try:
            if attempt > 0:
                await asyncio.sleep(min(2 ** attempt, 4))
            resp = await asyncio.to_thread(
                requests.get,
                "https://lyrics.0061226.xyz/api/lyric",
                params={"id": song_id},
                timeout=timeout,
            )
            data = resp.json()
            normalized = _normalize_lyrics_payload(data)
            if normalized and db._has_non_empty_lyrics(normalized):
                await asyncio.to_thread(db.save_lyrics, song_id, normalized)
                return True, normalized, None
            if normalized:
                # 合法 200 但空歌词，继续尝试本地回退源
                last_error = "主源歌词内容为空"
                break
            last_error = f"主源返回 code={data.get('code')}"
        except Exception as e:
            last_error = f"主源请求失败: {e}"
            print(f"⚠️ [歌词] {last_error} ID:{song_id} (尝试 {attempt + 1}/{max_retries})")

    # 2. 降级回退：本地 NeteaseCloudMusicApi /lyric
    try:
        local_resp = await asyncio.to_thread(
            requests.get,
            f"{ncm_config.API_BASE_URL}lyric",
            params={"id": song_id},
            timeout=timeout,
        )
        local_data = local_resp.json()
        normalized = _normalize_lyrics_payload(local_data)
        if normalized:
            if db._has_non_empty_lyrics(normalized):
                await asyncio.to_thread(db.save_lyrics, song_id, normalized)
            return True, normalized, None
        last_error = f"本地回退源返回 code={local_data.get('code')}"
    except Exception as e:
        last_error = f"{last_error or ''}; 本地回退源失败: {e}".strip("; ")
        print(f"⚠️ [歌词] 本地回退源请求失败 ID:{song_id}: {e}")

    return False, None, last_error


async def fetch_lyrics_for_vrc_async(song_id: int) -> Tuple[bool, str, str, Optional[str]]:
    """为 /play/vrc 提取非空字符串格式的原文与翻译歌词"""
    ok, payload, err = await fetch_lyrics_payload_async(song_id, max_retries=2, timeout=8)
    if not ok or not payload:
        return False, f"[00:00.00] 歌词加载失败 ID:{song_id}", "", err

    lyrics_data = (payload.get("data") or {}).get("lyrics") or {}
    lrc = lyrics_data.get("lrc") or {}
    tlyric = lyrics_data.get("tlyric") or {}

    lrc_text = lrc.get("lyric") if isinstance(lrc, dict) else None
    trans_text = tlyric.get("lyric") if isinstance(tlyric, dict) else None

    final_lrc = str(lrc_text) if isinstance(lrc_text, str) and lrc_text.strip() else "暂无歌词"
    final_trans = str(trans_text) if isinstance(trans_text, str) else ""
    return True, final_lrc, final_trans, None


# ==================== 管理与鉴权端点 ====================
@router.get("/threadpool/status")
async def get_threadpool_status(_token: str = Depends(require_admin)):
    """获取线程池状态信息（需要管理员鉴权）"""
    return create_json_response({
        "code": 200,
        "message": "线程池状态获取成功",
        "data": video_executor.get_status(),
    })


@router.get("/")
async def root(request: Request):
    """返回可视化 Web 界面（需要有效会话令牌）"""
    if not verify_access_session(request):
        return HTMLResponse(content=get_login_page_html())
    return HTMLResponse(content=get_web_ui_html())


@router.post("/auth/verify")
async def verify_password(request: Request):
    """验证访问密码并签发独立随机 Session Token（受 IP 限流保护）"""
    client_ip = get_real_ip(request)
    if not rate_limiter.allow("auth_verify", client_ip, limit=10, window_seconds=60):
        return create_json_response({"code": 429, "message": "尝试过于频繁，请稍后再试"}, 429)

    body = await _extract_body_fields(request, "password")
    password = (body.get("password") or "").strip()
    if not password:
        return create_json_response({"code": 400, "message": "请输入密码"}, 400)

    is_valid = await asyncio.to_thread(AccessPasswordManager.verify_password, password)
    if not is_valid:
        return create_json_response({"code": 401, "message": "密码错误"}, 401)

    token = AccessPasswordManager.create_session()
    response = create_json_response({
        "code": 200,
        "message": "验证成功",
        "token": token,
    })
    response.set_cookie(
        key=SESSION_COOKIE_NAME,
        value=token,
        max_age=ncm_config.SESSION_TTL_SECONDS,
        httponly=True,
        samesite="lax",
        secure=_is_cookie_secure(request),
    )
    # 清除旧版遗留 Cookie 名
    response.delete_cookie(key=LEGACY_COOKIE_NAME, path="/")
    return response


@router.post("/auth/logout")
async def auth_logout(request: Request):
    """吊销当前 Session Token 并清除 HttpOnly Cookie"""
    token = _extract_session_token(request)
    if token:
        AccessPasswordManager.revoke_session(token)

    response = create_json_response({"code": 200, "message": "已退出登录"})
    response.delete_cookie(key=SESSION_COOKIE_NAME, path="/")
    response.delete_cookie(key=LEGACY_COOKIE_NAME, path="/")
    return response


@router.post("/auth/change-password")
async def change_password(request: Request):
    """修改访问密码（校验旧密码、受 IP 限流、吊销全部历史会话）"""
    client_ip = get_real_ip(request)
    if not rate_limiter.allow("auth_change_password", client_ip, limit=5, window_seconds=60):
        return create_json_response({"code": 429, "message": "请求过于频繁，请稍后再试"}, 429)

    body = await _extract_body_fields(request, "current_password", "new_password")
    current_password = (body.get("current_password") or "").strip()
    new_password = (body.get("new_password") or "").strip()

    is_valid = await asyncio.to_thread(AccessPasswordManager.verify_password, current_password)
    if not is_valid:
        return create_json_response({"code": 403, "message": "当前密码错误"}, 403)

    if len(new_password) < 6:
        return create_json_response({"code": 400, "message": "新密码长度至少6位"}, 400)

    updated = await asyncio.to_thread(AccessPasswordManager.update_password, new_password)
    if not updated:
        return create_json_response({"code": 500, "message": "密码修改失败"}, 500)

    response = create_json_response({
        "code": 200,
        "message": "密码修改成功，请使用新密码重新登录",
    })
    response.delete_cookie(key=SESSION_COOKIE_NAME, path="/")
    response.delete_cookie(key=LEGACY_COOKIE_NAME, path="/")
    return response


@router.get("/auth/check")
async def check_auth(request: Request):
    """检查当前会话令牌是否有效"""
    if verify_access_session(request):
        return create_json_response({"code": 200, "message": "已授权", "authorized": True})
    return create_json_response({"code": 401, "message": "未授权", "authorized": False}, 401)


@router.get("/api")
async def api_info():
    payload: Dict[str, Any] = {"message": "NCM API Service is running"}
    if ncm_config.DEV_MODE:
        payload["docs"] = "/docs"
    return create_json_response(payload)


@router.get("/favicon.ico")
async def favicon():
    return Response(status_code=204)


# ==================== 网易云账号管理端点（全部强制管理员鉴权） ====================
@router.get("/login/qr/key")
async def get_qr_key(_token: str = Depends(require_admin)):
    """获取扫码登录所需的 Key"""
    try:
        handler = _ensure_login_handler()
        key = await asyncio.to_thread(handler.getQRKey)
        return create_json_response({"code": 200, "unikey": key})
    except Exception as e:
        raise HTTPException(status_code=500, detail=str(e))


@router.get("/login/qr/create")
async def create_qr_code(key: str, _token: str = Depends(require_admin)):
    """根据 Key 生成二维码 (base64)"""
    try:
        handler = _ensure_login_handler()
        qrimg = await asyncio.to_thread(handler.getQRCode, key)
        return create_json_response({"code": 200, "qrimg": qrimg})
    except Exception as e:
        raise HTTPException(status_code=500, detail=str(e))


@router.get("/login/qr/check")
async def check_qr_status(key: str, _token: str = Depends(require_admin)):
    """检查扫码状态（不回显明文 Cookie）"""
    try:
        handler = _ensure_login_handler()
        data = await asyncio.to_thread(handler.checkQRStatus, key)
        if isinstance(data, dict) and data.get("code") == 803:
            cookie = data.get("cookie")
            if cookie:
                await asyncio.to_thread(save_cookie, cookie)
                await asyncio.to_thread(CookieManager.refresh_cache)
                print("✅ 用户登录成功，Cookie 已保存并同步到所有线程")
            sanitized = {k: v for k, v in data.items() if k != "cookie"}
            sanitized["has_cookie"] = bool(cookie)
            return create_json_response(sanitized)
        return create_json_response(data)
    except Exception as e:
        raise HTTPException(status_code=500, detail=str(e))


@router.get("/user/info")
async def get_user_info(_token: str = Depends(require_admin)):
    """获取当前登录用户信息"""
    cookie = await asyncio.to_thread(load_cookie)
    if not cookie:
        raise HTTPException(status_code=401, detail="未登录")
    data = await asyncio.to_thread(UserInteractive.getUserAccount, cookie)
    if not data:
        raise HTTPException(status_code=401, detail="未登录或 Cookie 已失效")
    return create_json_response(data)


@router.post("/logout")
async def logout(_token: str = Depends(require_admin)):
    """退出网易云登录（改为 POST 并同时清理磁盘和内存 Cookie 缓存）"""
    handler = _ensure_login_handler()
    result = await asyncio.to_thread(handler.Logout)
    return create_json_response(result)


@router.post("/login/sms/send")
async def send_sms_code(request: Request, _token: str = Depends(require_admin)):
    """发送短信验证码（仅接受 Form/JSON Body，受 IP 限流保护）"""
    client_ip = get_real_ip(request)
    if not rate_limiter.allow("sms_send", client_ip, limit=3, window_seconds=60):
        return create_json_response({"code": 429, "message": "短信发送过于频繁，请稍后再试"}, 429)

    body = await _extract_body_fields(request, "phone")
    phone = (body.get("phone") or "").strip()
    if not phone:
        raise HTTPException(status_code=400, detail="必须通过请求体提供 phone")

    try:
        handler = _ensure_login_handler()
        result = await asyncio.to_thread(handler.sendSMS, phone)
        return create_json_response(result)
    except Exception as e:
        raise HTTPException(status_code=500, detail=str(e))


@router.post("/login/sms/verify")
async def verify_sms_login(request: Request, _token: str = Depends(require_admin)):
    """短信验证码登录（仅接受 Form/JSON Body，不回显明文 Cookie）"""
    body = await _extract_body_fields(request, "phone", "captcha")
    phone = (body.get("phone") or "").strip()
    captcha = (body.get("captcha") or "").strip()
    if not phone or not captcha:
        raise HTTPException(status_code=400, detail="必须通过请求体提供 phone 与 captcha")

    try:
        handler = _ensure_login_handler()
        result = await asyncio.to_thread(handler.verifySMS, phone, captcha)
        if isinstance(result, dict) and result.get("code") == 200:
            cookie = result.get("cookie")
            if cookie:
                await asyncio.to_thread(save_cookie, cookie)
                await asyncio.to_thread(CookieManager.refresh_cache)
                print("✅ 用户通过短信登录成功，Cookie 已同步")
                return create_json_response({"code": 200, "message": "登录成功", "has_cookie": True})
        if isinstance(result, dict):
            result = {k: v for k, v in result.items() if k != "cookie"}
        return create_json_response(result)
    except Exception as e:
        raise HTTPException(status_code=500, detail=str(e))


@router.post("/login/password")
async def phone_password_login(request: Request, _token: str = Depends(require_admin)):
    """手机号密码登录（仅接受 Form/JSON Body，不回显明文 Cookie）"""
    body = await _extract_body_fields(request, "phone", "password")
    phone = (body.get("phone") or "").strip()
    password = (body.get("password") or "").strip()
    if not phone or not password:
        raise HTTPException(status_code=400, detail="必须通过请求体提供 phone 与 password")

    try:
        handler = _ensure_login_handler()
        result = await asyncio.to_thread(handler.PhonePasswordLogin, phone, password)
        if isinstance(result, dict) and result.get("code") == 200:
            cookie = result.get("cookie")
            if cookie:
                await asyncio.to_thread(save_cookie, cookie)
                await asyncio.to_thread(CookieManager.refresh_cache)
                print("✅ 用户通过密码登录成功，Cookie 已同步")
                return create_json_response({"code": 200, "message": "登录成功", "has_cookie": True})
        if isinstance(result, dict):
            result = {k: v for k, v in result.items() if k != "cookie"}
        return create_json_response(result)
    except Exception as e:
        raise HTTPException(status_code=500, detail=str(e))


@router.post("/cookie/import")
async def import_cookie(request: Request, _token: str = Depends(require_admin)):
    """手动导入 Cookie（仅接受 Form/JSON Body）"""
    body = await _extract_body_fields(request, "cookie")
    cookie = (body.get("cookie") or "").strip()
    if not cookie or len(cookie) < 10:
        raise HTTPException(status_code=400, detail="Cookie 格式不正确")

    try:
        await asyncio.to_thread(save_cookie, cookie)
        await asyncio.to_thread(CookieManager.refresh_cache)
        print("✅ Cookie 已导入并同步到所有线程")
        return create_json_response({"code": 200, "message": "Cookie 导入成功", "has_cookie": True})
    except Exception as e:
        raise HTTPException(status_code=500, detail=str(e))


@router.get("/cookie/refresh")
async def refresh_cookie(_token: str = Depends(require_admin)):
    """刷新 Cookie 缓存（不回显明文 Cookie 字符串）"""
    try:
        cookie = await asyncio.to_thread(CookieManager.refresh_cache)
        if cookie:
            return create_json_response({"code": 200, "message": "Cookie 刷新成功", "has_cookie": True})
        return create_json_response({"code": 404, "message": "未找到 Cookie", "has_cookie": False}, 404)
    except Exception as e:
        raise HTTPException(status_code=500, detail=str(e))


# ==================== 音乐解析、搜索与歌单接口 ====================
@router.get("/resolve")
async def resolve_song(
    id: int,
    level: str = "standard",
    unblock: bool = False,
    simple: bool = False,
    use_gpu: bool = False,
    threads: Optional[int] = None,
    gpu_device: Optional[str] = None,
):
    validate_level(level)
    validate_gpu_device(gpu_device)
    cookie = await asyncio.to_thread(load_cookie)
    result = await asyncio.to_thread(UserInteractive.getDownloadUrl, id, level, unblock, cookie)
    status_code = 200 if result.get("success") else 400
    return create_json_response(result, status_code)


@router.get("/song/detail")
async def get_song_detail(id: str, level: str = "standard", unblock: bool = False):
    """获取歌曲详情（包含封面和播放链接）"""
    validate_level(level)
    data = await asyncio.to_thread(UserInteractive.getSongDetail, id)

    if isinstance(data, dict) and data.get("code") == 200 and data.get("songs"):
        try:
            song_id = int(id)
            cookie = await asyncio.to_thread(load_cookie)
            url_result = await asyncio.to_thread(UserInteractive.getDownloadUrl, song_id, level, unblock, cookie)
            for song in data.get("songs", []):
                if url_result.get("success") and url_result.get("url"):
                    song["playUrl"] = url_result["url"]
                    song["playLevel"] = level
                    song["playSuccess"] = True
                else:
                    song["playUrl"] = None
                    song["playLevel"] = level
                    song["playSuccess"] = False
                    song["playError"] = url_result.get("error", "无法获取播放链接")
        except (ValueError, TypeError):
            for song in data.get("songs", []):
                song["playUrl"] = None
                song["playSuccess"] = False
                song["playError"] = "无效的歌曲 ID"
        except Exception as e:
            for song in data.get("songs", []):
                song["playUrl"] = None
                song["playSuccess"] = False
                song["playError"] = f"获取播放链接失败: {e}"

    return create_json_response(data)


@router.get("/playlist/detail")
async def get_playlist_detail(id: str):
    cookie = await asyncio.to_thread(load_cookie)
    data = await asyncio.to_thread(UserInteractive.getPlaylistDetail, id, cookie)
    return create_json_response(data)


@router.get("/playlist/tracks")
async def get_playlist_tracks(id: str):
    playlist_id = id.strip()
    if not playlist_id.isdigit():
        match = re.search(r"[?&]id=(\d+)", playlist_id)
        if match:
            playlist_id = match.group(1)
        else:
            return create_json_response({"code": 400, "message": "无效的歌单ID或URL"}, 400)

    cookie = await asyncio.to_thread(load_cookie)
    data = await asyncio.to_thread(UserInteractive.getPlaylistTracks, playlist_id, cookie)
    return create_json_response(data)


@router.get("/play")
async def play_song_redirect(
    id: Optional[str] = None,
    keywords: Optional[str] = None,
    level: str = "standard",
    unblock: bool = False,
):
    """VRChat 播放专用 - 重定向模式"""
    validate_level(level)
    if not id and not keywords:
        raise HTTPException(status_code=400, detail="必须提供 id 或 keywords 参数")

    song_id = id
    if keywords and (not song_id or not song_id.isdigit()):
        search_result = await asyncio.to_thread(UserInteractive.searchSong, keywords, 1)
        if not search_result or search_result.get("code") != 200:
            raise HTTPException(status_code=404, detail="搜索失败")
        songs = search_result.get("result", {}).get("songs", [])
        if not songs:
            raise HTTPException(status_code=404, detail="未找到相关歌曲")
        song_id = songs[0].get("id")

    try:
        parsed_song_id = int(song_id)  # type: ignore[arg-type]
    except (ValueError, TypeError):
        raise HTTPException(status_code=400, detail="无效的歌曲 ID")

    cookie = await asyncio.to_thread(load_cookie)
    result = await asyncio.to_thread(UserInteractive.getDownloadUrl, parsed_song_id, level, unblock, cookie)
    if result.get("success") and result.get("url"):
        return RedirectResponse(url=result["url"], status_code=307)
    raise HTTPException(status_code=404, detail="无法获取歌曲链接")


@router.get("/play/direct")
async def play_song_direct(
    id: Optional[str] = None,
    keywords: Optional[str] = None,
    level: str = "standard",
    unblock: bool = False,
):
    """返回音频直链 JSON"""
    validate_level(level)
    if not id and not keywords:
        raise HTTPException(status_code=400, detail="必须提供 id 或 keywords 参数")

    song_id = id
    song_info: Dict[str, Any] = {}

    if keywords and (not song_id or not song_id.isdigit()):
        search_result = await asyncio.to_thread(UserInteractive.searchSong, keywords, 1)
        if not search_result or search_result.get("code") != 200:
            return create_json_response({"code": 404, "success": False, "message": "搜索失败"}, 404)
        songs = search_result.get("result", {}).get("songs", [])
        if not songs:
            return create_json_response({"code": 404, "success": False, "message": "未找到相关歌曲"}, 404)
        first_song = songs[0]
        song_id = first_song.get("id")
        song_info["song_name"] = first_song.get("name") or ""
        ar_list = first_song.get("ar") or []
        song_info["artist"] = (ar_list[0].get("name") if ar_list else None) or "未知歌手"

    try:
        parsed_song_id = int(song_id)  # type: ignore[arg-type]
    except (ValueError, TypeError):
        return create_json_response({"code": 400, "success": False, "message": "无效的歌曲 ID"}, 400)

    cookie = await asyncio.to_thread(load_cookie)
    result = await asyncio.to_thread(UserInteractive.getDownloadUrl, parsed_song_id, level, unblock, cookie)

    if result.get("success") and result.get("url"):
        if not song_info:
            try:
                detail_result = await get_song_detail_cached_async(parsed_song_id)
                if detail_result and detail_result.get("code") == 200:
                    songs = detail_result.get("songs") or []
                    if songs:
                        song = songs[0]
                        song_info["song_name"] = song.get("name") or ""
                        ar_list = song.get("ar") or []
                        song_info["artist"] = (ar_list[0].get("name") if ar_list else None) or "未知歌手"
            except Exception as e:
                print(f"⚠️ 获取歌曲详情失败: {e}")

        response_data: Dict[str, Any] = {
            "code": 200,
            "success": True,
            "url": result["url"],
            "song_id": parsed_song_id,
            "level": level,
        }
        response_data.update(song_info)
        return create_json_response(response_data)

    return create_json_response(
        {"code": 404, "success": False, "message": "无法获取歌曲链接", "song_id": parsed_song_id},
        404,
    )


@router.get("/stream")
async def stream_audio_proxy(
    request: Request,
    id: Optional[str] = None,
    keywords: Optional[str] = None,
    level: str = "standard",
    unblock: bool = False,
):
    """音频流代理端点（支持 Range 透传与 206 Partial Content，保证上游连接关闭）"""
    validate_level(level)
    if not id and not keywords:
        raise HTTPException(status_code=400, detail="必须提供 id 或 keywords 参数")

    song_id = id
    if keywords and (not song_id or not song_id.isdigit()):
        search_result = await asyncio.to_thread(UserInteractive.searchSong, keywords, 1)
        if not search_result or search_result.get("code") != 200:
            raise HTTPException(status_code=404, detail="搜索失败")
        songs = search_result.get("result", {}).get("songs", [])
        if not songs:
            raise HTTPException(status_code=404, detail="未找到相关歌曲")
        song_id = songs[0].get("id")

    try:
        parsed_song_id = int(song_id)  # type: ignore[arg-type]
    except (ValueError, TypeError):
        raise HTTPException(status_code=400, detail="无效的歌曲 ID")

    cookie = await asyncio.to_thread(load_cookie)
    result = await asyncio.to_thread(UserInteractive.getDownloadUrl, parsed_song_id, level, unblock, cookie)
    if not result.get("success") or not result.get("url"):
        raise HTTPException(status_code=404, detail="无法获取歌曲链接")

    real_audio_url = result["url"]
    upstream_headers: Dict[str, str] = {"User-Agent": "Mozilla/5.0"}
    range_header = request.headers.get("range")
    if range_header:
        upstream_headers["Range"] = range_header

    try:
        audio_response = await asyncio.to_thread(
            requests.get,
            real_audio_url,
            headers=upstream_headers,
            stream=True,
            timeout=15,
        )
    except requests.RequestException as e:
        raise HTTPException(status_code=502, detail=f"获取音频流失败: {e}")

    if audio_response.status_code not in (200, 206):
        status = audio_response.status_code
        audio_response.close()
        raise HTTPException(status_code=status, detail=f"无法获取音频流: HTTP {status}")

    content_type = audio_response.headers.get("Content-Type", "audio/mpeg")
    content_length = audio_response.headers.get("Content-Length")
    content_range = audio_response.headers.get("Content-Range")
    resp_status = 206 if audio_response.status_code == 206 else 200

    def audio_stream():
        try:
            for chunk in audio_response.iter_content(chunk_size=8192):
                if chunk:
                    yield chunk
        except Exception as e:
            print(f"❌ [Stream Proxy] 流式传输错误: {e}")
        finally:
            audio_response.close()

    headers: Dict[str, str] = {
        "Content-Type": content_type,
        "Accept-Ranges": "bytes",
        "Cache-Control": "public, max-age=3600",
    }
    if content_length:
        headers["Content-Length"] = content_length
    if content_range:
        headers["Content-Range"] = content_range

    return StreamingResponse(
        audio_stream(),
        status_code=resp_status,
        media_type=content_type,
        headers=headers,
    )


# ==================== VRChat 主入口 (/play/vrc & /play/vrc/cover) ====================
@router.api_route("/play/vrc", methods=["GET", "HEAD"])
async def play_vrc_main(
    request: Request,
    background_tasks: BackgroundTasks,
    id: Optional[str] = None,
    keywords: Optional[str] = None,
    level: str = "standard",
    unblock: bool = False,
    user: Optional[str] = None,
    bvid: Optional[str] = None,
    qn: int = 64,
):
    """
    VRChat 主入口（支持 GET / HEAD、网易云音乐与 B站视频、完整 B站 URL / b23.tv、
    全平台播放器 UA 识别、no-store + Vary 缓存控制与非空字符串 JSON 保证）
    """
    validate_level(level)
    client_ip = get_real_ip(request)

    # 1. 检测 B站视频请求（bvid 参数 / BV 号 / bilibili.com 完整链接 / b23.tv 短链）
    is_bili_intent = False
    detected_bvid: Optional[str] = None

    if bvid is not None and bvid.strip():
        is_bili_intent, detected_bvid = await detect_bvid_async(bvid)
        if not is_bili_intent:
            is_bili_intent = True
    elif id is not None and id.strip():
        is_bili_intent, detected_bvid = await detect_bvid_async(id)

    if is_bili_intent:
        if not detected_bvid:
            raise HTTPException(status_code=400, detail="无效的 B站 BV 号或链接")
        # 切到 B 站视频时清空旧网易云封面会话，防止 /play/vrc/cover 残留上一首歌封面
        clear_ip_session(client_ip)

        try:
            handler = _ensure_bili_video_handler()
            cookie_dict = await asyncio.to_thread(BiliCookieManager.load_cookie)
            cookies = BiliCookieManager.dict_to_cookiejar(cookie_dict) if cookie_dict else None
            video_url = await asyncio.to_thread(handler.getPlayUrl, detected_bvid, qn, cookies)
            return RedirectResponse(
                url=video_url,
                status_code=302,
                headers={
                    "Cache-Control": "no-store, no-cache, must-revalidate",
                    "Pragma": "no-cache",
                    "Vary": "User-Agent, Range",
                },
            )
        except ValueError as e:
            raise HTTPException(status_code=400, detail=str(e))
        except Exception as e:
            print(f"❌ 获取B站视频流失败: {e}")
            raise HTTPException(status_code=500, detail=f"获取视频流失败: {e}")

    # 2. 网易云音乐分支
    if id:
        id = extract_song_id_from_url(id)

    if user:
        if id:
            set_user_binding_record(user, id, True)
        elif not id and not keywords:
            binding = get_user_binding_record(user)
            if binding:
                id = str(binding.get("id")) if binding.get("id") is not None else None

    target_id: Any = id
    if keywords and (not target_id or not str(target_id).isdigit()):
        try:
            res = await asyncio.to_thread(UserInteractive.searchSong, keywords, 1)
            songs = (res or {}).get("result", {}).get("songs", [])
            if songs:
                target_id = songs[0].get("id")
        except Exception:
            pass

    if not target_id:
        raise HTTPException(status_code=400, detail="ID Missing")

    try:
        parsed_song_id = int(str(target_id).strip())
    except (ValueError, TypeError):
        raise HTTPException(status_code=400, detail="无效的歌曲 ID")

    headers = request.headers
    user_agent = headers.get("user-agent", "").lower()
    range_header = headers.get("range")
    accept_header = headers.get("accept", "").lower()
    # Accept 头明确请求音视频媒体类型（且非浏览器 HTML / JSON 请求）时判定为播放器
    is_media_accept = (
        ("audio/" in accept_header or "video/" in accept_header)
        and "text/html" not in accept_header
        and "application/json" not in accept_header
    )
    # HEAD 探测仅媒体播放器使用（VRCStringDownloader 只发 GET），强制走音频分支避免误返回 JSON
    is_player_request = (
        request.method == "HEAD"
        or bool(range_header)
        or is_media_accept
        or any(ua in user_agent for ua in PLAYER_UA_KEYWORDS)
    )

    # 分支 A: 播放器请求 -> 302 重定向到音频直链
    if is_player_request:
        print(f"🔊 [VRC Player] {request.method} ID={parsed_song_id} | Range={bool(range_header)} | Accept={accept_header[:40]} | UA={user_agent[:60]}")
        cookie = await asyncio.to_thread(load_cookie)
        audio_res = await asyncio.to_thread(UserInteractive.getDownloadUrl, parsed_song_id, level, unblock, cookie)
        mp3_url = (audio_res or {}).get("url")
        if mp3_url:
            final_url = _append_cache_buster_if_safe(mp3_url)
            return RedirectResponse(
                url=final_url,
                status_code=302,
                headers={
                    "Cache-Control": "no-store, no-cache, must-revalidate, max-age=0",
                    "Pragma": "no-cache",
                    "Vary": "User-Agent, Range, Accept",
                },
            )
        raise HTTPException(status_code=404, detail="Audio URL Not Found")

    # 分支 B: Udon 脚本 / 浏览器请求 -> 更新 IP 会话并返回 JSON 歌词
    print(f"📝 [VRC Udon/JSON] {request.method} ID={parsed_song_id} | Accept={accept_header[:40]} | UA={user_agent[:60]}")
    set_ip_session(client_ip, parsed_song_id)

    song_name = "未知歌曲"
    artist_name = "未知歌手"
    try:
        detail = await get_song_detail_cached_async(parsed_song_id)
        if detail and detail.get("songs"):
            song = detail["songs"][0] or {}
            raw_name = song.get("name")
            if isinstance(raw_name, str) and raw_name.strip():
                song_name = raw_name
            ar_list = song.get("ar") or []
            artist_names = [
                str(ar.get("name"))
                for ar in ar_list
                if isinstance(ar, dict) and isinstance(ar.get("name"), str) and ar.get("name").strip()
            ]
            if artist_names:
                artist_name = ", ".join(artist_names)
    except Exception:
        pass

    success, lrc_text, trans_lrc_text, _error = await fetch_lyrics_for_vrc_async(parsed_song_id)
    if not success:
        lrc_text = f"[00:00.00] 歌词加载失败 ID:{parsed_song_id}"
        trans_lrc_text = ""

    return JSONResponse(
        content={
            "songName": str(song_name or "未知歌曲"),
            "artist": str(artist_name or "未知歌手"),
            "lyric": str(lrc_text or ""),
            "transLyric": str(trans_lrc_text or ""),
        },
        headers={
            "Access-Control-Allow-Origin": "*",
            "Cache-Control": "no-store, no-cache, must-revalidate",
            "Pragma": "no-cache",
            "Vary": "User-Agent, Range, Accept",
        },
    )


@router.get("/play/vrc/cover")
async def play_vrc_cover_proxy(request: Request, id: Optional[str] = Query(None, description="可选显式歌曲ID")):
    """封面代理：支持显式 ?id= 参数，未提供时兼容回退至 IP 会话缓存"""
    song_id: Optional[int] = None
    if id is not None and id.strip():
        extracted = extract_song_id_from_url(id)
        try:
            song_id = int(extracted)
        except (ValueError, TypeError):
            raise HTTPException(status_code=400, detail="无效的歌曲 ID")
    else:
        song_id = get_song_id_by_ip(request)

    if not song_id:
        return Response(status_code=404)

    try:
        detail = await get_song_detail_cached_async(song_id)
        if not (detail and detail.get("songs")):
            return Response(status_code=404)

        album = (detail["songs"][0] or {}).get("al") or {}
        cover_url = album.get("picUrl")
        if not cover_url:
            return Response(status_code=404)

        if "?" in cover_url:
            cover_url = cover_url.split("?", 1)[0]
        cover_url += "?param=512y512"

        img_resp = await asyncio.to_thread(requests.get, cover_url, timeout=10)
        if img_resp.status_code != 200:
            return Response(status_code=404 if img_resp.status_code == 404 else 502)

        content_type = (img_resp.headers.get("content-type") or "").lower()
        if not content_type.startswith("image/"):
            return Response(status_code=502)

        return Response(
            content=img_resp.content,
            media_type=content_type.split(";", 1)[0].strip(),
            headers={"Cache-Control": "no-cache, no-store"},
        )
    except HTTPException:
        raise
    except Exception as e:
        print(f"❌ [Cover] 获取失败: {e}")
        return Response(status_code=502)


# ==================== 歌词与搜索接口 ====================
@router.get("/lyric")
async def get_lyric(id: int):
    """获取歌词（统一缓存结构，带本地 NeteaseCloudMusicApi 回退）"""
    ok, data, error = await fetch_lyrics_payload_async(id, max_retries=2, timeout=10)
    if ok and data:
        return create_json_response(data)
    raise HTTPException(status_code=502, detail=f"歌词请求失败: {error or '未知错误'}")


@router.get("/search")
async def search_song(keywords: str, limit: int = 10, offset: int = 0):
    """搜索歌曲列表"""
    try:
        result = await async_retry_request(
            UserInteractive.searchSong,
            keywords,
            limit=limit,
            offset=offset,
            type=1,
            max_retries=2,
        )
        if not result or result.get("code") != 200:
            return create_json_response({"code": 404, "message": "搜索失败", "songs": []}, 404)

        songs = (result.get("result") or {}).get("songs") or []
        if not songs:
            return create_json_response({"code": 200, "message": "未找到相关歌曲", "songs": []})

        formatted_songs = []
        for song in songs:
            ar_list = song.get("ar") or []
            al_obj = song.get("al") or {}
            formatted_songs.append({
                "id": song.get("id"),
                "name": song.get("name") or "",
                "artist": ", ".join([str(ar.get("name") or "") for ar in ar_list if isinstance(ar, dict)]),
                "album": al_obj.get("name") or "",
                "duration": song.get("dt", 0),
                "picUrl": al_obj.get("picUrl") or "",
                "mvId": song.get("mv", 0),
                "fee": song.get("fee", 0),
            })

        return create_json_response({
            "code": 200,
            "message": "搜索成功",
            "songs": formatted_songs,
            "total": len(formatted_songs),
        })
    except Exception as e:
        return create_json_response({"code": 500, "message": f"搜索错误: {e}", "songs": []}, 500)


@router.get("/vrcsearch")
async def vrc_search_song(
    request: Request,
    keywords: str,
    level: str = "standard",
    simple: bool = False,
    use_gpu: bool = True,
    threads: Optional[int] = None,
    gpu_device: Optional[str] = None,
    mv: bool = True,
    access_token: Optional[str] = Query(None),
    access_hash: Optional[str] = Query(None),
):
    """搜索第一首歌曲并重定向到 /video（校验参数并透传鉴权令牌）"""
    validate_level(level)
    validate_gpu_device(gpu_device)

    try:
        result = await async_retry_request(
            UserInteractive.searchSong,
            keywords,
            limit=1,
            offset=0,
            type=1,
            max_retries=2,
        )
        if not result or result.get("code") != 200:
            raise HTTPException(status_code=404, detail="搜索失败")

        songs = (result.get("result") or {}).get("songs") or []
        if not songs:
            raise HTTPException(status_code=404, detail="未找到相关歌曲")

        song_id = songs[0].get("id")
        params: Dict[str, Any] = {
            "id": song_id,
            "level": level,
            "mv": "1" if mv else "0",
            "use_gpu": "1" if use_gpu else "0",
        }
        if simple:
            params["simple"] = "1"
        if threads:
            params["threads"] = threads
        if gpu_device:
            params["gpu_device"] = gpu_device

        forwarded_token = access_token or access_hash
        if forwarded_token:
            params["access_token"] = forwarded_token

        redirect_url = f"/video?{urlencode(params)}"
        return RedirectResponse(url=redirect_url, status_code=302)
    except HTTPException:
        raise
    except Exception as e:
        raise HTTPException(status_code=500, detail=f"搜索错误: {e}")


# ==================== 视频缓存与视频生成接口 ====================
@router.post("/video/cache/clear")
async def clear_video_cache(_token: str = Depends(require_admin)):
    """清理视频缓存（仅允许 POST 且需要管理员鉴权）"""
    def _clear() -> Dict[str, Any]:
        cache_dir = VideoGenerator.CACHE_DIR
        if os.path.exists(cache_dir):
            mp4_files = [f for f in os.listdir(cache_dir) if f.endswith(".mp4")]
            total_size = sum(os.path.getsize(os.path.join(cache_dir, f)) for f in mp4_files)
            shutil.rmtree(cache_dir)
            os.makedirs(cache_dir, exist_ok=True)
            return {
                "success": True,
                "message": f"已清理 {len(mp4_files)} 个缓存文件，释放 {total_size / 1024 / 1024:.2f} MB 空间",
            }
        return {"success": True, "message": "缓存目录不存在"}

    try:
        return await asyncio.to_thread(_clear)
    except Exception as e:
        return {"success": False, "error": str(e)}


@router.get("/video/cache/info")
async def get_cache_info(_token: str = Depends(require_admin)):
    """获取视频缓存统计信息（需要管理员鉴权，不暴露服务器本地绝对路径）"""
    def _info() -> Dict[str, Any]:
        cache_dir = VideoGenerator.CACHE_DIR
        if not os.path.exists(cache_dir):
            return {"exists": False, "files": 0, "size_mb": 0, "quota_mb": ncm_config.VIDEO_CACHE_MAX_SIZE_MB}
        files = [f for f in os.listdir(cache_dir) if f.endswith(".mp4")]
        total_size = sum(os.path.getsize(os.path.join(cache_dir, f)) for f in files)
        return {
            "exists": True,
            "files": len(files),
            "size_mb": round(total_size / 1024 / 1024, 2),
            "quota_mb": ncm_config.VIDEO_CACHE_MAX_SIZE_MB,
        }

    try:
        return await asyncio.to_thread(_info)
    except Exception as e:
        return {"error": str(e)}


@router.get("/video")
async def generate_video_for_vrchat(
    request: Request,
    background_tasks: BackgroundTasks,
    id: Optional[int] = None,
    keywords: Optional[str] = None,
    level: str = "standard",
    unblock: bool = False,
    simple: bool = False,
    use_gpu: bool = True,
    threads: Optional[int] = None,
    gpu_device: Optional[str] = None,
    mv: bool = True,
    user: Optional[str] = None,
):
    """生成 MP4 视频（需要有效会话令牌，严格校验 level/gpu_device）"""
    if not verify_access_session(request):
        raise HTTPException(
            status_code=403,
            detail="需要访问令牌。请先在 Web UI 中登录，或在 URL 中提供有效的 access_token 参数。",
        )

    validate_level(level)
    safe_gpu = validate_gpu_device(gpu_device)

    if user:
        if id:
            set_user_binding_record(user, id, mv)
        else:
            binding = get_user_binding_record(user)
            if binding:
                id = int(binding.get("id", 0)) or None
                mv = bool(binding.get("mv", True))

    if not id and not keywords:
        raise HTTPException(status_code=400, detail="必须提供 id 或 keywords 参数")

    song_id = id
    if keywords and not song_id:
        search_result = await asyncio.to_thread(UserInteractive.searchSong, keywords, 1)
        if not search_result or search_result.get("code") != 200:
            raise HTTPException(status_code=404, detail="搜索失败")
        songs = (search_result.get("result") or {}).get("songs") or []
        if not songs:
            raise HTTPException(status_code=404, detail="未找到相关歌曲")
        song_id = songs[0].get("id")

    try:
        parsed_song_id = int(song_id)  # type: ignore[arg-type]
    except (ValueError, TypeError):
        raise HTTPException(status_code=400, detail="无效的歌曲 ID")

    # 1. 优先尝试 MV
    if mv:
        try:
            song_detail = await get_song_detail_cached_async(parsed_song_id)
            mv_id = ((song_detail or {}).get("songs") or [{}])[0].get("mv", 0)
            if mv_id:
                mv_resp = await async_retry_request(
                    requests.get,
                    f"{ncm_config.API_BASE_URL}mv/url",
                    params={"id": mv_id},
                    max_retries=2,
                    timeout=5,
                )
                mv_data = mv_resp.json()
                mv_inner = mv_data.get("data") or {}
                if mv_data.get("code") == 200 and mv_inner.get("url") and mv_inner.get("code") == 200:
                    return RedirectResponse(
                        url=mv_inner["url"],
                        status_code=302,
                        headers={"Cache-Control": "public, max-age=3600"},
                    )
        except Exception as e:
            print(f"⚠️ MV 获取失败: {e}，降级使用音频生成视频")

    # 2. 检查已有视频缓存
    cached_video = await asyncio.to_thread(VideoGenerator._get_cached_video, parsed_song_id, level, not simple)
    if cached_video and os.path.exists(cached_video):
        song_name = f"Song_{parsed_song_id}"
        artist_name = "Unknown"
        try:
            song_detail = await get_song_detail_cached_async(parsed_song_id)
            if song_detail and song_detail.get("songs"):
                song_info = song_detail["songs"][0]
                song_name = song_info.get("name") or song_name
                ar_list = song_info.get("ar") or []
                if ar_list and ar_list[0].get("name"):
                    artist_name = ar_list[0]["name"]
        except Exception:
            pass

        return FileResponse(
            cached_video,
            media_type="video/mp4",
            filename=f"{song_name} - {artist_name}.mp4",
            headers={"Accept-Ranges": "bytes", "Cache-Control": "public, max-age=86400"},
        )

    # 3. 缓存未命中 -> 生成新视频
    try:
        thread_count = threads if threads and threads > 0 else None
        cookie = await asyncio.to_thread(load_cookie)
        audio_result = await async_retry_request(
            UserInteractive.getDownloadUrl,
            parsed_song_id,
            level,
            unblock,
            cookie,
            max_retries=2,
        )
        if not audio_result.get("success") or not audio_result.get("url"):
            raise HTTPException(status_code=404, detail=f"无法获取歌曲链接: {audio_result.get('error', '未知错误')}")
        audio_url = audio_result["url"]

        song_detail = await get_song_detail_cached_async(parsed_song_id)
        if not song_detail or song_detail.get("code") != 200 or not song_detail.get("songs"):
            raise HTTPException(status_code=404, detail="无法获取歌曲详情")

        song_info = song_detail["songs"][0]
        cover_url = (song_info.get("al") or {}).get("picUrl")
        song_name = song_info.get("name") or "未知歌曲"
        ar_list = song_info.get("ar") or []
        artist_name = (ar_list[0].get("name") if ar_list else None) or "未知歌手"
        if not cover_url:
            raise HTTPException(status_code=404, detail="无法获取封面图片")

        loop = asyncio.get_running_loop()

        async def _run_simple() -> str:
            try:
                return await asyncio.wait_for(
                    loop.run_in_executor(
                        video_executor,
                        VideoGenerator.generate_video_simple,
                        audio_url,
                        cover_url,
                        None,
                        use_gpu,
                        thread_count,
                        safe_gpu,
                        parsed_song_id,
                        level,
                    ),
                    timeout=300.0,
                )
            except (asyncio.TimeoutError, TimeoutError):
                raise HTTPException(status_code=504, detail="视频生成超时")

        if simple:
            video_path = await _run_simple()
        else:
            ok, payload, _err = await fetch_lyrics_payload_async(parsed_song_id, max_retries=2, timeout=8)
            lyrics_data = ((payload or {}).get("data") or {}).get("lyrics") or {}
            lrc_obj = lyrics_data.get("lrc") or {}
            tlyric_obj = lyrics_data.get("tlyric") or {}
            lrc = lrc_obj.get("lyric") if isinstance(lrc_obj, dict) else None
            tlyric = tlyric_obj.get("lyric") if isinstance(tlyric_obj, dict) else None

            if not ok or not lrc:
                video_path = await _run_simple()
            else:
                try:
                    video_path = await asyncio.wait_for(
                        loop.run_in_executor(
                            video_executor,
                            VideoGenerator.generate_video,
                            audio_url,
                            cover_url,
                            lrc,
                            tlyric,
                            song_name,
                            artist_name,
                            use_gpu,
                            thread_count,
                            safe_gpu,
                            parsed_song_id,
                            level,
                        ),
                        timeout=600.0,
                    )
                except (asyncio.TimeoutError, TimeoutError):
                    raise HTTPException(status_code=504, detail="视频生成超时")

        if not os.path.exists(video_path):
            raise HTTPException(status_code=500, detail="视频文件生成失败")

        return FileResponse(
            video_path,
            media_type="video/mp4",
            filename=f"{song_name} - {artist_name}.mp4",
            headers={"Accept-Ranges": "bytes", "Cache-Control": "public, max-age=86400"},
        )
    except HTTPException:
        raise
    except Exception as e:
        raise HTTPException(status_code=500, detail=f"视频生成失败: {e}")


# ==================== 用户绑定接口 ====================
@router.post("/api/user_binding")
async def set_user_binding(
    request: Request,
    user: str = Query(..., description="用户标识"),
    song_id: int = Query(..., description="歌曲ID"),
    mv: bool = Query(True, description="是否优先使用MV"),
):
    if not verify_access_session(request):
        raise HTTPException(status_code=403, detail="需要访问令牌")

    set_user_binding_record(user, song_id, mv)
    return {
        "code": 200,
        "message": "绑定成功",
        "data": {"user": user, "song_id": song_id, "mv": mv},
    }


@router.get("/api/user_binding")
async def get_user_binding(request: Request, user: str = Query(..., description="用户标识")):
    if not verify_access_session(request):
        raise HTTPException(status_code=403, detail="需要访问令牌")

    binding = get_user_binding_record(user)
    if binding:
        return {
            "code": 200,
            "data": {"user": user, "song_id": binding.get("id"), "mv": binding.get("mv", True)},
        }
    return {"code": 404, "message": "未找到绑定记录"}


@router.delete("/api/user_binding")
async def delete_user_binding(request: Request, user: str = Query(..., description="用户标识")):
    if not verify_access_session(request):
        raise HTTPException(status_code=403, detail="需要访问令牌")

    if delete_user_binding_record(user):
        return {"code": 200, "message": "删除成功"}
    return {"code": 404, "message": "未找到绑定记录"}


# ==================== B站账号管理端点（全部强制管理员鉴权） ====================
@router.get("/bili/login/qr")
async def bili_get_qr(_token: str = Depends(require_admin)):
    try:
        handler = _ensure_bili_login_handler()
        qr_url, qr_key = await asyncio.to_thread(handler.getQRCode)

        def _render_qr() -> Optional[str]:
            try:
                import qrcode

                qr = qrcode.QRCode(border=1)
                qr.add_data(qr_url)
                qr.make()
                img = qr.make_image(fill_color="black", back_color="white")
                buffer = BytesIO()
                img.save(buffer, format="PNG")
                return base64.b64encode(buffer.getvalue()).decode()
            except ImportError:
                return None

        img_base64 = await asyncio.to_thread(_render_qr)
        resp: Dict[str, Any] = {"code": 200, "qr_url": qr_url, "qr_key": qr_key}
        if img_base64:
            resp["qr_img"] = f"data:image/png;base64,{img_base64}"
        return resp
    except Exception as e:
        raise HTTPException(status_code=500, detail=str(e))


@router.get("/bili/login/poll")
async def bili_poll_login(qr_key: str = Query(..., description="二维码key"), _token: str = Depends(require_admin)):
    try:
        handler = _ensure_bili_login_handler()
        result = await asyncio.to_thread(handler.pollQRStatus, qr_key)
        if result.get("code") == 0 and "cookies" in result:
            await asyncio.to_thread(BiliCookieManager.save_cookie, result["cookies"])
            del result["cookies"]
            print("✅ B站登录成功，Cookie已保存")
        return result
    except Exception as e:
        raise HTTPException(status_code=500, detail=str(e))


@router.get("/bili/login/info")
async def bili_get_login_info(_token: str = Depends(require_admin)):
    try:
        cookie_dict = await asyncio.to_thread(BiliCookieManager.load_cookie)
        if not cookie_dict:
            return {"code": 401, "logged_in": False, "message": "未登录"}

        handler = _ensure_bili_login_handler()
        cookies = BiliCookieManager.dict_to_cookiejar(cookie_dict)
        user_info = await asyncio.to_thread(handler.getLoginInfo, cookies)
        return {"code": 200, **user_info}
    except Exception as e:
        raise HTTPException(status_code=500, detail=str(e))


@router.delete("/bili/login")
async def bili_logout(_token: str = Depends(require_admin)):
    try:
        await asyncio.to_thread(BiliCookieManager.clear_cookie)
        return {"code": 200, "message": "已退出登录"}
    except Exception as e:
        raise HTTPException(status_code=500, detail=str(e))
