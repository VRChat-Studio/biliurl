import hashlib
import threading
import time
import urllib.parse
from functools import reduce
from typing import Dict, Optional, Tuple
import requests

# B站 WBI 签名重排表
MIXIN_KEY_ENC_TAB = [
    46, 47, 18, 2, 53, 8, 23, 32, 15, 50, 10, 31, 58, 3, 45, 35,
    27, 43, 5, 49, 33, 9, 42, 19, 29, 28, 14, 39, 12, 38, 41, 13,
    37, 48, 7, 16, 24, 55, 40, 61, 26, 17, 0, 1, 60, 51, 30, 4,
    22, 25, 54, 21, 56, 59, 6, 63, 57, 62, 11, 36, 20, 34, 44, 52,
]

_WBI_CACHE_TTL = 3600  # 1 小时缓存


class BiliLogin:
    """B站登录协议实现"""

    def __init__(self):
        self.headers = {
            "User-Agent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
            "Accept": "application/json, text/plain, */*",
            "Accept-Language": "zh-CN,zh;q=0.9,en;q=0.8",
            "Origin": "https://www.bilibili.com",
            "Referer": "https://www.bilibili.com/",
        }
        self._lock = threading.RLock()

    def getQRCode(self) -> Tuple[str, str]:
        """获取登录二维码信息 (qr_url, qr_key)"""
        try:
            response = requests.get(
                "https://passport.bilibili.com/x/passport-login/web/qrcode/generate",
                headers=self.headers,
                timeout=10,
            )
            data = response.json()

            if data.get("code") == 0:
                qr_url = data["data"]["url"]
                qr_key = data["data"]["qrcode_key"]
                print("✅ 二维码获取成功")
                return qr_url, qr_key
            raise ValueError(f"获取二维码失败: {data.get('message', '未知错误')}")
        except Exception as e:
            print(f"❌ 获取二维码失败: {e}")
            raise

    def pollQRStatus(self, qr_key: str) -> Dict:
        """轮询二维码扫描状态"""
        try:
            response = requests.get(
                "https://passport.bilibili.com/x/passport-login/web/qrcode/poll",
                params={"qrcode_key": qr_key},
                headers=self.headers,
                timeout=10,
            )
            data = response.json()
            code = data["data"]["code"]

            status_map = {
                86101: "等待扫码",
                86090: "已扫码，等待确认",
                86038: "二维码已失效",
                0: "登录成功",
            }

            result = {
                "code": code,
                "message": status_map.get(code, "未知状态"),
            }

            if code == 0:
                result["cookies"] = response.cookies
                print("✅ B站登录成功")
            else:
                print(f"⏳ {result['message']}")

            return result
        except Exception as e:
            print(f"❌ 查询登录状态失败: {e}")
            raise

    def getLoginInfo(self, cookies) -> Dict:
        """获取当前登录用户信息"""
        try:
            response = requests.get(
                "https://api.bilibili.com/x/web-interface/nav",
                headers=self.headers,
                cookies=cookies,
                timeout=10,
            )
            data = response.json()

            if data.get("code") == 0:
                user_data = data["data"]
                return {
                    "logged_in": user_data.get("isLogin", False),
                    "mid": user_data.get("mid", 0),
                    "uname": user_data.get("uname", ""),
                    "face": user_data.get("face", ""),
                    "vip_status": user_data.get("vipStatus", 0),
                    "level": (user_data.get("level_info") or {}).get("current_level", 0),
                }
            return {"logged_in": False, "message": "未登录"}
        except Exception as e:
            print(f"❌ 获取用户信息失败: {e}")
            return {"logged_in": False, "error": str(e)}


class BiliVideo:
    """B站视频流获取（支持 WBI 签名）"""

    def __init__(self):
        self.headers = {
            "User-Agent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
            "Accept": "application/json, text/plain, */*",
            "Accept-Language": "zh-CN,zh;q=0.9,en;q=0.8",
            "Origin": "https://www.bilibili.com",
            "Referer": "https://www.bilibili.com/",
        }
        self._wbi_lock = threading.Lock()
        self._wbi_keys: Optional[Tuple[str, str, float]] = None

    @staticmethod
    def _get_mixin_key(orig: str) -> str:
        return reduce(lambda s, i: s + orig[i], MIXIN_KEY_ENC_TAB, "")[:32]

    @staticmethod
    def enc_wbi(params: Dict, img_key: str, sub_key: str) -> Dict:
        """对请求参数计算 Bilibili WBI 签名 (wts + w_rid)"""
        mixin_key = BiliVideo._get_mixin_key(img_key + sub_key)
        curr_time = int(time.time())
        signed = dict(params)
        signed["wts"] = curr_time
        signed = dict(sorted(signed.items()))
        # 过滤 value 中的 "!'()*" 字符
        filtered = {
            k: "".join(ch for ch in str(v) if ch not in "!'()*")
            for k, v in signed.items()
        }
        query = urllib.parse.urlencode(filtered)
        wbi_sign = hashlib.md5((query + mixin_key).encode("utf-8")).hexdigest()
        filtered["w_rid"] = wbi_sign
        return filtered

    def _get_wbi_keys(self, cookies=None) -> Optional[Tuple[str, str]]:
        """获取并缓存 WBI img_key 与 sub_key"""
        now = time.time()
        with self._wbi_lock:
            if self._wbi_keys and (now - self._wbi_keys[2]) < _WBI_CACHE_TTL:
                return self._wbi_keys[0], self._wbi_keys[1]

        try:
            resp = requests.get(
                "https://api.bilibili.com/x/web-interface/nav",
                headers=self.headers,
                cookies=cookies,
                timeout=10,
            )
            data = resp.json()
            wbi_img = (data.get("data") or {}).get("wbi_img") or {}
            img_url = wbi_img.get("img_url", "")
            sub_url = wbi_img.get("sub_url", "")
            if not img_url or not sub_url:
                return None

            img_key = img_url.rsplit("/", 1)[1].split(".")[0]
            sub_key = sub_url.rsplit("/", 1)[1].split(".")[0]
            if not img_key or not sub_key:
                return None

            with self._wbi_lock:
                self._wbi_keys = (img_key, sub_key, time.time())
            return img_key, sub_key
        except Exception as e:
            print(f"⚠️ 获取 B站 WBI 密钥失败，将回退无签名请求: {e}")
            return None

    def getCid(self, bvid: str, cookies=None) -> str:
        """获取视频的 cid"""
        try:
            response = requests.get(
                "https://api.bilibili.com/x/player/pagelist",
                params={"bvid": bvid},
                headers=self.headers,
                cookies=cookies,
                timeout=10,
            )
            data = response.json()

            if data.get("code") == 0 and data.get("data"):
                cid = str(data["data"][0]["cid"])
                print(f"✅ 获取cid成功: {cid}")
                return cid
            raise ValueError(f"获取cid失败: {data.get('message', '未知错误')}")
        except Exception as e:
            print(f"❌ 获取cid失败: {e}")
            raise

    def getVideoStream(self, bvid: str, cid: str, qn: int = 64, cookies=None) -> Dict:
        """获取视频流地址（优先带 WBI 签名请求 /x/player/wbi/playurl）"""
        try:
            base_params = {
                "bvid": bvid,
                "cid": cid,
                "qn": qn,
                "fnval": 1,  # MP4格式
                "fnver": 0,
                "fourk": 1,
                "platform": "html5",  # 绕过防盗链验证
                "high_quality": 1,
                "from_client": "BROWSER",
            }

            wbi_keys = self._get_wbi_keys(cookies=cookies)
            if wbi_keys:
                request_params = self.enc_wbi(base_params, wbi_keys[0], wbi_keys[1])
            else:
                request_params = base_params

            response = requests.get(
                "https://api.bilibili.com/x/player/wbi/playurl",
                params=request_params,
                headers=self.headers,
                cookies=cookies,
                timeout=15,
            )
            data = response.json()

            if data.get("code") == 0:
                video_data = data["data"]
                result = {
                    "quality": video_data.get("quality", qn),
                    "format": video_data.get("format", "mp4"),
                    "timelength": video_data.get("timelength", 0),
                    "accept_quality": video_data.get("accept_quality", []),
                    "accept_description": video_data.get("accept_description", []),
                }

                if "durl" in video_data and video_data["durl"]:
                    url = video_data["durl"][0]["url"]
                    backup_urls = video_data["durl"][0].get("backup_url", [])
                    result["url"] = url
                    result["backup_urls"] = backup_urls
                    print(f"✅ 获取MP4视频流成功: {url[:100]}...")
                elif "dash" in video_data:
                    result["dash"] = video_data["dash"]
                    print("✅ 获取DASH视频流成功")
                else:
                    raise ValueError("响应中没有视频流信息")

                return result
            raise ValueError(f"获取视频流失败: {data.get('message', '未知错误')}")
        except Exception as e:
            print(f"❌ 获取视频流失败: {e}")
            raise

    def getPlayUrl(self, bvid: str, qn: int = 64, cookies=None) -> str:
        """一键获取视频播放URL（整合 getCid 和 getVideoStream）"""
        cid = self.getCid(bvid, cookies)
        stream_data = self.getVideoStream(bvid, cid, qn, cookies)

        if "url" in stream_data:
            return stream_data["url"]
        raise ValueError("只支持返回MP4格式的直接播放URL，当前视频返回了DASH格式")
