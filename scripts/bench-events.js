#!/usr/bin/env node
// scripts/bench-events.js — Phase 0/1 Benchmark: JS Sync vs JS worker_threads vs Rust napi-rs (AsyncTask).
//
// Measures wall-clock latency (ms), Event Loop Delay p50/p95/p99 (ms), and memory usage
// on synthetic .events.jsonl files of 10k / 100k / 500k events.

const fs = require('fs');
const os = require('os');
const path = require('path');
const { performance, monitorEventLoopDelay } = require('perf_hooks');
const { Worker, isMainThread, parentPort, workerData } = require('worker_threads');

const SIZES_ARG = process.argv.find((a) => a.startsWith('--sizes='));
const SIZES = SIZES_ARG
  ? SIZES_ARG.slice('--sizes='.length).split(',').map((n) => Number(n.trim())).filter((n) => Number.isFinite(n) && n > 0)
  : [10_000, 100_000, 500_000];

if (!isMainThread) {
  // Worker thread runner for JS baseline comparison.
  process.env.TLR_DATA_DIR = workerData.dataDir;
  process.env.TLR_DISABLE_NATIVE = '1';
  process.env.MAX_EVENTS_FILE_BYTES = String(128 * 1024 * 1024);

  const { analyzeRecording } = require('../lib/highlights');
  const { buildGiftEconomy, buildWordFrequency } = require('../lib/analytics');
  const { buildLeaderboard } = require('../lib/leaderboard');

  parentPort.on('message', (msg) => {
    const { id, recordingName } = msg;
    try {
      const t0 = performance.now();
      const hl = analyzeRecording(recordingName, { sensitivity: 'balanced', includeAudio: false });
      const ge = buildGiftEconomy(recordingName);
      const wf = buildWordFrequency(recordingName);
      const lb = buildLeaderboard(recordingName);
      const elapsedMs = performance.now() - t0;
      parentPort.postMessage({
        id,
        ok: hl.ok && ge.ok && wf.ok && lb.ok,
        elapsedMs,
      });
    } catch (err) {
      parentPort.postMessage({ id, ok: false, error: err.message });
    }
  });
  return;
}

function generateEventsFile(evPath, mp4Path, count, baseTs) {
  fs.writeFileSync(mp4Path, 'bench-stub');
  const ws = fs.createWriteStream(evPath, { encoding: 'utf8', highWaterMark: 1024 * 1024 });
  const comments = [
    '55555 ฮาไม่ไหว 😂',
    'สุดยอดเลย ตึงมาก pog!!',
    'ตัดคลิปเก็บไว้เลย clip it!!',
    'hello stream nice play gg',
    'สวัสดีครับ แวะมาดูครับ',
    'เห้ย ช็อกมาก wtf 😱',
    'น่ารักมาก ❤️🥺',
  ];
  const gifts = [
    { name: 'Rose', diamond: 1 },
    { name: 'TikTok', diamond: 5 },
    { name: 'Perfume', diamond: 20 },
    { name: 'Galaxy', diamond: 1000 },
  ];

  return new Promise((resolve, reject) => {
    let i = 0;
    const writeChunk = () => {
      let ok = true;
      while (i < count && ok) {
        // Spread over 2 hours (7200s) with periodic spikes every 900 events
        const isSpike = (i % 900) < 120;
        const tOffsetMs = Math.floor((i / count) * 7200 * 1000) + (isSpike ? 0 : (i % 50));
        const ts = baseTs + tOffsetMs;
        const uid = `user_${i % 450}`;
        const nick = `User${i % 450}`;
        let line;
        const mod = i % 20;
        if (mod === 0) {
          const g = gifts[i % gifts.length];
          line = JSON.stringify({
            type: 'gift',
            ts,
            user: { uniqueId: uid, nickname: nick },
            giftName: g.name,
            diamondCount: g.diamond,
            repeatCount: (i % 3) + 1,
          });
        } else if (mod === 1) {
          line = JSON.stringify({ type: 'like', ts, user: { uniqueId: uid, nickname: nick }, likeCount: 15 });
        } else if (mod === 2 && (i % 200 === 2)) {
          line = JSON.stringify({ type: 'subscribe', ts, user: { uniqueId: uid, nickname: nick } });
        } else {
          line = JSON.stringify({
            type: 'chat',
            ts,
            user: { uniqueId: uid, nickname: nick },
            comment: comments[i % comments.length],
          });
        }
        ok = ws.write(line + '\n');
        i++;
      }
      if (i < count) {
        ws.once('drain', writeChunk);
      } else {
        ws.end();
      }
    };
    ws.on('finish', resolve);
    ws.on('error', reject);
    writeChunk();
  });
}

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
  const startRss = process.memoryUsage().rss;
  const t0 = performance.now();
  let wallMs = 0;
  try {
    await fn();
    wallMs = performance.now() - t0;
    // Allow at least one event-loop turn after fn() returns so synchronous stalls flush into histogram.
    await new Promise((r) => setTimeout(r, 25));
  } finally {
    clearInterval(heartbeat);
    h.disable();
  }
  const endMem = process.memoryUsage();
  const nsToMs = (ns) => Number((ns / 1e6).toFixed(2));
  return {
    wallMs: Number(wallMs.toFixed(1)),
    p50Ms: nsToMs(h.percentile(50)),
    p95Ms: nsToMs(h.percentile(95)),
    p99Ms: nsToMs(h.percentile(99)),
    maxElDelayMs: Number(Math.max(nsToMs(h.max), maxDriftMs).toFixed(1)),
    rssMb: Number((Math.max(startRss, endMem.rss) / (1024 * 1024)).toFixed(1)),
    heapMb: Number((endMem.heapUsed / (1024 * 1024)).toFixed(1)),
  };
}

function runInWorker(worker, recordingName) {
  return new Promise((resolve, reject) => {
    const id = Math.random().toString(36).slice(2);
    const onMsg = (msg) => {
      if (msg.id !== id) return;
      worker.off('message', onMsg);
      if (!msg.ok) reject(new Error(msg.error || 'worker failed'));
      else resolve(msg);
    };
    worker.on('message', onMsg);
    worker.postMessage({ id, recordingName });
  });
}

async function main() {
  const tempDataDir = fs.mkdtempSync(path.join(os.tmpdir(), 'tlr-bench-'));
  process.env.TLR_DATA_DIR = tempDataDir;
  process.env.MAX_EVENTS_FILE_BYTES = String(128 * 1024 * 1024);

  const storage = require('../lib/storage');
  const native = require('../lib/native');
  const { analyzeRecording, analyzeRecordingAsync } = require('../lib/highlights');
  const { buildGiftEconomy, buildGiftEconomyAsync, buildWordFrequency, buildWordFrequencyAsync } = require('../lib/analytics');
  const { buildLeaderboard, buildLeaderboardAsync } = require('../lib/leaderboard');

  const recDir = storage.getRecordingsDir();
  fs.mkdirSync(recDir, { recursive: true });

  const worker = new Worker(__filename, { workerData: { dataDir: tempDataDir } });

  try {
    const baseTs = Date.UTC(2026, 10, 17, 12, 0, 0);
    const rows = [];

    console.log(`[bench-events] Native addon available: ${native.isNativeAvailable()}`);
    console.log(`[bench-events] Sizes: ${SIZES.join(', ')} events\n`);

    for (const count of SIZES) {
      const base = `bench_${count}_20261117_120000`;
      const mp4Name = `${base}.mp4`;
      const mp4Path = path.join(recDir, mp4Name);
      const evPath = path.join(recDir, `${base}.events.jsonl`);
      await generateEventsFile(evPath, mp4Path, count, baseTs);
      const sizeMb = (fs.statSync(evPath).size / (1024 * 1024)).toFixed(2);
      console.log(`Generated ${mp4Name} (${count} events, ${sizeMb} MB)`);

      // Warmup worker slightly on smallest run
      const jsSyncStats = await measureWithEventLoop(() => {
        const prev = process.env.TLR_DISABLE_NATIVE;
        process.env.TLR_DISABLE_NATIVE = '1';
        try {
          analyzeRecording(mp4Name, { sensitivity: 'balanced', includeAudio: false });
          buildGiftEconomy(mp4Name);
          buildWordFrequency(mp4Name);
          buildLeaderboard(mp4Name);
        } finally {
          if (prev === undefined) delete process.env.TLR_DISABLE_NATIVE;
          else process.env.TLR_DISABLE_NATIVE = prev;
        }
      });

      const workerStats = await measureWithEventLoop(async () => {
        await runInWorker(worker, mp4Name);
      });

      let rustStats = null;
      if (native.isNativeAvailable()) {
        rustStats = await measureWithEventLoop(async () => {
          await analyzeRecordingAsync(mp4Name, { sensitivity: 'balanced', includeAudio: false });
          await buildGiftEconomyAsync(mp4Name);
          await buildWordFrequencyAsync(mp4Name);
          await buildLeaderboardAsync(mp4Name);
        });
      }

      rows.push({ count, sizeMb, mode: 'JS Sync', ...jsSyncStats });
      rows.push({ count, sizeMb, mode: 'JS worker_threads', ...workerStats });
      if (rustStats) {
        rows.push({ count, sizeMb, mode: 'Rust napi-rs', ...rustStats });
      }
    }

    console.log('\n=== Benchmark Results (Analyze + GiftEconomy + WordFreq + Leaderboard) ===');
    console.table(rows);

    for (const count of SIZES) {
      const jsRow = rows.find((r) => r.count === count && r.mode === 'JS Sync');
      const wkRow = rows.find((r) => r.count === count && r.mode === 'JS worker_threads');
      const rsRow = rows.find((r) => r.count === count && r.mode === 'Rust napi-rs');
      if (jsRow && rsRow) {
        const speedupVsSync = (jsRow.wallMs / Math.max(0.1, rsRow.wallMs)).toFixed(2);
        const speedupVsWorker = wkRow ? (wkRow.wallMs / Math.max(0.1, rsRow.wallMs)).toFixed(2) : 'n/a';
        const stallDrop = jsRow.maxElDelayMs > 0
          ? (((jsRow.maxElDelayMs - rsRow.maxElDelayMs) / jsRow.maxElDelayMs) * 100).toFixed(1)
          : '0.0';
        console.log(
          `[${count} events] Rust speedup: ${speedupVsSync}x vs JS Sync, ${speedupVsWorker}x vs worker_threads | Max EventLoop stall drop: ${stallDrop}% (${jsRow.maxElDelayMs}ms -> ${rsRow.maxElDelayMs}ms)`,
        );
      }
    }
  } finally {
    await worker.terminate();
    try {
      fs.rmSync(tempDataDir, { recursive: true, force: true });
    } catch {}
  }
}

main().catch((err) => {
  console.error('[bench-events] Error:', err);
  process.exit(1);
});
