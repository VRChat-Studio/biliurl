"""
全量安全、并发、缓存与 VRChat 协议修复验证测试套件
"""
import hashlib
import json
import os
import sqlite3
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import MagicMock, patch

# 在导入 ncm 模块前注入独立临时 DATA_DIR 与测试初始密码，避免污染仓库目录
_TEST_TMP_DIR = tempfile.TemporaryDirectory(prefix="biliurl_test_")
os.environ["DATA_DIR"] = _TEST_TMP_DIR.name
os.environ["NCM_ACCESS_PASSWORD"] = "TestInitPass123!"
os.environ["DEV_MODE"] = "false"

REPO_ROOT = str(Path(__file__).resolve().parent.parent)
if REPO_ROOT not in sys.path:
    sys.path.insert(0, REPO_ROOT)

from fastapi.testclient import TestClient  # noqa: E402
from core.bili import BiliVideo  # noqa: E402
from ncm import config as ncm_config  # noqa: E402
from ncm.api import routes  # noqa: E402
from ncm.core.login import LoginProtocol  # noqa: E402
from ncm.core.music import UserInteractive  # noqa: E402
from ncm.core.video import VideoGenerator  # noqa: E402
from ncm.main import app  # noqa: E402
from ncm.utils.access_password import AccessPasswordManager  # noqa: E402
from ncm.utils.cookie import CookieManager  # noqa: E402
from ncm.utils.database import DatabaseManager  # noqa: E402


class MockResponse:
    def __init__(self, status_code=200, json_data=None, content=b"", headers=None):
        self.status_code = status_code
        self._json = json_data
        self.content = content
        self.headers = headers or {}
        self.closed = False

    def json(self):
        return self._json

    def iter_content(self, chunk_size=8192):
        for i in range(0, len(self.content), chunk_size):
            yield self.content[i : i + chunk_size]

    def close(self):
        self.closed = True


class AuditFixesTestCase(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        AccessPasswordManager.reset_cache()
        if os.path.exists(ncm_config.ACCESS_PASSWORD_FILE):
            os.remove(ncm_config.ACCESS_PASSWORD_FILE)
        AccessPasswordManager.initialize()
        routes.init_login_handler()
        cls.client = TestClient(app)

    @classmethod
    def tearDownClass(cls):
        _TEST_TMP_DIR.cleanup()

    def setUp(self):
        routes.rate_limiter.reset()
        with routes._ip_session_lock:
            routes.ip_session_cache.clear()
        with routes._user_binding_lock:
            routes.user_id_bindings.clear()

    def _login(self, password: str = "TestInitPass123!") -> str:
        resp = self.client.post("/auth/verify", data={"password": password})
        self.assertEqual(resp.status_code, 200, resp.text)
        data = resp.json()
        self.assertIn("token", data)
        self.assertNotIn("hash", data)
        return data["token"]

    # ==================== 1. Phase 0: 鉴权与敏感端点关闭 ====================
    def test_01_management_endpoints_require_auth(self):
        protected_get = [
            "/login/qr/key",
            "/login/qr/create?key=abc",
            "/login/qr/check?key=abc",
            "/cookie/refresh",
            "/user/info",
            "/video/cache/info",
            "/threadpool/status",
            "/bili/login/qr",
            "/bili/login/poll?qr_key=abc",
            "/bili/login/info",
        ]
        for path in protected_get:
            r = self.client.get(path)
            self.assertEqual(r.status_code, 401, f"GET {path} 应拒绝未鉴权请求，实际 {r.status_code}")

        protected_post = [
            "/logout",
            "/video/cache/clear",
            "/login/sms/send",
            "/login/sms/verify",
            "/login/password",
            "/cookie/import",
        ]
        for path in protected_post:
            r = self.client.post(path, json={})
            self.assertEqual(r.status_code, 401, f"POST {path} 应拒绝未鉴权请求，实际 {r.status_code}")

        r_bili_del = self.client.delete("/bili/login")
        self.assertEqual(r_bili_del.status_code, 401)

        # GET /logout 与 GET /video/cache/clear 必须被禁用 (405)
        self.assertEqual(self.client.get("/logout").status_code, 405)
        self.assertEqual(self.client.get("/video/cache/clear").status_code, 405)

    def test_02_removed_endpoints_and_prod_docs_disabled(self):
        self.assertEqual(self.client.get("/user/cookie").status_code, 404)
        self.assertEqual(self.client.get("/debug/session").status_code, 404)
        self.assertEqual(self.client.get("/docs").status_code, 404)
        self.assertEqual(self.client.get("/redoc").status_code, 404)
        self.assertEqual(self.client.get("/openapi.json").status_code, 404)

    def test_03_auth_session_lifecycle_and_no_pass_the_hash(self):
        stored_hash = AccessPasswordManager.load_password_hash()
        self.assertTrue(stored_hash.startswith("pbkdf2_sha256$200000$"))

        # 直接拿 password_hash 当 Cookie 或 Query 必须被拒绝（彻底消除 Pass-the-Hash）
        r_pth = self.client.get("/threadpool/status", params={"access_hash": stored_hash})
        self.assertEqual(r_pth.status_code, 401)
        r_pth_cookie = self.client.get("/threadpool/status", cookies={"access_token": stored_hash})
        self.assertEqual(r_pth_cookie.status_code, 401)

        # 正确密码登录签发随机独立 Session Token
        token = self._login("TestInitPass123!")
        self.assertNotEqual(token, stored_hash)

        # 使用有效 Session Token 访问管理接口成功
        r_ok = self.client.get("/threadpool/status", headers={"Authorization": f"Bearer {token}"})
        self.assertEqual(r_ok.status_code, 200)

        # 兼容 /video 等 URL 的 ?access_hash=<valid_session_token> 别名
        r_check = self.client.get("/auth/check", params={"access_hash": token})
        self.assertEqual(r_check.status_code, 200)

        # POST /auth/logout 吊销该会话并清除 Cookie
        r_out = self.client.post("/auth/logout", headers={"Authorization": f"Bearer {token}"})
        self.assertEqual(r_out.status_code, 200)
        r_after_out = self.client.get("/threadpool/status", headers={"Authorization": f"Bearer {token}"})
        self.assertEqual(r_after_out.status_code, 401)

        # 修改密码必须吊销全部已有会话
        token2 = self._login("TestInitPass123!")
        r_chg = self.client.post(
            "/auth/change-password",
            data={"current_password": "TestInitPass123!", "new_password": "NewStrongPass456!"},
        )
        self.assertEqual(r_chg.status_code, 200)
        self.assertNotIn("hash", r_chg.json())

        # 旧会话已被吊销
        self.assertEqual(
            self.client.get("/threadpool/status", headers={"Authorization": f"Bearer {token2}"}).status_code,
            401,
        )
        # 切回原测试密码，确保其他用例一致
        self.assertTrue(AccessPasswordManager.update_password("TestInitPass123!"))

    def test_04_rate_limiting_on_auth_verify(self):
        for _ in range(10):
            r = self.client.post("/auth/verify", json={"password": "wrong-password"})
            self.assertEqual(r.status_code, 401)
        r_limited = self.client.post("/auth/verify", json={"password": "wrong-password"})
        self.assertEqual(r_limited.status_code, 429)

    def test_05_legacy_v2_password_migration(self):
        legacy_pw = "legacy_pass_789"
        legacy_hash = hashlib.sha256(f"{legacy_pw}{ncm_config.LEGACY_ACCESS_PASSWORD_SALT}".encode()).hexdigest()
        with open(ncm_config.ACCESS_PASSWORD_FILE, "w", encoding="utf-8") as f:
            json.dump({"password_hash": legacy_hash, "salt_version": "v2"}, f)
        AccessPasswordManager.reset_cache()

        self.assertTrue(AccessPasswordManager.verify_password(legacy_pw))
        upgraded = AccessPasswordManager.load_password_hash()
        self.assertTrue(upgraded.startswith("pbkdf2_sha256$200000$"))

        # 恢复测试密码
        self.assertTrue(AccessPasswordManager.update_password("TestInitPass123!"))

    def test_06_input_validation_level_and_gpu_device(self):
        token = self._login()
        headers = {"Authorization": f"Bearer {token}"}

        # 路径穿越 level 被拒绝
        r1 = self.client.get("/resolve", params={"id": 12345, "level": "../../etc/passwd"})
        self.assertEqual(r1.status_code, 400)
        r2 = self.client.get("/video", params={"id": 12345, "level": "../bad"}, headers=headers)
        self.assertEqual(r2.status_code, 400)

        # 命令/参数注入 gpu_device 被拒绝
        r3 = self.client.get(
            "/video",
            params={"id": 12345, "gpu_device": "/dev/dri/renderD128;touch /tmp/pwn"},
            headers=headers,
        )
        self.assertEqual(r3.status_code, 400)
        r4 = self.client.get("/resolve", params={"id": 12345, "gpu_device": "/etc/passwd"})
        self.assertEqual(r4.status_code, 400)

    def test_07_cookie_hygiene_and_logout_cache_clear(self):
        token = self._login()
        headers = {"Authorization": f"Bearer {token}"}

        # 导入 Cookie 必须走 Body（Query 无效）
        r_bad = self.client.post("/cookie/import?cookie=MUSIC_U=secret_cookie_value", headers=headers)
        self.assertEqual(r_bad.status_code, 400)

        r_imp = self.client.post(
            "/cookie/import",
            json={"cookie": "MUSIC_U=super_secret_vip_cookie_12345; os=pc"},
            headers=headers,
        )
        self.assertEqual(r_imp.status_code, 200)

        # /cookie/refresh 绝不回显明文 Cookie
        r_ref = self.client.get("/cookie/refresh", headers=headers)
        self.assertEqual(r_ref.status_code, 200)
        ref_body = r_ref.json()
        self.assertTrue(ref_body.get("has_cookie"))
        self.assertNotIn("cookie", ref_body)
        self.assertNotIn("super_secret_vip_cookie", r_ref.text)

        # Logout() 必须同时清除磁盘文件与内存缓存
        with patch.object(LoginProtocol, "Logout", wraps=routes._ensure_login_handler().Logout):
            with patch("requests.Session.get", return_value=MockResponse(200, {"code": 200})):
                r_logout = self.client.post("/logout", headers=headers)
                self.assertEqual(r_logout.status_code, 200)
        self.assertIsNone(CookieManager.load_cookie(use_cache=True))
        self.assertFalse(os.path.exists(ncm_config.COOKIE_FILE))

        # 若文件在外部被删除，refresh_cache() 必须清空 _cached_cookie
        CookieManager.save_cookie("MUSIC_U=another_secret_cookie_67890")
        self.assertIsNotNone(CookieManager.load_cookie(use_cache=True))
        os.remove(ncm_config.COOKIE_FILE)
        self.assertIsNone(CookieManager.refresh_cache())
        self.assertIsNone(CookieManager.load_cookie(use_cache=True))

    # ==================== 2. Phase 1 & 2: SQLite / VRChat / Bilibili / Stream ====================
    def test_08_sqlite_wal_song_info_cache_and_empty_lyrics_guard(self):
        test_db_path = os.path.join(_TEST_TMP_DIR.name, "unit_cache.db")
        mgr = DatabaseManager(db_file=test_db_path)

        conn = sqlite3.connect(test_db_path)
        mode = conn.execute("PRAGMA journal_mode").fetchone()[0]
        conn.close()
        self.assertEqual(mode.lower(), "wal")

        # 空歌词不会被持久化缓存
        empty_payload = {"code": 200, "data": {"lyrics": {"lrc": {"lyric": ""}, "tlyric": {"lyric": ""}}}}
        self.assertFalse(mgr.save_lyrics(10001, empty_payload))
        self.assertIsNone(mgr.get_lyrics(10001))

        # 有效歌词可缓存并读取
        valid_payload = {"code": 200, "data": {"lyrics": {"lrc": {"lyric": "[00:01.00]Hello"}, "tlyric": {"lyric": ""}}}}
        self.assertTrue(mgr.save_lyrics(10002, valid_payload))
        self.assertEqual(mgr.get_lyrics(10002)["data"]["lyrics"]["lrc"]["lyric"], "[00:01.00]Hello")

        # song_info_cache 正常工作
        detail_payload = {"code": 200, "songs": [{"id": 10002, "name": "Test Song", "ar": [{"name": "Artist"}]}]}
        self.assertTrue(mgr.save_song_info(10002, detail_payload))
        cached_detail = mgr.get_song_info(10002)
        self.assertIsNotNone(cached_detail)
        self.assertEqual(cached_detail["songs"][0]["name"], "Test Song")

    def test_09_play_vrc_headers_null_safety_head_and_cover(self):
        # 模拟上游返回 null 的 name 和 tlyric.lyric，同时验证 song_info_cache 复用避免重复调 song/detail
        detail_mock = MagicMock(return_value={
            "code": 200,
            "songs": [
                {
                    "id": 987654,
                    "name": None,
                    "ar": [{"name": None}],
                    "al": {"picUrl": "https://img.example.com/cover.jpg"},
                }
            ],
        })

        def fake_requests_get(url, **kwargs):
            if "lyrics.0061226.xyz" in url:
                return MockResponse(
                    200,
                    json_data={
                        "code": 200,
                        "data": {"lyrics": {"lrc": {"lyric": "[00:01.00]Line 1"}, "tlyric": {"lyric": None}}},
                    },
                )
            if "img.example.com/cover.jpg" in url:
                return MockResponse(200, content=b"\xff\xd8\xff\xe0FAKEJPEG", headers={"content-type": "image/jpeg"})
            return MockResponse(404)

        with patch.object(UserInteractive, "getSongDetail", detail_mock), patch("requests.get", side_effect=fake_requests_get):
            # Udon 请求
            r_udon = self.client.get("/play/vrc", params={"id": "987654"}, headers={"User-Agent": "VRChat-Udon"})
            self.assertEqual(r_udon.status_code, 200)
            self.assertIn("no-store", r_udon.headers.get("cache-control", "").lower())
            self.assertIn("user-agent", r_udon.headers.get("vary", "").lower())
            self.assertIn("range", r_udon.headers.get("vary", "").lower())

            body = r_udon.json()
            for key in ("songName", "artist", "lyric", "transLyric"):
                self.assertIsInstance(body[key], str, f"{key} 必须为非 null 字符串")
            self.assertEqual(body["songName"], "未知歌曲")
            self.assertEqual(body["artist"], "未知歌手")
            self.assertEqual(body["transLyric"], "")

            # HEAD /play/vrc 与 Accept: audio/* 均应走音频分支 (302) 避免播放器探测误收 JSON
            with patch.object(UserInteractive, "getDownloadUrl", return_value={"url": "https://cdn.example.com/987654.mp3"}):
                r_head = self.client.head("/play/vrc", params={"id": "987654"}, headers={"User-Agent": "VRChat-Udon"}, follow_redirects=False)
                self.assertEqual(r_head.status_code, 302)
                r_accept = self.client.get("/play/vrc", params={"id": "987654"}, headers={"User-Agent": "GenericClient/1.0", "Accept": "audio/mpeg, audio/*"}, follow_redirects=False)
                self.assertEqual(r_accept.status_code, 302)

            # /play/vrc/cover?id=987654 直接生效且命中 song_info_cache（detail_mock 仅被调用 1 次）
            r_cover = self.client.get("/play/vrc/cover", params={"id": "987654"})
            self.assertEqual(r_cover.status_code, 200)
            self.assertEqual(r_cover.headers.get("content-type"), "image/jpeg")
            self.assertEqual(detail_mock.call_count, 1)

        # 上游图床返回非 200 或非 image/* 时拒绝返回 200
        with patch("requests.get", return_value=MockResponse(500, content=b"error", headers={"content-type": "text/html"})):
            r_bad_cover = self.client.get("/play/vrc/cover", params={"id": "987654"})
            self.assertEqual(r_bad_cover.status_code, 502)

        with patch("requests.get", return_value=MockResponse(200, content=b"<html>oops</html>", headers={"content-type": "text/html"})):
            r_bad_ct = self.client.get("/play/vrc/cover", params={"id": "987654"})
            self.assertEqual(r_bad_ct.status_code, 502)

    def test_10_play_vrc_invalid_id_player_ua_signed_url_and_bili_full_url(self):
        # 非法非数字 ID 必须返回 400 而非 500
        self.assertEqual(self.client.get("/play/vrc", params={"id": "not-a-number"}).status_code, 400)
        self.assertEqual(self.client.get("/play/vrc", params={"id": "https://www.bilibili.com/video/invalid"}).status_code, 400)

        # 扩展播放器 UA (UnityVideo / ExoPlayer) 命中 302；带 sign 参数的 URL 不追加 _t
        signed_url = "https://cdn.example.com/audio.mp3?sign=abcdef&expires=9999999999"
        plain_url = "https://m801.music.126.net/song.mp3"

        with patch.object(UserInteractive, "getDownloadUrl", return_value={"success": True, "url": signed_url}):
            r_signed = self.client.get(
                "/play/vrc",
                params={"id": "123456"},
                headers={"User-Agent": "UnityVideoPlayer/2022"},
                follow_redirects=False,
            )
            self.assertEqual(r_signed.status_code, 302)
            self.assertEqual(r_signed.headers["location"], signed_url)
            self.assertIn("no-store", r_signed.headers.get("cache-control", "").lower())
            self.assertIn("user-agent", r_signed.headers.get("vary", "").lower())

        with patch.object(UserInteractive, "getDownloadUrl", return_value={"success": True, "url": plain_url}):
            r_plain = self.client.get(
                "/play/vrc",
                params={"id": "123456"},
                headers={"User-Agent": "ExoPlayerLib/2.18"},
                follow_redirects=False,
            )
            self.assertEqual(r_plain.status_code, 302)
            self.assertTrue(r_plain.headers["location"].startswith(f"{plain_url}?_t="))

        # 完整 B站链接识别并重定向，同时清理 IP 封面缓存
        routes.set_ip_session("testclient", 123456)
        with patch.object(routes._ensure_bili_video_handler(), "getPlayUrl", return_value="https://upos.bilivideo.com/test.mp4") as m_bili:
            r_bili = self.client.get(
                "/play/vrc",
                params={"id": "https://www.bilibili.com/video/BV1xx411c7mD/?p=1"},
                follow_redirects=False,
            )
            self.assertEqual(r_bili.status_code, 302)
            self.assertEqual(r_bili.headers["location"], "https://upos.bilivideo.com/test.mp4")
            m_bili.assert_called_once()
            self.assertEqual(m_bili.call_args[0][0], "BV1xx411c7mD")
        self.assertNotIn("testclient", routes.ip_session_cache)

    def test_11_stream_range_206_and_response_close(self):
        upstream_resp = MockResponse(
            status_code=206,
            content=b"0123456789",
            headers={
                "Content-Type": "audio/mpeg",
                "Content-Length": "10",
                "Content-Range": "bytes 0-9/100",
            },
        )
        with patch.object(UserInteractive, "getDownloadUrl", return_value={"success": True, "url": "https://cdn.example.com/a.mp3"}), \
             patch("requests.get", return_value=upstream_resp) as m_get:
            r = self.client.get("/stream", params={"id": "12345"}, headers={"Range": "bytes=0-9"})
            self.assertEqual(r.status_code, 206)
            self.assertEqual(r.headers.get("content-range"), "bytes 0-9/100")
            self.assertEqual(r.content, b"0123456789")
            self.assertEqual(m_get.call_args[1]["headers"]["Range"], "bytes=0-9")
            self.assertTrue(upstream_resp.closed)

    def test_12_bili_wbi_signing_and_video_windows_escape_and_playlist_fields(self):
        # 1. WBI 签名测试
        bili = BiliVideo()
        signed = bili.enc_wbi(
            {"bvid": "BV1xx411c7mD", "cid": "123", "qn": 64},
            img_key="7cd084941338484aae1ad9425b84077c",
            sub_key="4932caff0ff746eab6f01bf08b70ac45",
        )
        self.assertIn("wts", signed)
        self.assertIn("w_rid", signed)
        self.assertEqual(len(signed["w_rid"]), 32)

        # 2. Windows subtitles 路径转义测试
        escaped = VideoGenerator._escape_ffmpeg_subtitles_path(r"C:\Users\demo\lyrics.srt")
        self.assertEqual(escaped, r"C\:/Users/demo/lyrics.srt")

        # 3. /playlist/tracks 返回 creator 和 playCount
        fake_playlist_detail = {
            "code": 200,
            "playlist": {
                "id": 777,
                "name": "My Playlist",
                "creator": {"nickname": "Tester"},
                "coverImgUrl": "https://img.example.com/pl.jpg",
                "playCount": 123456,
                "trackCount": 1,
                "trackIds": [{"id": 111}],
            },
        }
        fake_song_batch = {"code": 200, "songs": [{"id": 111, "name": "Song 1"}]}
        with patch.object(UserInteractive, "getPlaylistDetail", return_value=fake_playlist_detail), \
             patch("requests.get", return_value=MockResponse(200, json_data=fake_song_batch)):
            pl_res = UserInteractive.getPlaylistTracks("777")
            self.assertEqual(pl_res["code"], 200)
            self.assertEqual(pl_res["playlist_info"]["creator"], "Tester")
            self.assertEqual(pl_res["playlist_info"]["playCount"], 123456)

    def test_13_lyrics_local_fallback_unified_schema_and_vrcsearch_token_forward(self):
        # 1. lyrics.0061226.xyz 失败时自动回退本地 NeteaseCloudMusicApi /lyric，且统一产出 processed
        def fake_lyric_get(url, **kwargs):
            if "lyrics.0061226.xyz" in url:
                raise ConnectionError("primary down")
            if url.endswith("/lyric"):
                return MockResponse(
                    200,
                    json_data={
                        "code": 200,
                        "lrc": {"lyric": "[00:01.00]Fallback Line"},
                        "tlyric": {"lyric": "[00:01.00]翻译行"},
                        "yrc": {"lyric": "[1000,2000](1000,500,0)Fallback"},
                    },
                )
            return MockResponse(404)

        with patch("requests.get", side_effect=fake_lyric_get):
            r_lrc = self.client.get("/lyric", params={"id": 555666})
            self.assertEqual(r_lrc.status_code, 200)
            lrc_body = r_lrc.json()
            lyrics_node = lrc_body["data"]["lyrics"]
            self.assertEqual(lyrics_node["lrc"]["lyric"], "[00:01.00]Fallback Line")
            self.assertIn("processed", lyrics_node)
            self.assertEqual(lyrics_node["processed"][0]["translation"], "翻译行")

        # 2. /vrcsearch 透传 access_token 至 /video 重定向 URL
        with patch.object(
            UserInteractive,
            "searchSong",
            return_value={"code": 200, "result": {"songs": [{"id": 222333, "name": "Demo", "ar": [{"name": "A"}]}]}},
        ):
            r_vrcsearch = self.client.get(
                "/vrcsearch",
                params={"keywords": "demo", "access_hash": "tok_xyz"},
                follow_redirects=False,
            )
            self.assertEqual(r_vrcsearch.status_code, 302)
            self.assertIn("/video?", r_vrcsearch.headers["location"])
            self.assertIn("access_token=tok_xyz", r_vrcsearch.headers["location"])

    def test_14_video_simple_fallback_kwargs_and_b23_short_link(self):
        # 1. 空歌词降级调用 generate_video_simple 参数不再错位（原 video.py:632,641 bug）
        with patch.object(VideoGenerator, "generate_video_simple", return_value="/tmp/fake.mp4") as m_simple:
            res = VideoGenerator.generate_video(
                audio_url="https://example.com/a.mp3",
                cover_url="https://example.com/c.jpg",
                lyrics_lrc="",
                use_gpu=False,
                threads=4,
                gpu_device="/dev/dri/renderD128",
                song_id=12345,
                level="standard",
            )
            self.assertEqual(res, "/tmp/fake.mp4")
            m_simple.assert_called_once()
            kwargs = m_simple.call_args.kwargs
            self.assertIsNone(kwargs["duration_seconds"])
            self.assertEqual(kwargs["threads"], 4)
            self.assertEqual(kwargs["gpu_device"], "/dev/dri/renderD128")
            self.assertEqual(kwargs["song_id"], 12345)
            self.assertEqual(kwargs["level"], "standard")

        # 2. b23.tv 短链解析
        fake_b23_resp = MockResponse(302, headers={"location": "https://www.bilibili.com/video/BV1ab411c7mD?share=1"})
        with patch("requests.get", return_value=fake_b23_resp), \
             patch.object(routes._ensure_bili_video_handler(), "getPlayUrl", return_value="https://upos.bilivideo.com/short.mp4") as m_bili:
            r = self.client.get("/play/vrc", params={"id": "https://b23.tv/abc1234"}, follow_redirects=False)
            self.assertEqual(r.status_code, 302)
            self.assertEqual(r.headers["location"], "https://upos.bilivideo.com/short.mp4")
            self.assertEqual(m_bili.call_args[0][0], "BV1ab411c7mD")


if __name__ == "__main__":
    unittest.main()
