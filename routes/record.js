// routes/record.js — /api/record/* and /api/recordings/* endpoints.

const { Router } = require('express');
const fs = require('fs');
const path = require('path');
const accounts = require('../lib/accounts');
const stealth = require('../lib/stealth');
const { parseChannelInput, derivePlatformFromFilename, stripPlatformPrefix } = require('../lib/providers');
const { safeError, safeFilename, sanitizeQuality, sanitizeAudioBitrate, resolveRecordingPath, assertPathInsideRealDir, readEventsSliceAsync, parseStartTimeFromName, buildSubtitlesFromFileAsync } = require('../lib/utils');
const db = require('../lib/db');
const {
  recorderEvents,
  startRecording,
  stopJob,
  cutLiveClip,
  getJobsList,
  activeFilePaths,
} = require('../lib/recorder');
const {
  getRecordingsDir,
  getClipsDir,
  scanRecordingsCatalogAsync,
  deleteRecordingBundle,
  readMeta,
  updateRecordingMeta,
  ensureThumbnailAndMeta,
  isMediaProbeCoolingDown,
  extractAudio,
  compressRecording,
  mergeRecordingParts,
} = require('../lib/storage');
const { analyzeRecordingAsync } = require('../lib/highlights');

const router = Router();

// ── Recording control ──

router.post('/api/record/start', async (req, res) => {
  const { platform, username } = parseChannelInput(req.body?.username, req.body?.platform);
  const quality = sanitizeQuality(req.body?.quality, undefined);
  const audioOnly = !!req.body?.audioOnly;
  const recordChat = req.body?.recordChat !== false;
  const audioBitrate = req.body?.audioBitrate !== undefined
    ? sanitizeAudioBitrate(req.body.audioBitrate, null)
    : undefined;
  const liveFromStart = req.body?.liveFromStart !== undefined ? !!req.body.liveFromStart : undefined;
  const downloadSubtitles = req.body?.downloadSubtitles !== undefined ? !!req.body.downloadSubtitles : undefined;
  const downloadLiveChat = req.body?.downloadLiveChat !== undefined ? !!req.body.downloadLiveChat : undefined;
  const videoPassword = typeof req.body?.videoPassword === 'string' ? req.body.videoPassword : '';
  const extractorArgs = typeof req.body?.extractorArgs === 'string' ? req.body.extractorArgs : '';
  if (!username) return res.status(400).json({ error: 'missing username' });
  const auth = accounts.resolveRequestAuthOptions(
    { accountId: req.body?.accountId, anon: req.body?.anon, forceAnon: req.body?.forceAnon },
    platform,
  );
  if (!auth.ok) return res.status(400).json({ error: auth.error });
  try {
    stealth.assertStealthTransportAllowed(platform, { accountId: auth.accountId, forceAnon: auth.forceAnon });
    const result = await startRecording(username, quality, {
      platform,
      audioOnly,
      audioBitrate,
      recordChat,
      accountId: auth.accountId,
      forceAnon: auth.forceAnon,
      liveFromStart,
      downloadSubtitles,
      downloadLiveChat,
      videoPassword,
      extractorArgs,
    });
    invalidateRecordingsCache();
    console.log(`[audit] record start: [${platform}] @${username} q=${quality || 'auto'} ao=${audioOnly} abr=${audioBitrate ?? 'default'} -> ${result.file}`);
    res.json(result);
  } catch (e) {
    const status =
      e.code === 'STEALTH_PROXY_REQUIRED' ? 403 :
      e.code === 'NOT_LIVE' ? 409 :
      e.code === 'LIMIT' ? 429 :
      e.code === 'DISK_FULL' ? 507 :
      (e.code === 'NO_FFMPEG' || e.code === 'NO_YTDLP' || e.code === 'STORAGE_UNAVAILABLE') ? 503 : 500;
    res.status(status).json({ error: safeError(e), code: e.code });
  }
});

router.post('/api/record/stop', async (req, res) => {
  const id = Number(req.body?.id);
  if (!Number.isFinite(id) || id <= 0) return res.status(400).json({ error: 'invalid id' });
  try {
    const result = await stopJob(id);
    if (!result) return res.status(404).json({ error: 'job not found' });
    if (!result.alreadyExited) {
      console.log(`[audit] record stop: job#${id} @${result.username} graceful=${result.graceful}`);
    }
    res.json(result);
  } catch (e) {
    res.status(500).json({ error: safeError(e) });
  }
});

router.post('/api/record/live-clip', async (req, res) => {
  const id = Number(req.body?.id);
  const seconds = req.body?.seconds !== undefined ? Number(req.body.seconds) : 30;
  if (!Number.isFinite(id) || id <= 0) return res.status(400).json({ error: 'invalid id' });
  try {
    const result = await cutLiveClip(id, seconds);
    invalidateRecordingsCache();
    console.log(`[audit] live-clip: job#${id} -> ${result.name} (${result.durSec}s)`);
    res.json(result);
  } catch (e) {
    const status =
      e.code === 'NOT_FOUND' ? 404 :
      (e.code === 'JOB_EXITED' || e.code === 'TOO_SHORT') ? 409 :
      e.code === 'DISK_FULL' ? 507 :
      e.code === 'BUSY' ? 429 :
      e.code === 'NO_FFMPEG' ? 503 : 500;
    res.status(status).json({ error: safeError(e), code: e.code });
  }
});

router.get('/api/record/jobs', (_req, res) => {
  res.json(getJobsList());
});

// ── Recordings file management ──

// Lightweight in-memory cache for the recording list. Many UI clients
// (SavedRecordings polls on mount, multiple tabs, repeated refresh after
// recording start) hit this endpoint at the same time. Without caching,
// each call does a sync readdir + statSync per file + JSON parse of the
// highlights sidecar, which can spike CPU on large libraries.
let recordingsCache = { ts: 0, data: null };
const RECORDINGS_LIST_TTL_MS = 2000;
function invalidateRecordingsCache() { recordingsCache = { ts: 0, data: null }; }
recorderEvents.on('recordings', invalidateRecordingsCache);

router.get('/api/recordings', async (_req, res) => {
  const now = Date.now();
  if (recordingsCache.data && now - recordingsCache.ts < RECORDINGS_LIST_TTL_MS) {
    return res.json(recordingsCache.data);
  }
  try {
    const recordingsDir = getRecordingsDir();
    // Cache the highlights sidecar dir listing so we don't readdir for every mp4.
    const clipsDir = getClipsDir();
    let clipFiles = [];
    try { clipFiles = await fs.promises.readdir(clipsDir); } catch {}
    const activeFiles = activeFilePaths();

    const scanned = await scanRecordingsCatalogAsync('.mp4');
    const files = scanned
      .map((entry) => {
        const segs = String(entry.name || '').split('/');
        if (segs.length < 1 || segs.length > 2 || segs.some((s) => !s || safeFilename(s) !== s)) {
          return null;
        }
        const f = segs.join('/');
        const folder = segs.length === 2 ? segs[0] : null;
        const artifactStem = segs.join('__').replace(/\.[^.]+$/, '');
        const fullPath = path.resolve(recordingsDir, ...segs);

        let meta = null;
        if (entry.metaJson) {
          try { meta = JSON.parse(entry.metaJson); } catch {}
        }
        let spriteMeta = null;
        if (entry.spriteJson) {
          try { spriteMeta = JSON.parse(entry.spriteJson); } catch {}
        }
        const hasThumb = !!entry.hasThumb;
        const thumbUrl = hasThumb ? `/files/thumbs/${encodeURIComponent(artifactStem + '.jpg')}` : null;
        const spriteUrl = spriteMeta ? `/files/thumbs/${encodeURIComponent(artifactStem + '_sprite.jpg')}` : null;

        // Count generated clips matching this recording's prefix.
        const prefix = `${artifactStem}_clip_`;
        let clipCount = 0;
        for (const c of clipFiles) {
          if (c.startsWith(prefix) && c.endsWith('.mp4')) clipCount++;
        }

        const isActive = activeFiles.has(fullPath);
        const needsMedia = meta?.vcodec === undefined || (!!meta.vcodec && !hasThumb);
        if (!isActive && needsMedia && entry.sizeBytes > 0 && !isMediaProbeCoolingDown(f)) {
          // Lazily kick off background thumbnail/probe generation for completed files
          setImmediate(() => {
            ensureThumbnailAndMeta(f)
              .then((updated) => { if (updated?.vcodec !== undefined || updated?.hasThumb) invalidateRecordingsCache(); })
              .catch(() => {});
          });
        }
        return {
          name: f, sizeBytes: entry.sizeBytes, mtime: entry.mtimeMs,
          platform: derivePlatformFromFilename(f, meta, folder),
          hasEvents: !!entry.hasEvents,
          highlightCount: entry.highlightCount || 0,
          clipCount,
          durationSec: meta?.durationSec ?? null,
          width: meta?.width ?? null,
          height: meta?.height ?? null,
          fps: meta?.fps ?? null,
          vcodec: meta?.vcodec ?? null,
          thumbUrl,
          spriteUrl,
          spriteMeta,
          protected: !!meta?.protected,
          displayTitle: typeof meta?.displayTitle === 'string' && meta.displayTitle ? meta.displayTitle : null,
          notes: typeof meta?.notes === 'string' ? meta.notes : '',
        };
      })
      .filter(Boolean)
      .sort((a, b) => b.mtime - a.mtime);
    recordingsCache = { ts: Date.now(), data: files };
    res.json(files);
  } catch (e) {
    res.status(500).json({ error: safeError(e) });
  }
});

router.get('/api/recordings/:name', async (req, res) => {
  const resolved = resolveRecordingPath(getRecordingsDir(), req.params.name, '.mp4');
  if (!resolved) return res.status(400).json({ error: 'bad name' });
  const { name, full, folder, fileName } = resolved;

  let st;
  try { st = fs.statSync(full); } catch { return res.status(404).json({ error: 'not found' }); }

  const meta = readMeta(name);
  const rawStartedAt = meta?.startedAt;
  const metaStartMs =
    rawStartedAt != null && rawStartedAt !== '' && Number.isFinite(Number(rawStartedAt)) && Number(rawStartedAt) > 0
      ? Number(rawStartedAt)
      : null;
  const startMs = parseStartTimeFromName(name) || metaStartMs;
  const eventsFile = full.replace(/\.mp4$/i, '.events.jsonl');
  const offset = req.query.offset !== undefined ? Math.max(0, Number(req.query.offset) || 0) : 0;
  const limit = req.query.limit !== undefined && Number(req.query.limit) > 0 ? Number(req.query.limit) : undefined;
  const typeFilter = typeof req.query.type === 'string' && req.query.type.trim() ? req.query.type.trim() : undefined;
  const tail = req.query.tail === '1' || req.query.tail === 'true';

  let events = [];
  let eventCount = 0;
  let hasCaptions = false;
  let eventsExists = false;
  try {
    if (assertPathInsideRealDir(getRecordingsDir(), eventsFile) && fs.existsSync(eventsFile)) {
      eventsExists = true;
      const sliced = await readEventsSliceAsync(eventsFile, {
        sort: false,
        startMs,
        offset,
        limit,
        typeFilter,
        tail,
      });
      events = sliced.events;
      eventCount = sliced.totalCount;
      hasCaptions = sliced.hasCaptions;
    }
  } catch (e) {
    return res.status(500).json({ error: safeError(e) });
  }

  // Derive username & platform from metadata, creator subfolder, or filename
  const userMatch = stripPlatformPrefix(fileName).match(/^(.+?)_\d{4}(?:-\d{2}-\d{2}_\d{2}-\d{2}-\d{2}|\d{4}_\d{6})/);
  const platform = derivePlatformFromFilename(name, meta, folder);
  const username = meta?.username || (folder ? stripPlatformPrefix(folder) : null) || (userMatch ? userMatch[1] : null);

  res.json({
    name, platform, username, sizeBytes: st.size, startMs, mtimeMs: st.mtimeMs,
    eventsExists, hasCaptions, eventCount, events,
    protected: !!meta?.protected,
    displayTitle: meta?.displayTitle ?? null,
    notes: meta?.notes ?? '',
    spriteUrl: meta?.spriteUrl ?? null,
    spriteMeta: meta?.spriteMeta ?? null,
  });
});

router.get('/api/recordings/:name/events', async (req, res) => {
  const resolved = resolveRecordingPath(getRecordingsDir(), req.params.name, '.mp4');
  if (!resolved) return res.status(400).json({ error: 'bad name' });
  const { name, full } = resolved;
  if (!fs.existsSync(full)) return res.status(404).json({ error: 'not found' });

  const meta = readMeta(name);
  const rawStartedAt = meta?.startedAt;
  const metaStartMs =
    rawStartedAt != null && rawStartedAt !== '' && Number.isFinite(Number(rawStartedAt)) && Number(rawStartedAt) > 0
      ? Number(rawStartedAt)
      : null;
  const startMs = parseStartTimeFromName(name) || metaStartMs;
  const eventsFile = full.replace(/\.mp4$/i, '.events.jsonl');
  if (!assertPathInsideRealDir(getRecordingsDir(), eventsFile) || !fs.existsSync(eventsFile)) {
    return res.json({ events: [], totalCount: 0, hasCaptions: false });
  }

  const offset = req.query.offset !== undefined ? Math.max(0, Number(req.query.offset) || 0) : 0;
  const limit = req.query.limit !== undefined && Number(req.query.limit) > 0 ? Number(req.query.limit) : undefined;
  const typeFilter = typeof req.query.type === 'string' && req.query.type.trim() ? req.query.type.trim() : undefined;
  const tail = req.query.tail === '1' || req.query.tail === 'true';

  try {
    const sliced = await readEventsSliceAsync(eventsFile, {
      sort: false,
      startMs,
      offset,
      limit,
      typeFilter,
      tail,
    });
    res.json(sliced);
  } catch (e) {
    res.status(500).json({ error: safeError(e) });
  }
});

router.get('/api/recordings/:name/subtitles', async (req, res) => {
  const resolved = resolveRecordingPath(getRecordingsDir(), req.params.name, '.mp4');
  if (!resolved) return res.status(400).json({ error: 'bad name' });
  const { name, full } = resolved;
  if (!fs.existsSync(full)) return res.status(404).json({ error: 'not found' });

  const eventsFile = full.replace(/\.mp4$/i, '.events.jsonl');
  if (!assertPathInsideRealDir(getRecordingsDir(), eventsFile) || !fs.existsSync(eventsFile)) return res.status(404).json({ error: 'no captions available' });

  const rawFmt = String(req.query.format || 'vtt').toLowerCase();
  const format = rawFmt === 'srt' ? 'srt' : rawFmt === 'ass' ? 'ass' : 'vtt';
  const meta = readMeta(name);
  const rawStartedAt = meta?.startedAt;
  const metaStartMs =
    rawStartedAt != null && rawStartedAt !== '' && Number.isFinite(Number(rawStartedAt)) && Number(rawStartedAt) > 0
      ? Number(rawStartedAt)
      : null;
  const startMs = parseStartTimeFromName(name) || metaStartMs;

  let subRes;
  try {
    subRes = await buildSubtitlesFromFileAsync(eventsFile, { startMs, format });
  } catch (e) {
    return res.status(500).json({ error: safeError(e) });
  }

  const { content, count } = subRes;
  if (count === 0) return res.status(404).json({ error: 'no captions available' });

  const contentType =
    format === 'srt' ? 'application/x-subrip; charset=utf-8' :
    format === 'ass' ? 'text/x-ssa; charset=utf-8' :
    'text/vtt; charset=utf-8';
  res.setHeader('Content-Type', contentType);
  if (req.query.download === '1') {
    const safeBase = path.basename(name).replace(/\.mp4$/i, '').replace(/[^\w.-]+/g, '_');
    res.setHeader('Content-Disposition', `attachment; filename="${safeBase}.${format}"`);
  }
  res.send(content);
});

router.post('/api/recordings/merge', async (req, res) => {
  const files = req.body?.files;
  const deleteSources = !!req.body?.deleteSources;
  try {
    const out = await mergeRecordingParts(files, {
      deleteSources,
      activeFiles: activeFilePaths(),
    });
    if (out.hasEvents) {
      await analyzeRecordingAsync(out.name, { includeAudio: false }).catch(() => {});
    }
    try {
      await db.indexRecordingAsync(out.name).catch(() => {});
      for (const del of out.deletedSources || []) db.removeRecording(del);
    } catch {}
    invalidateRecordingsCache();
    recorderEvents.emit('recordings');
    console.log(`[audit] merge: ${out.parts.length} parts -> ${out.name} (deleted=${out.deletedSources.length})`);
    res.json({ ok: true, ...out });
  } catch (e) {
    const status =
      e.code === 'BAD_INPUT' ? 400 :
      e.code === 'NOT_FOUND' ? 404 :
      e.code === 'ACTIVE_RECORDING' ? 409 :
      e.code === 'BUSY' ? 429 :
      e.code === 'DISK_FULL' ? 507 :
      e.code === 'NO_FFMPEG' ? 503 : 500;
    res.status(status).json({ error: safeError(e), code: e.code });
  }
});

router.patch('/api/recordings/:name', (req, res) => {
  const resolved = resolveRecordingPath(getRecordingsDir(), req.params.name, '.mp4');
  if (!resolved) return res.status(400).json({ error: 'bad name' });
  try {
    const updated = updateRecordingMeta(resolved.name, {
      protected: typeof req.body?.protected === 'boolean' ? req.body.protected : undefined,
      displayTitle: req.body?.displayTitle,
      notes: req.body?.notes,
    });
    try { db.indexRecording(resolved.name); } catch {}
    invalidateRecordingsCache();
    res.json({ ok: true, meta: updated });
  } catch (e) {
    const status = e.code === 'NOT_FOUND' ? 404 : 500;
    res.status(status).json({ error: safeError(e) });
  }
});

router.post('/api/recordings/:name/audio', async (req, res) => {
  const resolved = resolveRecordingPath(getRecordingsDir(), req.params.name, '.mp4');
  if (!resolved) return res.status(400).json({ error: 'bad name' });
  if (activeFilePaths().has(resolved.full)) {
    return res.status(409).json({ error: 'recording is active' });
  }
  const format = req.body?.format === 'mp3' ? 'mp3' : 'm4a';
  const bitrate = sanitizeAudioBitrate(req.body?.bitrate, null);
  try {
    const out = await extractAudio(resolved.name, format, bitrate);
    res.json({ ok: true, ...out });
  } catch (e) {
    const status = e.code === 'NOT_FOUND' ? 404 : e.code === 'BUSY' ? 429 : e.code === 'DISK_FULL' ? 507 : e.code === 'NO_FFMPEG' ? 503 : 500;
    res.status(status).json({ error: safeError(e) });
  }
});

router.post('/api/recordings/:name/compress', async (req, res) => {
  const resolved = resolveRecordingPath(getRecordingsDir(), req.params.name, '.mp4');
  if (!resolved) return res.status(400).json({ error: 'bad name' });
  if (activeFilePaths().has(resolved.full)) {
    return res.status(409).json({ error: 'recording is active' });
  }
  const preset = req.body?.preset === 'compact' ? 'compact' : 'balanced';
  try {
    const out = await compressRecording(resolved.name, preset);
    await db.indexRecordingAsync(out.name).catch(() => {});
    invalidateRecordingsCache();
    console.log(`[audit] compress: ${resolved.name} (${preset}) -> ${out.name} (${out.sizeBytes} bytes)`);
    res.json({ ok: true, ...out });
  } catch (e) {
    const status =
      e.code === 'NOT_FOUND' ? 404 :
      e.code === 'BUSY' ? 429 :
      e.code === 'DISK_FULL' ? 507 :
      e.code === 'NO_FFMPEG' ? 503 :
      (e.code === 'ALREADY_COMPRESSED' || e.code === 'AUDIO_ONLY') ? 400 : 500;
    res.status(status).json({ error: safeError(e) });
  }
});

router.delete('/api/recordings/:name', (req, res) => {
  const resolved = resolveRecordingPath(getRecordingsDir(), req.params.name, '.mp4');
  if (!resolved) return res.status(400).json({ error: 'bad name' });
  if (activeFilePaths().has(resolved.full)) {
    return res.status(409).json({ error: 'recording is active' });
  }
  if (!fs.existsSync(resolved.full)) {
    return res.status(404).json({ error: 'not found' });
  }
  if (readMeta(resolved.name)?.protected) {
    return res.status(409).json({ error: 'recording is protected' });
  }
  try {
    deleteRecordingBundle(resolved.name);
    try { db.removeRecording(resolved.name); } catch {}
    invalidateRecordingsCache();
    console.log(`[audit] file deleted: ${resolved.name}`);
    res.json({ ok: true });
  } catch (e) {
    const status = e.code === 'ENOENT' ? 404 : 500;
    res.status(status).json({ error: safeError(e) });
  }
});

module.exports = router;
module.exports.invalidateRecordingsCache = invalidateRecordingsCache;
