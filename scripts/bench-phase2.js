#!/usr/bin/env node
// scripts/bench-phase2.js — Phase 2 Benchmark:
// 1) Audio Peak RMS: FFmpeg astats text pipe (JS) vs FFmpeg f32le PCM + Rust PcmRmsAccumulator
// 2) SQLite FTS5 bulk indexing: Main-Thread Sync vs worker_threads + JS vs worker_threads + Rust extractChatRowsNative

const fs = require('fs');
const os = require('os');
const path = require('path');
const { spawnSync } = require('child_process');
const { performance, monitorEventLoopDelay } = require('perf_hooks');

const tempDataDir = fs.mkdtempSync(path.join(os.tmpdir(), 'tlr-bench-p2-'));
process.env.TLR_DATA_DIR = tempDataDir;

const storage = require('../lib/storage');
const ffmpeg = require('../lib/ffmpeg');
const native = require('../lib/native');
const db = require('../lib/db');
const { analyzeAudioPeaks } = require('../lib/highlights');

async function measureWithEventLoop(fn) {
  const h = monitorEventLoopDelay({ resolution: 1 });
  h.enable();
  let lastTick = performance.now();
  let maxDriftMs = 0;
  const heartbeat = setInterval(() => {
    const now = performance.now();
    const drift = Math.max(0, now - lastTick - 5);
    if (drift > maxDriftMs) maxDriftMs = drift;
    lastTick = now;
  }, 5);
  const t0 = performance.now();
  let wallMs = 0;
  try {
    await fn();
    wallMs = performance.now() - t0;
    await new Promise((r) => setTimeout(r, 25));
  } finally {
    clearInterval(heartbeat);
    h.disable();
  }
  const nsToMs = (ns) => Number((ns / 1e6).toFixed(2));
  return {
    wallMs: Number(wallMs.toFixed(1)),
    p99Ms: nsToMs(h.percentile(99)),
    maxElDelayMs: Number(Math.max(nsToMs(h.max), maxDriftMs).toFixed(1)),
  };
}

async function generateEvents(evPath, mp4Path, count, baseTs) {
  fs.writeFileSync(mp4Path, 'bench-p2');
  const ws = fs.createWriteStream(evPath, { encoding: 'utf8', highWaterMark: 1024 * 1024 });
  const comments = [
    'สวัสดีครับ สตรีมสนุกมาก 55555 😂',
    'สุดยอดเลย ตึงมาก pog!!',
    'hello world nice play gg',
    'ตัดคลิปเก็บไว้เลย clip it!',
  ];
  return new Promise((resolve, reject) => {
    let i = 0;
    const write = () => {
      let ok = true;
      while (i < count && ok) {
        const line = JSON.stringify({
          type: i % 10 === 0 ? 'gift' : 'chat',
          ts: baseTs + i * 100,
          user: { uniqueId: `user_${i % 500}`, nickname: `User${i % 500}` },
          comment: comments[i % comments.length],
          giftName: 'Rose',
          diamondCount: 1,
          repeatCount: 1,
        });
        ok = ws.write(line + '\n');
        i++;
      }
      if (i < count) ws.once('drain', write);
      else ws.end();
    };
    ws.on('finish', resolve);
    ws.on('error', reject);
    write();
  });
}

async function withNativeDisabled(fn) {
  const prev = process.env.TLR_DISABLE_NATIVE;
  process.env.TLR_DISABLE_NATIVE = '1';
  try {
    return await fn();
  } finally {
    if (prev === undefined) delete process.env.TLR_DISABLE_NATIVE;
    else process.env.TLR_DISABLE_NATIVE = prev;
  }
}

async function main() {
  const recDir = storage.getRecordingsDir();
  fs.mkdirSync(recDir, { recursive: true });

  console.log(`[bench-phase2] Native available: ${native.isNativeAvailable()}, SQLite available: ${db.isAvailable()}`);

  // ── 1. Audio Peak RMS Benchmark (60s synthetic video) ──
  const audioMp4 = path.join(recDir, 'bench_audio_60s_20261118_120000.mp4');
  const gen = spawnSync(ffmpeg.resolveFfmpeg(), [
    '-y',
    '-f', 'lavfi', '-i', 'testsrc=size=128x128:rate=5:duration=60',
    '-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=16000:duration=60',
    '-af', "volume='if(between(t,25,30),0.9,0.02)':eval=frame",
    '-c:v', 'libx264', '-preset', 'ultrafast', '-pix_fmt', 'yuv420p',
    '-c:a', 'aac', '-b:a', '48k',
    audioMp4,
  ], { encoding: 'utf8' });
  if (gen.status !== 0) throw new Error(`ffmpeg failed: ${gen.stderr}`);

  const audioRows = [];
  const jsAudio = await measureWithEventLoop(() => withNativeDisabled(() => analyzeAudioPeaks(audioMp4)));
  audioRows.push({ mode: 'FFmpeg astats text (JS)', ...jsAudio });
  if (native.isNativeAvailable()) {
    const rustAudio = await measureWithEventLoop(() => analyzeAudioPeaks(audioMp4));
    audioRows.push({ mode: 'FFmpeg f32le + Rust RMS', ...rustAudio });
  }
  console.log('\n=== Audio Peak RMS (60s MP4) ===');
  console.table(audioRows);

  // ── 2. SQLite FTS5 Bulk Indexing Benchmark (50,000 events) ──
  if (db.isAvailable()) {
    const baseTs = Date.UTC(2026, 10, 18, 12, 0, 0);
    const dbRows = [];
    const modes = [
      { label: 'SQLite Sync (Main Thread)', run: (name) => db.indexRecording(name) },
      { label: 'SQLite worker_threads + JS', run: (name) => withNativeDisabled(() => db.indexRecordingAsync(name)) },
    ];
    if (native.isNativeAvailable()) {
      modes.push({ label: 'SQLite worker_threads + Rust', run: (name) => db.indexRecordingAsync(name) });
    }

    for (let idx = 0; idx < modes.length; idx++) {
      const m = modes[idx];
      const base = `bench_db_${idx}_20261118_120000`;
      const mp4Name = `${base}.mp4`;
      await generateEvents(path.join(recDir, `${base}.events.jsonl`), path.join(recDir, mp4Name), 50_000, baseTs);
      const res = await measureWithEventLoop(() => m.run(mp4Name));
      dbRows.push({ mode: m.label, ...res });
    }

    console.log('\n=== SQLite FTS5 Bulk Indexing (50,000 events / 45,000 chat rows) ===');
    console.table(dbRows);
  }
}

main()
  .finally(() => {
    try { db.closeDb(); } catch {}
    try { fs.rmSync(tempDataDir, { recursive: true, force: true }); } catch {}
  })
  .catch((err) => {
    console.error('[bench-phase2] Error:', err);
    process.exit(1);
  });
