'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const EventEmitter = require('node:events');
const fs = require('node:fs');
const http = require('node:http');
const https = require('node:https');
const os = require('node:os');
const path = require('node:path');
const express = require('express');

const tempDataDir = fs.mkdtempSync(path.join(os.tmpdir(), 'tlr-audit-p1-'));
const prevTlrDataDir = process.env.TLR_DATA_DIR;
process.env.TLR_DATA_DIR = tempDataDir;

const db = require('../lib/db');
const accounts = require('../lib/accounts');
const accountsRouter = require('../routes/accounts');
const settings = require('../lib/settings');
const stealth = require('../lib/stealth');
const ffmpeg = require('../lib/ffmpeg');
const transcode = require('../lib/transcode');
const hlsProxy = require('../lib/hls-proxy');
const network = require('../lib/utils/network');
const recorder = require('../lib/recorder');
const streamProxy = require('../lib/native/stream-proxy');
const native = require('../lib/native');
const ytdlp = require('../lib/providers/ytdlp');
const { createProviderHttpClient } = require('../lib/providers/shared/http');
const { encodeBilibiliPacket, decodeBilibiliPackets } = require('../lib/providers/chat/bilibili-chat');
const { TwitchChatSession } = require('../lib/providers/twitch');
const { BilibiliChatSession } = require('../lib/providers/bilibili');
const { startYouTubeAdaptivePump } = require('../lib/youtube-live-pump');

test.after(() => {
  try { db.closeDb(); } catch {}
  if (prevTlrDataDir === undefined) delete process.env.TLR_DATA_DIR;
  else process.env.TLR_DATA_DIR = prevTlrDataDir;
  try {
    fs.rmSync(tempDataDir, { recursive: true, force: true });
  } catch {}
});

function snapshotStealthAndProxy() {
  return {
    mode: stealth.getStealthMode(),
    level: stealth.getStealthLevel(),
    requireProxy: stealth.getStealthRequireProxy(),
    platforms: stealth.getStealthPlatforms(),
    proxyUrl: settings.getSettings().proxyUrl || '',
  };
}

function restoreStealthAndProxy(snap) {
  settings.updateSettings({ proxyUrl: snap.proxyUrl });
  stealth.setStealthMode(snap.mode, { persist: false });
  stealth.setStealthLevel(snap.level, { persist: false });
  stealth.setStealthRequireProxy(snap.requireProxy, { persist: false });
  stealth.setStealthPlatforms(snap.platforms, { persist: false });
}

test('SEC-H1: DNS pinning, -max_redirects 0, and local HLS proxy block SSRF/loopback targets', async () => {
  const snap = snapshotStealthAndProxy();
  try {
    settings.updateSettings({ proxyUrl: '' });

    await assert.rejects(() => network.assertPublicDns('127.0.0.1'));
    await assert.rejects(() => network.assertPublicDns('localhost'));

    const lookup = network.createPinnedLookup([
      { address: '93.184.216.34', family: 4 },
      { address: '2606:2800:220:1:248:1893:25c8:1946', family: 6 },
    ]);

    const singleV4 = await new Promise((resolve, reject) => {
      lookup('example.com', { family: 4, all: false }, (err, address, family) => {
        if (err) reject(err);
        else resolve({ address, family });
      });
    });
    assert.deepEqual(singleV4, { address: '93.184.216.34', family: 4 });

    const allV4 = await new Promise((resolve, reject) => {
      lookup('example.com', { family: 4, all: true }, (err, records) => {
        if (err) reject(err);
        else resolve(records);
      });
    });
    assert.deepEqual(allV4, [{ address: '93.184.216.34', family: 4 }]);

    const transcodeExtArgs = transcode.buildTranscodeArgs('https://cdn.example.com/live.m3u8');
    const mrIdx = transcodeExtArgs.indexOf('-max_redirects');
    assert.ok(mrIdx >= 0 && transcodeExtArgs[mrIdx + 1] === '0');

    const transcodeLoopbackArgs = transcode.buildTranscodeArgs('http://127.0.0.1:41234/abc/manifest.m3u8');
    assert.equal(transcodeLoopbackArgs.includes('-max_redirects'), false);

    const recArgs = ffmpeg.buildRecordArgs(
      { url: 'https://cdn.example.com/v.m3u8', audioUrl: 'https://cdn.example.com/a.m3u8', kind: 'cmaf' },
      'out.mp4',
    );
    const maxRedirMatches = recArgs.filter((x, i) => x === '-max_redirects' && recArgs[i + 1] === '0');
    assert.equal(maxRedirMatches.length, 2);

    const recLoopbackArgs = ffmpeg.buildRecordArgs(
      { url: 'http://127.0.0.1:41234/abc/manifest.m3u8', kind: 'hls' },
      'out.mp4',
    );
    assert.equal(recLoopbackArgs.includes('-max_redirects'), false);

    await assert.rejects(() => hlsProxy.resolveSafeRedirectUrl('http://127.0.0.1:80/secret'));
    await assert.rejects(() => hlsProxy.resolveSafeRedirectUrl('https://169.254.169.254/latest/meta-data/'));
    await assert.rejects(() => hlsProxy.startSafeLocalHlsProxy({ url: 'http://127.0.0.1:80/evil.m3u8' }));

    const localHls = await hlsProxy.startSafeLocalHlsProxy({
      url: 'https://example.com/live.m3u8',
      allowProxyListOnly: false,
    });
    try {
      const token = new URL(localHls.manifestUrl).pathname.split('/')[1];
      const blockedUrl = `http://127.0.0.1:${localHls.port}/${token}/proxy?u=${encodeURIComponent('http://127.0.0.1:80/seg.ts')}`;
      const resp = await new Promise((resolve, reject) => {
        http.get(blockedUrl, (res) => {
          res.resume();
          resolve(res.statusCode);
        }).on('error', reject);
      });
      assert.equal(resp, 403);
    } finally {
      localHls.close();
    }
  } finally {
    restoreStealthAndProxy(snap);
  }
});

test('SEC-H2: Rust stealth_fetch wires SsrfSafeDnsResolver and resolved address pinning for wreq', () => {
  const ssrfRs = fs.readFileSync(path.join(__dirname, '..', 'native', 'tlr-stream-proxy', 'src', 'ssrf.rs'), 'utf8');
  const stealthFetchRs = fs.readFileSync(path.join(__dirname, '..', 'native', 'tlr-stream-proxy', 'src', 'stealth_fetch.rs'), 'utf8');
  assert.match(ssrfRs, /impl\s+wreq::dns::Resolve\s+for\s+SsrfSafeDnsResolver/);
  assert.match(stealthFetchRs, /\.dns_resolver\((?:std::sync::)?Arc::new\(crate::ssrf::SsrfSafeDnsResolver\)\)/);
  assert.match(stealthFetchRs, /\.resolve_to_addrs\(pinned_host,\s*pinned_addrs\)/);
});

test('SEC-H3: Bilibili SUPER_CHAT_MESSAGE blocks backslash host bypass in both JS and Rust tlr-core', () => {
  const buildSuperChatFrame = (faceUrl) => encodeBilibiliPacket(5, JSON.stringify({
    cmd: 'SUPER_CHAT_MESSAGE',
    data: {
      uid: 42,
      price: 30,
      message: 'hello',
      user_info: { uname: 'Tester', face: faceUrl },
    },
  }), 0);

  const evilFrame = buildSuperChatFrame('https://evil.example\\.hdslb.com/avatar.jpg');
  const validFrame = buildSuperChatFrame('https://i0.hdslb.com/bfs/face/ok.jpg');

  const prevDisable = process.env.TLR_DISABLE_NATIVE;
  try {
    process.env.TLR_DISABLE_NATIVE = '1';
    const jsEvil = decodeBilibiliPackets(evilFrame);
    assert.equal(jsEvil.length, 1);
    assert.equal(jsEvil[0].user?.profilePictureUrl, undefined);

    const jsValid = decodeBilibiliPackets(validFrame);
    assert.equal(jsValid.length, 1);
    assert.equal(jsValid[0].user?.profilePictureUrl, 'https://i0.hdslb.com/bfs/face/ok.jpg');
  } finally {
    if (prevDisable === undefined) delete process.env.TLR_DISABLE_NATIVE;
    else process.env.TLR_DISABLE_NATIVE = prevDisable;
  }

  const binding = native.getNativeBinding();
  assert.ok(binding && typeof binding.decodeBilibiliPacketsNative === 'function', 'native tlr-core binding should be available');
  const nativeEvil = binding.decodeBilibiliPacketsNative(evilFrame);
  assert.equal(nativeEvil.length, 1);
  assert.equal(nativeEvil[0].user?.profilePictureUrl ?? null, null);

  const nativeValid = binding.decodeBilibiliPacketsNative(validFrame);
  assert.equal(nativeValid.length, 1);
  assert.equal(nativeValid[0].user?.profilePictureUrl, 'https://i0.hdslb.com/bfs/face/ok.jpg');
});

test('SEC-H4: ytdlp cookieDomain isolation blocks cross-domain cookie leakage across routes and providers', async () => {
  const snap = snapshotStealthAndProxy();
  const createdIds = [];
  const server = express();
  server.use(express.json());
  server.use(accountsRouter);
  let httpServer = null;

  try {
    assert.equal(accounts.sanitizeCookieDomain('douyu.com'), 'douyu.com');
    assert.equal(accounts.sanitizeCookieDomain('https://WWW.DouYu.COM/123'), 'www.douyu.com');
    assert.equal(accounts.sanitizeCookieDomain('localhost'), '');
    assert.equal(accounts.sanitizeCookieDomain('127.0.0.1'), '');
    assert.equal(accounts.sanitizeCookieDomain('http://douyu.com'), '');
    assert.equal(accounts.sanitizeCookieDomain('intranet'), '');

    assert.equal(accounts.isCookieDomainMatch('douyu.com', 'douyu.com'), true);
    assert.equal(accounts.isCookieDomainMatch('douyu.com', 'www.douyu.com'), true);
    assert.equal(accounts.isCookieDomainMatch('douyu.com', 'evildouyu.com'), false);
    assert.equal(accounts.isCookieDomainMatch('x.com', 'douyu.com'), false);

    stealth.setStealthMode(false, { persist: false });
    stealth.setStealthPlatforms({ ytdlp: false }, { persist: false });

    const seenArgsWrong = [];
    await ytdlp.fetchViaYtDlp('https://example.com/live', {
      isAnon: false,
      cookie: 'auth_token=secret123456',
      cookieDomain: 'x.com',
      ytDlpExec: async (_bin, args) => {
        seenArgsWrong.push(...args);
        return JSON.stringify({ is_live: false });
      },
    });
    assert.equal(seenArgsWrong.includes('--cookies'), false);

    let capturedCookieFileContent = '';
    const seenArgsMatch = [];
    await ytdlp.fetchViaYtDlp('https://sub.example.com/live', {
      isAnon: false,
      cookie: 'auth_token=secret123456',
      cookieDomain: 'example.com',
      ytDlpExec: async (_bin, args) => {
        seenArgsMatch.push(...args);
        const cIdx = args.indexOf('--cookies');
        if (cIdx >= 0 && args[cIdx + 1]) {
          capturedCookieFileContent = fs.readFileSync(args[cIdx + 1], 'utf8');
        }
        return JSON.stringify({ is_live: false });
      },
    });
    assert.equal(seenArgsMatch.includes('--cookies'), true);
    assert.match(capturedCookieFileContent, /^\.example\.com\t/m);

    const douyuCookieHeaders = {};
    const makeDouyuFetch = () => async (url, init = {}) => {
      douyuCookieHeaders[url] = init.headers?.Cookie ?? init.headers?.cookie ?? null;
      if (url.startsWith('https://www.douyu.com/7779')) {
        return { ok: true, status: 200, headers: {}, text: async () => '<script>room_id = 309763;</script>' };
      }
      if (url.startsWith('https://open.douyucdn.cn/api/RoomApi/room/309763')) {
        return { ok: true, status: 200, headers: {}, text: async () => JSON.stringify({ error: 0, data: { room_status: '2' } }) };
      }
      return { ok: false, status: 404, headers: {}, text: async () => '' };
    };

    await ytdlp.fetchDouyuNative('https://www.douyu.com/7779', {
      isAnon: false,
      cookie: 'acf_did=secret999',
      cookieDomain: 'x.com',
      fetchImpl: makeDouyuFetch(),
    });
    assert.equal(douyuCookieHeaders['https://www.douyu.com/7779'], null);

    await ytdlp.fetchDouyuNative('https://www.douyu.com/7779', {
      isAnon: false,
      cookie: 'acf_did=secret999',
      cookieDomain: 'douyu.com',
      fetchImpl: makeDouyuFetch(),
    });
    assert.equal(douyuCookieHeaders['https://www.douyu.com/7779'], 'acf_did=secret999');
    assert.equal(douyuCookieHeaders['https://open.douyucdn.cn/api/RoomApi/room/309763'], null);

    await new Promise((resolve) => {
      httpServer = server.listen(0, '127.0.0.1', resolve);
    });
    const baseUrl = `http://127.0.0.1:${httpServer.address().port}`;

    const badRes = await fetch(`${baseUrl}/api/accounts`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ label: 'bad-ytdlp', sessionId: 'cookie_val=12345678', platform: 'ytdlp' }),
    });
    assert.equal(badRes.status, 400);

    const goodRes = await fetch(`${baseUrl}/api/accounts`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        label: 'good-ytdlp',
        sessionId: 'acf_did=1234567890',
        platform: 'ytdlp',
        cookieDomain: 'douyu.com',
      }),
    });
    assert.equal(goodRes.status, 200);
    const created = await goodRes.json();
    assert.equal(created.cookieDomain, 'douyu.com');
    createdIds.push(created.id);

    const listRes = await fetch(`${baseUrl}/api/accounts`);
    const listData = await listRes.json();
    const match = listData.accounts.find((a) => a.id === created.id);
    assert.ok(match);
    assert.equal(match.cookieDomain, 'douyu.com');
  } finally {
    if (httpServer) await new Promise((resolve) => httpServer.close(resolve));
    for (const id of createdIds) {
      try { accounts.remove(id); } catch {}
    }
    restoreStealthAndProxy(snap);
  }
});

test('SEC-H5: Stealth Proxy Kill-Switch blocks http/HLS/adaptive-pump/chat transports without blocking non-stealth requests', async () => {
  const snap = snapshotStealthAndProxy();
  try {
    settings.updateSettings({ proxyUrl: '' });
    stealth.setStealthRequireProxy(true, { persist: false });

    // 1. Stealth OFF + non-stealth unauthenticated/authenticated call must be allowed
    stealth.setStealthMode(false, { persist: false });
    stealth.setStealthPlatforms({ twitch: false, youtube: false, bilibili: false, '17live': false }, { persist: false });

    const twitchClient = createProviderHttpClient({
      platform: 'twitch',
      isAllowedHost: (h) => h === 'example.com',
    });
    // Explicitly forcing anon/stealth account triggers kill-switch even when global stealth is off
    await assert.rejects(
      () => twitchClient('https://example.com/test', { accountId: 'anon', isAnon: true }),
      (err) => err?.code === 'STEALTH_PROXY_REQUIRED',
    );
    // Whereas normal non-stealth request (isAnon omitted, platform stealth off, accountId unset) must NOT throw STEALTH_PROXY_REQUIRED
    const origHttpsReq = https.request;
    https.request = (_url, _opts, cb) => {
      const req = new EventEmitter();
      req.write = () => {};
      req.end = () => {
        const res = new EventEmitter();
        res.statusCode = 200;
        res.headers = {};
        res.complete = true;
        res.destroy = () => {};
        cb(res);
        res.emit('end');
      };
      req.destroy = () => {};
      return req;
    };
    try {
      const okRes = await twitchClient('https://example.com/ok');
      assert.equal(okRes.status, 200);
    } finally {
      https.request = origHttpsReq;
    }

    // 2. Standard stealth + stealthRequireProxy blocks shared/http, fetchPublicHlsManifest, startYouTubeAdaptivePump, and non-TikTok chat
    stealth.setStealthMode(true, { persist: false });
    stealth.setStealthLevel('standard', { persist: false });

    await assert.rejects(
      () => twitchClient('https://example.com/blocked'),
      (err) => err?.code === 'STEALTH_PROXY_REQUIRED',
    );
    await assert.rejects(
      () => network.fetchPublicHlsManifest('https://example.com/live.m3u8', {
        platform: '17live',
        isAllowedHost: () => true,
      }),
      (err) => err?.code === 'STEALTH_PROXY_REQUIRED',
    );
    await assert.rejects(
      () => startYouTubeAdaptivePump({ videoUrl: 'https://rr1.googlevideo.com/videoplayback' }),
      (err) => err?.code === 'STEALTH_PROXY_REQUIRED',
    );

    const twChat = new TwitchChatSession('streamer');
    await assert.rejects(
      () => twChat.connect(),
      (err) => err?.code === 'STEALTH_PROXY_REQUIRED',
    );
    const biliChat = new BilibiliChatSession('12345');
    await assert.rejects(
      () => biliChat.connect(),
      (err) => err?.code === 'STEALTH_PROXY_REQUIRED',
    );
  } finally {
    restoreStealthAndProxy(snap);
  }
});

test('SEC-H6: Dockerfile keeps /app root-owned and separates writable data to /app/data', () => {
  const dockerfile = fs.readFileSync(path.join(__dirname, '..', 'Dockerfile'), 'utf8');
  const compose = fs.readFileSync(path.join(__dirname, '..', 'docker-compose.yml'), 'utf8');
  assert.match(dockerfile, /^ENV\s+TLR_DATA_DIR=\/app\/data/m);
  assert.match(dockerfile, /chown\s+-R\s+node:node\s+\/app\/data/);
  assert.equal(/chown\s+(?:-R\s+)?node:node\s+\/app(?:\s|$)/m.test(dockerfile), false);
  assert.match(compose, /\.\/recordings:\/app\/data\/recordings/);
});

test('BUG-H1: Aborting sidecarJsonRequest and readStreamWithLimit closes socket immediately without unhandledRejection', async () => {
  const unhandled = [];
  const onUnhandled = (reason) => unhandled.push(reason);
  process.on('unhandledRejection', onUnhandled);

  let serverReqsClosed = 0;
  const server = http.createServer((req, _res) => {
    req.on('close', () => { serverReqsClosed++; });
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const port = server.address().port;

  try {
    const ac1 = new AbortController();
    const p1 = streamProxy.sidecarJsonRequest(
      { port, token: 'tok' },
      'GET',
      '/pump/session/s1/wait-refresh',
      undefined,
      10_000,
      { signal: ac1.signal },
    );
    setTimeout(() => ac1.abort(), 25);
    await assert.rejects(p1, (err) => err?.code === 'ABORT_ERR');
    await new Promise((r) => setTimeout(r, 40));
    assert.ok(serverReqsClosed >= 1);

    const ac2 = new AbortController();
    const fakeStream = new EventEmitter();
    fakeStream.destroy = () => {};
    const p2 = streamProxy.readStreamWithLimit(fakeStream, 1024, 10_000, { signal: ac2.signal });
    setTimeout(() => ac2.abort(), 15);
    await assert.rejects(p2, (err) => err?.code === 'ABORT_ERR');

    assert.equal(unhandled.length, 0);
  } finally {
    process.off('unhandledRejection', onUnhandled);
    await new Promise((resolve) => server.close(resolve));
  }
});

test('BUG-H2: shared/http rejects promptly on premature close and maxBytes overflow', async () => {
  const snap = snapshotStealthAndProxy();
  const origHttpsRequest = https.request;
  try {
    stealth.setStealthMode(false, { persist: false });
    stealth.setStealthPlatforms({ twitch: false }, { persist: false });

    // Case 1: Premature close with res.complete === false
    https.request = (_url, _opts, cb) => {
      const req = new EventEmitter();
      req.write = () => {};
      req.destroy = () => {};
      req.end = () => {
        const res = new EventEmitter();
        res.statusCode = 200;
        res.headers = {};
        res.complete = false;
        res.destroy = () => {};
        cb(res);
        res.emit('data', Buffer.from('partial'));
        res.emit('close');
      };
      return req;
    };
    const clientClose = createProviderHttpClient({
      platform: 'twitch',
      isAllowedHost: (h) => h === 'example.com',
      maxBytes: 1024,
    });
    await assert.rejects(
      () => clientClose('https://example.com/drop'),
      /closed prematurely/i,
    );

    // Case 2: Exceeding maxBytes destroys req & rejects cleanly
    let reqDestroyed = false;
    https.request = (_url, _opts, cb) => {
      const req = new EventEmitter();
      req.write = () => {};
      req.destroy = () => { reqDestroyed = true; };
      req.end = () => {
        const res = new EventEmitter();
        res.statusCode = 200;
        res.headers = {};
        res.complete = false;
        res.destroy = () => {};
        cb(res);
        res.emit('data', Buffer.alloc(2048));
      };
      return req;
    };
    await assert.rejects(
      () => clientClose('https://example.com/huge'),
      /exceeded size limit/i,
    );
    assert.equal(reqDestroyed, true);
  } finally {
    https.request = origHttpsRequest;
    restoreStealthAndProxy(snap);
  }
});

test('BUG-H3: buildWinTaskkillArgs avoids /F on SIGINT and cleanupYtDlpTempFiles removes only matching temp files', () => {
  assert.deepEqual(recorder.buildWinTaskkillArgs(4242, 'SIGINT'), ['/PID', '4242', '/T']);
  assert.deepEqual(recorder.buildWinTaskkillArgs(4242, 'SIGKILL'), ['/PID', '4242', '/T', '/F']);

  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'tlr-ytdlp-clean-'));
  try {
    const capFile = path.join(tmp, 'clip.mp4');
    fs.writeFileSync(capFile, '');
    fs.writeFileSync(path.join(tmp, 'clip.mp4.part'), 'a');
    fs.writeFileSync(path.join(tmp, 'clip.mp4.part-Frag1'), 'b');
    fs.writeFileSync(path.join(tmp, 'clip.mp4.ytdl'), 'c');
    fs.writeFileSync(path.join(tmp, 'clip.f137.mp4.part'), 'd');
    fs.writeFileSync(path.join(tmp, 'other.mp4.part'), 'keep');

    const removed = recorder.cleanupYtDlpTempFiles(capFile);
    assert.equal(removed, 4);
    assert.equal(fs.existsSync(capFile), true);
    assert.equal(fs.existsSync(path.join(tmp, 'other.mp4.part')), true);
    assert.equal(fs.existsSync(path.join(tmp, 'clip.mp4.part')), false);
    assert.equal(fs.existsSync(path.join(tmp, 'clip.mp4.part-Frag1')), false);
    assert.equal(fs.existsSync(path.join(tmp, 'clip.mp4.ytdl')), false);
    assert.equal(fs.existsSync(path.join(tmp, 'clip.f137.mp4.part')), false);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});
