import time
import requests
from ncm import config as ncm_config
from ncm.utils.cookie import load_cookie

DEFAULT_TIMEOUT = 10


class UserInteractive:
    """用户交互功能类"""

    @staticmethod
    def getDownloadUrl(songID, level="standard", unblock=False, cookie=None):
        """获取歌曲下载链接（支持灰色歌曲检测和备用API）"""
        try:
            if level not in ncm_config.ALLOWED_AUDIO_LEVELS:
                return {"success": False, "error": f"无效的音质等级: {level}"}

            if not cookie:
                cookie = load_cookie()

            def fetch(current_level, current_unblock, current_cookie):
                payload = {
                    "id": songID,
                    "level": current_level,
                    "unblock": "true" if current_unblock else "false",
                }
                if current_cookie:
                    c_str = current_cookie
                    if "os=pc" not in c_str.lower():
                        c_str += "; os=pc"
                    payload["cookie"] = c_str

                if current_unblock:
                    payload["source"] = "migu,qq"

                ts = int(time.time() * 1000)
                url = f"{ncm_config.API_BASE_URL}song/url/v1"
                print(
                    f"📡 [SongURL] 请求 | songID={songID} "
                    f"level={current_level} unblock={current_unblock} ts={ts}"
                )
                resp = requests.post(url, params={"timestamp": ts}, data=payload, timeout=15)
                return resp.json()

            def try_grey_song_api(song_id):
                """尝试使用灰色歌曲备用API获取音源"""
                try:
                    ts = int(time.time() * 1000)
                    grey_api_url = f"{ncm_config.API_BASE_URL}song/url/match"
                    print(f"🔓 检测到灰色/ID不匹配，尝试使用备用API: song_id={song_id}")
                    resp = requests.get(
                        grey_api_url,
                        params={"id": song_id, "timestamp": ts},
                        timeout=30,
                    )
                    data = resp.json()

                    if data.get("code") == 200:
                        url_data = data.get("data")
                        if isinstance(url_data, str) and url_data:
                            print(f"✅ 备用API成功获取音源: {url_data[:80]}...")
                            return {"url": url_data, "level": "grey_unlocked", "source": "grey_api"}
                        if isinstance(url_data, dict):
                            url = url_data.get("url")
                            if url:
                                print(f"✅ 备用API成功获取音源: {url[:80]}...")
                                return {"url": url, "level": url_data.get("type", "grey_unlocked"), "source": "grey_api"}
                    return None
                except Exception as e:
                    print(f"⚠️ 备用API请求失败: {e}")
                    return None

            downloadUrl = None
            song_info = {}

            data = fetch(level, unblock, cookie)

            if "data" in data and isinstance(data["data"], list) and len(data["data"]) > 0:
                song_info = data["data"][0]
                downloadUrl = song_info.get("url")
                api_song_id = song_info.get("id")

                if str(api_song_id) != str(songID):
                    print(f"⚠️ [严重错误] ID不匹配! 请求:{songID} 实际返回:{api_song_id} -> 判定为脏读，丢弃结果。")
                    downloadUrl = None
                else:
                    print(
                        f"📊 [SongURL] API响应正常 | req_id={songID} api_id={api_song_id} "
                        f"url={str(downloadUrl)[:80]}"
                    )

                is_grey = False
                if not downloadUrl:
                    print("⚠️ 未获取到下载链接，可能是灰色歌曲或脏读")
                    is_grey = True
                elif "1325645003.mp3" in downloadUrl:
                    print("⚠️ 检测到酷狗占位符，视为灰色")
                    is_grey = True

                if is_grey:
                    if not unblock:
                        print("🔄 正在尝试开启解灰模式重新获取...")
                        data = fetch(level, True, None)
                    else:
                        print("🔄 正在尝试强制切换咪咕音源...")
                        params_migu = {
                            "id": songID,
                            "level": "standard",
                            "unblock": "true",
                            "source": "migu",
                            "timestamp": int(time.time() * 1000),
                        }
                        migu_url = f"{ncm_config.API_BASE_URL}song/url/v1"
                        data = requests.get(migu_url, params=params_migu, timeout=15).json()

                    if "data" in data and isinstance(data["data"], list) and len(data["data"]) > 0:
                        song_info = data["data"][0]
                        downloadUrl = song_info.get("url")
                        if str(song_info.get("id")) != str(songID):
                            downloadUrl = None

            if not downloadUrl:
                print("⚠️ 常规方式失败(或ID不匹配)，尝试使用备用API...")
                grey_result = try_grey_song_api(songID)
                if grey_result and grey_result.get("url"):
                    return {
                        "success": True,
                        "level": grey_result.get("level", "未知"),
                        "url": grey_result["url"],
                        "raw": {"source": "grey_api"},
                        "is_grey_unlocked": True,
                    }

                print(f"❌ 所有方式均失败，无法获取歌曲 {songID}")
                return {
                    "success": False,
                    "data": data,
                    "error": "获取失败或ID不匹配",
                }

            return {
                "success": True,
                "level": song_info.get("level", "未知"),
                "url": downloadUrl,
                "raw": song_info,
            }

        except Exception as e:
            print(f"❌ 获取下载链接失败: {e}")
            return {"success": False, "error": str(e)}

    @staticmethod
    def getUserAccount(cookie):
        """获取用户账号信息"""
        try:
            if not cookie:
                return None
            url = f"{ncm_config.API_BASE_URL}user/account"
            if "os=pc" not in cookie.lower():
                cookie += "; os=pc"
            response = requests.post(
                url,
                params={"timestamp": int(time.time() * 1000)},
                data={"cookie": cookie},
                timeout=15,
            )
            if response.status_code != 200:
                return None
            return response.json()
        except Exception:
            return None

    @staticmethod
    def searchSong(keywords, limit=30, offset=0, type=1):
        """搜索歌曲"""
        try:
            url = f"{ncm_config.API_BASE_URL}cloudsearch"
            params = {
                "keywords": keywords,
                "limit": limit,
                "offset": offset,
                "type": type,
                "timestamp": int(time.time() * 1000),
            }
            response = requests.get(url, params=params, timeout=DEFAULT_TIMEOUT)
            return response.json()
        except Exception as e:
            return {"code": 500, "message": str(e)}

    @staticmethod
    def getSongDetail(ids):
        """获取歌曲详情"""
        try:
            url = f"{ncm_config.API_BASE_URL}song/detail"
            params = {
                "ids": ids,
                "timestamp": int(time.time() * 1000),
            }
            response = requests.get(url, params=params, timeout=DEFAULT_TIMEOUT)
            return response.json()
        except Exception as e:
            return {"code": 500, "message": str(e)}

    @staticmethod
    def getPlaylistDetail(playlist_id, cookie=None):
        try:
            if not cookie:
                cookie = load_cookie()
            url = f"{ncm_config.API_BASE_URL}playlist/detail"
            params = {"id": playlist_id, "timestamp": int(time.time() * 1000)}
            data = {"cookie": cookie} if cookie else None
            if data:
                response = requests.post(url, params=params, data=data, timeout=20)
            else:
                response = requests.get(url, params=params, timeout=20)
            return response.json()
        except Exception as e:
            return {"code": 500, "message": str(e)}

    @staticmethod
    def getPlaylistTracks(playlist_id, cookie=None):
        try:
            playlist_data = UserInteractive.getPlaylistDetail(playlist_id, cookie)
            if playlist_data.get("code") != 200:
                return playlist_data

            playlist = playlist_data.get("playlist") or {}
            track_ids = [item.get("id") for item in (playlist.get("trackIds") or []) if item.get("id") is not None]
            creator_obj = playlist.get("creator") or {}
            creator_name = creator_obj.get("nickname") or "未知"
            playlist_info = {
                "id": playlist.get("id"),
                "name": playlist.get("name") or "未知歌单",
                "creator": creator_name,
                "coverImgUrl": playlist.get("coverImgUrl") or "",
                "playCount": playlist.get("playCount", 0),
                "trackCount": playlist.get("trackCount", len(track_ids)),
            }

            if not track_ids:
                return {
                    "code": 200,
                    "playlist_info": playlist_info,
                    "songs": [],
                    "total": 0,
                }

            batch_size = 1000
            all_songs = []
            for i in range(0, len(track_ids), batch_size):
                batch_ids = track_ids[i : i + batch_size]
                ids_str = ",".join(map(str, batch_ids))
                url = f"{ncm_config.API_BASE_URL}song/detail"
                params = {"ids": ids_str, "timestamp": int(time.time() * 1000)}
                if cookie:
                    resp = requests.post(url, params=params, data={"cookie": cookie}, timeout=20)
                else:
                    resp = requests.get(url, params=params, timeout=20)
                batch_data = resp.json()
                if batch_data.get("code") == 200:
                    all_songs.extend(batch_data.get("songs", []))

            return {
                "code": 200,
                "playlist_info": playlist_info,
                "songs": all_songs,
                "total": len(all_songs),
            }
        except Exception as e:
            return {"code": 500, "message": str(e)}
