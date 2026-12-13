#!/usr/bin/env node
// scripts/bench-phase3.js — Phase 3 Benchmark:
// 1) WebM & fMP4 binary framing (8 MB / 32 MB segments): JS vs Rust sidecar
// 2) Concurrent 8-stream m3u8 manifest rewrite + framing burst (Grid View simulation)

const { performance, monitorEventLoopDelay } = require('perf_hooks');
const streamProxy = require('../lib/native/stream-proxy');
const { prepareWebmSegment, prepareMp4Segment } = require('../lib/youtube-live-pump');
const { isAllowedProxyUrl, isValidStreamUrl } = require('../lib/utils');

function jsRewriteM3u8(text, effectiveUrl) {
  const baseUrl = new URL(effectiveUrl);
  const rewriteProxyUri = (rawUri) => {
    const abs = new URL(rawUri, baseUrl).toString();
    if (!isAllowedProxyUrl(abs) && !isValidStreamUrl(abs)) return null;
    return `/api/proxy?url=${encodeURIComponent(abs)}`;
  };
  return text
    .split('\n')
    .map((line) => {
      const trimmed = line.trim();
      if (!trimmed || trimmed.startsWith('#')) {
        return line.replace(/URI="([^"]+)"/g, (full, u) => {
          try {
            const proxied = rewriteProxyUri(u);
            return proxied ? `URI="${proxied}"` : full;
          } catch { return full; }
        });
      }
      try {
        return rewriteProxyUri(trimmed) || '# disallowed segment skipped';
      } catch { return line; }
    })
    .join('\n');
}

function makeWebmBuffer(sizeBytes) {
  const buf = Buffer.alloc(sizeBytes, 0x22);
  const hdr = Buffer.from([
    0x1A, 0x45, 0xDF, 0xA3, 0x01, 0x00, 0x00, 0x00,
    0x18, 0x53, 0x80, 0x67, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x12, 0x34,
  ]);
  hdr.copy(buf, 0);
  // Place cluster ID near offset 4096
  Buffer.from([0x1F, 0x43, 0xB6, 0x75]).copy(buf, 4096);
  return buf;
}

function makeMp4Buffer(sizeBytes) {
  const buf = Buffer.alloc(sizeBytes, 0x33);
  buf.writeUInt32BE(4096, 0);
  buf.write('sidx', 4, 'ascii');
  buf.writeUInt32BE(sizeBytes - 4096, 4096);
  buf.write('moof', 4100, 'ascii');
  return buf;
}

function makeLargeM3u8(linesCount = 400) {
  const lines = ['#EXTM3U', '#EXT-X-VERSION:6', '#EXT-X-MAP:URI="init.mp4?v=1"'];
  for (let i = 0; i < linesCount; i++) {
    lines.push('#EXTINF:2.000,');
    lines.push(`seg_${i}.ts?token=abc123&sq=${i}`);
  }
  return lines.join('\n');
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

async function main() {
  const avail = streamProxy.isStreamProxyAvailable();
  console.log(`[bench-phase3] Stream-proxy sidecar available: ${avail}`);
  if (avail) {
    await streamProxy.ensureStreamProxy();
  }

  const webm8 = makeWebmBuffer(8 * 1024 * 1024);
  const webm32 = makeWebmBuffer(32 * 1024 * 1024);
  const mp4_8 = makeMp4Buffer(8 * 1024 * 1024);
  const manifest = makeLargeM3u8(400);
  const effUrl = 'https://pull-f5.tiktokcdn.com/live/stream.m3u8';

  const rows = [];

  // 1. 8x Concurrent M3U8 Rewrite (400-segment playlists)
  const jsM3u8 = await measureWithEventLoop(() => {
    for (let i = 0; i < 8; i++) jsRewriteM3u8(manifest, effUrl);
  });
  rows.push({ workload: '8x Grid M3U8 Rewrite (400 segs)', mode: 'JS Main Thread', ...jsM3u8 });

  if (avail) {
    const rustM3u8 = await measureWithEventLoop(() =>
      Promise.all(
        Array.from({ length: 8 }, () =>
          streamProxy.rewriteM3u8ViaSidecar({ text: manifest, effectiveUrl: effUrl }),
        ),
      ),
    );
    rows.push({ workload: '8x Grid M3U8 Rewrite (400 segs)', mode: 'Rust Sidecar (/m3u8/rewrite)', ...rustM3u8 });
  }

  // 2. Framing 8MB/32MB (in-memory JS vs loopback round-trip IPC; real /pump/segment fetches upstream inside Rust)
  const jsFraming = await measureWithEventLoop(() => {
    for (let i = 0; i < 8; i++) {
      prepareWebmSegment(webm8, i === 0);
      prepareMp4Segment(mp4_8, false);
    }
    prepareWebmSegment(webm32, true);
  });
  rows.push({ workload: 'Framing 8x(8MB+8MB)+32MB', mode: 'JS In-Memory', ...jsFraming });

  if (avail) {
    const rustFraming = await measureWithEventLoop(async () => {
      await Promise.all(
        Array.from({ length: 8 }, (_, i) =>
          Promise.all([
            streamProxy.sliceFrameViaSidecar(webm8, { isWebm: true, isFirst: i === 0 }),
            streamProxy.sliceFrameViaSidecar(mp4_8, { isWebm: false, isFirst: false }),
          ]),
        ),
      );
      await streamProxy.sliceFrameViaSidecar(webm32, { isWebm: true, isFirst: true });
    });
    rows.push({ workload: 'Framing 8x(8MB+8MB)+32MB', mode: 'Rust Sidecar (loopback IPC)', ...rustFraming });
  }

  console.log('\n=== Phase 3 Stream Proxy & Binary Framing Benchmark ===');
  console.table(rows);
}

main()
  .finally(() => {
    try { streamProxy.shutdownStreamProxy(); } catch {}
  })
  .catch((err) => {
    console.error('[bench-phase3] Error:', err);
    process.exit(1);
  });
