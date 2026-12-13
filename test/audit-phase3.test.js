'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const { spawnSync } = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const zlib = require('node:zlib');

const ROOT = path.resolve(__dirname, '..');

const transcode = require('../lib/transcode');
const proxyConfig = require('../lib/proxy-config');
const providersIndex = require('../lib/providers');
const { encodeBilibiliPacket, decodeBilibiliPackets } = require('../lib/providers/chat/bilibili-chat');
const native = require('../lib/native');

test('SEC-L1: Vite dev proxy only rewrites Origin/Referer when host matches req.headers.host', () => {
  const src = fs.readFileSync(path.join(ROOT, 'client', 'vite.config.ts'), 'utf8');
  assert.equal(src.includes('isSameDevOrigin'), true);
  assert.equal(src.includes('u.host.toLowerCase() === reqHost.trim().toLowerCase()'), true);
  assert.equal(src.includes('isLoopbackOrigin'), false);

  // Evaluate the exact matching predicate logic against same-port vs cross-port origins
  const LOOPBACK_HOSTS = new Set(['localhost', '127.0.0.1', '[::1]', '::1']);
  const isSameDevOrigin = (raw, reqHost) => {
    if (typeof raw !== 'string' || !raw.trim() || typeof reqHost !== 'string' || !reqHost.trim()) return false;
    try {
      const u = new URL(raw);
      if (u.protocol !== 'http:' && u.protocol !== 'https:') return false;
      if (!LOOPBACK_HOSTS.has(u.hostname.toLowerCase())) return false;
      return u.host.toLowerCase() === reqHost.trim().toLowerCase();
    } catch {
      return false;
    }
  };

  assert.equal(isSameDevOrigin('http://localhost:5173', 'localhost:5173'), true);
  assert.equal(isSameDevOrigin('http://127.0.0.1:5173/app', '127.0.0.1:5173'), true);
  assert.equal(isSameDevOrigin('http://localhost:8080', 'localhost:5173'), false);
  assert.equal(isSameDevOrigin('http://127.0.0.1:3000', 'localhost:5173'), false);
  assert.equal(isSameDevOrigin('https://evil.example', 'localhost:5173'), false);
});

test('SEC-L2: settings.json encrypts proxyUrl, discordWebhookUrl, telegramBotToken at rest without creating key on non-secret save', () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'tlr-sec-l2-'));
  const settingsFile = path.join(tmpDir, 'settings.json');
  const keyFile = path.join(tmpDir, '.accounts.key');
  try {
    // 1. Saving a non-secret setting must NOT create .accounts.key
    const step1 = spawnSync(
      process.execPath,
      [
        '-e',
        `
        const settings = require('./lib/settings');
        settings.updateSettings({ minFreeGb: 9 });
        `,
      ],
      {
        cwd: ROOT,
        env: { ...process.env, TLR_DATA_DIR: tmpDir, TLR_SETTINGS_FILE: settingsFile },
        encoding: 'utf8',
      },
    );
    assert.equal(step1.status, 0, step1.stderr);
    assert.equal(fs.existsSync(keyFile), false, 'non-secret save must not create .accounts.key');

    // 2. Saving secrets writes enc:v1: ciphertext on disk (no plaintext)
    const sampleProxy = 'http://alice:supersecretpass@proxy.example.com:8080';
    const sampleWebhook = 'https://discord.com/api/webhooks/123456789012345678/AbCdEfGhIjKlMnOpQrStUvWxYz_1234567890';
    const sampleBotToken = '123456789:AAH_abcdefghijklmnopqrstuvwxyz12345';

    const step2 = spawnSync(
      process.execPath,
      [
        '-e',
        `
        const settings = require('./lib/settings');
        const pub = settings.updateSettings({
          proxyUrl: ${JSON.stringify(sampleProxy)},
          discordWebhookUrl: ${JSON.stringify(sampleWebhook)},
          telegramBotToken: ${JSON.stringify(sampleBotToken)},
        });
        console.log(JSON.stringify({ hasProxy: pub.hasProxy, hasDiscord: pub.hasDiscordWebhook, hasToken: pub.hasTelegramToken }));
        `,
      ],
      {
        cwd: ROOT,
        env: { ...process.env, TLR_DATA_DIR: tmpDir, TLR_SETTINGS_FILE: settingsFile },
        encoding: 'utf8',
      },
    );
    assert.equal(step2.status, 0, step2.stderr);
    const pub = JSON.parse(step2.stdout.trim());
    assert.deepEqual(pub, { hasProxy: true, hasDiscord: true, hasToken: true });
    assert.equal(fs.existsSync(keyFile), true, '.accounts.key should be created when persisting secrets');

    const rawDisk = fs.readFileSync(settingsFile, 'utf8');
    const diskJson = JSON.parse(rawDisk);
    assert.ok(diskJson.proxyUrl.startsWith('enc:v1:'));
    assert.ok(diskJson.discordWebhookUrl.startsWith('enc:v1:'));
    assert.ok(diskJson.telegramBotToken.startsWith('enc:v1:'));
    assert.equal(rawDisk.includes('supersecretpass'), false);
    assert.equal(rawDisk.includes('AbCdEfGhIjKlMnOpQrStUvWxYz'), false);
    assert.equal(rawDisk.includes('AAH_abcdefghijklmnopqrstuvwxyz12345'), false);

    // 3. Fresh process decrypts and loads settings cleanly
    const step3 = spawnSync(
      process.execPath,
      [
        '-e',
        `
        const settings = require('./lib/settings');
        const s = settings.getSettings();
        console.log(JSON.stringify({
          proxyUrl: s.proxyUrl,
          discordWebhookUrl: s.discordWebhookUrl,
          telegramBotToken: s.telegramBotToken,
        }));
        `,
      ],
      {
        cwd: ROOT,
        env: { ...process.env, TLR_DATA_DIR: tmpDir, TLR_SETTINGS_FILE: settingsFile },
        encoding: 'utf8',
      },
    );
    assert.equal(step3.status, 0, step3.stderr);
    const loaded = JSON.parse(step3.stdout.trim());
    assert.equal(loaded.proxyUrl, sampleProxy);
    assert.equal(loaded.discordWebhookUrl, sampleWebhook);
    assert.equal(loaded.telegramBotToken, sampleBotToken);

    // 4. Legacy plaintext settings.json loads transparently and upgrades to enc:v1: on next write
    fs.writeFileSync(
      settingsFile,
      JSON.stringify({
        proxyUrl: sampleProxy,
        discordWebhookUrl: sampleWebhook,
        telegramBotToken: sampleBotToken,
        minFreeGb: 3,
      }),
      'utf8',
    );
    const step4 = spawnSync(
      process.execPath,
      [
        '-e',
        `
        const settings = require('./lib/settings');
        const before = settings.getSettings();
        settings.updateSettings({ minFreeGb: 4 });
        console.log(JSON.stringify({ proxyUrl: before.proxyUrl }));
        `,
      ],
      {
        cwd: ROOT,
        env: { ...process.env, TLR_DATA_DIR: tmpDir, TLR_SETTINGS_FILE: settingsFile },
        encoding: 'utf8',
      },
    );
    assert.equal(step4.status, 0, step4.stderr);
    assert.equal(JSON.parse(step4.stdout.trim()).proxyUrl, sampleProxy);
    const upgraded = JSON.parse(fs.readFileSync(settingsFile, 'utf8'));
    assert.ok(upgraded.proxyUrl.startsWith('enc:v1:'));
    assert.ok(upgraded.discordWebhookUrl.startsWith('enc:v1:'));
    assert.ok(upgraded.telegramBotToken.startsWith('enc:v1:'));
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test('SEC-L3: buildTranscodeArgs never passes -http_proxy CLI arg and getFfmpegProxyArgs returns empty', () => {
  const args = transcode.buildTranscodeArgs('https://cdn.example.com/live.m3u8', 'libx264', {
    useEnvProxy: false,
  });
  assert.equal(args.includes('-http_proxy'), false);
  assert.deepEqual(proxyConfig.getFfmpegProxyArgs(), []);
});

test('SEC-L4: Bilibili cumulative decompression budget, WS maxPayload, recorder safeError, and credential stripping', () => {
  // 1. Cumulative decompression budget across two compressed sub-packets in JS and Rust
  const inner = Buffer.concat([
    encodeBilibiliPacket(5, Buffer.from(JSON.stringify({ cmd: 'DANMU_MSG', info: [[], 'hi', [1, 'u']] })), 0),
    encodeBilibiliPacket(99, Buffer.alloc(1024 * 1024 + 1024), 0),
  ]);
  const compressed = zlib.deflateSync(inner);
  const frame = Buffer.concat([
    encodeBilibiliPacket(5, compressed, 2),
    encodeBilibiliPacket(5, compressed, 2),
  ]);

  // Verify JS fallback path (depth=1 skips native hook at depth=0)
  const jsEvents = decodeBilibiliPackets(frame, 1);
  assert.equal(jsEvents.length, 1);
  const binding = native.getNativeBinding();
  if (binding?.decodeBilibiliPacketsNative) {
    const rustEvents = binding.decodeBilibiliPacketsNative(frame);
    assert.equal(rustEvents.length, 1);
  }

  // 2. All 5 non-TikTok WS chat clients specify maxPayload
  for (const file of ['twitch-chat.js', 'kick-chat.js', 'soop-chat.js', 'chzzk-chat.js', 'bilibili-chat.js']) {
    const src = fs.readFileSync(path.join(ROOT, 'lib', 'providers', 'chat', file), 'utf8');
    assert.match(src, /new WebSocket\([\s\S]*?maxPayload:\s*4\s*\*\s*1024\s*\*\s*1024/, `${file} must set maxPayload`);
  }

  // 3. recorder.js uses safeError(e) on error/warning logs
  const recSrc = fs.readFileSync(path.join(ROOT, 'lib', 'recorder.js'), 'utf8');
  assert.equal(recSrc.includes('auto-merge failed:`, e?.message || e'), false);
  assert.equal(recSrc.includes('analysis failed:`, e?.message || e'), false);
  assert.equal(recSrc.includes('auto-cut error:`, e?.message || e'), false);
  assert.equal(recSrc.includes('auto-merge failed:`, safeError(e)'), true);
  assert.equal(recSrc.includes('analysis failed:`, safeError(e)'), true);
  assert.equal(recSrc.includes('auto-cut error:`, safeError(e)'), true);

  // 4. youtube/twitch/kick strip [\r\n\x00-\x1f\x7f] from credentials
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'tlr-sec-l4-'));
  try {
    const check = spawnSync(
      process.execPath,
      [
        '-e',
        `
        const assert = require('node:assert/strict');
        const accounts = require('./lib/accounts');
        const yt = require('./lib/providers/youtube');
        const tw = require('./lib/providers/twitch');
        const kk = require('./lib/providers/kick');

        (async () => {
          const ytAcc = accounts.add('yt', 'SAPISID=abc\\r\\nX-Injected: 1\\x00\\x7f', '', 'youtube');
          accounts.switchTo(ytAcc.id);
          const ytHeaders = yt.buildYouTubeHeaders({}, 'www.youtube.com', { accountId: ytAcc.id });
          assert.equal(/[\\r\\n\\x00-\\x1f\\x7f]/.test(ytHeaders.Cookie || ''), false);
          assert.ok((ytHeaders.Cookie || '').includes('SAPISID=abc'));

          const twAcc = accounts.add('tw', 'tok123\\r\\nEvil: 1\\x07', '', 'twitch');
          let seenTwAuth = '';
          await tw.fetchLiveStatus('testuser', {
            noCache: true,
            accountId: twAcc.id,
            fetchImpl: async (_url, opts) => {
              seenTwAuth = opts.headers.Authorization || '';
              return { ok: true, status: 200, text: JSON.stringify({ data: { user: null } }) };
            },
          });
          assert.equal(/[\\r\\n\\x00-\\x1f\\x7f]/.test(seenTwAuth), false);
          assert.equal(seenTwAuth, 'OAuth tok123Evil: 1');

          const kkAcc = accounts.add('kk', 'kicktok\\r\\nBad: 2\\x1f', '', 'kick');
          let seenKkAuth = '';
          await kk.fetchLiveStatus('testuser', {
            noCache: true,
            accountId: kkAcc.id,
            useYtDlpFallback: false,
            fetchImpl: async (_url, opts) => {
              seenKkAuth = opts.headers.Authorization || '';
              return { ok: true, status: 200, text: JSON.stringify({ livestream: null }) };
            },
          });
          assert.equal(/[\\r\\n\\x00-\\x1f\\x7f]/.test(seenKkAuth), false);
          assert.equal(seenKkAuth, 'Bearer kicktokBad: 2');
        })().catch((e) => { console.error(e); process.exit(1); });
        `,
      ],
      {
        cwd: ROOT,
        env: { ...process.env, TLR_DATA_DIR: tmpDir },
        encoding: 'utf8',
      },
    );
    assert.equal(check.status, 0, check.stderr);
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test('BUG-M1: derivePlatformFromFilename detects platform from subfolder, filename, or meta', () => {
  assert.equal(
    providersIndex.derivePlatformFromFilename('alice/twitch_alice_20260102_130000.mp4', null, 'alice'),
    'twitch',
  );
  assert.equal(
    providersIndex.derivePlatformFromFilename('twitch_alice/clip_01.mp4', null, 'twitch_alice'),
    'twitch',
  );
  assert.equal(
    providersIndex.derivePlatformFromFilename('alice/clip.mp4', { platform: 'yt' }, 'alice'),
    'youtube',
  );
  assert.equal(
    providersIndex.derivePlatformFromFilename('alice/alice_20260102_130000.mp4', null, 'alice'),
    'tiktok',
  );
});

test('BUG-L1: rotateProxy avoids double-rotation, kick/rumble pass usedProxy, recorder checks shuttingDown after ingest', () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'tlr-bug-l1-'));
  const settingsFile = path.join(tmpDir, 'settings.json');
  try {
    const check = spawnSync(
      process.execPath,
      [
        '-e',
        `
        const assert = require('node:assert/strict');
        const settings = require('./lib/settings');
        const proxyCfg = require('./lib/proxy-config');
        settings.updateSettings({ proxyUrl: 'http://p1.example:8080, http://p2.example:8080, http://p3.example:8080' });
        const first = proxyCfg.getActiveProxyUrl();
        assert.equal(first, 'http://p1.example:8080');
        const second = proxyCfg.rotateProxy(first);
        assert.equal(second, 'http://p2.example:8080');
        // Concurrent failure reporting stale 'first' must NOT skip p2
        const stillSecond = proxyCfg.rotateProxy(first);
        assert.equal(stillSecond, 'http://p2.example:8080');
        `,
      ],
      {
        cwd: ROOT,
        env: { ...process.env, TLR_DATA_DIR: tmpDir, TLR_SETTINGS_FILE: settingsFile },
        encoding: 'utf8',
      },
    );
    assert.equal(check.status, 0, check.stderr);
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }

  const kickSrc = fs.readFileSync(path.join(ROOT, 'lib', 'providers', 'kick.js'), 'utf8');
  const rumbleSrc = fs.readFileSync(path.join(ROOT, 'lib', 'providers', 'rumble.js'), 'utf8');
  assert.equal(kickSrc.includes('rotateProxy(usedProxy)'), true);
  assert.equal(rumbleSrc.includes('rotateProxy(usedProxy)'), true);

  const streamProxySrc = fs.readFileSync(path.join(ROOT, 'lib', 'native', 'stream-proxy.js'), 'utf8');
  assert.equal(streamProxySrc.includes('child.stdout.resume()'), true);
  assert.equal(streamProxySrc.includes('child.stderr.resume()'), true);

  const recSrc = fs.readFileSync(path.join(ROOT, 'lib', 'recorder.js'), 'utf8');
  const idxIngest = recSrc.indexOf('startIngestSessionViaSidecar');
  const idxHlsProxy = recSrc.indexOf('let proxiedPrimaryUrl = pick.url;');
  assert.ok(idxIngest > 0 && idxHlsProxy > idxIngest);
  const between = recSrc.slice(idxIngest, idxHlsProxy);
  assert.equal(between.includes('if (shuttingDown)'), true);
});

test('BUG-M14/M15/L3: Frontend replay seek sync, GridTile fallback/retry, and Phase 3 React hardening', () => {
  const replaySrc = fs.readFileSync(path.join(ROOT, 'client', 'src', 'pages', 'ReplayPage.tsx'), 'utf8');
  assert.match(replaySrc, /pendingSeekRef\.current\s*\?\?\s*\(media\s*&&\s*Number\.isFinite\(media\.currentTime\)\s*\?\s*media\.currentTime\s*:\s*0\)/);

  const gridSrc = fs.readFileSync(path.join(ROOT, 'client', 'src', 'components', 'GridTile.tsx'), 'utf8');
  assert.equal(gridSrc.includes('pickedAudioUrl'), true);
  assert.equal(gridSrc.includes("if (activeKind === 'hls' && (!hlsLib || !hlsLib.isSupported()) && !canPlayNativeHls)"), true);
  assert.equal(gridSrc.includes('if (errInfo?.code === 503)'), true);
  assert.equal(gridSrc.includes('loadPlayers().then(({ hls, flv }) =>'), true);

  const playbackSrc = fs.readFileSync(path.join(ROOT, 'client', 'src', 'components', 'stream', 'useStreamPlayback.ts'), 'utf8');
  assert.equal(playbackSrc.includes('loadPlayers().then(({ hls, flv }) =>'), true);
  assert.equal(playbackSrc.includes('!loadedLibs.hls && !loadedLibs.flv && !canFallbackNativeHls'), true);
  // Listener attachment must precede load() / loadSource() / video.src assignment
  assert.ok(playbackSrc.indexOf('attachFlvErrorHandler(p)') < playbackSrc.indexOf('p.attachMediaElement(video); p.load()'));
  assert.ok(playbackSrc.indexOf('attachHlsErrorHandler(h)') < playbackSrc.indexOf('h.loadSource(proxied); h.attachMedia(video)'));
  assert.ok(playbackSrc.indexOf("video.addEventListener('loadedmetadata', nativeMetaHandler)") < playbackSrc.indexOf("video.src = '/api/proxy?url='"));

  const savedRecSrc = fs.readFileSync(path.join(ROOT, 'client', 'src', 'components', 'SavedRecordings.tsx'), 'utf8');
  assert.equal(savedRecSrc.includes('reqSeqRef'), true);
  assert.equal(savedRecSrc.includes('diskSeqRef'), true);

  const dashSrc = fs.readFileSync(path.join(ROOT, 'client', 'src', 'pages', 'DashboardPage.tsx'), 'utf8');
  assert.equal(dashSrc.includes('reqSeqRef'), true);
  assert.equal(dashSrc.includes('mountedRef'), true);
  assert.equal(dashSrc.includes('useState<Set<string>>(() => new Set())'), true);
  const dashFetchBlock = dashSrc.slice(dashSrc.indexOf('getChatDashboard<DashboardData>()'));
  const dashEffectEnd = dashFetchBlock.indexOf('const sseHandlers');
  assert.equal(dashFetchBlock.slice(0, dashEffectEnd).includes('[t]'), false, 'DashboardPage initial fetch must not re-run on language toggle');

  const folderSrc = fs.readFileSync(path.join(ROOT, 'client', 'src', 'components', 'FolderBrowserModal.tsx'), 'utf8');
  assert.equal(folderSrc.includes('reqSeqRef'), true);
  assert.equal(folderSrc.includes('mountedRef'), true);

  const chatPanelSrc = fs.readFileSync(path.join(ROOT, 'client', 'src', 'components', 'ChatPanel.tsx'), 'utf8');
  assert.equal(chatPanelSrc.includes('useState<string[]>(getKeywords)'), true);

  const searchSrc = fs.readFileSync(path.join(ROOT, 'client', 'src', 'components', 'SearchSection.tsx'), 'utf8');
  assert.equal(searchSrc.includes('useState(getHistory)'), true);
  assert.equal(searchSrc.includes('useState(getFavorites)'), true);

  const settingsPageSrc = fs.readFileSync(path.join(ROOT, 'client', 'src', 'pages', 'SettingsPage.tsx'), 'utf8');
  assert.equal(settingsPageSrc.includes("if (telegramChatId.trim() !== (settings?.telegramChatId || ''))"), true);
});
