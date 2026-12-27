import json
import os
import threading
from typing import Optional
from ncm import config as ncm_config

# 全局线程安全的 Cookie 管理器
_cookie_lock = threading.RLock()
_cached_cookie: Optional[str] = None


class CookieManager:
    """线程安全的 Cookie 管理器"""

    @staticmethod
    def _resolve_filename(filename: Optional[str]) -> str:
        return filename if filename is not None else ncm_config.COOKIE_FILE

    @staticmethod
    def save_cookie(cookie: str, filename: Optional[str] = None):
        """保存 Cookie 到文件（线程安全）"""
        global _cached_cookie
        target_file = CookieManager._resolve_filename(filename)
        with _cookie_lock:
            parent = os.path.dirname(os.path.abspath(target_file))
            if parent:
                os.makedirs(parent, exist_ok=True)
            with open(target_file, "w", encoding="utf-8") as f:
                json.dump({"cookie": cookie}, f)
            if target_file == ncm_config.COOKIE_FILE:
                _cached_cookie = cookie
            print(f"💾 Cookie 已保存至 {target_file}")

    @staticmethod
    def load_cookie(filename: Optional[str] = None, use_cache: bool = True) -> Optional[str]:
        """从文件加载 Cookie（线程安全；文件不存在时清空内存缓存）"""
        global _cached_cookie
        target_file = CookieManager._resolve_filename(filename)
        is_default = target_file == ncm_config.COOKIE_FILE

        with _cookie_lock:
            if use_cache and is_default and _cached_cookie is not None:
                return _cached_cookie

            if not os.path.exists(target_file):
                if is_default:
                    _cached_cookie = None
                return None

            try:
                with open(target_file, "r", encoding="utf-8") as f:
                    data = json.load(f)
                    cookie = data.get("cookie")
                    if is_default:
                        _cached_cookie = cookie
                    return cookie
            except Exception as e:
                print(f"❌ 加载 cookie 失败：{e}")
                if is_default:
                    _cached_cookie = None
                return None

    @staticmethod
    def clear_cookie(filename: Optional[str] = None):
        """清除 Cookie 文件与内存缓存（线程安全）"""
        global _cached_cookie
        target_file = CookieManager._resolve_filename(filename)
        with _cookie_lock:
            if target_file == ncm_config.COOKIE_FILE:
                _cached_cookie = None
            if os.path.exists(target_file):
                os.remove(target_file)
                print(f"🗑️ Cookie 文件已删除: {target_file}")

    @staticmethod
    def refresh_cache(filename: Optional[str] = None) -> Optional[str]:
        """刷新缓存（从文件重新加载；文件不存在时清空 _cached_cookie）"""
        return CookieManager.load_cookie(filename=filename, use_cache=False)


# 为了向后兼容，保留原来的函数名
def save_cookie(cookie: str, filename: Optional[str] = None):
    """保存Cookie到文件"""
    return CookieManager.save_cookie(cookie, filename)


def load_cookie(filename: Optional[str] = None) -> Optional[str]:
    """从文件加载Cookie"""
    return CookieManager.load_cookie(filename)


def filter_cookie(cookie_str: Optional[str]) -> str:
    """
    过滤 Cookie，只保留核心字段，防止 Header/URL 过长导致 502
    """
    if not cookie_str:
        return ""

    if "os=pc" not in cookie_str.lower():
        cookie_str += "; os=pc"

    core_keys = {"MUSIC_U", "__csrf", "NMTID", "os"}
    filtered_parts = []

    for part in cookie_str.split(";"):
        part = part.strip()
        if not part:
            continue
        try:
            key = part.split("=", 1)[0].strip()
            if key in core_keys:
                filtered_parts.append(part)
        except Exception:
            continue

    result = "; ".join(filtered_parts)
    if not result:
        return cookie_str[:2000]
    return result
