# Rust Development Roadmap (Phase 5+)

เอกสารสรุปสถาปัตยกรรม Rust ที่มีอยู่แล้วในโปรเจกต์ (`Phase 1–4`) และแผนพัฒนาต่อยอดส่วนที่ยังใช้ Rust เพิ่มประสิทธิภาพ ความปลอดภัย และปลดล็อกฟีเจอร์ใหม่ได้ในอนาคต

---

## 1. สถานะปัจจุบัน (Current Rust Architecture — Phase 1–4)

โปรเจกต์มี Rust crates หลักอยู่แล้ว 3 ตัวภายใต้ `native/` (พร้อม `TLR_DISABLE_NATIVE=1` fallback ไปยัง JS):

| Crate | รูปแบบ | หน้าที่หลักที่ทำแล้ว |
| --- | --- | --- |
| `native/tlr-core` | N-API addon (`.node`) บน libuv worker pool | `highlights.rs`, `realtime_highlights.rs` (O(1) sliding window), `db.rs` (SQLite + FTS5 trigram via `rusqlite`), `storage.rs` (Rayon parallel catalog/disk scan), `media.rs` (MP4 probe, `+faststart` relocator, MPEG-TS keyframe slicer), `audio.rs` (`PcmRmsAccumulator`), `bilibili.rs` / `chat_parsers.rs` (BiliBili / SOOP / Twitch IRCv3), `events.rs` / `events_ops.rs`, `analytics.rs`, `leaderboard.rs`, `subtitles.rs`, `live_chat.rs`, `search.rs`, `send_win_ctrl_break_native` |
| `native/tlr-stream-proxy` | Local HTTP sidecar (`axum` + `tokio` + `reqwest`) | Zero-copy HLS proxy + SSRF DNS resolver (`ssrf.rs`), `m3u8.rs` rewriter, `stealth_fetch.rs` (+ optional `tls-impersonate` via `wreq`/`wreq-util`), YouTube 2K/4K adaptive `pump_session.rs` + `framing.rs`, Bounded-backpressure Direct HLS/FLV/TS ingest (`ingest_session.rs`) |
| `native/tlr-launcher` | Native binary (`tlr-launcher.exe`) | Portable launcher (`portable.rs`), cross-platform system tray (`tray.rs` — Win32 / Linux SNI / macOS NSStatusItem), status polling & graceful child shutdown |

---

## 2. Tier 1: High ROI — ต่อยอดจาก Crate เดิม (Phase 5A / 5B)

### 2.1 อัปเกรด Direct Ingest Engine + Timeshift Ring Buffer
* **จุดอ้างอิง:** `native/tlr-stream-proxy/src/ingest_session.rs` (L387–397)
* **ปัญหาปัจจุบัน:** `ingest_session.rs` ยังคืน `422 UNPROCESSABLE_ENTITY` (`fallback: true`) ให้ FFmpeg รับช่วงต่อเมื่อพบ HLS ที่มีแท็กยุคใหม่ 3 แบบ
* **แนวทางพัฒนา:**
  - [ ] **AES-128 HLS Decryption (`#EXT-X-KEY`):** เพิ่ม crate `aes` + `cbc` เพื่อดึง key และถอดรหัส segment ใน Rust โดยตรง (คุม SSRF guard และ proxy rotation ได้ครบกว่าปล่อย FFmpeg ดึง key เอง)
  - [ ] **fMP4 / CMAF Init Segments (`#EXT-X-MAP`):** รองรับสตรีม HEVC/AV1/fMP4 (เช่น Kick / CHZZK / YouTube) โดยดึง init segment ครั้งเดียวแล้วส่งนำหน้า media segments
  - [ ] **Master Playlist Selection (`#EXT-X-STREAM-INF`):** เลือก variant ตามคุณภาพ/แบนด์วิดท์ใน Rust แทนการ fallback
  - [ ] **Circular Timeshift Ring Buffer (ย้อนหลัง 1–5 นาที):** เก็บ segment ล่าสุดไว้ใน memory/disk ring buffer ของ `tlr-stream-proxy` เพื่อรองรับการกด Instant Replay / Clip ย้อนหลังทันทีโดยไม่ต้องพึ่ง loopback FFmpeg

### 2.2 Pure-Rust Audio Peak RMS Decoding (ตัดการ spawn FFmpeg)
* **จุดอ้างอิง:** `lib/highlights/analyzer.js` (L243–313), `native/tlr-core/src/audio.rs`
* **ปัญหาปัจจุบัน:** แม้ตัวสะสม RMS (`PcmRmsAccumulator`) จะอยู่ใน Rust แล้ว แต่ `analyzeAudioPeaks` ยังต้อง spawn `ffmpeg` เพื่อ decode เสียงเป็น `f32le` PCM และต้องต่อคิว `acquireHeavyMediaSlot` (รันได้พร้อมกันสูงสุด 2 งาน)
* **แนวทางพัฒนา:**
  - [ ] เพิ่ม `symphonia` (pure-Rust MP4/AAC/Opus/MP3 demuxer + decoder) ใน `native/tlr-core`
  - [ ] สร้าง N-API AsyncTask อ่าน `.mp4` และคำนวณ RMS dBFS per-second ใน worker thread ของ Rust โดยตรง ไม่ต้อง spawn `ffmpeg`

### 2.3 ขยาย `native/tlr-core/src/media.rs` แทนที่งาน FFmpeg แบบไม่ Re-encode
* **จุดอ้างอิง:** `lib/storage/media-ops.js` (L658–831), `native/tlr-core/src/media.rs`
* **ปัญหาปัจจุบัน:** `remuxTsToMp4` (รันทุกครั้งหลังอัด `.ts` จบ) และส่วน video concat ของ `mergeRecordingParts` ยังเรียก `ffmpeg -c copy` อยู่ รวมถึง `probe_mp4` ยังไม่รองรับ `.ts` / `.flv` / `.mkv`
* **แนวทางพัฒนา:**
  - [ ] **Pure-Rust `remux_ts_to_mp4`:** แปลง MPEG-TS → MP4 พร้อม `+faststart` และ ADTS-to-ASC AudioSpecificConfig
  - [ ] **MP4 Box-Level Concat (`merge_mp4_parts`):** รวมไฟล์ MP4 แบบ zero-reencode เมื่อ codec/timescale ตรงกัน (จับคู่กับการรวม `.events.jsonl` ที่ทำใน Rust แล้ว)
  - [ ] **ขยาย Container Probe:** รองรับการ probe metadata ของ `.ts`, `.flv`, และ `.mkv` เพิ่มเติมจาก `.mp4`

### 2.4 Quick Wins & Security / Reliability Hardening
* **SQLite Connection Reuse (`native/tlr-core/src/db.rs` L100–112):**
  - [ ] เก็บ persistent connection / read pool (เช่น `OnceLock<Mutex<...>>`) แทนการ `Connection::open()` + รัน `SCHEMA_SQL` ใหม่ในทุกการเรียก `search_chat_fts_native`, `index_recording_native`, และ `get_index_stats_native`
* **Windows Process Supervision (`lib/recorder.js` L128–150, `native/tlr-launcher`):**
  - [ ] ย้าย `sendWinGracefulCtrlBreak` จากการ spawn `node.exe -e ...` ไปเป็น subcommand เบาๆ ใน `tlr-launcher` (เช่น `tlr-launcher --ctrl-break <pid>`)
  - [ ] เพิ่ม Win32 Job Object (`AssignProcessToJobObject` + `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) ใน `tlr-core` ผูก child processes (`ffmpeg` / `yt-dlp`) ไว้กับ server เพื่อป้องกัน process ค้างเมื่อ Node crash
* **OS-Native Key Protection (`lib/secret-store.js`):**
  - [ ] เพิ่ม N-API helper ใน `tlr-core` ใช้ Windows DPAPI (`CryptProtectData` / `CryptUnprotectData`), macOS Keychain, หรือ Linux Secret Service ห่อหุ้ม `.accounts.key` ผูกกับ OS user พร้อมล้างหน่วยความจำด้วย `zeroize`

---

## 3. Tier 2: High-Value New Capabilities (Phase 6)

### 3.1 Local AI Auto-Captions (Speech-to-Text) + ค้นหาคำพูดในไลฟ์
* **จุดอ้างอิง:** `lib/highlights/clipper.js` (L85–135), `lib/utils/events.js` (L88–120), `native/tlr-core/src/subtitles.rs`
* **ความพร้อมที่มีอยู่:** ระบบ subtitle (VTT/SRT/ASS), highlight clipper, และ SQLite FTS5 รองรับ event `type: "caption"` รอไว้อยู่แล้ว
* **แนวทางพัฒนา:**
  - [ ] สร้าง optional Rust sidecar/feature ด้วย `whisper-rs` (`whisper.cpp`) + Silero VAD (`ort`)
  - [ ] ถอดเสียงภาษาไทย/อังกฤษแบบ 100% Local-first แล้วเขียนเป็น `caption` event ลง `.events.jsonl` เพื่อใช้ฝังซับอัตโนมัติ ค้นหาคำพูดผ่าน FTS5 และให้คะแนน Smart Highlights

### 3.2 Visual Scene-Change / Motion / PK Detection (Smart Highlights v3)
* **ปัญหาปัจจุบัน:** Smart Highlights ใช้สัญญาณจากแชทและ Audio RMS เป็นหลัก ทำให้จับช่วงเงียบแต่ภาพมีเหตุการณ์สำคัญได้จำกัด
* **แนวทางพัฒนา:**
  - [ ] เพิ่มตัวตรวจจับ scene-change / motion spike หรือ layout change (เช่น จอ PK แบ่งครึ่ง) บน keyframe/thumbnail ใน Rust เพื่อนำคะแนนมารวมกับ Chat + Audio fusion

### 3.3 High-Throughput Compressed Event Logger (`.events.jsonl.zst`)
* **จุดอ้างอิง:** `native/tlr-core/src/db.rs` (รองรับอ่าน `.gz`/`.br` แล้ว)
* **แนวทางพัฒนา:**
  - [ ] ย้ายการ buffer และเขียน event log ระหว่างอัดไลฟ์สดเข้า Rust พร้อม background streaming compression (`zstd`) เพื่อลดขนาดไฟล์แชทลง 80–90% และลด GC pressure ของ Node ในห้องแชทความเร็วสูง

---

## 4. Tier 3: Long-Term / Architectural (Phase 7)

### 4.1 ตัด Double-Hop ของ Video Data Plane
* **จุดอ้างอิง:** `routes/proxy.js`, `server.js` (`/files/`)
* **ปัญหาปัจจุบัน:** HLS stream วิ่ง 2 ต่อ (`Upstream → tlr-stream-proxy → Express → Browser`) และไฟล์ MP4 ใน `/files/` เสิร์ฟ Range request ผ่าน Node Express
* **แนวทางพัฒนา:**
  - [ ] ให้ Browser (เช่น `GridPage` / `ReplayPage`) ดึง media proxy และ `/files/` HTTP Range จาก `tlr-stream-proxy` โดยตรงผ่าน short-lived signed token เพื่อลด CPU/memory overhead ของ Node เมื่อเปิดหลายจอพร้อมกัน

### 4.2 TikTok Webcast Protobuf & Multi-Room Chat WS Gateway
* **จุดอ้างอิง:** `lib/providers/chat/tiktok-chat.js`
* **แนวทางพัฒนา:**
  - [ ] ย้ายการถือ WebSocket + decode Webcast Protobuf (`prost` + `tokio-tungstenite`) ไปยัง Rust sidecar เพื่อลด RAM เมื่อติดตาม 5–10 ห้องพร้อมกัน *(โดยคงชั้น signing / room API resolver ไว้ใน JS เพื่อให้แก้ hotfix ได้เร็ว)*

### 4.3 Desktop App Wrapper (Tauri v2)
* **จุดอ้างอิง:** `native/tlr-launcher/`, `client/`
* **แนวทางพัฒนา:**
  - [ ] ต่อยอด `tlr-launcher` เป็น Tauri v2 desktop app โดยใช้ React UI (`client/`) และ Rust crates เดิมที่มีอยู่ รองรับหน้าต่างแอปจริงและ global hotkey กด Bookmark / Clip ทันที

---

## 5. ส่วนที่ "ไม่แนะนำ" ให้ย้ายไป Rust (Keep in JS / FFmpeg)

* **Platform Scrapers / API Providers 14+ แพลตฟอร์ม (`lib/providers/*.js`):** เว็บสตรีมมิ่งเปลี่ยนโครงสร้าง DOM/JSON/headers บ่อย การคงไว้ใน JS ช่วยให้แก้และปล่อย hotfix ได้เร็วโดยไม่ต้อง cross-compile Rust ข้าม 3 OS (ให้ Rust ทำหน้าที่เพียง `stealth-fetch` TLS impersonation อย่างปัจจุบันเหมาะสมที่สุด)
* **Video Re-encoding / 9:16 Blur / Burn Subtitles (`lib/transcode.js`, `lib/highlights/clipper.js`):** ปล่อยให้ **FFmpeg** จัดการ GPU hardware encoders (`h264_nvenc`, `h264_qsv`, `h264_amf`) และ filtergraph ต่อไป
* **Express CRUD Routes / Settings / Watchlist (`routes/*.js`, `lib/watcher.js`):** เป็น control plane ที่โหลดต่ำมาก การย้ายไป Rust ไม่คุ้มค่าดูแลเมื่อเทียบกับผลลัพธ์

---

## 6. ลำดับการทำที่แนะนำ (Suggested Execution Order)

1. **Phase 5A (Quick Wins):** SQLite connection pool ใน `db.rs` + `--ctrl-break` / Win32 Job Objects + DPAPI/Keychain ห่อ `.accounts.key`
2. **Phase 5B (Core Streaming & Media):** รองรับ `#EXT-X-KEY` / `#EXT-X-MAP` / `#EXT-X-STREAM-INF` ใน `ingest_session.rs` + `symphonia` Audio RMS ใน `tlr-core` + `remux_ts_to_mp4`
3. **Phase 6 (New Capabilities):** Local Whisper + VAD auto-captions sidecar + `.events.jsonl.zst` logger + Visual scene detection
4. **Phase 7 (Architecture):** Direct-to-browser data plane / Multi-room chat WS gateway / Tauri v2 desktop wrapper

### Verification Checklist (เมื่อลงมือทำแต่ละเฟส)
- [ ] `cargo clippy --manifest-path native/tlr-core/Cargo.toml --all-targets -- -D warnings`
- [ ] `cargo clippy --manifest-path native/tlr-stream-proxy/Cargo.toml --all-targets -- -D warnings`
- [ ] `cargo clippy --manifest-path native/tlr-launcher/Cargo.toml --all-targets -- -D warnings`
- [ ] `cargo test` สำหรับทุก crate ที่แก้ไข และ `npm run build:native`
- [ ] `npm test` (รวมถึงการทดสอบ fallback เมื่อตั้ง `TLR_DISABLE_NATIVE=1`)
