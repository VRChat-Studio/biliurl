"""全局配置模块（统一 DATA_DIR 与安全默认配置）"""
import os
import re
from pathlib import Path

# 项目根目录与持久化数据目录
PROJECT_ROOT = Path(__file__).resolve().parent.parent
DATA_DIR = Path(os.environ.get("DATA_DIR") or PROJECT_ROOT).resolve()

# 运行模式与安全开关
DEV_MODE = os.environ.get("DEV_MODE", "false").strip().lower() in ("1", "true", "yes")
NCM_COOKIE_SECURE = os.environ.get("NCM_COOKIE_SECURE", "").strip().lower()

# 上游 API 配置
_raw_api_base = os.environ.get("NCM_API_BASE_URL", "http://localhost:3002/").strip()
API_BASE_URL = _raw_api_base if _raw_api_base.endswith("/") else f"{_raw_api_base}/"
DEFAULT_SONG_ID = 1856336348
DEFAULT_BIT_RATE = 320000

# 持久化文件路径（统一锚定至 DATA_DIR）
COOKIE_FILE = str(DATA_DIR / "cookie.json")
GUEST_COOKIE_FILE = str(DATA_DIR / "cookie-guest.json")
ACCESS_PASSWORD_FILE = str(DATA_DIR / "access_password.json")
BILI_COOKIE_FILE = str(DATA_DIR / "bili_cookie.json")
CACHE_DB_FILE = str(DATA_DIR / "cache.db")
VIDEO_CACHE_DIR = str(DATA_DIR / "video_cache")

# 访问密码与会话配置
# 优先读取环境变量 NCM_ACCESS_PASSWORD；未设置且无密码文件时首次启动生成一次性随机密码
NCM_ACCESS_PASSWORD = os.environ.get("NCM_ACCESS_PASSWORD")
PBKDF2_ITERATIONS = 200_000
SESSION_TTL_SECONDS = int(os.environ.get("SESSION_TTL_SECONDS", str(30 * 24 * 60 * 60)))
# 仅用于兼容迁移旧版 v2 access_password.json，不用于新密码哈希
LEGACY_ACCESS_PASSWORD_SALT = "ncm_secure_salt_2024"

# 视频缓存与并发配置
VIDEO_CACHE_MAX_SIZE_MB = int(os.environ.get("VIDEO_CACHE_MAX_SIZE_MB", "2048"))
VIDEO_MAX_WORKERS = int(os.environ.get("VIDEO_MAX_WORKERS", str(min(4, max(2, os.cpu_count() or 2)))))

# B站配置
DEFAULT_BILI_QUALITY = 64  # 默认清晰度 (64=720P)

# 参数校验白名单
ALLOWED_AUDIO_LEVELS = frozenset({
    "standard",
    "higher",
    "exhigh",
    "lossless",
    "hires",
    "jyeffect",
    "sky",
    "jymaster",
})
GPU_DEVICE_PATTERN = re.compile(r"^/dev/dri/renderD\d+$")
