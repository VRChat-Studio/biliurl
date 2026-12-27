import json
import os
import threading
from typing import Optional
from requests.cookies import RequestsCookieJar
from ncm import config as ncm_config

# 全局线程安全的 B站 Cookie 管理器
_bili_cookie_lock = threading.RLock()
_bili_cached_cookie: Optional[dict] = None

# 兼容导出路径常量（统一锚定至 DATA_DIR）
BILI_COOKIE_FILE = ncm_config.BILI_COOKIE_FILE


class BiliCookieManager:
    """线程安全的 B站 Cookie 管理器"""

    @staticmethod
    def _resolve_filename(filename: Optional[str]) -> str:
        return filename if filename is not None else ncm_config.BILI_COOKIE_FILE

    @staticmethod
    def save_cookie(cookies: RequestsCookieJar, filename: Optional[str] = None):
        """保存 B站 Cookie 到文件（线程安全）"""
        global _bili_cached_cookie
        target_file = BiliCookieManager._resolve_filename(filename)
        with _bili_cookie_lock:
            parent = os.path.dirname(os.path.abspath(target_file))
            if parent:
                os.makedirs(parent, exist_ok=True)
            cookie_dict = dict(cookies)
            with open(target_file, "w", encoding="utf-8") as f:
                json.dump(cookie_dict, f, indent=2)
            if target_file == ncm_config.BILI_COOKIE_FILE:
                _bili_cached_cookie = cookie_dict
            print(f"💾 B站 Cookie 已保存至 {target_file}")

    @staticmethod
    def load_cookie(filename: Optional[str] = None, use_cache: bool = True) -> Optional[dict]:
        """从文件加载 B站 Cookie（线程安全；文件不存在时清空内存缓存）"""
        global _bili_cached_cookie
        target_file = BiliCookieManager._resolve_filename(filename)
        is_default = target_file == ncm_config.BILI_COOKIE_FILE

        with _bili_cookie_lock:
            if use_cache and is_default and _bili_cached_cookie is not None:
                return _bili_cached_cookie

            if not os.path.exists(target_file):
                if is_default:
                    _bili_cached_cookie = None
                return None

            try:
                with open(target_file, "r", encoding="utf-8") as f:
                    cookie_dict = json.load(f)
                    if is_default:
                        _bili_cached_cookie = cookie_dict
                    return cookie_dict
            except Exception as e:
                print(f"❌ 加载 B站 cookie 失败：{e}")
                if is_default:
                    _bili_cached_cookie = None
                return None

    @staticmethod
    def clear_cookie(filename: Optional[str] = None):
        """清除 B站 Cookie 文件与内存缓存（线程安全）"""
        global _bili_cached_cookie
        target_file = BiliCookieManager._resolve_filename(filename)
        with _bili_cookie_lock:
            if target_file == ncm_config.BILI_COOKIE_FILE:
                _bili_cached_cookie = None
            if os.path.exists(target_file):
                os.remove(target_file)
                print("🗑️ B站 Cookie 已清除")

    @staticmethod
    def dict_to_cookiejar(cookie_dict: dict) -> RequestsCookieJar:
        """将字典转换为 RequestsCookieJar"""
        jar = RequestsCookieJar()
        for key, value in cookie_dict.items():
            jar.set(key, value)
        return jar

    @staticmethod
    def is_logged_in(filename: Optional[str] = None) -> bool:
        """检查是否已登录"""
        cookie_dict = BiliCookieManager.load_cookie(filename)
        return bool(cookie_dict and "SESSDATA" in cookie_dict)


# 便捷函数
def save_bili_cookie(cookies: RequestsCookieJar, filename: Optional[str] = None):
    BiliCookieManager.save_cookie(cookies, filename)


def load_bili_cookie(filename: Optional[str] = None, use_cache: bool = True) -> Optional[dict]:
    return BiliCookieManager.load_cookie(filename, use_cache)


def clear_bili_cookie(filename: Optional[str] = None):
    BiliCookieManager.clear_cookie(filename)


def is_bili_logged_in(filename: Optional[str] = None) -> bool:
    return BiliCookieManager.is_logged_in(filename)
