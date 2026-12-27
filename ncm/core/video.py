"""
视频生成模块
将音乐MP3 + 封面图片 + 歌词 合成为MP4视频，供VRChat USharpVideo使用
包含：
- 参数白名单校验（防止路径穿越与 FFmpeg 参数注入）
- per-cache_key singleflight 互斥锁（消除重复转码 Cache Stampede）
- FFmpeg 子进程超时强制 kill（防止孤儿/僵尸进程）
- 硬件编码器探测结果缓存
- Windows/Linux 通用 subtitles 路径转义
- video_cache 磁盘配额与 LRU 淘汰
"""
import contextlib
import json
import multiprocessing
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from typing import Dict, Optional, Tuple
import requests
from PIL import Image, ImageDraw, ImageFont

from ncm import config as ncm_config


class VideoGenerator:
    """视频生成器"""

    # 缓存目录 - 统一锚定至 DATA_DIR
    CACHE_DIR = ncm_config.VIDEO_CACHE_DIR

    # per-cache_key singleflight 锁表: {cache_key: [Lock, ref_count]}
    _flight_guard = threading.Lock()
    _flight_locks: Dict[str, list] = {}

    # 硬件编码器探测结果缓存: {(use_gpu, gpu_device): encoder_conf}
    _encoder_cache_lock = threading.Lock()
    _encoder_cache: Dict[Tuple[bool, Optional[str]], Dict] = {}

    @staticmethod
    def _validate_level(level: str) -> str:
        if level not in ncm_config.ALLOWED_AUDIO_LEVELS:
            raise ValueError(f"无效的音质等级: {level}")
        return level

    @staticmethod
    def _validate_gpu_device(gpu_device: Optional[str]) -> Optional[str]:
        if gpu_device is None or gpu_device == "":
            return None
        if not ncm_config.GPU_DEVICE_PATTERN.match(gpu_device):
            raise ValueError(f"非法的 GPU 设备路径: {gpu_device}")
        return gpu_device

    @staticmethod
    @contextlib.contextmanager
    def _singleflight(cache_key: Optional[str]):
        """同一 cache_key 的并发生成只允许一个线程执行 FFmpeg，其余等待并复用结果"""
        if not cache_key:
            yield
            return

        with VideoGenerator._flight_guard:
            entry = VideoGenerator._flight_locks.get(cache_key)
            if entry is None:
                entry = [threading.Lock(), 0]
                VideoGenerator._flight_locks[cache_key] = entry
            entry[1] += 1
            lock = entry[0]

        try:
            with lock:
                yield
        finally:
            with VideoGenerator._flight_guard:
                entry = VideoGenerator._flight_locks.get(cache_key)
                if entry is not None:
                    entry[1] -= 1
                    if entry[1] <= 0:
                        VideoGenerator._flight_locks.pop(cache_key, None)

    @staticmethod
    def _get_ffmpeg_path() -> str:
        """Linux 上优先使用系统 FFmpeg，避免 Conda 库冲突"""
        if sys.platform.startswith("linux") and os.path.exists("/usr/bin/ffmpeg"):
            return "/usr/bin/ffmpeg"
        return "ffmpeg"

    @staticmethod
    def _ensure_cache_dir() -> None:
        os.makedirs(VideoGenerator.CACHE_DIR, exist_ok=True)

    @staticmethod
    def _get_cache_key(song_id, level: str, with_lyrics: bool = True) -> str:
        safe_level = VideoGenerator._validate_level(level)
        safe_id = int(song_id)
        lyrics_suffix = "lyrics" if with_lyrics else "simple"
        return f"{safe_id}_{safe_level}_{lyrics_suffix}"

    @staticmethod
    def _get_cached_video(song_id, level: str, with_lyrics: bool = True) -> Optional[str]:
        """获取已完成的缓存视频（仅读取原子替换后的 .mp4）"""
        VideoGenerator._ensure_cache_dir()
        cache_key = VideoGenerator._get_cache_key(song_id, level, with_lyrics)
        cache_path = os.path.join(VideoGenerator.CACHE_DIR, f"{cache_key}.mp4")

        if os.path.exists(cache_path):
            try:
                file_size = os.path.getsize(cache_path)
            except OSError:
                return None

            if file_size > 1024 * 1024:
                # 更新访问时间以支持 LRU
                try:
                    os.utime(cache_path, None)
                except OSError:
                    pass
                print(f"✅ 使用缓存视频: {cache_path} ({file_size / 1024 / 1024:.2f} MB)")
                return cache_path

            print(f"⚠️ 缓存文件异常（{file_size} bytes），将重新生成")
            try:
                os.remove(cache_path)
            except OSError:
                pass
        return None

    @staticmethod
    def _enforce_cache_quota(keep_path: Optional[str] = None) -> None:
        """按 LRU 淘汰最旧的缓存文件，将 video_cache 控制在配置配额内"""
        max_bytes = max(1, ncm_config.VIDEO_CACHE_MAX_SIZE_MB) * 1024 * 1024
        cache_dir = VideoGenerator.CACHE_DIR
        if not os.path.isdir(cache_dir):
            return

        keep_abs = os.path.abspath(keep_path) if keep_path else None
        entries = []
        total_size = 0
        now = time.time()

        try:
            for name in os.listdir(cache_dir):
                full_path = os.path.join(cache_dir, name)
                if not os.path.isfile(full_path):
                    continue
                # 顺便清理超过 1 小时的残留 .tmp 文件
                if name.endswith(".tmp"):
                    try:
                        if now - os.path.getmtime(full_path) > 3600:
                            os.remove(full_path)
                    except OSError:
                        pass
                    continue
                if not name.endswith(".mp4"):
                    continue
                try:
                    st = os.stat(full_path)
                    total_size += st.st_size
                    entries.append((st.st_mtime, st.st_size, os.path.abspath(full_path)))
                except OSError:
                    continue

            if total_size <= max_bytes:
                return

            entries.sort(key=lambda item: item[0])  # 最旧的优先淘汰
            for _, size, path in entries:
                if total_size <= max_bytes:
                    break
                if keep_abs and path == keep_abs:
                    continue
                try:
                    os.remove(path)
                    total_size -= size
                    print(f"🧹 [VideoCache LRU] 已淘汰旧缓存: {os.path.basename(path)}")
                except OSError:
                    pass
        except Exception as e:
            print(f"⚠️ [VideoCache LRU] 配额清理异常: {e}")

    @staticmethod
    def _save_to_cache(video_path: str, song_id, level: str, with_lyrics: bool = True) -> str:
        """保存视频到持久化缓存"""
        try:
            VideoGenerator._ensure_cache_dir()
            cache_key = VideoGenerator._get_cache_key(song_id, level, with_lyrics)
            cache_path = os.path.join(VideoGenerator.CACHE_DIR, f"{cache_key}.mp4")

            if os.path.abspath(video_path) == os.path.abspath(cache_path):
                VideoGenerator._enforce_cache_quota(keep_path=cache_path)
                return cache_path

            shutil.move(video_path, cache_path)
            VideoGenerator._enforce_cache_quota(keep_path=cache_path)
            print(f"💾 视频已持久化存储: {cache_path}")
            return cache_path
        except Exception as e:
            print(f"⚠️ 缓存保存失败: {e}")
            return video_path

    @staticmethod
    def _escape_ffmpeg_subtitles_path(path: str) -> str:
        """转义 FFmpeg subtitles 滤镜路径（兼容 Windows 盘符冒号与特殊字符）"""
        normalized = path.replace("\\", "/")
        # FFmpeg filtergraph 参数内特殊字符转义
        escaped = (
            normalized.replace(":", "\\:")
            .replace("'", "\\'")
            .replace(",", "\\,")
            .replace("[", "\\[")
            .replace("]", "\\]")
        )
        return escaped

    @staticmethod
    def _build_clean_env(use_gpu: bool, enc_conf: Dict, gpu_device: Optional[str]) -> Dict[str, str]:
        env = os.environ.copy()
        for key in list(env.keys()):
            if "CONDA" in key or "LD_PRELOAD" in key:
                del env[key]
        if use_gpu and enc_conf.get("encoder") == "h264_vaapi":
            env["LIBVA_DRIVER_NAME"] = "iHD"
            env["LIBVA_DRM_DEVICE"] = enc_conf.get("device") or gpu_device or "/dev/dri/renderD128"
            env["LIBVA_DRIVERS_PATH"] = "/usr/lib/x86_64-linux-gnu/dri"
        return env

    @staticmethod
    def _run_ffmpeg(cmd: list, env: Dict[str, str], timeout: int = 270) -> subprocess.CompletedProcess:
        """以 Popen 运行 FFmpeg，超时强制 kill 防止孤儿/僵尸进程"""
        proc = subprocess.Popen(
            cmd,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=env,
        )
        try:
            stdout, stderr = proc.communicate(timeout=timeout)
            return subprocess.CompletedProcess(cmd, proc.returncode, stdout, stderr)
        except subprocess.TimeoutExpired:
            try:
                proc.kill()
            except OSError:
                pass
            try:
                proc.communicate(timeout=5)
            except Exception:
                pass
            raise TimeoutError(f"FFmpeg 执行超时（超过 {timeout} 秒），已强制终止子进程")

    @staticmethod
    def _software_encoder_conf() -> Dict:
        return {
            "encoder": "libx264",
            "encoder_args": ["-preset", "fast", "-crf", "23"],
            "vf_suffix": None,
            "pre_args": [],
        }

    @staticmethod
    def _select_encoder(use_gpu: bool = False, gpu_device: Optional[str] = None) -> Dict:
        """选择编码器并缓存探测结果，按需启用硬件加速"""
        validated_device = VideoGenerator._validate_gpu_device(gpu_device)
        if not use_gpu:
            return VideoGenerator._software_encoder_conf()

        cache_key = (bool(use_gpu), validated_device)
        with VideoGenerator._encoder_cache_lock:
            cached = VideoGenerator._encoder_cache.get(cache_key)
            if cached is not None:
                return dict(cached)

        result = VideoGenerator._probe_encoder(validated_device)
        with VideoGenerator._encoder_cache_lock:
            VideoGenerator._encoder_cache[cache_key] = dict(result)
        return result

    @staticmethod
    def _probe_encoder(gpu_device: Optional[str] = None) -> Dict:
        platform = sys.platform
        if platform == "darwin":
            return {
                "encoder": "h264_videotoolbox",
                "encoder_args": ["-b:v", "4M"],
                "vf_suffix": None,
                "pre_args": [],
            }

        if platform.startswith("linux"):
            device = gpu_device or "/dev/dri/renderD128"
            if not os.path.exists(device):
                for i in range(128, 132):
                    alt_device = f"/dev/dri/renderD{i}"
                    if os.path.exists(alt_device):
                        device = alt_device
                        break
                else:
                    return VideoGenerator._software_encoder_conf()

            if not os.access(device, os.R_OK | os.W_OK):
                return VideoGenerator._software_encoder_conf()

            driver_paths = [
                "/usr/lib/x86_64-linux-gnu/dri/iHD_drv_video.so",
                "/usr/lib/x86_64-linux-gnu/dri/i965_drv_video.so",
            ]
            if not any(os.path.exists(p) for p in driver_paths):
                return VideoGenerator._software_encoder_conf()

            try:
                test_env = os.environ.copy()
                for key in list(test_env.keys()):
                    if "CONDA" in key or "LD_PRELOAD" in key:
                        del test_env[key]
                test_env["LIBVA_DRIVER_NAME"] = "iHD"
                test_env["LIBVA_DRM_DEVICE"] = device
                test_env["LIBVA_DRIVERS_PATH"] = "/usr/lib/x86_64-linux-gnu/dri"

                ffmpeg_path = VideoGenerator._get_ffmpeg_path()
                test_result = subprocess.run(
                    [
                        ffmpeg_path,
                        "-init_hw_device",
                        f"vaapi=va:{device}",
                        "-f",
                        "lavfi",
                        "-i",
                        "nullsrc",
                        "-t",
                        "0.001",
                        "-f",
                        "null",
                        "-",
                    ],
                    capture_output=True,
                    text=True,
                    timeout=5,
                    env=test_env,
                )
                if test_result.returncode != 0:
                    return VideoGenerator._software_encoder_conf()
            except Exception:
                return VideoGenerator._software_encoder_conf()

            return {
                "encoder": "h264_vaapi",
                "encoder_args": ["-compression_level", "2"],
                "vf_suffix": "format=nv12,hwupload=extra_hw_frames=64",
                "pre_args": ["-init_hw_device", f"vaapi=va:{device}", "-filter_hw_device", "va"],
                "device": device,
            }

        if platform.startswith("win"):
            return {
                "encoder": "h264_nvenc",
                "encoder_args": ["-b:v", "4M"],
                "vf_suffix": None,
                "pre_args": [],
            }

        return VideoGenerator._software_encoder_conf()

    @staticmethod
    def parse_lrc(lrc_text):
        """解析 LRC 格式歌词"""
        if not lrc_text:
            return []

        lyrics = []
        for line in lrc_text.split("\n"):
            match = re.search(r"\[(\d{2}):(\d{2})[\.:,](\d{2,3})\](.*)", line)
            if match:
                m, s, ms_str, text = match.groups()
                text = text.strip()
                if not text:
                    continue
                ms = int(ms_str.ljust(3, "0")[:3])
                total_seconds = int(m) * 60 + int(s) + ms / 1000.0
                lyrics.append((total_seconds, text))
        return lyrics

    @staticmethod
    def generate_lyrics_srt(lyrics, translation_lyrics=None):
        """生成 SRT 字幕文件内容"""
        if not lyrics:
            return ""

        srt_content = []
        trans_map = {}
        if translation_lyrics:
            for t, text in translation_lyrics:
                trans_map[t] = text

        for i, (time_sec, text) in enumerate(lyrics):
            end_time_sec = lyrics[i + 1][0] if i + 1 < len(lyrics) else time_sec + 5.0
            start_time = VideoGenerator._seconds_to_srt_time(time_sec)
            end_time = VideoGenerator._seconds_to_srt_time(end_time_sec)

            translation = None
            for t_time, t_text in trans_map.items():
                if abs(time_sec - t_time) < 1.0:
                    translation = t_text
                    break

            full_text = f"{text}\n{translation}" if translation else text
            srt_content.append(f"{i + 1}")
            srt_content.append(f"{start_time} --> {end_time}")
            srt_content.append(full_text)
            srt_content.append("")

        return "\n".join(srt_content)

    @staticmethod
    def _seconds_to_srt_time(seconds: float) -> str:
        hours = int(seconds // 3600)
        minutes = int((seconds % 3600) // 60)
        secs = int(seconds % 60)
        millis = int((seconds % 1) * 1000)
        return f"{hours:02d}:{minutes:02d}:{secs:02d},{millis:03d}"

    @staticmethod
    def create_lyric_image(lyrics, width=960, height=1080, font_size=40):
        img = Image.new("RGB", (width, height), color="black")
        draw = ImageDraw.Draw(img)
        try:
            font = ImageFont.truetype("/System/Library/Fonts/PingFang.ttc", font_size)
        except Exception:
            try:
                font = ImageFont.truetype("/System/Library/Fonts/Hiragino Sans GB.ttc", font_size)
            except Exception:
                font = ImageFont.load_default()

        y_offset = 50
        for _, text in lyrics[:20]:
            draw.text((50, y_offset), text, fill="white", font=font)
            y_offset += font_size + 20
            if y_offset > height - 100:
                break

        temp_img = tempfile.NamedTemporaryFile(delete=False, suffix=".png")
        img.save(temp_img.name)
        return temp_img.name

    @staticmethod
    def _download_audio_and_cover(audio_url: str, cover_url: str, temp_dir: str, cover_size: Tuple[int, int]):
        audio_path = os.path.join(temp_dir, "audio.mp3")
        headers = {
            "User-Agent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
            "Accept": "*/*",
            "Accept-Encoding": "identity",
            "Connection": "keep-alive",
        }
        with requests.get(audio_url, timeout=60, headers=headers, stream=True) as audio_response:
            audio_response.raise_for_status()
            with open(audio_path, "wb") as f:
                for chunk in audio_response.iter_content(chunk_size=8192):
                    if chunk:
                        f.write(chunk)

        audio_size = os.path.getsize(audio_path)
        if audio_size < 10240:
            raise ValueError(f"音频文件大小异常: {audio_size} bytes")

        cover_path = os.path.join(temp_dir, "cover.jpg")
        cover_response = requests.get(cover_url, timeout=30)
        cover_response.raise_for_status()
        with open(cover_path, "wb") as f:
            f.write(cover_response.content)

        with Image.open(cover_path) as img:
            if img.mode == "RGBA":
                background = Image.new("RGB", img.size, (255, 255, 255))
                background.paste(img, mask=img.split()[3])
                img = background
            elif img.mode != "RGB":
                img = img.convert("RGB")
            img = img.resize(cover_size, Image.Resampling.LANCZOS)
            cover_resized = os.path.join(temp_dir, "cover_resized.jpg")
            img.save(cover_resized, quality=95)

        return audio_path, cover_resized

    @staticmethod
    def generate_video(
        audio_url,
        cover_url,
        lyrics_lrc,
        translation_lrc=None,
        song_name="未知歌曲",
        artist="未知歌手",
        use_gpu=False,
        threads=None,
        gpu_device=None,
        song_id=None,
        level="standard",
        ffmpeg_timeout=540,
    ):
        """生成带字幕的 MP4 视频（含 singleflight 去重、超时强杀、LRU 配额控制）"""
        safe_level = VideoGenerator._validate_level(level)
        safe_gpu = VideoGenerator._validate_gpu_device(gpu_device)
        print(f"🎬 开始生成视频: {song_name} - {artist} (ID: {song_id})")

        # 提前解析歌词，若无有效歌词直接走简化模式（避免重复下载及错位参数 bug）
        lyrics_parsed = VideoGenerator.parse_lrc(lyrics_lrc)
        translation_parsed = VideoGenerator.parse_lrc(translation_lrc) if translation_lrc else None
        srt_content = VideoGenerator.generate_lyrics_srt(lyrics_parsed, translation_parsed)
        if not srt_content or not srt_content.strip():
            print("⚠️ 字幕内容为空，自动降级为简化模式")
            return VideoGenerator.generate_video_simple(
                audio_url=audio_url,
                cover_url=cover_url,
                duration_seconds=None,
                use_gpu=use_gpu,
                threads=threads,
                gpu_device=safe_gpu,
                song_id=song_id,
                level=safe_level,
            )

        cache_key = VideoGenerator._get_cache_key(song_id, safe_level, with_lyrics=True) if song_id else None

        with VideoGenerator._singleflight(cache_key):
            if song_id:
                cached_video = VideoGenerator._get_cached_video(song_id, safe_level, with_lyrics=True)
                if cached_video:
                    return cached_video

            VideoGenerator._ensure_cache_dir()
            unique_id = uuid.uuid4().hex[:8]
            thread_id = threading.current_thread().ident

            if song_id and cache_key:
                final_path = os.path.join(VideoGenerator.CACHE_DIR, f"{cache_key}.mp4")
                output_path = os.path.join(VideoGenerator.CACHE_DIR, f"{cache_key}_{unique_id}_{thread_id}.tmp")
            else:
                final_path = None
                temp_base = tempfile.mkdtemp(prefix=f"ncm_video_{unique_id}_")
                output_path = os.path.join(temp_base, "output.mp4")

            temp_dir = tempfile.mkdtemp(prefix=f"ncm_temp_{unique_id}_")
            try:
                audio_path, cover_resized = VideoGenerator._download_audio_and_cover(
                    audio_url, cover_url, temp_dir, (1080, 1080)
                )

                srt_path = os.path.join(temp_dir, "lyrics.srt")
                with open(srt_path, "w", encoding="utf-8") as f:
                    f.write(srt_content)

                if not os.path.exists(srt_path) or os.path.getsize(srt_path) == 0:
                    raise RuntimeError("字幕文件写入失败")

                enc_conf = VideoGenerator._select_encoder(use_gpu, safe_gpu)
                encoder = enc_conf["encoder"]
                thread_count = str(threads if threads and threads > 0 else (multiprocessing.cpu_count() or 2))

                escaped_srt = VideoGenerator._escape_ffmpeg_subtitles_path(srt_path)
                vf_chain = (
                    "scale=1920:1080:force_original_aspect_ratio=decrease,"
                    "pad=1920:1080:(ow-iw)/2:(oh-ih)/2:black,"
                    f"subtitles='{escaped_srt}'"
                )
                if enc_conf["vf_suffix"]:
                    vf_chain = f"{vf_chain},{enc_conf['vf_suffix']}"

                pix_fmt_args = [] if encoder in ("h264_qsv", "h264_vaapi") else ["-pix_fmt", "yuv420p"]
                ffmpeg_cmd = (
                    [VideoGenerator._get_ffmpeg_path(), "-threads", thread_count]
                    + enc_conf["pre_args"]
                    + [
                        "-loop", "1",
                        "-framerate", "25",
                        "-i", cover_resized,
                        "-i", audio_path,
                        "-vf", vf_chain,
                        "-c:v", encoder,
                    ]
                    + enc_conf["encoder_args"]
                    + ["-c:a", "aac", "-b:a", "192k", "-ar", "44100"]
                    + pix_fmt_args
                    + [
                        "-shortest",
                        "-fflags", "+shortest",
                        "-max_interleave_delta", "0",
                        "-vsync", "cfr",
                        "-async", "1",
                        "-movflags", "+faststart",
                        "-f", "mp4",
                        "-y",
                        output_path,
                    ]
                )

                env = VideoGenerator._build_clean_env(use_gpu, enc_conf, safe_gpu)
                result = VideoGenerator._run_ffmpeg(ffmpeg_cmd, env=env, timeout=ffmpeg_timeout)
                if result.returncode != 0:
                    raise RuntimeError(f"FFmpeg执行失败: {result.stderr}")

                if song_id and final_path:
                    os.replace(output_path, final_path)
                    VideoGenerator._enforce_cache_quota(keep_path=final_path)
                    output_path = final_path

                return output_path
            except Exception:
                if song_id and os.path.exists(output_path) and output_path != final_path:
                    try:
                        os.remove(output_path)
                    except OSError:
                        pass
                raise
            finally:
                shutil.rmtree(temp_dir, ignore_errors=True)

    @staticmethod
    def generate_video_simple(
        audio_url,
        cover_url,
        duration_seconds=None,
        use_gpu=False,
        threads=None,
        gpu_device=None,
        song_id=None,
        level="standard",
        ffmpeg_timeout=270,
    ):
        """简化版视频生成（无字幕）"""
        safe_level = VideoGenerator._validate_level(level)
        safe_gpu = VideoGenerator._validate_gpu_device(gpu_device)
        print(f"🎬 开始生成简单视频 (ID: {song_id})")

        cache_key = VideoGenerator._get_cache_key(song_id, safe_level, with_lyrics=False) if song_id else None

        with VideoGenerator._singleflight(cache_key):
            if song_id:
                cached_video = VideoGenerator._get_cached_video(song_id, safe_level, with_lyrics=False)
                if cached_video:
                    return cached_video

            VideoGenerator._ensure_cache_dir()
            unique_id = uuid.uuid4().hex[:8]
            thread_id = threading.current_thread().ident

            if song_id and cache_key:
                final_path = os.path.join(VideoGenerator.CACHE_DIR, f"{cache_key}.mp4")
                output_path = os.path.join(VideoGenerator.CACHE_DIR, f"{cache_key}_{unique_id}_{thread_id}.tmp")
            else:
                final_path = None
                temp_base = tempfile.mkdtemp(prefix=f"ncm_video_{unique_id}_")
                output_path = os.path.join(temp_base, "output.mp4")

            temp_dir = tempfile.mkdtemp(prefix=f"ncm_temp_{unique_id}_")
            try:
                audio_path, cover_resized = VideoGenerator._download_audio_and_cover(
                    audio_url, cover_url, temp_dir, (1920, 1080)
                )

                enc_conf = VideoGenerator._select_encoder(use_gpu, safe_gpu)
                encoder = enc_conf["encoder"]
                thread_count = str(threads if threads and threads > 0 else (multiprocessing.cpu_count() or 2))

                vf_chain = "scale=1920:1080:force_original_aspect_ratio=decrease,pad=1920:1080:(ow-iw)/2:(oh-ih)/2:black"
                if enc_conf["vf_suffix"]:
                    vf_chain = f"{vf_chain},{enc_conf['vf_suffix']}"

                pix_fmt_args = [] if encoder in ("h264_qsv", "h264_vaapi") else ["-pix_fmt", "yuv420p"]
                duration_args = ["-t", str(duration_seconds)] if duration_seconds else []

                ffmpeg_cmd = (
                    [VideoGenerator._get_ffmpeg_path(), "-threads", thread_count]
                    + enc_conf["pre_args"]
                    + [
                        "-loop", "1",
                        "-framerate", "25",
                        "-i", cover_resized,
                        "-i", audio_path,
                        "-vf", vf_chain,
                        "-c:v", encoder,
                    ]
                    + enc_conf["encoder_args"]
                    + ["-c:a", "aac", "-b:a", "192k", "-ar", "44100"]
                    + pix_fmt_args
                    + duration_args
                    + [
                        "-shortest",
                        "-fflags", "+shortest",
                        "-max_interleave_delta", "0",
                        "-vsync", "cfr",
                        "-async", "1",
                        "-movflags", "+faststart",
                        "-f", "mp4",
                        "-y",
                        output_path,
                    ]
                )

                env = VideoGenerator._build_clean_env(use_gpu, enc_conf, safe_gpu)
                result = VideoGenerator._run_ffmpeg(ffmpeg_cmd, env=env, timeout=ffmpeg_timeout)
                if result.returncode != 0:
                    raise RuntimeError(f"FFmpeg执行失败: {result.stderr}")

                if song_id and final_path:
                    os.replace(output_path, final_path)
                    VideoGenerator._enforce_cache_quota(keep_path=final_path)
                    output_path = final_path

                return output_path
            except Exception:
                if song_id and os.path.exists(output_path) and output_path != final_path:
                    try:
                        os.remove(output_path)
                    except OSError:
                        pass
                raise
            finally:
                shutil.rmtree(temp_dir, ignore_errors=True)
