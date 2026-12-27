import json
import os
import time
import requests
from ncm import config as ncm_config
from ncm.utils.cookie import CookieManager

DEFAULT_TIMEOUT = 10


class LoginProtocol:
    """网易云音乐登录协议实现"""

    def __init__(self):
        self.session = requests.Session()
        self.headers = {
            "User-Agent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
            "Accept": "application/json, text/plain, */*",
            "Accept-Language": "zh-CN,zh;q=0.9,en;q=0.8",
            "Connection": "keep-alive",
            "Cache-Control": "no-cache",
        }

    def guestLogin(self):
        """游客登录，获取临时Cookie"""
        url = f"{ncm_config.API_BASE_URL}register/anonimous"
        try:
            print(f"🔗 正在连接: {url}")
            response = self.session.get(url, timeout=15, allow_redirects=True)
            print(f"📡 响应状态码: {response.status_code}")

            if response.status_code != 200:
                print(f"⚠️ API 返回非 200 状态码: {response.status_code}")
                raise ValueError(f"API 返回错误状态码: {response.status_code}")

            response_data = response.json()

            if response_data.get("code") == 400:
                print("⚠️ API 返回 400 错误，尝试使用备用方案：读取现有游客 cookie 文件")
                guest_file = ncm_config.GUEST_COOKIE_FILE
                if os.path.exists(guest_file):
                    with open(guest_file, "r", encoding="utf-8") as f:
                        data = json.load(f)
                        existing_cookie = data.get("cookie")
                        if existing_cookie:
                            print("✅ 使用已存在的游客 Cookie")
                            return existing_cookie

                raise ValueError(
                    f"游客登录失败，API 返回 code: {response_data.get('code')}, "
                    f"message: {response_data.get('message', '无')}"
                )

            if "cookie" in response_data:
                print("🌐 游客 Cookie 获取成功")
                guest_file = ncm_config.GUEST_COOKIE_FILE
                parent = os.path.dirname(os.path.abspath(guest_file))
                if parent:
                    os.makedirs(parent, exist_ok=True)
                with open(guest_file, "w", encoding="utf-8") as f:
                    json.dump({"cookie": response_data["cookie"]}, f)
                return response_data["cookie"]

            raise ValueError("游客登录失败，响应中缺少 cookie 字段")
        except requests.exceptions.RequestException as e:
            print(f"❌ 网络请求失败: {type(e).__name__}: {e}")
            raise
        except Exception as e:
            print(f"❌ 游客登录请求失败: {type(e).__name__}: {e}")
            raise

    def getLoginInfo(self):
        """获取当前登录信息"""
        url = f"{ncm_config.API_BASE_URL}user/account"
        try:
            response = self.session.get(url, timeout=DEFAULT_TIMEOUT)
            response_data = response.json()
            if response_data.get("account") is None:
                return "未登录"
            return f"登录用户ID: {response_data['account'].get('id')}"
        except Exception as e:
            print(f"❌ 获取登录信息失败: {e}")
            return "获取登录信息出错"

    def getQRKey(self):
        """获取二维码登录的key"""
        headers = {
            "Cache-Control": "no-cache, no-store",
            "Pragma": "no-cache",
            "User-Agent": f"Mozilla/5.0 NetEase-MusicBox/{time.time()}",
        }
        url = f"{ncm_config.API_BASE_URL}login/qr/key"
        params = {"random": int(time.time() * 1000)}
        try:
            resp = self.session.get(url, params=params, headers=headers, timeout=DEFAULT_TIMEOUT)
            response = resp.json()
            return response["data"]["unikey"]
        except Exception as e:
            print(f"❌ 获取QR Key失败: {e}")
            raise

    def getQRCode(self, key: str):
        """获取并显示二维码"""
        url = f"{ncm_config.API_BASE_URL}login/qr/create"
        params = {"key": key, "qrimg": "true"}
        try:
            response = self.session.get(url, params=params, timeout=DEFAULT_TIMEOUT).json()
            return response["data"]["qrimg"]
        except Exception as e:
            print(f"❌ 获取QR码失败: {e}")
            raise

    def checkQRStatus(self, key: str):
        """检查二维码扫描状态"""
        url = f"{ncm_config.API_BASE_URL}login/qr/check"
        params = {"key": key, "timestamp": int(time.time() * 1000)}
        try:
            resp = self.session.get(url, params=params, headers=self.headers, timeout=DEFAULT_TIMEOUT)
            return resp.json()
        except Exception as e:
            print(f"❌ 检查QR状态时出错: {e}")
            return {"code": -1, "message": str(e)}

    def Logout(self):
        """退出登录：同时清理上游会话、本地 Cookie 文件与内存缓存"""
        url = f"{ncm_config.API_BASE_URL}logout"
        try:
            response = self.session.get(url, timeout=DEFAULT_TIMEOUT)
            return response.json()
        except Exception as e:
            print(f"❌ 退出登录上游请求失败: {e}")
            return {"code": 200, "message": f"本地 Cookie 已清除（上游响应异常: {e}）"}
        finally:
            CookieManager.clear_cookie()

    def sendSMS(self, phone: str):
        """发送短信验证码"""
        url = f"{ncm_config.API_BASE_URL}captcha/sent"
        try:
            response = self.session.get(url, params={"phone": phone}, timeout=DEFAULT_TIMEOUT)
            return response.json()
        except Exception as e:
            print(f"❌ 发送短信失败: {e}")
            return {"code": -1, "message": str(e)}

    def verifySMS(self, phone: str, captcha: str):
        """验证短信验证码并登录"""
        verify_url = f"{ncm_config.API_BASE_URL}captcha/verify"
        try:
            verify_response = self.session.get(
                verify_url,
                params={"phone": phone, "captcha": captcha},
                timeout=DEFAULT_TIMEOUT,
            )
            verify_data = verify_response.json()

            if verify_data.get("code") != 200:
                return {"code": verify_data.get("code", -1), "message": "验证码错误或登录失败"}

            login_url = f"{ncm_config.API_BASE_URL}login/cellphone"
            login_response = self.session.post(
                login_url,
                data={"phone": phone, "captcha": captcha},
                timeout=DEFAULT_TIMEOUT,
            )
            return login_response.json()
        except Exception as e:
            print(f"❌ 验证短信失败: {e}")
            return {"code": -1, "message": str(e)}

    def PhonePasswordLogin(self, phone: str, password: str):
        """手机号密码登录"""
        url = f"{ncm_config.API_BASE_URL}login/cellphone"
        try:
            response = self.session.post(
                url,
                data={"phone": phone, "password": password},
                timeout=DEFAULT_TIMEOUT,
            )
            return response.json()
        except Exception as e:
            print(f"❌ 密码登录失败: {e}")
            return {"code": -1, "message": str(e)}
