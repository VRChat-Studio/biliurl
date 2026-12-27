# biliurl (`biliurl-rs`)

高性能 Rust 重写版网易云音乐 / Bilibili / VRChat ProTV 统一媒体网关后端（单二进制内嵌 Web 管理面板，零 Python 运行时依赖）。

> 原 Python / FastAPI 版本已完整归档并保留在 **`legacy`** 分支。

## 主要特性
- **VRChat `/play/vrc` 统一入口**：自动区分 `UnityPlayer`（返回元数据与歌词 JSON，支持 `yrcLyric` / `ytlrcLyric` / `romaLyric` 真逐字歌词）与 `NSPlayer` / `AVPro` / `HEAD` / `Range`（302 重定向音频或 B 站 MP4 直链）。
- **低内存高并发**：基于 `axum` + `tokio` + `reqwest (rustls)` + `rusqlite (bundled WAL)`，线上常驻内存约 `10 MB RSS`。
- **完整安全与协议兼容**：PBKDF2-HMAC-SHA256 密码哈希（兼容旧版 v2 自动迁移）、Session Token 防 Pass-the-Hash、滑动窗口限流、B 站 WBI 签名与 `b23.tv` SSRF 防护、Range 206 流代理、FFmpeg 异步单飞视频合成与 LRU 缓存配额。
- **内嵌 Web 管理端**：`web/templates/` 与 `web/static/` 编译期静态内嵌，零外部路径依赖。

## 快速构建与测试

```bash
# 运行全部单元测试与离线集成测试
cargo test

# 构建发布版单二进制
cargo build --release

# 启动服务（默认监听 0.0.0.0:7997）
PORT=80 DATA_DIR=/opt/biliurl ./target/release/biliurl-server

# 重置访问密码
DATA_DIR=/opt/biliurl ./target/release/biliurl-server --reset-password
```

## 常用环境变量
- `HOST`（默认 `0.0.0.0`）、`PORT`（默认 `7997`）
- `DATA_DIR`（默认当前目录，存放 `cache.db`、`cookie*.json`、`access_password.json`、`video_cache/`）
- `NCM_API_BASE_URL`（默认 `http://localhost:3002/`）
- `NCM_ACCESS_PASSWORD`（首次初始化默认密码，未设置则自动生成 16 位随机密码并打印）
- `DEV_MODE`（默认 `false`）、`NCM_COOKIE_SECURE`、`SESSION_TTL_SECONDS`、`VIDEO_CACHE_MAX_SIZE_MB`、`VIDEO_MAX_WORKERS`
