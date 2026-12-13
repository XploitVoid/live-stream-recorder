// test/audit-fixes-v2.test.js — Comprehensive regression tests for full codebase audit fixes.

const test = require('node:test');
const assert = require('node:assert/strict');
const { spawn, spawnSync } = require('node:child_process');
const { EventEmitter } = require('node:events');
const fs = require('node:fs');
const http = require('node:http');
const https = require('node:https');
const os = require('node:os');
const path = require('node:path');
const { PassThrough } = require('node:stream');

const settings = require('../lib/settings');
const browser = require('../lib/storage/browser');
const proxyConfig = require('../lib/proxy-config');
const ytdlpRuntime = require('../lib/ytdlp-runtime');
const ytdlpProvider = require('../lib/providers/ytdlp');
const rutube = require('../lib/providers/rutube');
const youtube = require('../lib/providers/youtube');
const soop = require('../lib/providers/soop');
const twitch = require('../lib/providers/twitch');
const utils = require('../lib/utils');
const { pumpTrack } = require('../lib/youtube-live-pump');
const { addBookmark } = require('../lib/bookmarks');
const { deleteRecordingBundle, mergeRecordingParts } = require('../lib/storage');
const { createLiveClipManager } = require('../lib/recorder/clip');

test('Audit v2 security: mixed-slash UNC/device paths and portable TLR_DATA_DIR ancestors are blocked', () => {
  const bad1 = settings.validateRecordingsDirPath('\\/server/share/dir');
  assert.equal(bad1.ok, false);
  const bad2 = settings.validateRecordingsDirPath('/\\?\\C:\\Windows\\System32');
  assert.equal(bad2.ok, false);

  assert.throws(() => browser.browseStorageDir('\\/attacker/share'), /invalid browse path/);
  assert.throws(() => browser.browseStorageDir('/\\?\\C:\\Windows'), /invalid browse path/);
  assert.throws(() => browser.createStorageSubdir('\\/attacker/share', 'sub'), /invalid parentPath/);

  // Portable mode (TLR_DATA_DIR): ancestor of DATA_ROOT must be blocked, subfolder allowed
  const tmpParent = fs.mkdtempSync(path.join(os.tmpdir(), 'tlr-portable-'));
  const dataDir = path.join(tmpParent, 'TLRData');
  const subDir = path.join(dataDir, 'custom-rec');
  const binDir = path.join(dataDir, 'bin');
  fs.mkdirSync(subDir, { recursive: true });
  fs.mkdirSync(binDir, { recursive: true });
  try {
    const script = `
      const s = require('./lib/settings');
      console.log(JSON.stringify({
        parent: s.validateRecordingsDirPath(${JSON.stringify(tmpParent)}).ok,
        root: s.validateRecordingsDirPath(${JSON.stringify(dataDir)}).ok,
        bin: s.validateRecordingsDirPath(${JSON.stringify(binDir)}).ok,
        sub: s.validateRecordingsDirPath(${JSON.stringify(subDir)}).ok,
      }));
    `;
    const run = spawnSync(process.execPath, ['-e', script], {
      cwd: path.resolve(__dirname, '..'),
      env: { ...process.env, TLR_DATA_DIR: dataDir },
      encoding: 'utf8',
    });
    assert.equal(run.status, 0, run.stderr);
    const parsed = JSON.parse(run.stdout.trim());
    assert.equal(parsed.parent, false, 'ancestor of TLR_DATA_DIR must be blocked');
    assert.equal(parsed.root, false, 'TLR_DATA_DIR root must be blocked');
    assert.equal(parsed.bin, false, 'TLR_DATA_DIR/bin must be blocked');
    assert.equal(parsed.sub, true, 'subfolder inside TLR_DATA_DIR must be allowed');
  } finally {
    fs.rmSync(tmpParent, { recursive: true, force: true });
  }
});

test('Audit v2 security: assertPathInsideRealDir checks existing ancestors for non-existent files', () => {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'tlr-symanc-'));
  const baseDir = path.join(tmpRoot, 'base');
  const outsideDir = path.join(tmpRoot, 'outside');
  fs.mkdirSync(baseDir, { recursive: true });
  fs.mkdirSync(outsideDir, { recursive: true });

  const linkDir = path.join(baseDir, 'escape_dir');
  let symlinkCreated = false;
  try {
    fs.symlinkSync(outsideDir, linkDir, process.platform === 'win32' ? 'junction' : 'dir');
    symlinkCreated = true;
  } catch {
    // Skip if symlink/junction creation is disallowed in environment
  }
  try {
    if (symlinkCreated) {
      const nonExistentEscaped = path.join(linkDir, 'new-sidecar.json');
      assert.equal(utils.assertPathInsideRealDir(baseDir, nonExistentEscaped), false);
    }
    const safeNew = path.join(baseDir, 'nested', 'new-sidecar.json');
    assert.equal(utils.assertPathInsideRealDir(baseDir, safeNew), true);
  } finally {
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
});

test('Audit v2 security: HEAD cross-origin blocked on SENSITIVE_GET_PATHS', async () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'tlr-head-csrf-'));
  const tempSettingsFile = path.join(tmpDir, 'settings.json');
  const port = 34500 + Math.floor(Math.random() * 1000);
  const token = 'test_head_csrf_token_123456';
  const child = spawn(process.execPath, [path.resolve(__dirname, '..', 'server.js')], {
    cwd: path.resolve(__dirname, '..'),
    env: {
      ...process.env,
      PORT: String(port),
      HOST: '127.0.0.1',
      APP_TOKEN: token,
      QUIET_LOGS: '1',
      TLR_SETTINGS_FILE: tempSettingsFile,
    },
    stdio: ['ignore', 'pipe', 'pipe'],
  });

  const baseUrl = `http://127.0.0.1:${port}`;
  try {
    let ready = false;
    for (let i = 0; i < 30; i++) {
      try {
        const r = await fetch(`${baseUrl}/api/health`);
        if (r.ok) { ready = true; break; }
      } catch {}
      await new Promise((r) => setTimeout(r, 150));
    }
    assert.equal(ready, true, 'server failed to become healthy');

    const headStatus = await new Promise((resolve, reject) => {
      const req = http.request({
        host: '127.0.0.1',
        port,
        method: 'HEAD',
        path: '/api/settings',
        headers: {
          Host: `127.0.0.1:${port}`,
          Origin: 'https://evil.example',
          'Sec-Fetch-Site': 'cross-site',
          'X-App-Token': token,
        },
      }, (res) => { res.resume(); resolve(res.statusCode); });
      req.on('error', reject);
      req.end();
    });
    assert.equal(headStatus, 403);
  } finally {
    child.kill('SIGKILL');
    await new Promise((r) => child.once('close', r));
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test('Audit v2 security: yt-dlp omits --proxy from argv, getProcessProxyEnv sets env, and sanitizeStderrTail redacts multi-line secrets', () => {
  const prevProxy = settings.getSettings().proxyUrl;
  try {
    settings.updateSettings({ proxyUrl: 'socks5h://u:s3cr3t@127.0.0.1:1080' });
    const args = ytdlpRuntime.buildYtDlpBaseArgs({ isAnon: true, platform: 'ytdlp' });
    assert.equal(args.includes('--proxy'), false, '--proxy must not be exposed in child argv');

    const procEnv = proxyConfig.getProcessProxyEnv();
    assert.equal(procEnv.HTTPS_PROXY, 'socks5h://u:s3cr3t@127.0.0.1:1080');
    assert.equal(procEnv.ALL_PROXY, 'socks5h://u:s3cr3t@127.0.0.1:1080');
    assert.match(procEnv.NO_PROXY, /127\.0\.0\.1/);
  } finally {
    settings.updateSettings({ proxyUrl: prevProxy || '' });
  }

  const redacted = utils.sanitizeStderrTail(
    'http://alice:superpass@proxy.local:8080: Connection refused\nhttps://cdn.example/live.m3u8?token=SECRET_TOK\nC:\\Users\\demo\\secret\\file.mp4',
  );
  assert.equal(redacted.includes('superpass'), false);
  assert.equal(redacted.includes('SECRET_TOK'), false);
  assert.equal(redacted.includes('demo'), false);
  assert.match(redacted, /\*\*\*@/);
});

test('Audit v2 streaming: fetchPublicHlsManifest settles on size overflow & pumpTrack refreshes auth without ReferenceError', async () => {
  // 1. fetchPublicHlsManifest size-limit rejection must settle immediately instead of hanging
  const origHttpsReq = https.request;
  https.request = (_url, _opts, cb) => {
    const req = new PassThrough();
    req.setTimeout = () => req;
    req.destroy = () => {
      req.destroyed = true;
    };
    req.end = () => {
      const res = new PassThrough();
      res.statusCode = 200;
      res.headers = { 'content-type': 'application/vnd.apple.mpegurl' };
      cb(res);
      process.nextTick(() => {
        res.emit('data', Buffer.alloc(100, 0x41));
        res.emit('data', Buffer.alloc(100, 0x41));
      });
    };
    return req;
  };
  try {
    await assert.rejects(
      () => utils.fetchPublicHlsManifest('https://cdn.example.com/big.m3u8', { agent: {}, maxBytes: 128 }),
      /HLS manifest exceeded size limit/,
    );
  } finally {
    https.request = origHttpsReq;
  }

  // 2. pumpTrack 401/403 URL refresh must not throw ReferenceError: state is not defined
  let currentTrackUrl = '';
  let refreshCount = 0;
  let stopped = false;
  const pumpSrv = http.createServer((req, res) => {
    if (req.url.startsWith('/expired')) {
      res.writeHead(403);
      res.end('forbidden');
      return;
    }
    if (req.url.startsWith('/fresh')) {
      res.writeHead(200, { 'Content-Type': 'video/mp4' });
      res.end(Buffer.from([0x00, 0x00, 0x00, 0x08, 0x66, 0x74, 0x79, 0x70]));
      return;
    }
    res.writeHead(404);
    res.end();
  });
  await new Promise((resolve) => pumpSrv.listen(0, '127.0.0.1', resolve));
  const pumpPort = pumpSrv.address().port;
  currentTrackUrl = `http://127.0.0.1:${pumpPort}/expired`;

  const fakeRes = new EventEmitter();
  fakeRes.destroyed = false;
  fakeRes.writableEnded = false;
  const written = [];
  fakeRes.writeHead = () => {};
  fakeRes.write = (buf) => { written.push(buf); stopped = true; return true; };
  fakeRes.end = () => { fakeRes.writableEnded = true; };

  const startedAt = Date.now();
  try {
    await pumpTrack({
      trackUrl: currentTrackUrl,
      getTrackUrl: () => currentTrackUrl,
      trackKind: 'video',
      isWebm: false,
      startSeq: 1,
      userAgent: 'test-ua',
      res: fakeRes,
      activeReqs: new Set(),
      isStopped: () => stopped,
      ensureFreshUrls: async () => {
        refreshCount++;
        currentTrackUrl = `http://127.0.0.1:${pumpPort}/fresh`;
        return true;
      },
    });
  } finally {
    await new Promise((resolve) => pumpSrv.close(resolve));
  }
  const elapsed = Date.now() - startedAt;
  assert.equal(refreshCount, 1);
  assert.ok(written.length > 0, 'fresh segment should be written immediately after refresh');
  assert.ok(elapsed < 800, `refresh retry should not sleep 1s on ReferenceError (took ${elapsed}ms)`);
});

test('Audit v2 providers: ytdlp muxed HLS audio pollution, rutube fallback, youtube 4K preservation, soop global URLs, twitch cache & HLS fallback', async () => {
  // 1. ytdlp.parseYtDlpInfoToStreams must not attach DASH audio to muxed HLS quality
  const streams = ytdlpProvider.parseYtDlpInfoToStreams({
    formats: [
      { url: 'https://cdn.example.com/audio.m4a', vcodec: 'none', acodec: 'mp4a.40.2', abr: 128, ext: 'm4a', protocol: 'https' },
      { url: 'https://cdn.example.com/1080p_muxed.m3u8', vcodec: 'avc1.640028', acodec: 'mp4a.40.2', height: 1080, protocol: 'm3u8_native' },
      { url: 'https://cdn.example.com/1080p_dash_video.mp4', vcodec: 'avc1.640028', acodec: 'none', height: 1080, ext: 'mp4', protocol: 'https' },
    ],
  });
  assert.equal(streams.audioByQuality.uhd, undefined);
  const picked = ytdlpProvider.pickPreferredStream(streams);
  assert.equal(picked.kind, 'hls');
  assert.equal(picked.audioUrl, undefined);

  // 2. rutube.js: if Step 2 fails after Step 1 succeeds, yt-dlp fallback must still run
  let rutubeYtDlpCalled = false;
  const rtRes = await rutube.fetchLiveStatus('u_streamer', {
    noCache: true,
    useYtDlpFallback: true,
    fetchImpl: async (url) => {
      if (url.includes('/api/profile/user/')) {
        return { ok: true, status: 200, text: JSON.stringify({ id: 999 }) };
      }
      if (url.includes('/api/video/person/')) {
        return { ok: false, status: 500, text: 'error' };
      }
      if (url.includes('.m3u8')) {
        return { ok: true, status: 200, text: '#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1280x720\nhttps://cdn.rutube.ru/720.m3u8\n' };
      }
      return { ok: false, status: 404, text: '' };
    },
    ytDlpExec: async () => {
      rutubeYtDlpCalled = true;
      return JSON.stringify({
        is_live: true,
        id: 'vid12345678',
        title: 'Fallback Live',
        formats: [{ protocol: 'm3u8_native', height: 720, url: 'https://cdn.rutube.ru/master.m3u8' }],
      });
    },
  });
  assert.equal(rutubeYtDlpCalled, true);
  assert.equal(rtRes.isLive, true);

  // 3. youtube.js: IOS 1080p adaptiveFormats must not overwrite ANDROID 2160p adaptiveFormats
  const initialPlayer = {
    videoDetails: { isLive: true, videoId: 'AbCdEfGhI12', title: '4K Live', author: 'Tester', isLiveContent: true },
    playabilityStatus: { status: 'OK' },
    streamingData: {
      adaptiveFormats: [
        { itag: 315, height: 2160, fps: 60, mimeType: 'video/webm; codecs="vp9"', url: 'https://rr1---sn.googlevideo.com/videoplayback?c=WEB&n=unsolved&itag=315' },
      ],
    },
  };
  const ytRes = await youtube.fetchLiveStatus('v_AbCdEfGhI12', {
    noCache: true,
    useYtDlpFallback: false,
    fetchImpl: async (url, init) => {
      if (url.includes('/watch?')) {
        return { ok: true, status: 200, text: `<html>"INNERTUBE_API_KEY":"fake_key";var ytInitialPlayerResponse = ${JSON.stringify(initialPlayer)};</html>` };
      }
      if (url.includes('youtubei/v1/player')) {
        const body = JSON.parse(init?.body || '{}');
        const clientName = body?.context?.client?.clientName;
        if (clientName === 'ANDROID') {
          return {
            ok: true,
            status: 200,
            text: JSON.stringify({
              videoDetails: { isLive: true, videoId: 'AbCdEfGhI12', title: '4K Live', author: 'Tester' },
              streamingData: {
                adaptiveFormats: [
                  { itag: 315, height: 2160, fps: 60, mimeType: 'video/webm; codecs="vp9"', url: 'https://rr1---sn.googlevideo.com/videoplayback?mime=video%2Fwebm&itag=315' },
                  { itag: 140, mimeType: 'audio/mp4; codecs="mp4a.40.2"', url: 'https://rr1---sn.googlevideo.com/videoplayback?mime=audio%2Fmp4&itag=140' },
                ],
              },
            }),
          };
        }
        return {
          ok: true,
          status: 200,
          text: JSON.stringify({
            videoDetails: { isLive: true, videoId: 'AbCdEfGhI12', title: '4K Live', author: 'Tester' },
            streamingData: {
              hlsManifestUrl: 'https://manifest.googlevideo.com/api/manifest/hls_playlist/master.m3u8',
              adaptiveFormats: [
                { itag: 299, height: 1080, fps: 60, mimeType: 'video/mp4; codecs="avc1.64002a"', url: 'https://rr1---sn.googlevideo.com/videoplayback?mime=video%2Fmp4&itag=299' },
              ],
            },
          }),
        };
      }
      if (url.includes('master.m3u8')) {
        return { ok: true, status: 200, text: '#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=4000000,RESOLUTION=1920x1080\nhttps://rr1---sn.googlevideo.com/1080.m3u8\n' };
      }
      return { ok: false, status: 404, text: '' };
    },
  });
  assert.ok(ytRes.streams?.cmaf?.uhd4k_60, 'ANDROID 4K format must be preserved when IOS returns 1080p');

  // 4. soop.js: global sooplive.com/station/<id> and /live/<id>
  assert.equal(soop.normalizeUsername('https://www.sooplive.com/station/mybj'), 'mybj');
  assert.equal(soop.normalizeUsername('https://www.sooplive.com/live/mybj'), 'mybj');

  // 5. twitch.js: invalidateCache normalizes @handle and non-variant m3u8 falls back to buildBasicHlsStreams
  let gqlHits = 0;
  const twFetch = async (url) => {
    if (url.includes('gql.twitch.tv')) {
      gqlHits++;
      return {
        ok: true,
        status: 200,
        text: JSON.stringify({
          data: {
            user: { id: '1', login: 'shroud', stream: { id: 's1', type: 'live' } },
            streamPlaybackAccessToken: { value: 'tok', signature: 'sig' },
          },
        }),
      };
    }
    return { ok: true, status: 200, text: '#EXTM3U\n#EXTINF:2.0,\nseg1.ts\n' };
  };
  const tw1 = await twitch.fetchLiveStatus('shroud', { noCache: true, fetchImpl: twFetch });
  assert.ok(tw1.streams?.hlsByQuality?.origin, 'non-variant m3u8 should fall back to buildBasicHlsStreams origin');
  twitch.invalidateCache('@shroud');
  await twitch.fetchLiveStatus('shroud', { fetchImpl: twFetch });
  assert.equal(gqlHits, 2, 'invalidateCache("@shroud") must evict cached "shroud" entry');
});

test('Audit v2 storage, events, bookmarks, and live clip concurrency', async () => {
  // 1. buildSubtitlesFromEvents handles 150,000+ events without RangeError
  const bigEvents = new Array(150_000);
  for (let i = 0; i < bigEvents.length; i++) {
    bigEvents[i] = i === 0
      ? { ts: 1_700_000_000_000, type: 'caption', definite: true, text: 'hello world', durationMs: 2000 }
      : { ts: 1_700_000_000_000 + i, type: 'chat', comment: 'x' };
  }
  const subs = utils.buildSubtitlesFromEvents(bigEvents, null, 'vtt');
  assert.equal(subs.count, 1);

  // 2. addBookmark rejects huge timeSec that would format in scientific notation
  assert.throws(() => addBookmark('nonexistent_rec.mp4', 1e21, 'boom'), /invalid timeSec/);

  // 3. deleteRecordingBundle cleans up sidecars for uppercase .MP4
  const tmpRecDir = fs.mkdtempSync(path.join(os.tmpdir(), 'tlr-upper-mp4-'));
  const prevRecDir = settings.getSettings().recordingsDir;
  settings.updateSettings({ recordingsDir: tmpRecDir });
  try {
    const mp4Path = path.join(tmpRecDir, 'streamer_20260101_000000.MP4');
    const vttPath = path.join(tmpRecDir, 'streamer_20260101_000000.en.vtt');
    fs.writeFileSync(mp4Path, 'video');
    fs.writeFileSync(vttPath, 'WEBVTT');
    assert.equal(deleteRecordingBundle('streamer_20260101_000000.MP4'), true);
    assert.equal(fs.existsSync(mp4Path), false);
    assert.equal(fs.existsSync(vttPath), false);

    // 4. mergeRecordingParts does not shift Part 2 timestamps when Part 1 lacks durationSec
    const ffmpeg = require('../lib/ffmpeg');
    const ffBin = ffmpeg.resolveFfmpeg();
    const p0 = 'alice_20260101_000000.mp4';
    const p1 = 'alice_20260101_000100.mp4';
    const p2 = 'alice_20260101_000200.mp4';
    const p0Start = utils.parseStartTimeFromName(p0);
    const p2Start = utils.parseStartTimeFromName(p2);
    for (const f of [p0, p1, p2]) {
      const gen = spawnSync(ffBin, [
        '-y', '-f', 'lavfi', '-i', 'testsrc=size=64x64:rate=10',
        '-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=44100',
        '-t', '1', '-c:v', 'libx264', '-preset', 'ultrafast', '-pix_fmt', 'yuv420p', '-c:a', 'aac',
        path.join(tmpRecDir, f),
      ], { encoding: 'utf8' });
      assert.equal(gen.status, 0, gen.stderr);
    }
    fs.writeFileSync(path.join(tmpRecDir, 'alice_20260101_000000.meta.json'), JSON.stringify({ durationSec: 60 }));
    // Part 1 intentionally has no .meta.json (durationSec unknown)
    fs.writeFileSync(path.join(tmpRecDir, 'alice_20260101_000200.events.jsonl'), JSON.stringify({ id: 1, ts: p2Start + 5000, type: 'chat', comment: 'part2' }) + '\n');
    const mergeRes = await mergeRecordingParts([p0, p1, p2], { deleteSources: false });
    assert.ok(mergeRes.name);
    const mergedEv = utils.readEvents(path.join(tmpRecDir, mergeRes.name.replace(/\.mp4$/i, '.events.jsonl')));
    assert.equal(mergedEv.length, 1);
    assert.equal(mergedEv[0].ts, p2Start + 5000, 'Part 2 event timestamp must not be shifted onto Part 1 when Part 1 durationSec is unknown');
    assert.ok(mergedEv[0].ts > p0Start + 60_000);

    // 5. createLiveClipManager enforces BUSY limit when >3 clips run concurrently
    const clipMgr = createLiveClipManager({ jobs: new Map() });
    const clipSrc = path.join(tmpRecDir, p0);
    const results = await Promise.allSettled([
      clipMgr.cutLiveClipFromFile(clipSrc, 10, 5),
      clipMgr.cutLiveClipFromFile(clipSrc, 10, 5),
      clipMgr.cutLiveClipFromFile(clipSrc, 10, 5),
      clipMgr.cutLiveClipFromFile(clipSrc, 10, 5),
    ]);
    assert.ok(results.some((r) => r.status === 'rejected' && r.reason?.code === 'BUSY'), '4th concurrent live clip must fail with BUSY');
  } finally {
    settings.updateSettings({ recordingsDir: prevRecDir || '' });
    fs.rmSync(tmpRecDir, { recursive: true, force: true });
  }
});
