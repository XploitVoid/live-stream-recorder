// test/native-parity.test.js — Differential parity & fallback tests for native/tlr-core (Rust) vs pure JS.

const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');

const tempDataDir = fs.mkdtempSync(path.join(os.tmpdir(), 'tlr-native-parity-'));
const prevTlrDataDir = process.env.TLR_DATA_DIR;
process.env.TLR_DATA_DIR = tempDataDir;

const { spawnSync } = require('node:child_process');
const storage = require('../lib/storage');
const native = require('../lib/native');
const db = require('../lib/db');
const ffmpeg = require('../lib/ffmpeg');
const { analyzeRecording, analyzeRecordingAsync, analyzeAudioPeaks } = require('../lib/highlights');
const {
  buildGiftEconomy,
  buildGiftEconomyAsync,
  buildWordFrequency,
  buildWordFrequencyAsync,
  spamScore,
} = require('../lib/analytics');
const { buildLeaderboard, buildLeaderboardAsync } = require('../lib/leaderboard');
const { searchChat, searchChatAsync } = require('../lib/bookmarks');

test.after(() => {
  try { db.closeDb(); } catch {}
  if (prevTlrDataDir === undefined) delete process.env.TLR_DATA_DIR;
  else process.env.TLR_DATA_DIR = prevTlrDataDir;
  try {
    fs.rmSync(tempDataDir, { recursive: true, force: true });
  } catch {}
});

function createRecordingFixture(baseName, eventsLines, { meta = null, mtimeMs = null } = {}) {
  const mp4Name = `${baseName}.mp4`;
  const recDir = storage.getRecordingsDir();
  fs.mkdirSync(recDir, { recursive: true });
  const mp4Path = path.join(recDir, mp4Name);
  const evPath = path.join(recDir, `${baseName}.events.jsonl`);
  fs.writeFileSync(mp4Path, 'mp4-stub');
  fs.writeFileSync(evPath, eventsLines.join('\n') + (eventsLines.length ? '\n' : ''));
  if (meta) {
    fs.writeFileSync(path.join(recDir, `${baseName}.meta.json`), JSON.stringify(meta));
  }
  if (mtimeMs) {
    const t = new Date(mtimeMs);
    fs.utimesSync(mp4Path, t, t);
    fs.utimesSync(evPath, t, t);
  }
  return { mp4Name, mp4Path, evPath };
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

test('TLR_DISABLE_NATIVE=1 disables native addon and async APIs fall back cleanly to JS', async () => {
  const baseTs = Date.UTC(2026, 10, 17, 12, 0, 0);
  const base = `fallback_20261117_120000`;
  const lines = [
    JSON.stringify({ type: 'chat', ts: baseTs + 1000, user: { uniqueId: 'u1', nickname: 'Alice' }, comment: 'สวัสดีครับ 55555 😂' }),
    JSON.stringify({ type: 'chat', ts: baseTs + 2000, user: { uniqueId: 'u2', nickname: 'Bob' }, comment: 'สุดยอดเลย clip it!' }),
    JSON.stringify({ type: 'gift', ts: baseTs + 3000, user: { uniqueId: 'u1', nickname: 'Alice' }, giftName: 'Rose', diamondCount: 10, repeatCount: 2 }),
    JSON.stringify({ type: 'chat', ts: baseTs + 4000, user: { uniqueId: 'u3', nickname: 'Charlie' }, comment: 'pog!!' }),
    JSON.stringify({ type: 'like', ts: baseTs + 5000, user: { uniqueId: 'u4', nickname: 'Dave' }, likeCount: 25 }),
  ];
  const { mp4Name } = createRecordingFixture(base, lines, { mtimeMs: baseTs + 90_000 });

  await withNativeDisabled(async () => {
    assert.equal(native.isNativeAvailable(), false);
    assert.equal(native.getNativeBinding(), null);

    const hlJs = analyzeRecording(mp4Name, { sensitivity: 'balanced' });
    const hlAsync = await analyzeRecordingAsync(mp4Name, { sensitivity: 'balanced', includeAudio: false });
    assert.deepStrictEqual(hlAsync, hlJs);

    const geJs = buildGiftEconomy(mp4Name);
    const geAsync = await buildGiftEconomyAsync(mp4Name);
    assert.deepStrictEqual(geAsync, geJs);

    const wfJs = buildWordFrequency(mp4Name);
    const wfAsync = await buildWordFrequencyAsync(mp4Name);
    assert.deepStrictEqual(wfAsync, wfJs);

    const lbJs = buildLeaderboard(mp4Name);
    const lbAsync = await buildLeaderboardAsync(mp4Name);
    assert.deepStrictEqual(lbAsync, lbJs);

    const sJs = searchChat('สวัสดี');
    const sAsync = await searchChatAsync('สวัสดี');
    assert.deepStrictEqual(sAsync, sJs);
    assert.ok(sAsync.length >= 1);
  });
});

test('native/tlr-core is available when TLR_DISABLE_NATIVE is not set', () => {
  if (process.env.TLR_DISABLE_NATIVE === '1') return;
  assert.equal(native.isNativeAvailable(), true, 'Expected compiled .node addon to load');
  const binding = native.getNativeBinding();
  assert.equal(typeof binding.analyzeHighlightsNative, 'function');
  assert.equal(typeof binding.buildGiftEconomyNative, 'function');
  assert.equal(typeof binding.buildWordFrequencyNative, 'function');
  assert.equal(typeof binding.buildLeaderboardNative, 'function');
  assert.equal(typeof binding.searchChatFallbackNative, 'function');
  assert.equal(typeof binding.spamScoreNative, 'function');
});

test('differential parity: highlights across sensitivities, Thai/EN/emoji/bots, PK, audio fusion, truncated/unsorted JSONL', async () => {
  if (!native.isNativeAvailable()) return;

  const baseTs = Date.UTC(2026, 10, 17, 13, 0, 0);
  const base = `parity_hl_20261117_130000`;

  const rawEvents = [];
  // Quiet baseline first 60s
  for (let s = 2; s <= 58; s += 8) {
    rawEvents.push({
      type: 'chat',
      ts: baseTs + s * 1000,
      user: { uniqueId: `quiet_${s}`, nickname: `Quiet${s}` },
      comment: 'hello stream',
    });
  }
  // Hype/Funny spike around 70s-85s (intentionally out-of-order + bots + commands + duplicates + custom emotes)
  const spikeEvents = [
    { type: 'chat', ts: baseTs + 74_000, user: { uniqueId: 'u_b', nickname: 'B' }, comment: '555555 ลั่นมาก 😂🤣 :kekw: :pog_champ:' },
    { type: 'chat', ts: baseTs + 71_000, user: { uniqueId: 'u_a', nickname: 'A' }, comment: 'ตัดคลิปเลย!! OMG!! จีจีgg' },
    { type: 'chat', ts: baseTs + 72_000, user: { uniqueId: 'u_a', nickname: 'A' }, comment: 'ตัดคลิปเลย!! OMG!! จีจีgg' },
    { type: 'chat', ts: baseTs + 73_000, user: { uniqueId: 'u_a', nickname: 'A' }, comment: 'another chat 3' },
    { type: 'chat', ts: baseTs + 75_000, user: { uniqueId: 'u_a', nickname: 'A' }, comment: 'another chat 4' },
    { type: 'chat', ts: baseTs + 76_000, user: { uniqueId: 'nightbot', nickname: 'Nightbot' }, comment: '55555 clip it!!!' },
    { type: 'chat', ts: baseTs + 77_000, user: { uniqueId: 'u_c', nickname: 'C' }, comment: '!clip ตัดคลิป' },
    { type: 'gift', ts: baseTs + 78_000, user: { uniqueId: 'whale1', nickname: 'Whale', profilePictureUrl: 'https://img/w.png' }, giftName: 'Galaxy', diamondCount: 100, repeatCount: 2 },
    { type: 'subscribe', ts: baseTs + 79_000, user: { uniqueId: 'sub1', nickname: 'SubOne' } },
    { type: 'follow', ts: baseTs + 80_000, user: { uniqueId: 'fol1', nickname: 'FolOne' } },
    { type: 'share', ts: baseTs + 81_000, user: { uniqueId: 'sh1', nickname: 'ShOne' } },
    { type: 'like', ts: baseTs + 82_000, user: { uniqueId: 'lk1', nickname: 'LkOne' }, likeCount: 30 },
    { type: 'chat', ts: baseTs + 83_000, user: { uniqueId: 'u_d', nickname: 'D' }, comment: 'น่ารักมาก ❤️🥺💖' },
    { type: 'chat', ts: baseTs + 84_000, user: { uniqueId: 'u_e', nickname: 'E' }, comment: 'เห้ยยยย ช็อก wtf bruh 😱' },
  ];
  // PK Battle window 120s..160s + unclosed PK starting at 210s
  const pkEvents = [
    { type: 'pkStart', ts: baseTs + 120_000, battleId: 'b_1', battleUsers: [{ uniqueId: 'opp1', nickname: 'Opponent One' }] },
    { type: 'chat', ts: baseTs + 130_000, user: { uniqueId: 'u_pk', nickname: 'PKFan' }, comment: 'สุดยอด สู้ๆ 🔥' },
    { type: 'gift', ts: baseTs + 135_000, user: { uniqueId: 'whale1', nickname: 'Whale' }, giftName: 'Rose', diamondCount: 5, repeatCount: 5 },
    { type: 'pkEnd', ts: baseTs + 160_000, battleId: 'b_1' },
    { type: 'pkStart', ts: baseTs + 210_000, battleId: 'b_open', battleUsers: [{ uniqueId: 'opp2' }] },
    { type: 'chat', ts: baseTs + 250_000, user: { uniqueId: 'u_end', nickname: 'Ender' }, comment: 'gg ez' },
  ];
  const lines = [
    ...rawEvents.map((e) => JSON.stringify(e)),
    ...spikeEvents.map((e) => JSON.stringify(e)),
    ...pkEvents.map((e) => JSON.stringify(e)),
    '{"type":"chat","ts":null,"comment":"valid without ts"}',
    '[1, 2, 3]',
    '{"type":"chat","ts":1700000000000,"comment":"truncated line',
  ];

  const audioRmsBySec = new Array(280).fill(-30.25);
  for (let s = 68; s <= 75; s++) audioRmsBySec[s] = -12.0;
  for (let s = 185; s <= 192; s++) audioRmsBySec[s] = -10.5; // audio-only cluster

  const { mp4Name } = createRecordingFixture(base, lines, {
    meta: { durationSec: 280 },
    mtimeMs: baseTs + 280_000,
  });

  for (const sensitivity of ['strict', 'balanced', 'sensitive']) {
    const jsRes = await withNativeDisabled(() =>
      analyzeRecording(mp4Name, { sensitivity, audioRmsBySec })
    );
    const nativeRes = await analyzeRecordingAsync(mp4Name, { sensitivity, audioRmsBySec });
    assert.deepStrictEqual(nativeRes, jsRes, `Highlights parity mismatch for sensitivity=${sensitivity}`);
  }
});

test('differential parity: highlights edge cases (empty, too few events, audioOnly, fallback topMomentBuckets)', async () => {
  if (!native.isNativeAvailable()) return;

  const baseTs = Date.UTC(2026, 10, 17, 14, 0, 0);

  // 1. Empty .events.jsonl
  const emptyFix = createRecordingFixture('parity_empty_20261117_140000', [], { mtimeMs: baseTs + 60_000 });
  const jsEmpty = await withNativeDisabled(() => analyzeRecording(emptyFix.mp4Name));
  const natEmpty = await analyzeRecordingAsync(emptyFix.mp4Name, { includeAudio: false });
  assert.deepStrictEqual(natEmpty, jsEmpty);

  // 2. Too few events (<5) WITH audioRmsBySec (audioOnly)
  const audioFix = createRecordingFixture(
    'parity_audio_only_20261117_140500',
    [JSON.stringify({ type: 'chat', ts: baseTs + 1000, user: { uniqueId: 'u1' }, comment: 'hi' })],
    { mtimeMs: baseTs + 120_000 },
  );
  const rms = new Array(100).fill(-32.0);
  for (let s = 30; s <= 38; s++) rms[s] = -11.0;
  const jsAudioOnly = await withNativeDisabled(() =>
    analyzeRecording(audioFix.mp4Name, { audioRmsBySec: rms })
  );
  const natAudioOnly = await analyzeRecordingAsync(audioFix.mp4Name, { audioRmsBySec: rms });
  assert.deepStrictEqual(natAudioOnly, jsAudioOnly);
  assert.equal(natAudioOnly.audioOnly, true);

  // 3. Fallback topMomentBuckets (uniform activity so z-score/ratio doesn't trigger primary spikes)
  const fbLines = [];
  for (let i = 0; i < 12; i++) {
    const t = baseTs + (i * 10 + 1) * 1000;
    fbLines.push(JSON.stringify({ type: 'chat', ts: t, user: { uniqueId: `u_${i}_1` }, comment: 'hi' }));
    fbLines.push(JSON.stringify({ type: 'chat', ts: t + 500, user: { uniqueId: `u_${i}_2` }, comment: 'yo' }));
  }
  const fbFix = createRecordingFixture('parity_fb_20261117_141000', fbLines, {
    meta: { durationSec: 130 },
    mtimeMs: baseTs + 130_000,
  });
  const jsFb = await withNativeDisabled(() => analyzeRecording(fbFix.mp4Name, { sensitivity: 'strict' }));
  const natFb = await analyzeRecordingAsync(fbFix.mp4Name, { sensitivity: 'strict', includeAudio: false });
  assert.deepStrictEqual(natFb, jsFb);
});

test('differential parity: buildGiftEconomy, buildWordFrequency, buildLeaderboard, spamScore, searchChatFallback', async () => {
  if (!native.isNativeAvailable()) return;

  const baseTs = Date.UTC(2026, 10, 17, 15, 0, 0);
  const base = 'parity_analytics_20261117_150000';
  const lines = [
    JSON.stringify({ type: 'chat', ts: baseTs + 1000, user: { uniqueId: 'u1', nickname: 'หนึ่ง', profilePictureUrl: 'p1' }, comment: 'สวัสดี ครับ น้อง น้อง 😂😂' }),
    JSON.stringify({ type: 'chat', ts: baseTs + 5000, user: { uniqueId: 'u2', nickname: 'Two' }, comment: 'hello world hello stream!!' }),
    JSON.stringify({ type: 'chat', ts: baseTs + 9000, user: { uniqueId: 'u1', nickname: 'หนึ่ง-ใหม่', profilePictureUrl: 'p2' }, comment: 'สุดยอด เลย ครับ hello' }),
    JSON.stringify({ type: 'gift', ts: baseTs + 10_000, user: { uniqueId: 'u1', nickname: 'หนึ่ง-ใหม่' }, giftName: 'Rose', diamondCount: 5, repeatCount: 4 }),
    JSON.stringify({ type: 'gift', ts: baseTs + 20_000, user: { uniqueId: 'u3', nickname: 'Three' }, giftName: 'Lion', diamondCount: 100, repeatCount: 1 }),
    JSON.stringify({ type: 'gift', ts: baseTs + 35_000, user: { uniqueId: 'u2', nickname: 'Two' }, giftName: 'Rose', diamondCount: 5, repeatCount: 2 }),
    JSON.stringify({ type: 'gift', ts: baseTs + 60_000, giftName: 'AnonGift', diamondCount: 20, repeatCount: 1 }), // exact 60s boundary & no user!
    JSON.stringify({ type: 'like', ts: baseTs + 40_000, user: { uniqueId: 'u4', nickname: 'Four' }, likeCount: 50 }),
    JSON.stringify({ type: 'follow', ts: baseTs + 42_000, user: { uniqueId: 'u4', nickname: 'Four' } }),
    JSON.stringify({ type: 'share', ts: baseTs + 44_000, user: { uniqueId: 'u3', nickname: 'Three' } }),
    JSON.stringify({ type: 'subscribe', ts: baseTs + 46_000, user: { uniqueId: 'u3', nickname: 'Three' } }),
  ];
  const { mp4Name, evPath } = createRecordingFixture(base, lines, { mtimeMs: baseTs + 70_000 });

  // Gift economy
  const jsGe = buildGiftEconomy(mp4Name);
  const natGe = await buildGiftEconomyAsync(mp4Name);
  assert.deepStrictEqual(natGe, jsGe);

  // Word frequency
  const jsWf = buildWordFrequency(mp4Name);
  const natWf = await buildWordFrequencyAsync(mp4Name);
  assert.deepStrictEqual(natWf, jsWf);

  // Leaderboard
  const jsLb = buildLeaderboard(mp4Name);
  const natLb = await buildLeaderboardAsync(mp4Name);
  assert.deepStrictEqual(natLb, jsLb);

  // Empty file parity for analytics/leaderboard
  const emptyFix = createRecordingFixture('parity_an_empty_20261117_151000', [], { mtimeMs: baseTs + 80_000 });
  assert.deepStrictEqual(await buildGiftEconomyAsync(emptyFix.mp4Name), buildGiftEconomy(emptyFix.mp4Name));
  assert.deepStrictEqual(await buildWordFrequencyAsync(emptyFix.mp4Name), buildWordFrequency(emptyFix.mp4Name));
  assert.deepStrictEqual(await buildLeaderboardAsync(emptyFix.mp4Name), buildLeaderboard(emptyFix.mp4Name));

  // spamScore parity
  const binding = native.getNativeBinding();
  const spamSamples = [
    '',
    '   ',
    'a',
    'aa',
    '555',
    '😂😂😂😂😂',
    'aaaaaaa',
    '!!!!!!!',
    'HELLO WORLD THIS IS ALL CAPS',
    'check out https://example.com follow bio',
    'hi hi hi hi',
    'สวัสดีครับ สตรีมนี้สนุกมากเลย',
    'a\n\n\n\n\n\na',
  ];
  for (const s of spamSamples) {
    assert.equal(binding.spamScoreNative(s), spamScore(s), `spamScore mismatch for: ${JSON.stringify(s)}`);
  }

  // Fallback search parity (calling native searchChatFallbackNative directly vs JS fallback logic)
  const hits = await binding.searchChatFallbackNative(
    [{ path: evPath, recording: mp4Name }],
    'หนึ่ง',
    10,
    50 * 1024 * 1024,
    50 * 1024 * 1024,
  );
  assert.equal(hits.length, 2);
  assert.equal(hits[0].recording, mp4Name);
  assert.equal(hits[0].user, 'u1');

  // Size limit guard
  await assert.rejects(
    () => binding.analyzeHighlightsNative(evPath, { maxBytes: 10 }),
    /exceeds safety limit/,
  );
});

test('Phase 2: PcmRmsAccumulator unit & unaligned chunk parity', () => {
  if (!native.isNativeAvailable()) return;
  const binding = native.getNativeBinding();

  // 1. Silence -> -90 dBFS
  const silenceBuf = Buffer.alloc(16000 * 2 * 4, 0);
  const silOut = binding.computePcmRmsNative(silenceBuf, 16000, 3600);
  assert.deepStrictEqual(silOut, [-90, -90]);

  // 2. Full-scale 440Hz sine (~ -3.01 dB) vs half-scale (~ -9.03 dB)
  const samples = new Float32Array(16000 * 2);
  for (let i = 0; i < samples.length; i++) {
    const val = Math.sin((2 * Math.PI * 440 * i) / 16000);
    samples[i] = i < 16000 ? val : val * 0.5;
  }
  const fullBuf = Buffer.from(samples.buffer);
  const contig = binding.computePcmRmsNative(fullBuf, 16000, 3600);
  assert.equal(contig.length, 2);
  assert.ok(Math.abs(contig[0] - (-3.0103)) < 0.05, `expected ~-3.01 dB, got ${contig[0]}`);
  assert.ok(Math.abs(contig[1] - (-9.0309)) < 0.05, `expected ~-9.03 dB, got ${contig[1]}`);

  // 3. Unaligned 1, 3, 7-byte chunk pushes must match contiguous push identically
  const acc = new binding.PcmRmsAccumulator(16000, 3600);
  const stepSizes = [1, 3, 7, 13, 251, 1021];
  let offset = 0;
  let stepIdx = 0;
  while (offset < fullBuf.length) {
    const step = stepSizes[stepIdx % stepSizes.length];
    acc.push(fullBuf.subarray(offset, Math.min(fullBuf.length, offset + step)));
    offset += step;
    stepIdx++;
  }
  const chunked = acc.finish();
  assert.deepStrictEqual(chunked, contig);

  // 4. maxSeconds cap
  const capped = binding.computePcmRmsNative(fullBuf, 16000, 1);
  assert.equal(capped.length, 1);
});

test('Phase 2: real FFmpeg analyzeAudioPeaks raw PCM pipe matches astats text pipe', async () => {
  if (!native.isNativeAvailable()) return;
  const recDir = storage.getRecordingsDir();
  fs.mkdirSync(recDir, { recursive: true });
  const aMp4 = path.join(recDir, `pcm_parity_${Date.now()}.mp4`);
  const gen = spawnSync(ffmpeg.resolveFfmpeg(), [
    '-y',
    '-f', 'lavfi', '-i', 'testsrc=size=128x128:rate=5:duration=20',
    '-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=16000:duration=20',
    '-af', "volume='if(between(t,10,13),0.9,0.01)':eval=frame",
    '-c:v', 'libx264', '-preset', 'ultrafast', '-pix_fmt', 'yuv420p',
    '-c:a', 'aac', '-b:a', '48k',
    aMp4,
  ], { encoding: 'utf8' });
  assert.equal(gen.status, 0);

  try {
    const rmsNative = await analyzeAudioPeaks(aMp4);
    const rmsJs = await withNativeDisabled(() => analyzeAudioPeaks(aMp4));
    assert.ok(Array.isArray(rmsNative) && rmsNative.length >= 18);
    assert.ok(Array.isArray(rmsJs) && rmsJs.length >= 18);
    assert.ok(Math.abs(rmsNative.length - rmsJs.length) <= 1);
    assert.ok(Math.abs(rmsNative[5] - rmsJs[5]) < 1.5, `quiet 5s diff: native=${rmsNative[5]} js=${rmsJs[5]}`);
    assert.ok(Math.abs(rmsNative[11] - rmsJs[11]) < 1.5, `loud 11s diff: native=${rmsNative[11]} js=${rmsJs[11]}`);
    assert.ok(rmsNative[11] > rmsNative[5] + 15, `native burst=${rmsNative[11]} quiet=${rmsNative[5]}`);
  } finally {
    fs.rmSync(aMp4, { force: true });
  }
});

test('Phase 2: db.indexRecordingAsync & syncAllRecordingsAsync parity and pruning', async () => {
  if (!db.isAvailable()) return;
  const baseTs = Date.UTC(2026, 10, 18, 12, 0, 0);
  const baseA = 'db_async_a_20261118_120000';
  const baseB = 'db_async_b_20261118_120500';
  const linesA = [
    JSON.stringify({ type: 'chat', ts: baseTs + 1000, user: { uniqueId: 'u_thai', nickname: 'น้องเอ' }, comment: 'สวัสดีครับ ทดสอบ SQLite async 🔥' }),
    JSON.stringify({ type: 'gift', ts: baseTs + 2000, user: { uniqueId: 'u_thai' }, giftName: 'Rose', diamondCount: 5, repeatCount: 1 }),
    JSON.stringify({ type: 'chat', ts: baseTs + 3000, user: { uniqueId: 'u_en' }, comment: 'awesome phase two indexing' }),
  ];
  const linesB = [
    JSON.stringify({ type: 'chat', ts: baseTs + 4000, user: { uniqueId: 'u_b' }, comment: 'temporary recording to prune' }),
  ];

  const fixA = createRecordingFixture(baseA, linesA, { mtimeMs: baseTs + 50_000 });
  const fixB = createRecordingFixture(baseB, linesB, { mtimeMs: baseTs + 60_000 });

  // Index A with native extractor (when available) and B with TLR_DISABLE_NATIVE=1
  const okA = await db.indexRecordingAsync(fixA.mp4Name);
  assert.equal(okA, true);
  const okB = await withNativeDisabled(() => db.indexRecordingAsync(fixB.mp4Name));
  assert.equal(okB, true);

  const thaiHits = db.searchChatIndexed('สวัสดี');
  assert.ok(thaiHits.some((h) => h.recording === fixA.mp4Name && h.user === 'u_thai'));
  const enHits = db.searchChatIndexed('phase two');
  assert.ok(enHits.some((h) => h.recording === fixA.mp4Name));
  const bHits = db.searchChatIndexed('prune');
  assert.ok(bHits.some((h) => h.recording === fixB.mp4Name));

  // Delete B from disk and verify syncAllRecordingsAsync prunes it cleanly
  fs.rmSync(fixB.mp4Path, { force: true });
  fs.rmSync(fixB.evPath, { force: true });
  const syncRes = await db.syncAllRecordingsAsync({ force: true });
  assert.ok(syncRes.pruned >= 1);
  const bHitsAfter = db.searchChatIndexed('prune');
  assert.equal(bHitsAfter.some((h) => h.recording === fixB.mp4Name), false);
});

test('BiliBili binary danmaku framing parity (raw, zlib, brotli, zip-bomb guard)', async () => {
  if (!native.isNativeAvailable()) return;
  const zlib = require('node:zlib');
  const bilibili = require('../lib/providers/chat/bilibili-chat');

  const viewerBuf = Buffer.alloc(4);
  viewerBuf.writeUInt32BE(12345, 0);
  const pktViewer = bilibili.encodeBilibiliPacket(3, viewerBuf, 1);

  const pktChat = bilibili.encodeBilibiliPacket(5, {
    cmd: 'DANMU_MSG:0:2:2:2:2:0',
    info: [[], 'สวัสดี\u0007 BiliBili 🔥', [101, 'BiliFan']],
  }, 0);
  const pktGiftGold = bilibili.encodeBilibiliPacket(5, {
    cmd: 'SEND_GIFT',
    data: { uid: 202, uname: 'Gifter', giftName: 'Flower', num: 2, total_coin: 1000, coin_type: 'gold' },
  }, 1);
  const pktGiftSilver = bilibili.encodeBilibiliPacket(5, {
    cmd: 'SEND_GIFT',
    data: { uid: 203, uname: 'Silver', giftName: 'Spicy', num: 1, price: 100, coin_type: 'silver' },
  }, 0);
  const pktSuperAllowed = bilibili.encodeBilibiliPacket(5, {
    cmd: 'SUPER_CHAT_MESSAGE',
    data: {
      uid: 303,
      price: 30,
      message: 'GG!',
      user_info: { uname: 'SCUser', face: 'http://i0.hdslb.com/bfs/face/ok.jpg' },
    },
  }, 0);
  const pktSuperBlocked = bilibili.encodeBilibiliPacket(5, {
    cmd: 'SUPER_CHAT_MESSAGE',
    data: {
      uid: 304,
      price: 5,
      message: 'BadFace',
      user_info: { uname: 'SC2', face: 'https://evil.example.com/x.jpg' },
    },
  }, 0);
  const pktFollow = bilibili.encodeBilibiliPacket(5, {
    cmd: 'INTERACT_WORD',
    data: { uid: 404, uname: 'Follower', msg_type: 2 },
  }, 0);
  const pktWatched = bilibili.encodeBilibiliPacket(5, {
    cmd: 'WATCHED_CHANGE',
    data: { num: 999 },
  }, 0);

  const innerZlib = Buffer.concat([pktChat, pktGiftGold, pktSuperAllowed]);
  const pktZlib = bilibili.encodeBilibiliPacket(5, zlib.deflateSync(innerZlib), 2);

  const innerBrotli = Buffer.concat([pktGiftSilver, pktSuperBlocked, pktFollow, pktWatched]);
  const pktBrotli = bilibili.encodeBilibiliPacket(5, zlib.brotliCompressSync(innerBrotli), 3);

  // Oversized > 2 MB compressed payload must be dropped safely
  const bombInner = Buffer.alloc(2 * 1024 * 1024 + 512, 0x41);
  const pktBomb = bilibili.encodeBilibiliPacket(5, zlib.deflateSync(bombInner), 2);

  const combined = Buffer.concat([pktViewer, pktZlib, pktBrotli, pktBomb]);

  const natEvents = bilibili.decodeBilibiliPackets(combined);
  const jsEvents = await withNativeDisabled(() => bilibili.decodeBilibiliPackets(combined));
  assert.deepStrictEqual(natEvents, jsEvents);
  assert.equal(natEvents.length, 8);
  assert.equal(natEvents[0].viewerCount, 12345);
  assert.equal(natEvents[1].comment, 'สวัสดี BiliBili 🔥');
  assert.equal(natEvents[3].user.profilePictureUrl, 'https://i0.hdslb.com/bfs/face/ok.jpg');
  assert.equal('profilePictureUrl' in natEvents[5].user, false);
});

test('Phase 5 parity: readEventsSliceAsync pagination, typeFilter, tail, startMs t-offset, and hasCaptions', async () => {
  const { readEventsSliceAsync } = require('../lib/utils');
  const baseTs = Date.UTC(2026, 11, 1, 10, 0, 0);
  const base = 'phase5_slice_20261201_100000';
  const lines = [
    JSON.stringify({ type: 'chat', ts: baseTs + 1000, user: { uniqueId: 'u1' }, comment: 'one', customField: 'keepMe' }),
    'not valid json',
    '12345',
    JSON.stringify({ type: 'caption', ts: baseTs + 2000, text: 'hello captions', durationMs: 2500 }),
    JSON.stringify({ type: 'chat', ts: baseTs + 3000, user: { uniqueId: 'u2' }, comment: 'two' }),
    JSON.stringify({ type: 'gift', ts: baseTs + 4000, user: { uniqueId: 'u3' }, giftName: 'Rose', diamondCount: 5, repeatCount: 1 }),
    JSON.stringify({ type: 'chat', ts: baseTs + 5000, user: { uniqueId: 'u4' }, comment: 'three' }),
  ];
  const { evPath } = createRecordingFixture(base, lines);

  const optsList = [
    { sort: false, startMs: baseTs, offset: 0, limit: 10 },
    { sort: false, startMs: baseTs, typeFilter: 'chat', offset: 1, limit: 1 },
    { sort: false, startMs: baseTs, typeFilter: 'chat', tail: true, limit: 2 },
    { sort: true, startMs: null, offset: 0, limit: 0 },
  ];

  for (const opts of optsList) {
    const natRes = await readEventsSliceAsync(evPath, opts);
    const jsRes = await withNativeDisabled(() => readEventsSliceAsync(evPath, opts));
    assert.deepStrictEqual(natRes, jsRes);
  }

  const first = await readEventsSliceAsync(evPath, { startMs: baseTs });
  assert.equal(first.totalCount, 5);
  assert.equal(first.hasCaptions, true);
  assert.equal(first.events[0].customField, 'keepMe');
  assert.equal(first.events[0].t, 1);
});

test('Phase 5 parity: buildSubtitlesFromFileAsync (vtt, srt, ass) & buildSrtForWindowAsync', async () => {
  const { buildSubtitlesFromFileAsync } = require('../lib/utils');
  const { buildSrtForWindowAsync } = require('../lib/highlights/clipper');
  const baseTs = Date.UTC(2026, 11, 1, 11, 0, 0);
  const base = 'phase5_subs_20261201_110000';
  const lines = [
    JSON.stringify({ type: 'chat', ts: baseTs + 500, user: { uniqueId: 'c1', nickname: 'Ann' }, comment: 'hi {ignore} <b>chat</b>' }),
    JSON.stringify({ type: 'caption', ts: baseTs + 1000, text: 'First --> line\nwith ctrl\x07', definite: true, durationMs: 3000 }),
    JSON.stringify({ type: 'caption', ts: baseTs + 1500, text: 'Draft ignored', definite: false, durationMs: 2000 }),
    JSON.stringify({ type: 'caption', ts: baseTs + 2000, text: 'First --> line\nwith ctrl\x07', definite: true, durationMs: 3000 }),
    JSON.stringify({ type: 'caption', ts: baseTs + 2800, text: 'Second {ass} \\n cue', definite: true, durationMs: 5000 }),
  ];
  const { mp4Name, evPath } = createRecordingFixture(base, lines);

  for (const format of ['vtt', 'srt', 'ass']) {
    const natRes = await buildSubtitlesFromFileAsync(evPath, { startMs: baseTs, format });
    const jsRes = await withNativeDisabled(() => buildSubtitlesFromFileAsync(evPath, { startMs: baseTs, format }));
    assert.deepStrictEqual(natRes, jsRes, `subtitle parity mismatch for ${format}`);
    assert.equal(natRes.count, 2);
  }

  // Test clip window SRT with captions
  const natWinCap = await buildSrtForWindowAsync(mp4Name, 0, 10);
  const jsWinCap = await withNativeDisabled(() => buildSrtForWindowAsync(mp4Name, 0, 10));
  assert.deepStrictEqual(natWinCap, jsWinCap);

  // Test clip window SRT fallback to chat when no captions in window
  const chatOnlyBase = 'phase5_subchat_20261201_110500';
  const chatBaseTs = new Date(2026, 11, 1, 11, 5, 0).getTime();
  const { mp4Name: chatMp4 } = createRecordingFixture(chatOnlyBase, [
    JSON.stringify({ type: 'chat', ts: chatBaseTs + 2000, user: { uniqueId: 'u1', nickname: 'Alice' }, comment: 'wow 555 --> nice' }),
    JSON.stringify({ type: 'chat', ts: chatBaseTs + 4000, user: { uniqueId: 'u2', nickname: 'Bob' }, comment: 'lets go!!' }),
  ]);
  const natWinChat = await buildSrtForWindowAsync(chatMp4, 0, 10);
  const jsWinChat = await withNativeDisabled(() => buildSrtForWindowAsync(chatMp4, 0, 10));
  assert.deepStrictEqual(natWinChat, jsWinChat);
  assert.ok(natWinChat && natWinChat.includes('Alice: wow 555 nice'));
});

test('Phase 5 parity: convertYtDlpLiveChatJsonToEvents, autoTagsAsync, and mergeEventsFilesNative', async () => {
  const { convertYtDlpLiveChatJsonToEvents } = require('../lib/ytdlp-runtime');
  const { autoTagsAsync } = require('../lib/bookmarks');
  const baseTs = Date.UTC(2026, 11, 1, 12, 0, 0);

  // 1. convertYtDlpLiveChatJsonToEvents parity
  const lcPath = path.join(tempDataDir, 'sample.live_chat.json');
  const outNat = path.join(tempDataDir, 'conv_nat.events.jsonl');
  const outJs = path.join(tempDataDir, 'conv_js.events.jsonl');
  const lcLines = [
    JSON.stringify({
      replayChatItemAction: {
        videoOffsetTimeMsec: '1500',
        actions: [{
          addChatItemAction: {
            item: {
              liveChatTextMessageRenderer: {
                authorName: { simpleText: 'Alice' },
                authorExternalChannelId: 'UC_ALICE',
                message: {
                  runs: [
                    { text: 'Hello ' },
                    { emoji: { emojiId: '🔥' } },
                    { emoji: { emojiId: 'custom_pog', shortcuts: [':pog:'], isCustomEmoji: true, image: { thumbnails: [{ url: '//yt3.ggpht.com/pog.png' }], accessibility: { accessibilityData: { label: 'PogChamp' } } } } },
                  ],
                },
              },
            },
          },
        }],
      },
    }),
    JSON.stringify({
      addChatItemAction: {
        item: {
          liveChatPaidMessageRenderer: {
            authorName: { simpleText: 'Whale' },
            authorExternalChannelId: 'UC_WHALE',
            purchaseAmountText: { simpleText: '$50.00' },
            timestampUsec: String((baseTs + 5000) * 1000),
            message: { simpleText: 'Keep going!\n\t' },
          },
        },
      },
    }),
  ];
  fs.writeFileSync(lcPath, lcLines.join('\n') + '\n', 'utf8');

  const convNat = await convertYtDlpLiveChatJsonToEvents(lcPath, outNat, baseTs);
  const convJs = await withNativeDisabled(() => convertYtDlpLiveChatJsonToEvents(lcPath, outJs, baseTs));
  assert.deepStrictEqual(convNat, convJs);
  assert.equal(convNat.convertedCount, 2);
  const parsedNat = fs.readFileSync(outNat, 'utf8').trim().split('\n').map((l) => JSON.parse(l));
  const parsedJs = fs.readFileSync(outJs, 'utf8').trim().split('\n').map((l) => JSON.parse(l));
  assert.deepStrictEqual(parsedNat, parsedJs);

  // 2. autoTagsAsync parity
  const tagBase = 'phase5_tags_20261201_120000';
  const { mp4Name: tagMp4, mp4Path: tagMp4Path } = createRecordingFixture(tagBase, [
    JSON.stringify({ type: 'gift', ts: baseTs + 1000, diamondCount: 2500, repeatCount: 2 }),
    JSON.stringify({ type: 'superFan', ts: baseTs + 2000 }),
  ]);
  fs.writeFileSync(tagMp4Path.replace(/\.mp4$/i, '.highlights.json'), JSON.stringify({
    candidates: [
      { reason: 'pk_battle' },
      { reason: 'gift_spike' },
      { reason: 'chat_spike' },
      { reason: 'chat_spike' },
      { reason: 'chat_spike' },
      { reason: 'chat_spike' },
    ],
  }));
  const tagsNat = await autoTagsAsync(tagMp4);
  const tagsJs = await withNativeDisabled(() => autoTagsAsync(tagMp4));
  assert.deepStrictEqual(tagsNat, tagsJs);
  assert.deepStrictEqual(tagsNat, ['PK', 'gift-spike', 'eventful', 'high-diamond', 'whale-stream', 'subscriber']);

  // 3. mergeEventsFilesNative parity
  const binding = native.getNativeBinding();
  if (binding?.mergeEventsFilesNative) {
    const p1 = path.join(tempDataDir, 'merge_p1.events.jsonl');
    const p2 = path.join(tempDataDir, 'merge_p2.events.jsonl');
    const outM = path.join(tempDataDir, 'merge_out.events.jsonl');
    fs.writeFileSync(p1, [
      JSON.stringify({ type: 'chat', ts: baseTs + 1000, user: { uniqueId: 'u1' }, comment: 'dup' }),
      JSON.stringify({ type: 'chat', ts: baseTs + 1000, user: { uniqueId: 'u1' }, comment: 'dup' }),
    ].join('\n') + '\n');
    fs.writeFileSync(p2, [
      JSON.stringify({ type: 'gift', ts: baseTs + 5000, user: { uniqueId: 'u2' }, giftName: 'Rose', repeatCount: 1 }),
    ].join('\n') + '\n');
    const mRes = await binding.mergeEventsFilesNative(
      [{ path: p1, tsShiftMs: 0 }, { path: p2, tsShiftMs: -2000 }],
      outM,
      50 * 1024 * 1024,
    );
    assert.equal(mRes.hasEvents, true);
    assert.equal(mRes.eventCount, 2);
    const mergedLines = fs.readFileSync(outM, 'utf8').trim().split('\n').map((l) => JSON.parse(l));
    assert.equal(mergedLines[0].id, 1);
    assert.equal(mergedLines[1].id, 2);
    assert.equal(mergedLines[1].ts, baseTs + 3000);
  }
});

test('Phase 7 parity: aho-corasick prefilter & fast scanners match JS across edge cases', async () => {
  if (!native.isNativeAvailable()) return;
  const baseTs = Date.UTC(2026, 11, 1, 13, 0, 0);
  const base = 'phase7_ac_20261201_130000';
  const comments = [
    '❤', // U+2764 without U+FE0F
    '❤️', // U+2764 + U+FE0F
    '🥺💖',
    '5555!!',
    'OMG!! WTF?!',
    'สวัสดีOMGครับ',
    'notUPPERword',
    'foo:ab:bar:c_d_123:baz:too_long_aaaaaaaaaaaaaaaaaaaaaaaaa:',
    'clip that right now ตัดคลิป',
    'no reaction plain chat',
  ];
  const lines = comments.map((comment, i) => JSON.stringify({
    type: 'chat',
    ts: baseTs + (i + 1) * 1000,
    user: { uniqueId: `u_${i}`, nickname: `U${i}` },
    comment,
  }));
  // Include NightBot case-insensitive check
  lines.push(JSON.stringify({
    type: 'chat',
    ts: baseTs + 15000,
    user: { uniqueId: 'NightBot', nickname: 'NightBot' },
    comment: '55555 OMG!! clip it!',
  }));

  const { mp4Name } = createRecordingFixture(base, lines, { mtimeMs: baseTs + 60_000 });
  const nat = await analyzeRecordingAsync(mp4Name, { sensitivity: 'sensitive', includeAudio: false });
  const js = await withNativeDisabled(() => analyzeRecording(mp4Name, { sensitivity: 'sensitive' }));
  assert.deepStrictEqual(nat, js);
});

test('Phase 5 event-loop stall guard: async Rust tasks keep main-thread max delay < 30ms', async () => {
  if (!native.isNativeAvailable()) return;
  const { monitorEventLoopDelay } = require('node:perf_hooks');
  const { readEventsSliceAsync, buildSubtitlesFromFileAsync } = require('../lib/utils');
  const { autoTagsAsync } = require('../lib/bookmarks');
  const { convertYtDlpLiveChatJsonToEvents } = require('../lib/ytdlp-runtime');

  const baseTs = Date.UTC(2026, 11, 1, 14, 0, 0);
  const base = 'phase5_stall_20261201_140000';
  const evLines = [];
  const lcLines = [];
  for (let i = 0; i < 4000; i++) {
    evLines.push(JSON.stringify({
      type: i % 5 === 0 ? 'caption' : 'chat',
      ts: baseTs + i * 1000,
      user: { uniqueId: `u_${i % 50}`, nickname: `User${i % 50}` },
      comment: `55555 msg ${i}`,
      text: i % 5 === 0 ? `caption line ${i}` : undefined,
      definite: true,
    }));
    lcLines.push(JSON.stringify({
      replayChatItemAction: {
        videoOffsetTimeMsec: String(i * 500),
        actions: [{
          addChatItemAction: {
            item: {
              liveChatTextMessageRenderer: {
                authorName: { simpleText: `U${i}` },
                authorExternalChannelId: `UC_${i}`,
                message: { simpleText: `hello ${i}` },
              },
            },
          },
        }],
      },
    }));
  }
  const { mp4Name, evPath } = createRecordingFixture(base, evLines);
  const lcPath = path.join(tempDataDir, 'stall.live_chat.json');
  const lcOut = path.join(tempDataDir, 'stall_conv.events.jsonl');
  const mergeOut = path.join(tempDataDir, 'stall_merge.events.jsonl');
  fs.writeFileSync(lcPath, lcLines.join('\n') + '\n', 'utf8');

  const h = monitorEventLoopDelay({ resolution: 1 });
  h.enable();
  try {
    await readEventsSliceAsync(evPath, { startMs: baseTs, offset: 100, limit: 200 });
    await buildSubtitlesFromFileAsync(evPath, { startMs: baseTs, format: 'vtt' });
    await autoTagsAsync(mp4Name);
    await convertYtDlpLiveChatJsonToEvents(lcPath, lcOut, baseTs);
    await native.getNativeBinding().mergeEventsFilesNative(
      [{ path: evPath, tsShiftMs: 0 }, { path: lcOut, tsShiftMs: 0 }],
      mergeOut,
      50 * 1024 * 1024,
    );
  } finally {
    h.disable();
  }
  const maxStallMs = h.max / 1e6;
  assert.ok(maxStallMs < 30, `expected <30ms event-loop stall, got ${maxStallMs.toFixed(2)}ms`);
});

test('Phase 4 (4.4): RealtimeHighlightDetector JS vs Rust parity', async () => {
  if (!native.isNativeAvailable()) return;
  const { RealtimeHighlightDetector } = require('../lib/realtime-highlights');

  const baseTs = Date.UTC(2026, 11, 10, 12, 0, 0);
  const stream = [
    // pkStart at t=0
    { ts: baseTs, type: 'pkStart' },
    // Suppressed during 30s cooldown
    { ts: baseTs + 5_000, type: 'gift', user: { uniqueId: 'g0' }, diamondCount: 500, repeatCount: 1 },
    // Bot & command ignored
    { ts: baseTs + 31_000, type: 'chat', user: { uniqueId: 'nightbot' }, comment: 'ตัดคลิปเลย 55555' },
    { ts: baseTs + 31_500, type: 'chat', user: { uniqueId: 'u_cmd' }, comment: '!clip ตัดคลิป' },
    // Big gift after cooldown
    { ts: baseTs + 35_000, type: 'gift', user: { uniqueId: 'whale' }, diamondCount: 25, repeatCount: 5 },
    // Sub bomb (>=3 in 15s window after cooldown)
    { ts: baseTs + 70_000, type: 'subscribe', user: { uniqueId: 'sub1' } },
    { ts: baseTs + 71_000, type: 'superFan', user: { uniqueId: 'sub2' } },
    { ts: baseTs + 72_000, type: 'subscribe', user: { uniqueId: 'sub3' } },
    // Clip callout (>=3 unique users in 15s window after cooldown)
    { ts: baseTs + 110_000, type: 'chat', user: { uniqueId: 'c1' }, comment: 'ตัดคลิป!' },
    { ts: baseTs + 110_500, type: 'chat', user: { uniqueId: 'c1' }, comment: 'ตัดคลิป อีกที' }, // same user doesn't double-count
    { ts: baseTs + 111_000, type: 'chat', user: { uniqueId: 'c2' }, comment: 'clip it!!' },
    { ts: baseTs + 112_000, type: 'chat', user: { uniqueId: 'c3' }, comment: 'เก็บคลิปด่วน' },
    // Stale event (> 15s older than last pushed ts) must be ignored
    { ts: baseTs + 90_000, type: 'gift', user: { uniqueId: 'stale' }, diamondCount: 1000, repeatCount: 1 },
    // Slightly out-of-order event within 15s window
    { ts: baseTs + 150_000, type: 'chat', user: { uniqueId: 'r1' }, comment: 'hello' },
    { ts: baseTs + 149_000, type: 'chat', user: { uniqueId: 'r2' }, comment: '55555 ลั่นมาก 😂' },
  ];

  // Add burst of mixed chat/likes/gifts to trigger adaptive 'spike' after cooldown
  for (let i = 0; i < 25; i++) {
    stream.push({
      ts: baseTs + 151_000 + i * 200,
      type: i % 5 === 0 ? 'gift' : i % 3 === 0 ? 'like' : 'chat',
      user: { uniqueId: `burst_${i % 6}` },
      comment: i % 2 === 0 ? 'สุดยอด pog!! 🔥' : 'gg ez',
      diamondCount: 4,
      repeatCount: 2,
      likeCount: 15,
    });
  }

  const detRust = new RealtimeHighlightDetector('parity_rt');
  assert.ok(detRust._native, 'expected native detector to be active');
  const detJs = await withNativeDisabled(() => new RealtimeHighlightDetector('parity_rt'));
  assert.equal(detJs._native, null);

  for (const ev of stream) {
    detRust.onEvent(ev);
    detJs.onEvent(ev);
  }

  assert.deepStrictEqual(detRust.marks, detJs.marks);
  assert.ok(detRust.marks.length >= 5);
  assert.deepStrictEqual(
    detRust.getClipWindows(baseTs - 10_000),
    detJs.getClipWindows(baseTs - 10_000),
  );

  // Batch API parity
  const detBatch = new RealtimeHighlightDetector('parity_batch');
  detBatch.onEventsBatch(stream);
  assert.deepStrictEqual(detBatch.marks, detJs.marks);
});

test('Phase 4 (4.6): Parallel storage scanner & sumDirBytes parity + symlink security', async () => {
  if (!native.isNativeAvailable()) return;
  const binding = native.getNativeBinding();
  const scanDir = fs.mkdtempSync(path.join(os.tmpdir(), 'tlr-scan-parity-'));
  const outsideDir = fs.mkdtempSync(path.join(os.tmpdir(), 'tlr-scan-outside-'));
  try {
    const thumbs = path.join(scanDir, 'thumbs');
    const audio = path.join(scanDir, 'audio');
    const highlights = path.join(scanDir, 'highlights');
    const creatorDir = path.join(scanDir, 'creator_one');
    fs.mkdirSync(thumbs, { recursive: true });
    fs.mkdirSync(audio, { recursive: true });
    fs.mkdirSync(highlights, { recursive: true });
    fs.mkdirSync(creatorDir, { recursive: true });

    fs.writeFileSync(path.join(scanDir, 'root_20261210_120000.mp4'), '1234567890');
    fs.writeFileSync(path.join(scanDir, 'root_20261210_120000.events.jsonl'), '{"type":"chat"}\n');
    fs.writeFileSync(
      path.join(scanDir, 'root_20261210_120000.highlights.json'),
      JSON.stringify({ candidates: [{ id: 1 }, { id: 2 }, { id: 3 }] }),
    );
    fs.writeFileSync(
      path.join(scanDir, 'root_20261210_120000.meta.json'),
      JSON.stringify({ displayTitle: 'Root Title', vcodec: 'h264' }),
    );
    fs.writeFileSync(path.join(thumbs, 'root_20261210_120000.jpg'), 'thumb-bytes');
    fs.writeFileSync(path.join(creatorDir, 'sub_20261210_120500.mp4'), 'abcdef');
    fs.writeFileSync(path.join(scanDir, '.dotfile.mp4'), 'ignored');
    fs.writeFileSync(path.join(thumbs, 'ignored.mp4'), 'ignored');
    fs.writeFileSync(path.join(audio, 'ignored.mp4'), 'ignored');
    fs.writeFileSync(path.join(highlights, 'ignored.mp4'), 'ignored');

    // Attempt to create an external symlink/junction (skip assertion if OS policy disallows unprivileged symlinks)
    const outsideFile = path.join(outsideDir, 'secret_20261210.mp4');
    fs.writeFileSync(outsideFile, 'outside-secret-payload');
    const symPath = path.join(scanDir, 'escape.mp4');
    try {
      fs.symlinkSync(outsideFile, symPath, 'file');
    } catch {}

    const nativeEntries = await binding.scanRecordingsCatalogNative(scanDir, '.mp4', true);
    const names = nativeEntries.map((e) => e.name).sort();
    assert.deepStrictEqual(names, ['creator_one/sub_20261210_120500.mp4', 'root_20261210_120000.mp4']);

    const rootEntry = nativeEntries.find((e) => e.name === 'root_20261210_120000.mp4');
    assert.equal(rootEntry.sizeBytes, 10);
    assert.equal(rootEntry.hasEvents, true);
    assert.equal(rootEntry.highlightCount, 3);
    assert.equal(rootEntry.hasThumb, true);
    assert.ok(rootEntry.metaJson.includes('Root Title'));

    const nativeBytes = await binding.sumDirBytesNative(scanDir);
    const jsBytes = storage.sumDirBytes(scanDir);
    // If symlink was created, Rust excludes symlink target; JS sumDirBytes skips symlinks too (d.isFile() is false for symlinks)
    assert.equal(nativeBytes, jsBytes);

    // Async storage facade helpers work both with native and fallback
    const asyncListNat = await storage.listRecordingFilesAsync('.mp4');
    const asyncListJs = await withNativeDisabled(() => storage.listRecordingFilesAsync('.mp4'));
    assert.deepStrictEqual([...asyncListNat].sort(), [...asyncListJs].sort());

    const diskNat = await storage.getDiskStatusAsync();
    const diskJs = await withNativeDisabled(() => storage.getDiskStatusAsync());
    assert.equal(diskNat.recordingsBytes, diskJs.recordingsBytes);
    assert.equal(diskNat.pathAccessible, diskJs.pathAccessible);
  } finally {
    fs.rmSync(scanDir, { recursive: true, force: true });
    fs.rmSync(outsideDir, { recursive: true, force: true });
  }
});

test('Phase 4 (4.1): Native SQLite + FTS5 bulk indexer & search parity (js.db vs rust.db)', async () => {
  if (!native.isNativeAvailable()) return;
  const dbDir = fs.mkdtempSync(path.join(os.tmpdir(), 'tlr-db-parity-'));
  const prevDbEnv = process.env.RECORDER_DB_PATH;
  const baseTs = Date.UTC(2026, 11, 11, 12, 0, 0);

  const fixA = createRecordingFixture('p4_db_a_20261211_120000', [
    JSON.stringify({ type: 'chat', ts: baseTs + 1000, user: { uniqueId: 'thai_u', nickname: 'เอ' }, comment: 'สวัสดีครับ ทดสอบภาษาไทย 🔥 ดี' }),
    JSON.stringify({ type: 'chat', ts: baseTs + 2000, user: { uniqueId: 'en_u' }, comment: 'ok nice phase four indexing' }),
  ], { meta: { durationSec: 120, displayTitle: 'Stream A' }, mtimeMs: baseTs + 120_000 });

  const fixB = createRecordingFixture('p4_db_b_20261211_120500', [
    JSON.stringify({ type: 'chat', ts: baseTs + 3000, user: { uniqueId: 'b_u' }, comment: 'สวัสดีจากห้องสอง prune target' }),
  ], { mtimeMs: baseTs + 130_000 });

  const runSuiteOnDb = async (dbPath, disableNative) => {
    db.closeDb();
    process.env.RECORDER_DB_PATH = dbPath;
    const exec = async () => {
      const sync1 = await db.syncAllRecordingsAsync({ force: true });
      const stats1 = db.getIndexStats();
      const queries = ['สวัสดี', '🔥', 'ดี', 'ok', 'phase four', '"quoted"', 'a*b', '50%', 'a_b'];
      const results = {};
      for (const q of queries) {
        results[q] = await db.searchChatIndexedAsync(q, 50);
      }
      const filteredA = await db.searchChatIndexedAsync('สวัสดี', 50, fixA.mp4Name);
      const filteredB = await db.searchChatIndexedAsync('สวัสดี', 50, fixB.mp4Name);
      const removed = await db.removeRecordingAsync(fixB.mp4Name);
      const afterRemove = await db.searchChatIndexedAsync('prune', 50);
      const stats2 = db.getIndexStats();
      return { sync1, stats1, results, filteredA, filteredB, removed, afterRemove, stats2 };
    };
    return disableNative ? withNativeDisabled(exec) : exec();
  };

  try {
    const jsDbPath = path.join(dbDir, 'js.db');
    const rustDbPath = path.join(dbDir, 'rust.db');

    const jsOut = await runSuiteOnDb(jsDbPath, true);
    const rustOut = await runSuiteOnDb(rustDbPath, false);

    assert.equal(rustOut.sync1.synced, jsOut.sync1.synced);
    assert.equal(rustOut.stats1.recordingsIndexed, jsOut.stats1.recordingsIndexed);
    assert.equal(rustOut.stats1.chatMessagesIndexed, jsOut.stats1.chatMessagesIndexed);
    assert.deepStrictEqual(rustOut.results, jsOut.results);
    assert.deepStrictEqual(rustOut.filteredA, jsOut.filteredA);
    assert.deepStrictEqual(rustOut.filteredB, jsOut.filteredB);
    assert.equal(rustOut.filteredA.length, 1);
    assert.equal(rustOut.filteredA[0].recording, fixA.mp4Name);
    assert.equal(rustOut.removed, true);
    assert.deepStrictEqual(rustOut.afterRemove, []);
    assert.equal(rustOut.stats2.recordingsIndexed, jsOut.stats2.recordingsIndexed);
    assert.equal(rustOut.stats2.chatMessagesIndexed, jsOut.stats2.chatMessagesIndexed);
  } finally {
    db.closeDb();
    if (prevDbEnv === undefined) delete process.env.RECORDER_DB_PATH;
    else process.env.RECORDER_DB_PATH = prevDbEnv;
    fs.rmSync(fixA.mp4Path, { force: true });
    fs.rmSync(fixA.evPath, { force: true });
    fs.rmSync(fixA.mp4Path.replace(/\.mp4$/, '.meta.json'), { force: true });
    fs.rmSync(fixB.mp4Path, { force: true });
    fs.rmSync(fixB.evPath, { force: true });
    fs.rmSync(dbDir, { recursive: true, force: true });
  }
});

test('Phase 6 (4.7): SOOP & Twitch IRC chat parsers JS vs Rust parity', async () => {
  if (!native.isNativeAvailable()) return;
  const soop = require('../lib/providers/chat/soop-chat');
  const twitch = require('../lib/providers/chat/twitch-chat');

  const pktChat = soop.buildSoopPacket('0005', '\x0cสวัสดี\x07SOOP 🔥\x0cAlice_ID\x0c0\x0c0\x0c0\x0c앨리스');
  const pktGift = soop.buildSoopPacket('0018', '\x0cbj1\x0csender_1\x0cSenderNick\x0c5');
  const pktGift33 = soop.buildSoopPacket('0033', '\x0cbj1\x0c\x0cAnonFan\x0cbad');
  const truncatedTail = Buffer.from('\x1b\t000500099900\x0chi\x0cu1\x0c\x0c\x0c\x0cNick1', 'utf8');
  const multiSoop = Buffer.concat([pktChat, pktGift, pktGift33, truncatedTail]);

  const soopNat = soop.parseSoopKoreaPacket(multiSoop);
  const soopJs = await withNativeDisabled(() => soop.parseSoopKoreaPacket(multiSoop));
  assert.deepStrictEqual(soopNat, soopJs);
  assert.equal(soopNat.packets.length, 4);
  assert.equal(soopNat.events.length, 4);

  assert.equal(soop.parseSoopKoreaPacket(Buffer.from('not-soop')), null);

  const ircFrame = [
    '@badge-info=;bits=500;display-name=Alice\\sOne\\:Two\\\\Three;user-id=42 :alice!alice@alice.tmi.twitch.tv PRIVMSG #shroud :PogChamp สวัสดี 🔥',
    '@display-name=Bob;msg-id=resub;system-msg=Bob\\ssubscribed\\sfor\\s3\\smonths!;user-id=99 :tmi.twitch.tv USERNOTICE #shroud :love\\sthe stream',
    'PING :tmi.twitch.tv',
    ':tmi.twitch.tv RECONNECT',
    '',
    ':tmi.twitch.tv NOTICE #shroud :notice body',
  ].join('\r\n');

  const ircNat = twitch.parseTwitchIrcBatch(ircFrame);
  const ircJs = await withNativeDisabled(() => twitch.parseTwitchIrcBatch(ircFrame));
  assert.deepStrictEqual(ircNat, ircJs);
  assert.equal(ircNat.length, 5);
  assert.equal(ircNat[0].events.length, 2);
  assert.equal(ircNat[1].events[0].type, 'subscribe');
  assert.equal(ircNat[2].command, 'PING');
  assert.equal(ircNat[3].command, 'RECONNECT');
});

test('Phase 6 (4.8): Fast MP4 probe, pure-Rust +faststart, & MPEG-TS keyframe slicer parity', async () => {
  if (!native.isNativeAvailable() || !ffmpeg.isFfmpegAvailable()) return;
  const binding = native.getNativeBinding();
  const ffBin = ffmpeg.resolveFfmpeg();
  const fpBin = ffmpeg.resolveFfprobe();
  const mediaDir = fs.mkdtempSync(path.join(os.tmpdir(), 'tlr-media-p6-'));
  let liveClipOutName = null;

  try {
    // 1. Generate a real non-faststart MP4 (default ffmpeg writes moov at end)
    const slowMp4 = path.join(mediaDir, 'slow_20261213_120000.mp4');
    const fastMp4 = path.join(mediaDir, 'fast_20261213_120000.mp4');
    const genMp4 = spawnSync(ffBin, [
      '-y',
      '-f', 'lavfi', '-i', 'testsrc=size=160x120:rate=15:duration=4',
      '-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=44100:duration=4',
      '-c:v', 'libx264', '-preset', 'ultrafast', '-pix_fmt', 'yuv420p',
      '-c:a', 'aac', '-b:a', '64k',
      slowMp4,
    ], { encoding: 'utf8' });
    assert.equal(genMp4.status, 0, genMp4.stderr);

    const ffProbeSlow = spawnSync(fpBin, [
      '-v', 'error', '-print_format', 'json', '-show_format', '-show_streams', slowMp4,
    ], { encoding: 'utf8' });
    assert.equal(ffProbeSlow.status, 0, ffProbeSlow.stderr);
    const ffInfo = JSON.parse(ffProbeSlow.stdout);
    const ffV = ffInfo.streams.find((s) => s.codec_type === 'video');
    const ffA = ffInfo.streams.find((s) => s.codec_type === 'audio');

    const rustProbeSlow = await binding.probeMp4Native(slowMp4);
    assert.ok(rustProbeSlow);
    assert.equal(rustProbeSlow.durationSec, Math.round(Number(ffInfo.format.duration)));
    assert.equal(rustProbeSlow.width, ffV.width);
    assert.equal(rustProbeSlow.height, ffV.height);
    assert.equal(rustProbeSlow.fps, 15);
    assert.equal(rustProbeSlow.vcodec, 'h264');
    assert.equal(rustProbeSlow.acodec, ffA.codec_name);
    assert.equal(rustProbeSlow.isFaststart, false);

    // 2. Relocate moov -> +faststart and validate with ffprobe -v error
    const reloc = await binding.faststartMp4Native(slowMp4, fastMp4);
    assert.deepStrictEqual(reloc, { relocated: true, alreadyFaststart: false });

    const rustProbeFast = await binding.probeMp4Native(fastMp4);
    assert.equal(rustProbeFast.isFaststart, true);
    assert.equal(rustProbeFast.durationSec, rustProbeSlow.durationSec);
    assert.equal(rustProbeFast.width, rustProbeSlow.width);
    assert.equal(rustProbeFast.height, rustProbeSlow.height);

    const ffProbeFast = spawnSync(fpBin, [
      '-v', 'error', '-print_format', 'json', '-show_format', '-show_streams', fastMp4,
    ], { encoding: 'utf8' });
    assert.equal(ffProbeFast.status, 0, ffProbeFast.stderr);
    assert.equal(ffProbeFast.stderr.trim(), '');

    const noopReloc = await binding.faststartMp4Native(fastMp4, path.join(mediaDir, 'unused.mp4'));
    assert.deepStrictEqual(noopReloc, { relocated: false, alreadyFaststart: true });

    // 3. Generate a real 10s MPEG-TS file and slice [4s..8s] via sliceTsClipNative + cutLiveClipFromFile
    const srcTs = path.join(mediaDir, 'live_20261213_120000.ts');
    const sliceTs = path.join(mediaDir, 'slice_out.ts');
    const genTs = spawnSync(ffBin, [
      '-y',
      '-f', 'lavfi', '-i', 'testsrc=size=160x120:rate=15:duration=10',
      '-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=44100:duration=10',
      '-c:v', 'libx264', '-preset', 'ultrafast', '-g', '15', '-pix_fmt', 'yuv420p',
      '-c:a', 'aac', '-b:a', '64k',
      srcTs,
    ], { encoding: 'utf8' });
    assert.equal(genTs.status, 0, genTs.stderr);

    const sliceRes = await binding.sliceTsClipNative(srcTs, sliceTs, 4, 4);
    assert.equal(sliceRes.ok, true);
    assert.ok(sliceRes.bytesWritten > 0);
    assert.ok(sliceRes.actualStartSec <= 4.1);

    const ffProbeSlice = spawnSync(fpBin, [
      '-v', 'error', '-print_format', 'json', '-show_format', '-show_streams', sliceTs,
    ], { encoding: 'utf8' });
    assert.equal(ffProbeSlice.status, 0, ffProbeSlice.stderr);
    const sliceInfo = JSON.parse(ffProbeSlice.stdout);
    assert.ok(sliceInfo.streams.some((s) => s.codec_type === 'video'));
    assert.ok(sliceInfo.streams.some((s) => s.codec_type === 'audio'));
    assert.ok(Number(sliceInfo.format.duration) >= 3.0);

    const { createLiveClipManager } = require('../lib/recorder/clip');
    const clipMgr = createLiveClipManager();
    const liveClip = await clipMgr.cutLiveClipFromFile(srcTs, 9, 4, { artifactStem: 'p6_ts_test' });
    liveClipOutName = liveClip.name;
    assert.equal(liveClip.ok, true);
    assert.ok(liveClip.sizeBytes > 0);
  } finally {
    if (liveClipOutName) {
      fs.rmSync(path.join(storage.getClipsDir(), liveClipOutName), { force: true });
    }
    fs.rmSync(mediaDir, { recursive: true, force: true });
  }
});
