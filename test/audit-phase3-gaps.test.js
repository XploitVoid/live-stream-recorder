'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const { spawn, spawnSync } = require('node:child_process');
const dns = require('node:dns');
const EventEmitter = require('node:events');
const fs = require('node:fs');
const http = require('node:http');
const https = require('node:https');
const net = require('node:net');
const os = require('node:os');
const path = require('node:path');
const { PassThrough } = require('node:stream');
const express = require('express');

const ROOT = path.resolve(__dirname, '..');

const tempDataDir = fs.mkdtempSync(path.join(os.tmpdir(), 'tlr-audit-p3g-'));
const prevTlrDataDir = process.env.TLR_DATA_DIR;
process.env.TLR_DATA_DIR = tempDataDir;

const settings = require('../lib/settings');
const stealth = require('../lib/stealth');
const recorder = require('../lib/recorder');
const hlsProxy = require('../lib/hls-proxy');
const transcode = require('../lib/transcode');
const ffmpeg = require('../lib/ffmpeg');
const { createYtDlpFetcher } = require('../lib/providers/shared/ytdlp');
const youtube = require('../lib/providers/youtube');
const kick = require('../lib/providers/kick');
const { KickChatSession } = require('../lib/providers/kick');
const ytdlp = require('../lib/providers/ytdlp');
const { assertSafeGoogleVideoUrl } = require('../lib/youtube-live-pump');
const settingsRouter = require('../routes/settings');
const chat = require('../lib/chat');
const db = require('../lib/db');

test.after(() => {
  try { chat.closeAll(); } catch {}
  try { db.closeDb(); } catch {}
  if (prevTlrDataDir === undefined) delete process.env.TLR_DATA_DIR;
  else process.env.TLR_DATA_DIR = prevTlrDataDir;
  try {
    fs.rmSync(tempDataDir, { recursive: true, force: true });
  } catch {}
});

function snapshotState() {
  return {
    mode: stealth.getStealthMode(),
    level: stealth.getStealthLevel(),
    requireProxy: stealth.getStealthRequireProxy(),
    platforms: stealth.getStealthPlatforms(),
    proxyUrl: settings.getSettings().proxyUrl || '',
  };
}

function restoreState(snap) {
  settings.updateSettings({ proxyUrl: snap.proxyUrl });
  stealth.setStealthMode(snap.mode, { persist: false });
  stealth.setStealthLevel(snap.level, { persist: false });
  stealth.setStealthRequireProxy(snap.requireProxy, { persist: false });
  stealth.setStealthPlatforms(snap.platforms, { persist: false });
}

test('BUG-H3: sendWinGracefulCtrlBreak delivers real SIGINT to hidden child process on Windows', { skip: process.platform !== 'win32' }, async () => {
  const child = spawn(
    process.execPath,
    [
      '-e',
      "process.on('SIGINT', () => { process.stdout.write('GOT_SIGINT'); process.exit(0); }); process.stdout.write('READY\\n'); setInterval(() => {}, 1000);",
    ],
    { stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true },
  );

  let stdout = '';
  await new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error('child did not become ready')), 3000);
    child.stdout.on('data', (d) => {
      stdout += d.toString();
      if (stdout.includes('READY')) {
        clearTimeout(timer);
        resolve();
      }
    });
    child.on('error', (err) => {
      clearTimeout(timer);
      reject(err);
    });
  });

  const sent = recorder.sendWinGracefulCtrlBreak(child.pid);
  assert.equal(sent, true);

  const exitInfo = await new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      try { child.kill('SIGKILL'); } catch {}
      reject(new Error(`child timed out waiting for SIGINT; stdout=${JSON.stringify(stdout)}`));
    }, 3000);
    child.on('exit', (code, signal) => {
      clearTimeout(timer);
      resolve({ code, signal });
    });
  });

  assert.equal(exitInfo.code, 0);
  assert.equal(stdout.includes('GOT_SIGINT'), true);
});

test('SEC-H1: forward proxy blocks loopback/CONNECT, HLS proxy rewrites non-.m3u8 #EXTM3U, and transcode/recorder enforce disableRedirects', async () => {
  const snap = snapshotState();
  const origLookup = dns.promises.lookup;
  const origHttpsReq = https.request;

  try {
    settings.updateSettings({ proxyUrl: '' });

    // 1. startSafeLocalForwardProxy blocks loopback plain HTTP & CONNECT
    const fwd = await hlsProxy.startSafeLocalForwardProxy();
    try {
      const httpBlockStatus = await new Promise((resolve, reject) => {
        const req = http.request(
          {
            host: '127.0.0.1',
            port: fwd.port,
            method: 'GET',
            path: 'http://127.0.0.1:80/secret',
          },
          (res) => {
            res.resume();
            resolve(res.statusCode);
          },
        );
        req.on('error', reject);
        req.end();
      });
      assert.equal(httpBlockStatus, 403);

      const connectResp = await new Promise((resolve, reject) => {
        const sock = net.connect(fwd.port, '127.0.0.1', () => {
          sock.write('CONNECT 127.0.0.1:80 HTTP/1.1\r\nHost: 127.0.0.1:80\r\n\r\n');
        });
        let data = '';
        sock.on('data', (d) => {
          data += d.toString();
          if (data.includes('\r\n\r\n')) {
            sock.destroy();
            resolve(data);
          }
        });
        sock.on('end', () => resolve(data));
        sock.on('error', reject);
      });
      assert.match(connectResp, /^HTTP\/1\.1 403 Forbidden/);
    } finally {
      fwd.close();
    }

    // 2. startSafeLocalHlsProxy intercepts non-.m3u8 URL serving #EXTM3U with generic Content-Type
    dns.promises.lookup = async () => [{ address: '93.184.216.34', family: 4 }];
    https.request = (_url, _opts, cb) => {
      const req = new EventEmitter();
      req.setTimeout = () => {};
      req.destroy = () => {};
      req.end = () => {
        const res = new PassThrough();
        res.statusCode = 200;
        res.headers = { 'content-type': 'application/octet-stream' };
        res.complete = true;
        cb(res);
        res.write('#EXTM3U\n#EXTINF:4,\n');
        res.end('http://127.0.0.1:80/seg.ts\n');
      };
      return req;
    };

    const localHls = await hlsProxy.startSafeLocalHlsProxy({
      url: 'https://example.com/live/stream_no_ext',
      allowProxyListOnly: false,
    });
    try {
      const m3u8Resp = await new Promise((resolve, reject) => {
        http.get(localHls.manifestUrl, (res) => {
          const chunks = [];
          res.on('data', (c) => chunks.push(c));
          res.on('end', () => resolve({
            status: res.statusCode,
            ct: res.headers['content-type'],
            body: Buffer.concat(chunks).toString('utf8'),
          }));
        }).on('error', reject);
      });
      assert.equal(m3u8Resp.status, 200);
      assert.match(String(m3u8Resp.ct), /mpegurl/i);
      assert.equal(m3u8Resp.body.includes('# disallowed segment skipped'), true);
      assert.equal(m3u8Resp.body.includes('127.0.0.1:80'), false);
    } finally {
      localHls.close();
    }

    // 3. youtube-live-pump assertSafeGoogleVideoUrl returns pinned DNS records & wires createPinnedLookup
    const pinned = await assertSafeGoogleVideoUrl('https://rr1---sn.googlevideo.com/videoplayback');
    assert.ok(Array.isArray(pinned) && pinned.length > 0);
    assert.equal(pinned[0].address, '93.184.216.34');
    const pumpSrc = fs.readFileSync(path.join(ROOT, 'lib', 'youtube-live-pump.js'), 'utf8');
    assert.equal(pumpSrc.includes('createPinnedLookup(pinnedRecords)'), true);

    // 4. routes/transcode.js & lib/recorder.js always enforce disableRedirects: true
    const transcodeSrc = fs.readFileSync(path.join(ROOT, 'routes', 'transcode.js'), 'utf8');
    const recorderSrc = fs.readFileSync(path.join(ROOT, 'lib', 'recorder.js'), 'utf8');
    assert.equal(transcodeSrc.includes('disableRedirects: true'), true);
    assert.equal(transcodeSrc.includes('disableRedirects: !proxyActive'), false);
    assert.equal(recorderSrc.includes('disableRedirects: true'), true);
    assert.equal(recorderSrc.includes('disableRedirects: !getProxyAgent()'), false);
    assert.equal(transcode.buildTranscodeArgs('https://cdn.example.com/a.flv').includes('-max_redirects'), true);
    assert.equal(ffmpeg.buildRecordArgs({ url: 'https://cdn.example.com/a.flv', kind: 'flv' }, 'out.mp4').includes('-max_redirects'), true);
  } finally {
    dns.promises.lookup = origLookup;
    https.request = origHttpsReq;
    restoreState(snap);
  }
});

test('SEC-H5: yt-dlp fallbacks, KickChatSession token refresh, and settings proxy removal enforce Stealth Proxy Kill-Switch', async () => {
  const snap = snapshotState();
  const app = express();
  app.use(express.json());
  app.use(settingsRouter);
  let httpServer = null;

  try {
    settings.updateSettings({ proxyUrl: '' });
    stealth.setStealthMode(true, { persist: false });
    stealth.setStealthRequireProxy(true, { persist: false });

    // 1. createYtDlpFetcher & youtube.fetchViaYtDlp throw STEALTH_PROXY_REQUIRED
    const fetcher = createYtDlpFetcher({
      platform: 'kick',
      isAllowedHost: (h) => h === 'kick.com',
    });
    await assert.rejects(
      () => fetcher('https://kick.com/streamer', { isAnon: true }),
      (err) => err?.code === 'STEALTH_PROXY_REQUIRED',
    );
    await assert.rejects(
      () => youtube.fetchViaYtDlp('https://www.youtube.com/@streamer/live', { isAnon: true }),
      (err) => err?.code === 'STEALTH_PROXY_REQUIRED',
    );

    // 2. kick & youtube fetchLiveStatus rethrow STEALTH_PROXY_REQUIRED without calling ytDlpExec
    let ytDlpCalled = false;
    await assert.rejects(
      () => kick.fetchLiveStatus('streamer', {
        noCache: true,
        ytDlpExec: async () => { ytDlpCalled = true; return '{}'; },
      }),
      (err) => err?.code === 'STEALTH_PROXY_REQUIRED',
    );
    assert.equal(ytDlpCalled, false);

    // 3. KickChatSession._fetchRealtimeToken enforces kill-switch and forwards accountId
    stealth.setStealthMode(false, { persist: false });
    stealth.setPlatformStealth('kick', false, { persist: false });
    const kc = new KickChatSession('streamer', { accountId: 'anon' });
    await assert.rejects(
      () => kc._fetchRealtimeToken(),
      (err) => err?.code === 'STEALTH_PROXY_REQUIRED',
    );

    let capturedAccountId;
    const kcMock = new KickChatSession('streamer', {
      accountId: 'anon',
      fetchImpl: async (_url, opts) => {
        capturedAccountId = opts.accountId;
        return { ok: true, status: 200, text: JSON.stringify({ data: { token: 'tok123' } }) };
      },
    });
    assert.equal(await kcMock._fetchRealtimeToken(), 'tok123');
    assert.equal(capturedAccountId, 'anon');

    // 4. POST /api/settings clearing proxyUrl invokes chat.enforceStealth()
    const origEnforce = chat.enforceStealth;
    let enforceCalls = 0;
    chat.enforceStealth = () => { enforceCalls++; };
    try {
      settings.updateSettings({ proxyUrl: 'http://proxy.example:8080' });
      await new Promise((resolve) => {
        httpServer = app.listen(0, '127.0.0.1', resolve);
      });
      const base = `http://127.0.0.1:${httpServer.address().port}`;
      const res = await fetch(`${base}/api/settings`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ proxyUrl: '' }),
      });
      assert.equal(res.status, 200);
      assert.ok(enforceCalls >= 1);
    } finally {
      chat.enforceStealth = origEnforce;
    }
  } finally {
    if (httpServer) await new Promise((resolve) => httpServer.close(resolve));
    restoreState(snap);
  }
});

test('BUG-H2: douyuHttpRequest agent path enforces wall-clock timeout across trickled body', async (t) => {
  const snap = snapshotState();
  const origHttpsReq = https.request;
  const ytdlpSrc = fs.readFileSync(path.join(ROOT, 'lib', 'providers', 'ytdlp.js'), 'utf8');
  // Ensure clearWall() is NOT called inside the headers callback
  const reqIdx = ytdlpSrc.indexOf('async function douyuHttpRequest');
  const nextFnIdx = ytdlpSrc.indexOf('function extractDouyuRawRoomKey');
  const fnBody = ytdlpSrc.slice(reqIdx, nextFnIdx);
  const headersCbIdx = fnBody.indexOf('(res) => {');
  const dataCbIdx = fnBody.indexOf("res.on('data'", headersCbIdx);
  assert.equal(fnBody.slice(headersCbIdx, dataCbIdx).includes('clearWall()'), false);

  try {
    settings.updateSettings({ proxyUrl: 'http://127.0.0.1:8888' });
    t.mock.timers.enable({ apis: ['setTimeout'] });

    https.request = (_url, _opts, cb) => {
      const req = new EventEmitter();
      req.setTimeout = () => {};
      req.write = () => {};
      req.destroy = (err) => {
        process.nextTick(() => req.emit('error', err || new Error('destroyed')));
      };
      req.end = () => {
        const res = new EventEmitter();
        res.statusCode = 200;
        res.headers = {};
        res.complete = false;
        res.destroy = () => {};
        cb(res);
        res.emit('data', Buffer.from('partial'));
      };
      return req;
    };

    const p = ytdlp.douyuHttpRequest('https://www.douyu.com/1234', {});
    t.mock.timers.tick(12_005);
    await assert.rejects(p, /Douyu request timeout/i);
  } finally {
    t.mock.timers.reset();
    https.request = origHttpsReq;
    restoreState(snap);
  }
});

test('BUG-M3: createYtDlpProgressParser routes Retrying/Got error/Sleeping to onErrorLine without triggering onStats', () => {
  const statsSeen = [];
  const errsSeen = [];
  const parser = recorder.createYtDlpProgressParser({
    onStats: (s) => statsSeen.push(s),
    onErrorLine: (l) => errsSeen.push(l),
  });

  parser.push(
    '[download] Got error: HTTP Error 503\n' +
    '[download] Retrying (1/10)...\n' +
    '[download] Sleeping 2.00 seconds...\n' +
    '[download]  42.5% of ~100.00MiB at 2.50MiB/s ETA 00:22\n',
  );
  parser.flush();

  assert.equal(errsSeen.length, 3);
  assert.equal(statsSeen.length, 1);
  assert.equal(statsSeen[0].outTime, '42.5%');
});

test('BUG-M2/M4/M5 & BUG-M14/M16: stream-proxy port guard, direct-ingest, collision guard, and ReplayPage/HomePage fixes', () => {
  const spSrc = fs.readFileSync(path.join(ROOT, 'lib', 'native', 'stream-proxy.js'), 'utf8');
  assert.equal(spSrc.includes('if (procState && procState.dead) {\n    shutdownStreamProxy();'), true);
  assert.equal(spSrc.includes('if (procState && procState.port === info.port) procState.dead = true;'), true);

  const recSrc = fs.readFileSync(path.join(ROOT, 'lib', 'recorder.js'), 'utf8');
  // BUG-M4: direct-ingest uses active proxy, stealth headers, audioOnly audioUrl, and preserves proxyEnv + no_proxy
  assert.equal(recSrc.includes('const ingestSourceUrl = audioOnly && pick.audioUrl ? pick.audioUrl : pick.url;'), true);
  assert.equal(recSrc.includes('const activeProxy = getActiveProxyUrl();'), true);
  assert.equal(recSrc.includes('getStealthHeaders({'), true);
  assert.equal(recSrc.includes('const proxyEnv = hasExternalInput ? getFfmpegProxyEnv() : {};'), true);
  // BUG-M5: reservedCapturePaths + .meta.json collision check
  assert.equal(recSrc.includes('reservedCapturePaths.has(p)'), true);
  assert.equal(recSrc.includes("fs.existsSync(p.replace(/\\.mp4$/i, '.meta.json'))"), true);

  // BUG-M14: ReplayPage uses getEffectiveMediaTime across useEffect, toggleAudioMode, and handleFilterChange
  const replaySrc = fs.readFileSync(path.join(ROOT, 'client', 'src', 'pages', 'ReplayPage.tsx'), 'utf8');
  assert.equal(replaySrc.includes('const getEffectiveMediaTime ='), true);
  assert.equal(replaySrc.includes('const resumeAt = getEffectiveMediaTime(audioRef.current)'), true);
  assert.equal(replaySrc.includes('const resumeAt = getEffectiveMediaTime(videoRef.current)'), true);
  assert.equal(replaySrc.includes('const tPos = getEffectiveMediaTime(media)'), true);

  // BUG-M16: HomePage resets StreamPlayer with checkSeq and unmounts while loading
  const homeSrc = fs.readFileSync(path.join(ROOT, 'client', 'src', 'pages', 'HomePage.tsx'), 'utf8');
  assert.equal(homeSrc.includes('setCheckSeq((n) => n + 1)'), true);
  assert.equal(homeSrc.includes('{result && !loading && ('), true);
  assert.match(homeSrc, /<StreamPlayer[\s\S]*key=\{`player-.*?\$\{checkSeq\}`\}/);
});

test('SEC-L2 & SEC-H4: settings preserves undecryptable enc:v1 secrets and legacy ytdlp accounts do not inherit YTDLP_COOKIE_DOMAIN', () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'tlr-secl2-h4-'));
  const settingsFile = path.join(tmp, 'settings.json');
  const keyFile = path.join(tmp, '.accounts.key');
  const keyBackup = path.join(tmp, '.accounts.key.bak');
  try {
    // 1. Create encrypted settings.json
    const s1 = spawnSync(
      process.execPath,
      [
        '-e',
        `
        const settings = require('./lib/settings');
        settings.updateSettings({
          proxyUrl: 'http://u:secretpass@p.example:8080',
          discordWebhookUrl: 'https://discord.com/api/webhooks/111111111111111111/TokEn123456',
          telegramBotToken: '123456:AAH_token_value_here',
        });
        `,
      ],
      { cwd: ROOT, env: { ...process.env, TLR_DATA_DIR: tmp, TLR_SETTINGS_FILE: settingsFile }, encoding: 'utf8' },
    );
    assert.equal(s1.status, 0, s1.stderr);
    assert.equal(fs.existsSync(keyFile), true);

    // Temporarily move .accounts.key away, update an unrelated setting
    fs.renameSync(keyFile, keyBackup);
    const s2 = spawnSync(
      process.execPath,
      [
        '-e',
        `
        const settings = require('./lib/settings');
        settings.updateSettings({ minFreeGb: 15 });
        `,
      ],
      { cwd: ROOT, env: { ...process.env, TLR_DATA_DIR: tmp, TLR_SETTINGS_FILE: settingsFile }, encoding: 'utf8' },
    );
    assert.equal(s2.status, 0, s2.stderr);

    // Restore .accounts.key and verify secrets survived intact
    fs.renameSync(keyBackup, keyFile);
    const s3 = spawnSync(
      process.execPath,
      [
        '-e',
        `
        const settings = require('./lib/settings');
        const cur = settings.getSettings();
        console.log(JSON.stringify({
          minFreeGb: cur.minFreeGb,
          proxyUrl: cur.proxyUrl,
          discordWebhookUrl: cur.discordWebhookUrl,
          telegramBotToken: cur.telegramBotToken,
        }));
        `,
      ],
      { cwd: ROOT, env: { ...process.env, TLR_DATA_DIR: tmp, TLR_SETTINGS_FILE: settingsFile }, encoding: 'utf8' },
    );
    assert.equal(s3.status, 0, s3.stderr);
    const res = JSON.parse(s3.stdout.trim());
    assert.equal(res.minFreeGb, 15);
    assert.equal(res.proxyUrl, 'http://u:secretpass@p.example:8080');
    assert.equal(res.discordWebhookUrl, 'https://discord.com/api/webhooks/111111111111111111/TokEn123456');
    assert.equal(res.telegramBotToken, '123456:AAH_token_value_here');

    // 2. SEC-H4: legacy saved ytdlp account with empty cookieDomain must NOT inherit env YTDLP_COOKIE_DOMAIN
    const h4 = spawnSync(
      process.execPath,
      [
        '-e',
        `
        const fs = require('fs');
        const path = require('path');
        const accounts = require('./lib/accounts');
        const added = accounts.add('legacy-yt', 'custom_tok=abc12345', '', 'ytdlp', 'example.org');
        const accFile = path.join(process.env.TLR_DATA_DIR, 'accounts.json');
        const raw = JSON.parse(fs.readFileSync(accFile, 'utf8'));
        delete raw[0].cookieDomain;
        fs.writeFileSync(accFile, JSON.stringify(raw, null, 2));
        console.log(added.id);
        `,
      ],
      { cwd: ROOT, env: { ...process.env, TLR_DATA_DIR: tmp }, encoding: 'utf8' },
    );
    assert.equal(h4.status, 0, h4.stderr);
    const addedId = h4.stdout.trim();

    const h4Check = spawnSync(
      process.execPath,
      [
        '-e',
        `
        const accounts = require('./lib/accounts');
        accounts.switchTo(${JSON.stringify(addedId)});
        const ctx = accounts.getYtDlpCredentialContext(null);
        console.log(JSON.stringify(ctx));
        `,
      ],
      { cwd: ROOT, env: { ...process.env, TLR_DATA_DIR: tmp, YTDLP_COOKIE_DOMAIN: 'douyu.com' }, encoding: 'utf8' },
    );
    assert.equal(h4Check.status, 0, h4Check.stderr);
    const lastJsonLine = h4Check.stdout.trim().split(/\r?\n/).filter(Boolean).pop();
    const ctx = JSON.parse(lastJsonLine);
    assert.equal(ctx.cookieDomain, '');
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});
