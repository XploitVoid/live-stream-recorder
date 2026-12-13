// lib/db.js — Local SQLite FTS5 search index for recordings and chat messages.
// Powered by Node.js built-in `node:sqlite` (DatabaseSync), with off-thread
// worker_threads + optional Rust chat row extraction for non-blocking indexing.

const fs = require('fs');
const path = require('path');
const { Worker } = require('node:worker_threads');
const { dataPath } = require('./data-dir');
const { MAX_EVENTS_FILE_BYTES, resolveRecordingPath, parseStartTimeFromName } = require('./utils');
const { derivePlatformFromFilename } = require('./providers');
const { getNativeBinding } = require('./native');
const {
  getRecordingsDir,
  listRecordingFiles,
  scanRecordingsCatalogAsync,
  onRecordingsDeleted,
} = require('./storage');
const {
  openConfiguredDb,
  deriveUsername,
  prepareIndexInput,
  indexSingleRecording,
  removeSingleRecording,
  syncRecordingsInDb,
} = require('./db-core');

let DatabaseSync = null;
try {
  ({ DatabaseSync } = require('node:sqlite'));
} catch {
  DatabaseSync = null;
}

let dbInstance = null;
let dbInstancePath = null;
let lastSyncAt = 0;
const SYNC_THROTTLE_MS = 30_000;
const WORKER_IDLE_MS = 30_000;

let dbWorker = null;
let jobCounter = 0;
const pendingJobs = new Map();
let workerQueue = Promise.resolve();
let nativeWriteQueue = Promise.resolve();
let inflightSync = null;
let workerIdleTimer = null;

function getNativeDb() {
  if (process.env.TLR_DISABLE_NATIVE === '1') return null;
  const binding = getNativeBinding();
  if (
    binding &&
    typeof binding.indexRecordingNative === 'function' &&
    typeof binding.syncAllRecordingsNative === 'function' &&
    typeof binding.searchChatFtsNative === 'function' &&
    typeof binding.removeRecordingNative === 'function' &&
    typeof binding.getIndexStatsNative === 'function'
  ) {
    return binding;
  }
  return null;
}

function closeSyncHandleIfOpen() {
  if (dbInstance) {
    try { dbInstance.close(); } catch {}
    dbInstance = null;
    dbInstancePath = null;
  }
}

function runNativeWrite(fn) {
  const task = () => {
    closeSyncHandleIfOpen();
    return fn();
  };
  const next = nativeWriteQueue.then(task, task);
  nativeWriteQueue = next.catch(() => {});
  return next;
}

function catalogEntryToIndexInput(entry, recordingsDir, maxEventsFileBytes) {
  const segs = String(entry.name || '').split('/');
  const full = path.resolve(recordingsDir, ...segs);
  let meta = null;
  if (entry.metaJson) {
    try { meta = JSON.parse(entry.metaJson); } catch {}
  }
  const folder = entry.folder || null;
  const platform = derivePlatformFromFilename(entry.name, meta, folder);
  const username = deriveUsername(entry.name, meta, folder);
  const hasDuration = meta?.durationSec != null && Number.isFinite(Number(meta.durationSec));
  const evFile = entry.hasEvents ? full.replace(/\.mp4$/i, '.events.jsonl') : undefined;
  return {
    name: entry.name,
    platform: String(platform || 'tiktok'),
    username: username || undefined,
    folder: folder || undefined,
    sizeBytes: entry.sizeBytes,
    mtimeMs: entry.mtimeMs,
    durationSec: hasDuration ? Number(meta.durationSec) : undefined,
    isProtected: Boolean(meta?.protected),
    displayTitle: typeof meta?.displayTitle === 'string' && meta.displayTitle ? meta.displayTitle : undefined,
    notes: typeof meta?.notes === 'string' ? meta.notes : '',
    eventsFile: evFile,
    eventsIsFile: Boolean(entry.hasEvents),
    eventsMtimeMs: entry.hasEvents ? entry.eventsMtimeMs : 0,
    eventsSize: entry.hasEvents ? entry.eventsSize : 0,
    fallbackStartMs: parseStartTimeFromName(entry.name) || 0,
    maxEventsFileBytes: maxEventsFileBytes || undefined,
  };
}

function getDbPath() {
  return process.env.RECORDER_DB_PATH
    ? path.resolve(process.env.RECORDER_DB_PATH)
    : dataPath('recorder.db');
}

function isAvailable() {
  return Boolean(getNativeDb()) || typeof DatabaseSync === 'function';
}

function clearWorkerIdleTimer() {
  if (workerIdleTimer) {
    clearTimeout(workerIdleTimer);
    workerIdleTimer = null;
  }
}

function scheduleWorkerIdleShutdown() {
  clearWorkerIdleTimer();
  if (!dbWorker || pendingJobs.size > 0) return;
  workerIdleTimer = setTimeout(() => {
    workerIdleTimer = null;
    if (dbWorker && pendingJobs.size === 0) {
      const w = dbWorker;
      dbWorker = null;
      try { w.terminate(); } catch {}
    }
  }, WORKER_IDLE_MS);
  workerIdleTimer.unref?.();
}

function rejectPendingJobs(err) {
  for (const [, job] of pendingJobs) {
    try { job.reject(err); } catch {}
  }
  pendingJobs.clear();
}

function terminateWorker() {
  clearWorkerIdleTimer();
  if (dbWorker) {
    const w = dbWorker;
    dbWorker = null;
    rejectPendingJobs(new Error('db worker closed'));
    try { w.terminate(); } catch {}
  }
}

function closeDb() {
  terminateWorker();
  inflightSync = null;
  if (dbInstance) {
    try { dbInstance.close(); } catch {}
    dbInstance = null;
    dbInstancePath = null;
  }
  lastSyncAt = 0;
}

function ensureDb() {
  if (!isAvailable()) return null;
  const targetPath = getDbPath();
  if (dbInstance && dbInstancePath === targetPath) return dbInstance;
  if (dbInstance) {
    try { dbInstance.close(); } catch {}
    dbInstance = null;
    dbInstancePath = null;
  }
  const db = openConfiguredDb(DatabaseSync, targetPath);
  dbInstance = db;
  dbInstancePath = targetPath;
  return db;
}

function ensureWorker() {
  if (dbWorker) return dbWorker;
  const worker = new Worker(path.join(__dirname, 'db-worker.js'));
  worker.on('message', (msg) => {
    const job = pendingJobs.get(msg?.id);
    if (!job) return;
    pendingJobs.delete(msg.id);
    if (pendingJobs.size === 0) {
      worker.unref();
      scheduleWorkerIdleShutdown();
    }
    if (msg.ok) job.resolve(msg.result);
    else job.reject(new Error(msg.error || 'db worker error'));
  });
  worker.on('error', (err) => {
    if (dbWorker === worker) dbWorker = null;
    rejectPendingJobs(err);
  });
  worker.on('exit', () => {
    if (dbWorker === worker) dbWorker = null;
    if (pendingJobs.size > 0) {
      rejectPendingJobs(new Error('db worker exited unexpectedly'));
    }
  });
  worker.unref();
  dbWorker = worker;
  return worker;
}

function runWorkerOp(payload) {
  const task = () =>
    new Promise((resolve, reject) => {
      clearWorkerIdleTimer();
      let worker;
      try {
        worker = ensureWorker();
      } catch (err) {
        reject(err);
        return;
      }
      const id = ++jobCounter;
      pendingJobs.set(id, { resolve, reject });
      worker.ref();
      worker.postMessage({ ...payload, id });
    });

  const next = workerQueue.then(task, task);
  workerQueue = next.catch(() => {});
  return next;
}

function indexRecording(relName) {
  const nativeDb = getNativeDb();
  if (nativeDb) {
    const entry = prepareIndexInput({
      relName,
      recordingsDir: getRecordingsDir(),
      maxEventsFileBytes: MAX_EVENTS_FILE_BYTES,
    });
    if (!entry) return false;
    closeSyncHandleIfOpen();
    return nativeDb.indexRecordingSyncNative(getDbPath(), entry);
  }
  const db = ensureDb();
  if (!db) return false;
  return indexSingleRecording(db, {
    relName,
    recordingsDir: getRecordingsDir(),
    maxEventsFileBytes: MAX_EVENTS_FILE_BYTES,
    disableNative: process.env.TLR_DISABLE_NATIVE === '1',
  });
}

async function indexRecordingAsync(relName) {
  const nativeDb = getNativeDb();
  if (nativeDb) {
    const entry = prepareIndexInput({
      relName,
      recordingsDir: getRecordingsDir(),
      maxEventsFileBytes: MAX_EVENTS_FILE_BYTES,
    });
    if (!entry) return false;
    return runNativeWrite(() => nativeDb.indexRecordingNative(getDbPath(), entry));
  }
  const db = ensureDb();
  if (!db) return false;
  try {
    return await runWorkerOp({
      op: 'indexRecording',
      relName,
      dbPath: getDbPath(),
      recordingsDir: getRecordingsDir(),
      maxEventsFileBytes: MAX_EVENTS_FILE_BYTES,
      disableNative: process.env.TLR_DISABLE_NATIVE === '1',
    });
  } catch {
    return indexRecording(relName);
  }
}

function removeRecording(relName) {
  const nativeDb = getNativeDb();
  if (nativeDb) {
    const resolved = resolveRecordingPath(getRecordingsDir(), relName, '.mp4');
    const name = resolved ? resolved.name : String(relName || '');
    if (!name) return false;
    closeSyncHandleIfOpen();
    return nativeDb.removeRecordingSyncNative(getDbPath(), name);
  }
  const db = ensureDb();
  if (!db) return false;
  return removeSingleRecording(db, {
    relName,
    recordingsDir: getRecordingsDir(),
  });
}

async function removeRecordingAsync(relName) {
  const nativeDb = getNativeDb();
  if (nativeDb) {
    const resolved = resolveRecordingPath(getRecordingsDir(), relName, '.mp4');
    const name = resolved ? resolved.name : String(relName || '');
    if (!name) return false;
    return runNativeWrite(() => nativeDb.removeRecordingNative(getDbPath(), name));
  }
  return removeRecording(relName);
}

onRecordingsDeleted((names) => {
  for (const name of names) {
    try { removeRecording(name); } catch {}
  }
});

function syncAllRecordings({ force = true } = {}) {
  const nativeDb = getNativeDb();
  if (nativeDb) {
    const now = Date.now();
    if (!force && lastSyncAt > 0 && now - lastSyncAt < SYNC_THROTTLE_MS) {
      return { synced: 0, pruned: 0, throttled: true };
    }
    const recordingsDir = getRecordingsDir();
    const entries = listRecordingFiles()
      .map((relName) => prepareIndexInput({ relName, recordingsDir, maxEventsFileBytes: MAX_EVENTS_FILE_BYTES }))
      .filter(Boolean);
    closeSyncHandleIfOpen();
    const res = nativeDb.syncAllRecordingsSyncNative(getDbPath(), entries);
    lastSyncAt = Date.now();
    return res;
  }
  const db = ensureDb();
  if (!db) return { synced: 0, pruned: 0 };
  const now = Date.now();
  if (!force && lastSyncAt > 0 && now - lastSyncAt < SYNC_THROTTLE_MS) {
    return { synced: 0, pruned: 0, throttled: true };
  }
  const files = listRecordingFiles();
  const res = syncRecordingsInDb(db, {
    files,
    recordingsDir: getRecordingsDir(),
    maxEventsFileBytes: MAX_EVENTS_FILE_BYTES,
    disableNative: process.env.TLR_DISABLE_NATIVE === '1',
  });
  lastSyncAt = Date.now();
  return res;
}

async function syncAllRecordingsAsync({ force = true } = {}) {
  const nativeDb = getNativeDb();
  const now = Date.now();
  if (!force && lastSyncAt > 0 && now - lastSyncAt < SYNC_THROTTLE_MS) {
    return { synced: 0, pruned: 0, throttled: true };
  }
  if (!nativeDb) {
    const db = ensureDb();
    if (!db) return { synced: 0, pruned: 0 };
  }
  if (inflightSync) return inflightSync;

  const p = (async () => {
    if (nativeDb) {
      const recordingsDir = getRecordingsDir();
      const scanned = await scanRecordingsCatalogAsync('.mp4');
      const entries = scanned.map((e) => catalogEntryToIndexInput(e, recordingsDir, MAX_EVENTS_FILE_BYTES));
      const res = await runNativeWrite(() => nativeDb.syncAllRecordingsNative(getDbPath(), entries));
      lastSyncAt = Date.now();
      return res;
    }
    try {
      const files = listRecordingFiles();
      const res = await runWorkerOp({
        op: 'syncAllRecordings',
        files,
        dbPath: getDbPath(),
        recordingsDir: getRecordingsDir(),
        maxEventsFileBytes: MAX_EVENTS_FILE_BYTES,
        disableNative: process.env.TLR_DISABLE_NATIVE === '1',
      });
      lastSyncAt = Date.now();
      return res;
    } catch {
      return syncAllRecordings({ force });
    }
  })().finally(() => {
    if (inflightSync === p) inflightSync = null;
  });

  inflightSync = p;
  return p;
}

function searchChatIndexed(query, maxResults = 50, recording = null) {
  if (!isAvailable()) return null;
  if (typeof query !== 'string') return [];
  const nativeDb = getNativeDb();
  if (nativeDb) {
    const limit = Math.max(1, Math.min(200, Number(maxResults) || 50));
    const rows = nativeDb.searchChatFtsSyncNative(getDbPath(), query, limit, recording || undefined);
    return rows.map((r) => ({
      recording: r.recording,
      ts: r.ts ?? null,
      user: r.user,
      comment: r.comment,
    }));
  }
  const db = ensureDb();
  if (!db) return null;
  const trimmed = query.replace(/\0/g, '').trim();
  if (trimmed.length < 2 || trimmed.length > 100) return [];
  const limit = Math.max(1, Math.min(200, Number(maxResults) || 50));
  const recFilter = typeof recording === 'string' && recording ? recording : null;

  let rows;
  const codePointLen = [...trimmed].length;
  if (codePointLen >= 3) {
    const ftsQuery = `"${trimmed.replace(/"/g, '""')}"`;
    if (recFilter) {
      rows = db.prepare(
        'SELECT recording, ts, user, comment FROM chat_fts WHERE chat_fts MATCH ? AND recording = ? ORDER BY ts DESC LIMIT ?'
      ).all(ftsQuery, recFilter, limit);
    } else {
      rows = db.prepare(
        'SELECT recording, ts, user, comment FROM chat_fts WHERE chat_fts MATCH ? ORDER BY ts DESC LIMIT ?'
      ).all(ftsQuery, limit);
    }
  } else if (/[^\x00-\x7f]/.test(trimmed)) {
    const lowerQ = trimmed.toLowerCase();
    const stmt = recFilter
      ? db.prepare('SELECT recording, ts, user, comment FROM chat_messages WHERE recording = ? ORDER BY ts DESC, id DESC LIMIT ? OFFSET ?')
      : db.prepare('SELECT recording, ts, user, comment FROM chat_messages ORDER BY ts DESC, id DESC LIMIT ? OFFSET ?');
    const pageSize = 5000;
    let offset = 0;
    rows = [];
    while (rows.length < limit) {
      const candidates = recFilter ? stmt.all(recFilter, pageSize, offset) : stmt.all(pageSize, offset);
      if (candidates.length === 0) break;
      for (const r of candidates) {
        if (
          String(r.comment || '').toLowerCase().includes(lowerQ) ||
          String(r.user || '').toLowerCase().includes(lowerQ)
        ) {
          rows.push(r);
          if (rows.length >= limit) break;
        }
      }
      if (candidates.length < pageSize) break;
      offset += pageSize;
    }
  } else {
    const escaped = trimmed.toLowerCase().replace(/[\\%_]/g, '\\$&');
    const likePattern = `%${escaped}%`;
    if (recFilter) {
      rows = db.prepare(
        "SELECT recording, ts, user, comment FROM chat_messages WHERE recording = ? AND (LOWER(comment) LIKE ? ESCAPE '\\' OR LOWER(user) LIKE ? ESCAPE '\\') ORDER BY ts DESC LIMIT ?"
      ).all(recFilter, likePattern, likePattern, limit);
    } else {
      rows = db.prepare(
        "SELECT recording, ts, user, comment FROM chat_messages WHERE LOWER(comment) LIKE ? ESCAPE '\\' OR LOWER(user) LIKE ? ESCAPE '\\' ORDER BY ts DESC LIMIT ?"
      ).all(likePattern, likePattern, limit);
    }
  }
  return rows.map((r) => ({
    recording: r.recording,
    ts: r.ts,
    user: r.user,
    comment: r.comment,
  }));
}

async function searchChatIndexedAsync(query, maxResults = 50, recording = null) {
  if (!isAvailable()) return null;
  if (typeof query !== 'string') return [];
  const nativeDb = getNativeDb();
  if (nativeDb) {
    const limit = Math.max(1, Math.min(200, Number(maxResults) || 50));
    const rows = await nativeDb.searchChatFtsNative(getDbPath(), query, limit, recording || undefined);
    return rows.map((r) => ({
      recording: r.recording,
      ts: r.ts ?? null,
      user: r.user,
      comment: r.comment,
    }));
  }
  return searchChatIndexed(query, maxResults, recording);
}

function getIndexStats() {
  const nativeDb = getNativeDb();
  if (nativeDb) {
    return nativeDb.getIndexStatsNative(getDbPath());
  }
  if (!isAvailable()) {
    return { available: false, recordingsIndexed: 0, chatMessagesIndexed: 0, dbBytes: 0 };
  }
  const db = ensureDb();
  const recCount = db.prepare('SELECT COUNT(*) AS c FROM recordings').get()?.c || 0;
  const msgCount = db.prepare('SELECT COUNT(*) AS c FROM chat_messages').get()?.c || 0;
  const dbPath = getDbPath();
  let dbBytes = 0;
  for (const p of [dbPath, `${dbPath}-wal`, `${dbPath}-shm`]) {
    try { dbBytes += fs.statSync(p).size; } catch {}
  }
  return {
    available: true,
    recordingsIndexed: Number(recCount),
    chatMessagesIndexed: Number(msgCount),
    dbBytes,
  };
}

module.exports = {
  isAvailable,
  getDbPath,
  closeDb,
  indexRecording,
  indexRecordingAsync,
  removeRecording,
  removeRecordingAsync,
  syncAllRecordings,
  syncAllRecordingsAsync,
  searchChatIndexed,
  searchChatIndexedAsync,
  getIndexStats,
};
