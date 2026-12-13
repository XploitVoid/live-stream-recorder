// test/stream-proxy.test.js — Tests for native/tlr-stream-proxy Rust sidecar, auth, SSRF, m3u8 rewrite, and WebM/fMP4 slicing.

const test = require('node:test');
const assert = require('node:assert/strict');
const http = require('node:http');

const streamProxy = require('../lib/native/stream-proxy');
const { prepareWebmSegment, prepareMp4Segment } = require('../lib/youtube-live-pump');

test.after(() => {
  try { streamProxy.shutdownStreamProxy(); } catch {}
});

function withEnv(key, val, fn) {
  const prev = process.env[key];
  process.env[key] = val;
  try {
    return fn();
  } finally {
    if (prev === undefined) delete process.env[key];
    else process.env[key] = prev;
  }
}

test('TLR_DISABLE_STREAM_PROXY=1 and TLR_DISABLE_NATIVE=1 disable sidecar cleanly', async () => {
  await withEnv('TLR_DISABLE_STREAM_PROXY', '1', async () => {
    assert.equal(streamProxy.isStreamProxyAvailable(), false);
    assert.equal(await streamProxy.ensureStreamProxy(), null);
  });
  await withEnv('TLR_DISABLE_NATIVE', '1', async () => {
    assert.equal(streamProxy.isStreamProxyAvailable(), false);
    assert.equal(await streamProxy.ensureStreamProxy(), null);
  });
});

test('sidecar /health enforces constant-time x-tlr-proxy-token auth', async () => {
  if (!streamProxy.isStreamProxyAvailable()) return;
  const info = await streamProxy.ensureStreamProxy();
  assert.ok(info && info.port > 0 && info.token);

  const okRes = await fetch(`http://127.0.0.1:${info.port}/health`, {
    headers: { 'x-tlr-proxy-token': info.token },
  });
  assert.equal(okRes.status, 200);
  const body = await okRes.json();
  assert.equal(body.ok, true);

  const noTokRes = await fetch(`http://127.0.0.1:${info.port}/health`);
  assert.equal(noTokRes.status, 401);

  const badTokRes = await fetch(`http://127.0.0.1:${info.port}/health`, {
    headers: { 'x-tlr-proxy-token': 'wrong-token' },
  });
  assert.equal(badTokRes.status, 401);
});

test('sidecar /proxy/fetch and /pump/* enforce SSRF and CDN allowlist invariants', async () => {
  if (!streamProxy.isStreamProxyAvailable()) return;
  const info = await streamProxy.ensureStreamProxy();
  assert.ok(info);

  const blockedUrls = [
    `http://127.0.0.1:${info.port}/health`,
    'http://localhost:3000/api/health',
    'http://169.254.169.254/latest/meta-data',
    'https://user:pass@pull-f5.tiktokcdn.com/live/a.m3u8',
    'https://evil.example.com/stream.m3u8',
    'http://[::1]:3000/',
  ];

  for (const url of blockedUrls) {
    await assert.rejects(
      () => streamProxy.fetchViaSidecar({ url }),
      /invalid url/i,
      `Expected SSRF rejection for ${url}`,
    );
  }

  await assert.rejects(
    () => streamProxy.probeYouTubeViaSidecar({
      url: 'https://evil.example.com/videoplayback',
      userAgent: 'test-ua',
    }),
    /disallowed adaptive stream URL/i,
  );

  await assert.rejects(
    () => streamProxy.fetchYouTubeSegmentViaSidecar({
      url: 'http://rr1---sn.googlevideo.com/videoplayback',
      userAgent: 'test-ua',
    }),
    /disallowed adaptive stream URL/i,
  );
});

test('sidecar /pump/slice matches JS prepareWebmSegment and prepareMp4Segment byte-for-byte', async () => {
  if (!streamProxy.isStreamProxyAvailable()) return;

  // WebM with 8-byte Segment VINT + Cluster
  const webm8 = Buffer.from([
    0x1A, 0x45, 0xDF, 0xA3, 0x01, 0x00, 0x00, 0x00,
    0x18, 0x53, 0x80, 0x67, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x12, 0x34,
    0x1F, 0x43, 0xB6, 0x75, 0xAA, 0xBB,
  ]);
  // WebM with 1-byte Segment VINT
  const webm1 = Buffer.from([
    0x18, 0x53, 0x80, 0x67, 0x85, 0x1F, 0x43, 0xB6, 0x75, 0xCC,
  ]);

  assert.deepStrictEqual(
    await streamProxy.sliceFrameViaSidecar(webm8, { isWebm: true, isFirst: true }),
    prepareWebmSegment(webm8, true),
  );
  assert.deepStrictEqual(
    await streamProxy.sliceFrameViaSidecar(webm8, { isWebm: true, isFirst: false }),
    prepareWebmSegment(webm8, false),
  );
  assert.deepStrictEqual(
    await streamProxy.sliceFrameViaSidecar(webm1, { isWebm: true, isFirst: true }),
    prepareWebmSegment(webm1, true),
  );

  // fMP4 with 32-bit ftyp + 64-bit extended-size sidx + moof
  const mp4 = Buffer.alloc(36);
  mp4.writeUInt32BE(8, 0);
  mp4.write('ftyp', 4, 'ascii');
  mp4.writeUInt32BE(1, 8);
  mp4.write('sidx', 12, 'ascii');
  mp4.writeBigUInt64BE(16n, 16);
  mp4.writeUInt32BE(12, 24);
  mp4.write('moof', 28, 'ascii');
  mp4.writeUInt32BE(0xdeadbeef, 32);

  assert.deepStrictEqual(
    await streamProxy.sliceFrameViaSidecar(mp4, { isWebm: false, isFirst: true }),
    prepareMp4Segment(mp4, true),
  );
  assert.deepStrictEqual(
    await streamProxy.sliceFrameViaSidecar(mp4, { isWebm: false, isFirst: false }),
    prepareMp4Segment(mp4, false),
  );
});

test('sidecar /m3u8/rewrite matches routes/proxy.js rewriting and blocks private segments', async () => {
  if (!streamProxy.isStreamProxyAvailable()) return;

  const text = [
    '#EXTM3U',
    '#EXT-X-MAP:URI="init.mp4?t=1"',
    '#EXTINF:2.0,',
    'seg001.ts?token=abc',
    '#EXTINF:2.0,',
    'https://sub.new-cdn.example/chunk2.ts',
    '#EXTINF:2.0,',
    'http://127.0.0.1:8080/internal.ts',
  ].join('\n');

  const res = await streamProxy.rewriteM3u8ViaSidecar({
    text,
    effectiveUrl: 'https://pull-f5.tiktokcdn.com/live/master.m3u8',
    dynamicHosts: [],
  });

  const lines = res.rewritten.split('\n');
  assert.equal(
    lines[1],
    `#EXT-X-MAP:URI="/api/proxy?url=${encodeURIComponent('https://pull-f5.tiktokcdn.com/live/init.mp4?t=1')}"`,
  );
  assert.equal(
    lines[3],
    `/api/proxy?url=${encodeURIComponent('https://pull-f5.tiktokcdn.com/live/seg001.ts?token=abc')}`,
  );
  assert.equal(
    lines[5],
    `/api/proxy?url=${encodeURIComponent('https://sub.new-cdn.example/chunk2.ts')}`,
  );
  assert.equal(lines[7], '# disallowed segment skipped');
  assert.deepStrictEqual(res.discoveredUrls, ['https://sub.new-cdn.example/chunk2.ts']);
});

test('sidecar Phase 6 /pump/session enforces auth, googlevideo SSRF allowlist, and lifecycle', async () => {
  if (!streamProxy.isStreamProxyAvailable()) return;
  const info = await streamProxy.ensureStreamProxy();
  assert.ok(info && info.port > 0 && info.token);

  // Unauthenticated control-plane calls must fail with 401
  const unauthRes = await fetch(`http://127.0.0.1:${info.port}/pump/session`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({
      videoUrl: 'https://rr1---sn.googlevideo.com/videoplayback',
      userAgent: 'test-ua',
    }),
  });
  assert.equal(unauthRes.status, 401);

  // Non-googlevideo or http:// URLs must be rejected with 400
  await assert.rejects(
    () => streamProxy.createPumpSessionViaSidecar({
      videoUrl: 'http://rr1---sn.googlevideo.com/videoplayback',
      userAgent: 'test-ua',
    }),
    /disallowed adaptive stream URL/i,
  );
  await assert.rejects(
    () => streamProxy.createPumpSessionViaSidecar({
      videoUrl: 'https://evil.example.com/videoplayback',
      userAgent: 'test-ua',
    }),
    /disallowed adaptive stream URL/i,
  );

  // Valid googlevideo URLs create session, support refresh & wait-refresh, and clean delete
  const sess = await streamProxy.createPumpSessionViaSidecar({
    videoUrl: 'https://rr1---sn.googlevideo.com/videoplayback?itag=313',
    audioUrl: 'https://rr1---sn.googlevideo.com/videoplayback?itag=251',
    videoIsWebm: true,
    audioIsWebm: true,
    startSeq: 42,
    userAgent: 'test-ua',
  });
  assert.ok(sess.id && sess.id.length === 32);
  assert.equal(sess.videoUrl, `http://127.0.0.1:${info.port}/pump/stream/${sess.id}/video`);
  assert.equal(sess.audioUrl, `http://127.0.0.1:${info.port}/pump/stream/${sess.id}/audio`);

  const refRes = await streamProxy.refreshPumpSessionViaSidecar(sess.id, {
    videoUrl: 'https://rr2---sn.googlevideo.com/videoplayback?itag=313',
  });
  assert.equal(refRes.ok, true);
  assert.equal(refRes.version, 2);

  await assert.rejects(
    () => streamProxy.refreshPumpSessionViaSidecar(sess.id, {
      videoUrl: 'https://evil.example.com/videoplayback',
    }),
    /disallowed adaptive stream URL/i,
  );

  const delRes = await streamProxy.deletePumpSessionViaSidecar(sess.id);
  assert.equal(delRes.ok, true);

  const afterDel = await fetch(sess.videoUrl);
  assert.equal(afterDel.status, 404);
});

test('/health reports Phase 6B capabilities', async () => {
  if (!streamProxy.isStreamProxyAvailable()) return;
  const health = await streamProxy.getStreamProxyHealth({ force: true });
  assert.ok(health);
  assert.equal(health.ok, true);
  assert.equal(typeof health.capabilities?.stealthFetch, 'boolean');
  assert.equal(health.capabilities.stealthFetch, true);
  assert.equal(health.capabilities.directIngest, true);
  assert.equal(typeof health.capabilities.tlsImpersonate, 'boolean');
});

test('/api/stealth-fetch enforces token auth, HTTPS/SSRF guards, and proxy kill-switch', async () => {
  if (!streamProxy.isStreamProxyAvailable()) return;
  const info = await streamProxy.ensureStreamProxy();
  assert.ok(info && info.port > 0);

  const unauth = await fetch(`http://127.0.0.1:${info.port}/api/stealth-fetch`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ url: 'https://www.tiktok.com/' }),
  });
  assert.equal(unauth.status, 401);

  for (const badUrl of [
    'http://www.tiktok.com/',
    'https://127.0.0.1/secret',
    'https://169.254.169.254/latest/meta-data/',
    'https://user:pass@www.tiktok.com/',
  ]) {
    await assert.rejects(
      () => streamProxy.stealthFetchViaSidecar({ url: badUrl }),
      (err) => err && err.statusCode === 400,
    );
  }

  await assert.rejects(
    () => streamProxy.stealthFetchViaSidecar({
      url: 'https://www.tiktok.com/',
      requireProxy: true,
      proxyUrl: null,
    }),
    (err) => err && err.code === 'STEALTH_PROXY_REQUIRED' && err.statusCode === 403,
  );
});

test('/ingest endpoints enforce token auth, SSRF guards, and 404 on unknown session', async () => {
  if (!streamProxy.isStreamProxyAvailable()) return;
  const info = await streamProxy.ensureStreamProxy();
  assert.ok(info && info.port > 0);

  const unauth = await fetch(`http://127.0.0.1:${info.port}/ingest/start`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ url: 'https://example.com/live.m3u8' }),
  });
  assert.equal(unauth.status, 401);

  for (const ssrfUrl of [
    'http://127.0.0.1:8080/live.m3u8',
    'http://169.254.169.254/live.flv',
    'http://10.0.0.1/stream.ts',
  ]) {
    await assert.rejects(
      () => streamProxy.startIngestSessionViaSidecar({ url: ssrfUrl }),
      (err) => err && err.statusCode === 400,
    );
  }

  await assert.rejects(
    () => streamProxy.getIngestStatsViaSidecar('nonexistent-ingest-session-id'),
    (err) => err && err.statusCode === 404,
  );
  await streamProxy.stopIngestSessionViaSidecar('nonexistent-ingest-session-id');
});

test('shutdownStreamProxy cleanly terminates running sidecar process', async () => {
  if (!streamProxy.isStreamProxyAvailable()) return;
  const info = await streamProxy.ensureStreamProxy();
  assert.ok(info && info.port > 0);
  streamProxy.shutdownStreamProxy();
  await new Promise((r) => setTimeout(r, 150));
  await assert.rejects(
    () => fetch(`http://127.0.0.1:${info.port}/health`),
  );
});
