#!/usr/bin/env node
// scripts/bench-phase4.js — Phase 4 Benchmark:
// 1) RealtimeHighlightDetector (100k events): JS vs Rust NativeRealtimeDetector
// 2) Parallel Storage Scanner & Disk Accounting (5,000+ files): JS Sync vs Rust Rayon Async
// 3) SQLite FTS5 Bulk Reindex (500k events default, configurable via BENCH_EVENTS): JS/Worker vs Rust rusqlite

const fs = require('fs');
const os = require('os');
const path = require('path');
const { performance, monitorEventLoopDelay } = require('perf_hooks');

const tempDataDir = fs.mkdtempSync(path.join(os.tmpdir(), 'tlr-bench-p4-'));
process.env.TLR_DATA_DIR = tempDataDir;
process.env.MAX_EVENTS_FILE_BYTES = String(256 * 1024 * 1024);

const native = require('../lib/native');
const storage = require('../lib/storage');
const db = require('../lib/db');
const { RealtimeHighlightDetector } = require('../lib/realtime-highlights');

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

async function writeSyntheticEvents(evPath, mp4Path, count, baseTs) {
  fs.writeFileSync(mp4Path, 'bench-p4');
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
          user: { uniqueId: `user_${i % 1000}`, nickname: `User${i % 1000}` },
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

async function main() {
  console.log(`[bench-phase4] Native available: ${native.isNativeAvailable()}, SQLite available: ${db.isAvailable()}`);

  // ── 1. RealtimeHighlightDetector (100,000 events) ──
  const baseTs = Date.UTC(2026, 11, 13, 12, 0, 0);
  const rtCount = 100_000;
  const rtEvents = new Array(rtCount);
  const comments = ['hello', '55555 😂', 'สุดยอด pog!!', 'ตัดคลิป!'];
  for (let i = 0; i < rtCount; i++) {
    rtEvents[i] = {
      ts: baseTs + i * 20,
      type: i % 20 === 0 ? 'gift' : 'chat',
      user: { uniqueId: `u_${i % 200}` },
      comment: comments[i % comments.length],
      diamondCount: 2,
      repeatCount: 1,
    };
  }

  const origLog = console.log;
  console.log = () => {};
  let rtJsRes, rtRustPerEventRes, rtRustBatchRes;
  try {
    rtJsRes = await measureWithEventLoop(() =>
      withNativeDisabled(() => {
        const det = new RealtimeHighlightDetector('bench_js');
        for (const ev of rtEvents) det.onEvent(ev);
      }),
    );
    if (native.isNativeAvailable()) {
      rtRustPerEventRes = await measureWithEventLoop(() => {
        const det = new RealtimeHighlightDetector('bench_rust');
        for (const ev of rtEvents) det.onEvent(ev);
      });
      rtRustBatchRes = await measureWithEventLoop(() => {
        const det = new RealtimeHighlightDetector('bench_rust_batch');
        det.onEventsBatch(rtEvents);
      });
    }
  } finally {
    console.log = origLog;
  }
  const rtRows = [{ mode: 'Pure JS onEvent (100k)', ...rtJsRes }];
  if (rtRustPerEventRes) rtRows.push({ mode: 'Rust NativeRealtimeDetector onEvent (100k)', ...rtRustPerEventRes });
  if (rtRustBatchRes) rtRows.push({ mode: 'Rust NativeRealtimeDetector onEventsBatch (100k)', ...rtRustBatchRes });
  console.log('\n=== 4.4 RealtimeHighlightDetector (100,000 events) ===');
  console.table(rtRows);

  // ── 2. Parallel Storage Scanner & Disk Accounting (5,000+ files) ──
  const scanDir = path.join(tempDataDir, 'scan_5000');
  const thumbsDir = path.join(scanDir, 'thumbs');
  fs.mkdirSync(thumbsDir, { recursive: true });
  const numCreators = 20;
  const recsPerCreator = 85; // 1700 mp4 + 1700 meta + 1700 thumbs = 5,100 files
  for (let c = 0; c < numCreators; c++) {
    const cDir = path.join(scanDir, `creator_${c}`);
    fs.mkdirSync(cDir, { recursive: true });
    for (let r = 0; r < recsPerCreator; r++) {
      const stem = `rec_${c}_${r}`;
      fs.writeFileSync(path.join(cDir, `${stem}.mp4`), 'mp4');
      fs.writeFileSync(path.join(cDir, `${stem}.meta.json`), '{"vcodec":"h264"}');
      fs.writeFileSync(path.join(thumbsDir, `creator_${c}__${stem}.jpg`), 'jpg');
    }
  }

  const scanRows = [];
  const jsScanRes = await measureWithEventLoop(() => {
    storage.sumDirBytes(scanDir);
    // Simulate legacy main-thread catalog scan
    for (const d of fs.readdirSync(scanDir, { withFileTypes: true })) {
      if (!d.isDirectory() || d.name === 'thumbs') continue;
      const sub = path.join(scanDir, d.name);
      for (const f of fs.readdirSync(sub, { withFileTypes: true })) {
        fs.statSync(path.join(sub, f.name));
        if (f.name.endsWith('.meta.json')) fs.readFileSync(path.join(sub, f.name), 'utf8');
      }
    }
  });
  scanRows.push({ mode: 'JS Sync readdirSync + statSync (5,100 files)', ...jsScanRes });

  if (native.isNativeAvailable()) {
    const binding = native.getNativeBinding();
    const rustScanRes = await measureWithEventLoop(async () => {
      await Promise.all([
        binding.scanRecordingsCatalogNative(scanDir, '.mp4', true),
        binding.sumDirBytesNative(scanDir),
      ]);
    });
    scanRows.push({ mode: 'Rust Rayon Async scan + sumDirBytes (5,100 files)', ...rustScanRes });
  }
  console.log('\n=== 4.6 Storage Scan & Disk Accounting (5,100 files) ===');
  console.table(scanRows);

  // ── 3. SQLite FTS5 Bulk Reindex (500,000 events) ──
  if (db.isAvailable()) {
    const evCount = Number(process.env.BENCH_EVENTS) || 500_000;
    const recDir = storage.getRecordingsDir();
    fs.mkdirSync(recDir, { recursive: true });
    const base = 'bench_p4_sql_20261213_120000';
    const mp4Name = `${base}.mp4`;
    const mp4Path = path.join(recDir, mp4Name);
    const evPath = path.join(recDir, `${base}.events.jsonl`);
    await writeSyntheticEvents(evPath, mp4Path, evCount, baseTs);

    const dbRows = [];
    const jsDbPath = path.join(tempDataDir, 'bench_js.db');
    process.env.RECORDER_DB_PATH = jsDbPath;
    db.closeDb();
    const jsSqlRes = await measureWithEventLoop(() =>
      withNativeDisabled(() => db.indexRecordingAsync(mp4Name)),
    );
    const jsStats = db.getIndexStats();
    if (!jsStats.chatMessagesIndexed) {
      throw new Error(`JS SQLite benchmark indexed 0 rows for ${mp4Name}`);
    }
    dbRows.push({ mode: `JS worker_threads + node:sqlite (${evCount} events)`, indexed: jsStats.chatMessagesIndexed, ...jsSqlRes });

    if (native.isNativeAvailable()) {
      const rustDbPath = path.join(tempDataDir, 'bench_rust.db');
      process.env.RECORDER_DB_PATH = rustDbPath;
      db.closeDb();
      const rustSqlRes = await measureWithEventLoop(() => db.indexRecordingAsync(mp4Name));
      const rustStats = db.getIndexStats();
      if (!rustStats.chatMessagesIndexed) {
        throw new Error(`Rust SQLite benchmark indexed 0 rows for ${mp4Name}`);
      }
      dbRows.push({ mode: `Rust AsyncTask + rusqlite (${evCount} events)`, indexed: rustStats.chatMessagesIndexed, ...rustSqlRes });
    }
    console.log(`\n=== 4.1 SQLite FTS5 Bulk Reindex (${evCount} events) ===`);
    console.table(dbRows);
  }
}

main()
  .finally(() => {
    try { db.closeDb(); } catch {}
    try { fs.rmSync(tempDataDir, { recursive: true, force: true }); } catch {}
  })
  .catch((err) => {
    console.error('[bench-phase4] Error:', err);
    process.exit(1);
  });
