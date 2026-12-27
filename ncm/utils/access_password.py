"""
访问密码与会话令牌管理模块
- 密码哈希：PBKDF2-HMAC-SHA256 (200,000 次迭代) + 16 字节随机盐 + hmac.compare_digest
- 会话令牌：独立密码学随机 Token (secrets.token_urlsafe(32))，带 TTL 与吊销机制
- 严禁将 password_hash 作为 Cookie 或 URL 令牌返回或接受
"""

import hashlib
import hmac
import json
import os
import secrets
import string
import threading
import time
from typing import Dict, Optional

from ncm import config as ncm_config

# 线程安全锁
_password_lock = threading.RLock()
_cached_password_record: Optional[Dict] = None

# 独立会话存储: {token: expires_at_timestamp}
_session_lock = threading.RLock()
_active_sessions: Dict[str, float] = {}
_MAX_ACTIVE_SESSIONS = 2048


class AccessPasswordManager:
    """访问密码与会话令牌管理器"""

    HASH_PREFIX = "pbkdf2_sha256"

    @staticmethod
    def _get_password_file() -> str:
        return ncm_config.ACCESS_PASSWORD_FILE

    @staticmethod
    def _hash_password(password: str, iterations: Optional[int] = None) -> str:
        """使用 PBKDF2-HMAC-SHA256 和 16 字节随机盐计算密码哈希"""
        iters = iterations or ncm_config.PBKDF2_ITERATIONS
        salt = secrets.token_bytes(16)
        dk = hashlib.pbkdf2_hmac("sha256", password.encode("utf-8"), salt, iters)
        return f"{AccessPasswordManager.HASH_PREFIX}${iters}${salt.hex()}${dk.hex()}"

    @staticmethod
    def _verify_pbkdf2(password: str, stored_hash: str) -> bool:
        """校验 PBKDF2-HMAC-SHA256 格式哈希"""
        try:
            parts = stored_hash.split("$")
            if len(parts) != 4 or parts[0] != AccessPasswordManager.HASH_PREFIX:
                return False
            iters = int(parts[1])
            salt = bytes.fromhex(parts[2])
            expected_hex = parts[3]
            if iters < 10_000 or len(salt) < 8:
                return False
            dk = hashlib.pbkdf2_hmac("sha256", password.encode("utf-8"), salt, iters)
            return hmac.compare_digest(dk.hex(), expected_hex)
        except Exception:
            return False

    @staticmethod
    def _verify_legacy_v2(password: str, stored_hash: str) -> bool:
        """兼容校验旧版静态盐 SHA-256（仅用于登录时无感迁移）"""
        salted = f"{password}{ncm_config.LEGACY_ACCESS_PASSWORD_SALT}"
        legacy_hash = hashlib.sha256(salted.encode("utf-8")).hexdigest()
        return hmac.compare_digest(legacy_hash, stored_hash)

    @staticmethod
    def _write_record(record: Dict) -> None:
        password_file = AccessPasswordManager._get_password_file()
        parent = os.path.dirname(os.path.abspath(password_file))
        if parent:
            os.makedirs(parent, exist_ok=True)
        tmp_file = f"{password_file}.tmp"
        with open(tmp_file, "w", encoding="utf-8") as f:
            json.dump(record, f, indent=2)
        os.replace(tmp_file, password_file)

    @staticmethod
    def initialize() -> str:
        """初始化密码存储；已初始化时不打印明文密码"""
        global _cached_password_record

        with _password_lock:
            password_file = AccessPasswordManager._get_password_file()
            env_password = os.environ.get("NCM_ACCESS_PASSWORD")

            if os.path.exists(password_file):
                try:
                    with open(password_file, "r", encoding="utf-8") as f:
                        data = json.load(f)
                    stored_hash = data.get("password_hash")
                    if isinstance(stored_hash, str) and stored_hash:
                        # 支持新版 pbkdf2_sha256 与旧版 v2（登录时自动升级）
                        if stored_hash.startswith(f"{AccessPasswordManager.HASH_PREFIX}$") or data.get("salt_version") == "v2":
                            _cached_password_record = data
                            return stored_hash
                except Exception as e:
                    print(f"❌ 读取密码文件失败: {e}，将重新初始化")

            # 文件不存在或损坏：优先使用环境变量 NCM_ACCESS_PASSWORD，否则生成一次性随机初始密码
            if env_password and env_password.strip():
                initial_password = env_password.strip()
                source = "env"
            else:
                initial_password = AccessPasswordManager.generate_random_password(16)
                source = "random_initial"

            password_hash = AccessPasswordManager._hash_password(initial_password)
            record = {
                "password_hash": password_hash,
                "algorithm": "pbkdf2_sha256",
                "iterations": ncm_config.PBKDF2_ITERATIONS,
                "source": source,
                "updated_at": int(time.time()),
            }
            AccessPasswordManager._write_record(record)
            _cached_password_record = record

            if source == "env":
                print("🔐 访问密码已从环境变量 NCM_ACCESS_PASSWORD 初始化")
            else:
                print(f"🔐 首次初始化访问密码（仅此一次显示，请妥善保存）: {initial_password}")
            return password_hash

    @staticmethod
    def _load_record() -> Dict:
        global _cached_password_record

        with _password_lock:
            if _cached_password_record and _cached_password_record.get("password_hash"):
                return _cached_password_record

            password_file = AccessPasswordManager._get_password_file()
            if not os.path.exists(password_file):
                AccessPasswordManager.initialize()
                return _cached_password_record or {}

            try:
                with open(password_file, "r", encoding="utf-8") as f:
                    data = json.load(f)
                if data.get("password_hash"):
                    _cached_password_record = data
                    return data
            except Exception as e:
                print(f"❌ 加载密码文件失败: {e}")

            AccessPasswordManager.initialize()
            return _cached_password_record or {}

    @staticmethod
    def load_password_hash() -> str:
        """加载存储的密码哈希（仅供内部校验，切勿作为令牌下发）"""
        record = AccessPasswordManager._load_record()
        return record.get("password_hash", "")

    @staticmethod
    def verify_password(password: str) -> bool:
        """恒定时间验证密码；若为旧版 v2 哈希，验证成功后自动升级为 PBKDF2"""
        if not password or not isinstance(password, str):
            return False

        with _password_lock:
            record = AccessPasswordManager._load_record()
            stored_hash = record.get("password_hash", "")
            if not stored_hash:
                return False

            if stored_hash.startswith(f"{AccessPasswordManager.HASH_PREFIX}$"):
                return AccessPasswordManager._verify_pbkdf2(password, stored_hash)

            # 兼容迁移旧版 v2 格式
            if record.get("salt_version") == "v2" and AccessPasswordManager._verify_legacy_v2(password, stored_hash):
                upgraded_hash = AccessPasswordManager._hash_password(password)
                upgraded_record = {
                    "password_hash": upgraded_hash,
                    "algorithm": "pbkdf2_sha256",
                    "iterations": ncm_config.PBKDF2_ITERATIONS,
                    "source": "migrated_from_v2",
                    "updated_at": int(time.time()),
                }
                try:
                    AccessPasswordManager._write_record(upgraded_record)
                    global _cached_password_record
                    _cached_password_record = upgraded_record
                    print("🔐 旧版密码哈希已自动升级为 PBKDF2-HMAC-SHA256")
                except Exception as e:
                    print(f"⚠️ 密码哈希升级写入失败: {e}")
                return True

            return False

    @staticmethod
    def update_password(new_password: str) -> bool:
        """更新密码并吊销全部已有会话"""
        global _cached_password_record
        if not new_password or len(new_password) < 6:
            return False

        try:
            with _password_lock:
                password_hash = AccessPasswordManager._hash_password(new_password)
                record = {
                    "password_hash": password_hash,
                    "algorithm": "pbkdf2_sha256",
                    "iterations": ncm_config.PBKDF2_ITERATIONS,
                    "source": "manual_changed",
                    "updated_at": int(time.time()),
                }
                AccessPasswordManager._write_record(record)
                _cached_password_record = record
            # 修改密码后立即吊销所有旧会话
            AccessPasswordManager.revoke_all_sessions()
            print("🔐 访问密码已更新，所有历史会话已吊销")
            return True
        except Exception as e:
            print(f"❌ 更新密码失败: {e}")
            return False

    # ==================== 独立会话令牌管理 ====================

    @staticmethod
    def _prune_sessions_locked(now: float) -> None:
        expired = [tok for tok, exp in _active_sessions.items() if exp <= now]
        for tok in expired:
            del _active_sessions[tok]
        if len(_active_sessions) > _MAX_ACTIVE_SESSIONS:
            # 淘汰最早过期的会话
            sorted_tokens = sorted(_active_sessions.items(), key=lambda kv: kv[1])
            excess = len(_active_sessions) - _MAX_ACTIVE_SESSIONS
            for tok, _ in sorted_tokens[:excess]:
                del _active_sessions[tok]

    @staticmethod
    def create_session(ttl_seconds: Optional[int] = None) -> str:
        """签发独立密码学随机 Session Token"""
        ttl = ttl_seconds if ttl_seconds is not None else ncm_config.SESSION_TTL_SECONDS
        token = secrets.token_urlsafe(32)
        now = time.time()
        with _session_lock:
            AccessPasswordManager._prune_sessions_locked(now)
            _active_sessions[token] = now + max(1, ttl)
        return token

    @staticmethod
    def verify_session(token: Optional[str]) -> bool:
        """校验 Session Token（绝不接受 password_hash）"""
        if not token or not isinstance(token, str):
            return False
        now = time.time()
        with _session_lock:
            exp = _active_sessions.get(token)
            if exp is None:
                return False
            if exp <= now:
                _active_sessions.pop(token, None)
                return False
            return True

    @staticmethod
    def revoke_session(token: Optional[str]) -> bool:
        """吊销指定 Session Token"""
        if not token:
            return False
        with _session_lock:
            return _active_sessions.pop(token, None) is not None

    @staticmethod
    def revoke_all_sessions() -> None:
        """吊销所有活跃会话"""
        with _session_lock:
            _active_sessions.clear()

    @staticmethod
    def reset_cache() -> None:
        """清除内存缓存（供测试或重置脚本使用）"""
        global _cached_password_record
        with _password_lock:
            _cached_password_record = None
        AccessPasswordManager.revoke_all_sessions()

    @staticmethod
    def generate_random_password(length: int = 16) -> str:
        """生成强随机密码"""
        alphabet = string.ascii_letters + string.digits
        return "".join(secrets.choice(alphabet) for _ in range(length))

    @staticmethod
    def refresh_password() -> Optional[str]:
        """生成并设置新的随机密码"""
        new_password = AccessPasswordManager.generate_random_password()
        if AccessPasswordManager.update_password(new_password):
            return new_password
        return None
