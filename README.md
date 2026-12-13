# Live Stream Recorder

[![Release](https://img.shields.io/github/v/release/XploitVoid/live-stream-recorder?label=Release)](https://github.com/XploitVoid/live-stream-recorder/releases/latest)
![License](https://img.shields.io/github/license/XploitVoid/live-stream-recorder)
![Node.js](https://img.shields.io/badge/Node.js-%3E%3D20-green)
![Docker](https://img.shields.io/badge/Docker-Supported-blue)

A self-hosted Node.js and React app (originally TikTok LIVE Recorder) for monitoring live channels, capturing chat and gifts, and recording streams to MP4/TS. It includes 13 native platform providers, 7 real-time chat connectors, and a `yt-dlp`/Streamlink adapter for generic HTTPS streams.

Everything runs locally on your machine using `ffmpeg`, SQLite FTS5 (`node:sqlite`), and optional `yt-dlp`/Streamlink binaries. No external accounts or cloud services are required to watch or record public streams.

## Screenshots

### Recorder & live preview
![Recorder & Live Preview](docs/screenshots/home.png)

### Supported platforms & stealth accounts
| Supported Platforms | Accounts & Stealth |
|---|---|
| ![Supported Platforms](docs/screenshots/platforms.png) | ![Accounts & Stealth](docs/screenshots/accounts.png) |

### Multi-view grid & dashboard
| Multi-View Grid | Operations Dashboard |
|---|---|
| ![Multi-View Grid](docs/screenshots/grid.png) | ![Operations Dashboard](docs/screenshots/dashboard.png) |

### Settings
![Storage & Network Settings](docs/screenshots/settings.png)

## Supported platforms

### Main platforms

| Platform | Prefix / input | Video capture | Live chat / events | Stealth v2 |
| :--- | :--- | :--- | :--- | :--- |
| **TikTok LIVE** | `@username`, `tiktok:`, URL | FLV / HLS (HEVC & H.264) | WebSocket (chat, gifts, likes, PK battles) | Per-platform toggle |
| **Twitch** | `twitch:<channel>`, URL | HLS (up to 1080p60) | IRC / WebSocket | Per-platform toggle |
| **YouTube Live** | `youtube:@handle`, `yt:`, URL | HLS + 4K/2K `yt_adaptive` / DASH | InnerTube chat & Super Chat | Per-platform toggle |
| **Kick** | `kick:<channel>`, URL | HLS (up to 1080p60) | Pusher / Centrifugo WebSocket | Per-platform toggle |
| **SOOP (AfreecaTV)** | `soop:`, `sooplive:`, `afreeca:`, `afreecatv:`, URL | HLS (Global & Korea) | SOOP Chat WebSocket | Per-platform toggle |

### More native providers

| Platform | Prefixes | Video capture | Live chat | Notes |
| :--- | :--- | :--- | :--- | :--- |
| **CHZZK** | `chzzk:`, `czk:` | HLS / LL-HLS | WebSocket | Naver live streaming |
| **BiliBili** | `bilibili:`, `bili:` | FLV / HLS | Binary Danmaku WS (chat, gifts, Super Chat) | Optional `DedeUserID` / `buvid3` cookies |
| **TwitCasting** | `twitcast:`, `twitcasting:` | HLS | No | Optional cookie support |
| **Rumble** | `rumble:` | HLS | No | Native API with fallback |
| **17LIVE** | `17live:`, `live17:`, `17:`, `17app:` | HLS | No | Optional cookie support |
| **YouNow** | `younow:` | HLS | No | Optional cookie support |
| **MixChannel** | `mixch:`, `mixchannel:`, `mikucha:` | HLS | No | Optional cookie support |
| **RUTUBE** | `rutube:` | HLS | No | Channel or video URL |

### `yt-dlp` / Streamlink adapter

- **Built-in shortcuts:** `x:` / `twitter:` (X / Twitter), `douyin:` (Douyin), `douyu:` (Douyu, with native room resolver), `huya:` (Huya), `kwai:` / `kuaishou:` (Kwai / Kuaishou), `pandatv:` / `pandalive:` (PandaTV), `flextv:` (FLEXtv), `popkon:` / `popkontv:` (Popkon TV), `rplay:` (RPLAY).
- **Any HTTPS URL:** Paste an `https://...` live or VOD link (or prefix with `ytdlp:`, `generic:`, or `streamlink:`). Custom extractors placed in [`yt-dlp-plugins/`](yt-dlp-plugins/README.md) are picked up automatically.

## Features

**Recording and playback**
- Captures to `.mp4` or `.ts` (remuxed with `+faststart`), with stalled-stream watchdog checks, auto-retry, auto-merge for split parts, and 30s/60s instant clips while a recording is still running.
- Supports audio-only recording (`-vn`), configurable audio bitrates, 720p re-encoding, and hardware-accelerated H.264 transcoding (`/api/transcode`, auto-detecting NVENC, QuickSync, and AMF) for browsers that cannot play HEVC directly.
- Previews live feeds directly in the browser, including multi-stream monitoring on `/grid`.

**Chat, replay, and highlights**
- Logs live chat, gifts, Super Chats, likes, and PK events across the 7 chat-enabled platforms to `.events.jsonl` sidecars and indexes messages in the background via a SQLite FTS5 worker (`recorder.db`) for fast search.
- Synced chat replay (`/replay`) with fullscreen chat overlay, mobile `MediaSession` background audio, timeline sprite previews, an In/Out clip trimmer, gift analytics, `VTT`/`SRT` subtitle export, and `9:16` / PK split clip export.
- Smart Highlights v2 combines chat activity spikes (MAD Z-score with Thai/English hype filtering) and audio peaks to mark clip-worthy moments automatically.

**Watchlist, storage, and notifications**
- Watchlist polling with per-channel schedules, minimum viewer thresholds, priority polling, per-channel account binding, and Discord/Telegram webhook alerts.
- Creator subfolders (`@username/`) with filename templates, a folder picker in `/settings` (`RECORDINGS_DIR`), protected/pinned recordings, disk space guards, retention cleanup, and proxy failover.

**Accounts, stealth, and web UI**
- Encrypted account storage (`accounts.json` + `.accounts.key`) with periodic cookie checks on `/accounts`. Sensitive fields in `settings.json` (`proxyUrl`, `discordWebhookUrl`, `telegramBotToken`) are also encrypted at rest with AES-256-GCM.
- Stealth Mode (`/accounts`) offers `standard`, `strict`, and `paranoid` levels, browser fingerprint/User-Agent rotation, per-platform toggles, and a Proxy Kill-Switch that blocks direct requests when no proxy is active.
- Web UI pages at `/`, `/grid`, `/replay`, `/dashboard`, `/platforms`, `/accounts`, and `/settings`, localized in 12 languages (`en`, `th`, `ja`, `ko`, `zh-Hans`, `zh-Hant`, `id`, `vi`, `es`, `pt-BR`, `ru`, `fr`).

## Getting started

### Pre-built releases

Download the archive or installer for your OS from [GitHub Releases](https://github.com/XploitVoid/live-stream-recorder/releases). Release packages bundle Node.js, `ffmpeg`/`ffprobe`, and `yt-dlp`, and include `SHA256SUMS.txt` and `SOURCE.txt` for verification.

- **Windows Portable (`*-windows-x64-portable.exe`):** Single-file executable. Extracts and caches the runtime once under `%LOCALAPPDATA%\TikTokLiveRecorder\runtime\` and keeps user data in `TikTokLiveRecorder-Data/` next to the `.exe` (override with `TLR_DATA_DIR`).
- **Windows Installer (`*-windows-x64-setup.exe`):** Installs with Start Menu and optional Desktop shortcuts while preserving `recordings/`, `.env`, accounts, and watchlist across upgrades.
- **Linux / macOS (`*-linux-x64.tar.gz`, `*-macos-arm64.tar.gz`, `*-macos-x64.tar.gz`):** Extract and run `./start.sh` (or double-click `Start TikTok LIVE Recorder.command` on macOS).

The desktop launcher detects if an instance is already running and falls back through ports `3001`–`3020` if port `3000` is busy.

### Docker

The container image includes Node.js, `ffmpeg`, and `yt-dlp`. Runtime data lives under `/app/data`, with `./recordings` mounted to `/app/data/recordings` in [`docker-compose.yml`](docker-compose.yml):

```bash
docker compose up -d
```

Then open `http://localhost:3000`.

### From source

Requirements:
- **Node.js** 20 or newer (22 recommended).
- **ffmpeg / ffprobe:** Installed via `ffmpeg-static` and `ffprobe-static` during `npm install` (a system `ffmpeg` on `PATH` or `FFMPEG_PATH` is used first when present).
- **yt-dlp** (optional): Useful for YouTube 4K fallback and generic sites. Run `npm run setup:ytdlp` to download it into `bin/`, or place `yt-dlp` on `PATH`.

Install dependencies, build the frontend, and start the server:

```bash
npm run install:all
npm run setup:ytdlp   # optional
npm run build:start
```

Open `http://localhost:3000` (on Windows you can also run `scripts/win/build-and-start.bat` or `scripts/win/start.bat`).

For frontend/backend development with hot reload, run `npm start` and `npm run client:dev` in separate terminals (or `.\scripts\win\dev.bat` on Windows).

## CLI

You can check channels, resolve stream URLs, or record from the terminal using a username, platform prefix, or URL:

```bash
npm run check -- <channel-or-url>    # node cli/check.js
npm run stream -- <channel-or-url>   # node cli/get-stream.js
npm run record -- <channel-or-url>   # node cli/record.js
```

## Configuration

No configuration is needed for public streams. When you want remote login (`APP_TOKEN`), session cookies, proxies, webhooks, or custom paths, copy [`.env.example`](.env.example) to `.env`:

```ini
# Remote access auth (Web UI login cookie, X-App-Token header, or Bearer token)
APP_TOKEN=
ACCOUNTS_SECRET=

# Optional custom recordings directory (can also be picked in /settings)
# RECORDINGS_DIR=

# Optional session cookies (or store encrypted accounts in /accounts)
TIKTOK_SESSIONID=
TIKTOK_TT_TARGET_IDC=
EULER_API_KEY=
# CHZZK_COOKIE=
# BILIBILI_COOKIE=

# Optional Stealth Mode and extractor paths
STEALTH_MODE=0
# YTDLP_PATH=
# STREAMLINK_PATH=
```

By default the server binds to `127.0.0.1`. If you expose it on a LAN (`HOST=0.0.0.0`), set a strong `APP_TOKEN` and list permitted hostnames in `ALLOWED_HOSTS`.

Keep local state and credentials private: `.gitignore` and `.dockerignore` exclude `.env`, `accounts.json`, `.accounts.key`, `watchlist.json`, `settings.json`, `*.db*`, `*.key`, `*.pem`, `*cookies*.txt`, `recordings/`, `bin/`, `release-dist/`, and native build artifacts.

## Native Rust layer and development

An optional Rust layer under `native/` accelerates CPU-heavy paths and stream proxying:
- `native/tlr-core`: `napi-rs` addon for analytics, Smart Highlights v2, subtitles, leaderboard, chat search, BiliBili binary framing, MP4/TS operations, and audio peak RMS.
- `native/tlr-stream-proxy`: Axum sidecar for SSRF-safe HLS/YouTube live pumping and direct ingest.
- `native/tlr-launcher`: Cross-platform launcher and Windows portable stub.

Build it locally with Rust/Cargo installed via `npm run build:native`. If no native binaries are built (or if `TLR_DISABLE_NATIVE=1` is set), everything falls back to pure JavaScript.

```text
.
├── server.js            # Express + WebSocket server entrypoint
├── launcher.js          # Desktop/portable launcher with port fallback
├── cli/                 # CLI scripts (check.js, get-stream.js, record.js)
├── lib/                 # Providers, recorder, chat, SQLite worker, highlights, crypto
├── routes/              # API, SSE, proxy, and transcode route handlers
├── client/              # React 19 + TypeScript + Vite + Tailwind v4 frontend
├── native/              # Optional Rust crates (tlr-core, tlr-stream-proxy, tlr-launcher)
├── scripts/             # Release packaging, native build, and Windows batch helpers (scripts/win/)
├── packaging/           # Windows Inno Setup installer and portable stub config
├── docs/                # UI screenshots
└── test/                # Node.js test suites
```

Verification commands:
- `npm test`: Backend test suites
- `npm run build`: TypeScript check (`tsc -b`) and Vite production build (`client/dist/`)
- `npm --prefix client run lint`: Frontend ESLint
- `npm run build:native`: Optional Rust native build

See [CHANGELOG.md](CHANGELOG.md) for version history.

## License

MIT.

This is a personal educational project with no affiliation with any streaming platform. Respect each platform's Terms of Service and creators' rights before recording or redistributing content.
