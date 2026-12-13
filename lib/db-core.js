// lib/db-core.js — Shared SQLite schema initialization, chat row extraction, and recording indexing helpers.
// Used synchronously by lib/db.js and asynchronously by lib/db-worker.js.

const fs = require('fs');
const path = require('path');
const { assertPathInsideRealDir, resolveRecordingPath, parseStartTimeFromName, readEvents } = require('./utils');
const { derivePlatformFromFilename, stripPlatformPrefix } = require('./providers');
const { getNativeBinding } = require('./native');

const SCHEMA_SQL = `
  PRAGMA journal_mode = WAL;
  PRAGMA busy_timeout = 5000;
  PRAGMA synchronous = NORMAL;
  CREATE TABLE IF NOT EXISTS recordings (
    name TEXT PRIMARY KEY,
    platform TEXT DEFAULT 'tiktok',
    username TEXT,
    folder TEXT,
    size_bytes INTEGER,
    mtime_ms REAL,
    duration_sec REAL,
    protected INTEGER DEFAULT 0,
    display_title TEXT,
    notes TEXT,
    events_mtime_ms REAL DEFAULT 0,
    events_size INTEGER DEFAULT 0,
    event_count INTEGER DEFAULT 0
  );
  CREATE TABLE IF NOT EXISTS chat_messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    recording TEXT NOT NULL,
    ts INTEGER,
    user TEXT,
    comment TEXT
  );
  CREATE INDEX IF NOT EXISTS idx_chat_recording ON chat_messages(recording);
  CREATE VIRTUAL TABLE IF NOT EXISTS chat_fts USING fts5(
    recording UNINDEXED,
    ts UNINDEXED,
    user,
    comment,
    tokenize='trigram'
  );
`;

function openConfiguredDb(DatabaseSync, targetPath) {
  try { fs.mkdirSync(path.dirname(targetPath), { recursive: true }); } catch {}
  const db = new DatabaseSync(targetPath);
  try {
    db.exec(SCHEMA_SQL);
    try { db.exec("ALTER TABLE recordings ADD COLUMN platform TEXT DEFAULT 'tiktok'"); } catch {}
    return db;
  } catch (e) {
    try { db.close(); } catch {}
    throw e;
  }
}

function deriveUsername(relName, meta, folder) {
  if (meta?.username) return meta.username;
  if (folder) return stripPlatformPrefix(folder);
  const base = stripPlatformPrefix(path.basename(relName));
  const m = base.match(/^(.+?)_\d{4}(?:-\d{2}-\d{2}_\d{2}-\d{2}-\d{2}|\d{4}_\d{6})/);
  return m ? m[1] : null;
}

function readRecordingMeta(recordingsDir, resolvedFull) {
  const metaFile = resolvedFull.replace(/\.mp4$/i, '.meta.json');
  try {
    if (assertPathInsideRealDir(recordingsDir, metaFile) && fs.existsSync(metaFile)) {
      return JSON.parse(fs.readFileSync(metaFile, 'utf8'));
    }
  } catch {}
  return null;
}

function extractChatRows({ evFile, relName, maxEventsFileBytes, disableNative = false }) {
  const fallbackTs = parseStartTimeFromName(relName) || 0;
  if (!disableNative) {
    const native = getNativeBinding();
    if (native?.extractChatRowsNative) {
      return native.extractChatRowsNative(evFile, fallbackTs, maxEventsFileBytes);
    }
  }
  const events = readEvents(evFile, { sort: false, maxBytes: maxEventsFileBytes });
  const parsedRows = [];
  for (const ev of events) {
    if (ev?.type !== 'chat' || typeof ev.comment !== 'string') continue;
    const user = String(ev.user?.uniqueId || ev.user?.nickname || '?').slice(0, 80);
    const hasValidTs = ev.ts != null && ev.ts !== '' && Number.isFinite(Number(ev.ts));
    parsedRows.push({
      ts: hasValidTs ? Number(ev.ts) : fallbackTs,
      user,
      comment: ev.comment,
    });
  }
  return parsedRows;
}

function prepareIndexInput({ relName, recordingsDir, maxEventsFileBytes }) {
  const resolved = resolveRecordingPath(recordingsDir, relName, '.mp4');
  if (!resolved || !fs.existsSync(resolved.full)) return null;

  let st;
  try { st = fs.statSync(resolved.full); } catch { return null; }
  const meta = readRecordingMeta(recordingsDir, resolved.full);
  const platform = derivePlatformFromFilename(resolved.name, meta, resolved.folder);
  const username = deriveUsername(resolved.name, meta, resolved.folder);

  const evFile = resolved.full.replace(/\.mp4$/i, '.events.jsonl');
  let evStat = null;
  try {
    if (assertPathInsideRealDir(recordingsDir, evFile) && fs.existsSync(evFile)) {
      evStat = fs.statSync(evFile);
    }
  } catch {}

  const hasDuration = meta?.durationSec != null && Number.isFinite(Number(meta.durationSec));
  return {
    name: resolved.name,
    platform: String(platform || 'tiktok'),
    username: username || undefined,
    folder: resolved.folder || undefined,
    sizeBytes: st.size,
    mtimeMs: st.mtimeMs,
    durationSec: hasDuration ? Number(meta.durationSec) : undefined,
    isProtected: Boolean(meta?.protected),
    displayTitle: typeof meta?.displayTitle === 'string' && meta.displayTitle ? meta.displayTitle : undefined,
    notes: typeof meta?.notes === 'string' ? meta.notes : '',
    eventsFile: evStat ? evFile : undefined,
    eventsIsFile: Boolean(evStat && evStat.isFile()),
    eventsMtimeMs: evStat && evStat.isFile() ? evStat.mtimeMs : 0,
    eventsSize: evStat && evStat.isFile() ? evStat.size : 0,
    fallbackStartMs: parseStartTimeFromName(resolved.name) || 0,
    maxEventsFileBytes: maxEventsFileBytes || undefined,
  };
}

function indexSingleRecording(db, { relName, recordingsDir, maxEventsFileBytes, disableNative = false }) {
  const resolved = resolveRecordingPath(recordingsDir, relName, '.mp4');
  if (!resolved || !fs.existsSync(resolved.full)) return false;

  let st;
  try { st = fs.statSync(resolved.full); } catch { return false; }
  const meta = readRecordingMeta(recordingsDir, resolved.full);
  const platform = derivePlatformFromFilename(resolved.name, meta, resolved.folder);
  const username = deriveUsername(resolved.name, meta, resolved.folder);

  const evFile = resolved.full.replace(/\.mp4$/i, '.events.jsonl');
  let evStat = null;
  try {
    if (assertPathInsideRealDir(recordingsDir, evFile) && fs.existsSync(evFile)) {
      evStat = fs.statSync(evFile);
    }
  } catch {}
  let evMtime = evStat ? evStat.mtimeMs : 0;
  let evSize = evStat ? evStat.size : 0;

  const existing = db.prepare(
    'SELECT events_mtime_ms, events_size, event_count FROM recordings WHERE name = ?'
  ).get(resolved.name);

  let eventsChanged = !existing ||
    existing.events_mtime_ms !== evMtime ||
    existing.events_size !== evSize;

  let eventCount = existing ? (existing.event_count || 0) : 0;
  let chatRows = null;
  if (eventsChanged) {
    if (evStat && !evStat.isFile()) {
      eventsChanged = false;
      evMtime = existing ? (existing.events_mtime_ms || 0) : 0;
      evSize = existing ? (existing.events_size || 0) : 0;
    } else if (evStat && evSize > 0 && evSize <= maxEventsFileBytes) {
      try {
        chatRows = extractChatRows({
          evFile,
          relName: resolved.name,
          maxEventsFileBytes,
          disableNative,
        });
        eventCount = chatRows.length;
      } catch {
        eventsChanged = false;
        evMtime = existing ? (existing.events_mtime_ms || 0) : 0;
        evSize = existing ? (existing.events_size || 0) : 0;
      }
    } else {
      chatRows = [];
      eventCount = 0;
    }
  }

  db.exec('BEGIN');
  try {
    db.prepare(`
      INSERT INTO recordings (
        name, platform, username, folder, size_bytes, mtime_ms, duration_sec,
        protected, display_title, notes, events_mtime_ms, events_size, event_count
      ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
      ON CONFLICT(name) DO UPDATE SET
        platform = excluded.platform,
        username = excluded.username,
        folder = excluded.folder,
        size_bytes = excluded.size_bytes,
        mtime_ms = excluded.mtime_ms,
        duration_sec = excluded.duration_sec,
        protected = excluded.protected,
        display_title = excluded.display_title,
        notes = excluded.notes,
        events_mtime_ms = excluded.events_mtime_ms,
        events_size = excluded.events_size,
        event_count = excluded.event_count
    `).run(
      resolved.name,
      platform,
      username,
      resolved.folder,
      st.size,
      st.mtimeMs,
      meta?.durationSec ?? null,
      meta?.protected ? 1 : 0,
      meta?.displayTitle || null,
      meta?.notes || '',
      evMtime,
      evSize,
      eventCount,
    );

    if (eventsChanged) {
      db.prepare('DELETE FROM chat_messages WHERE recording = ?').run(resolved.name);
      db.prepare('DELETE FROM chat_fts WHERE recording = ?').run(resolved.name);
      if (chatRows && chatRows.length > 0) {
        const insMsg = db.prepare('INSERT INTO chat_messages (recording, ts, user, comment) VALUES (?, ?, ?, ?)');
        const insFts = db.prepare('INSERT INTO chat_fts (recording, ts, user, comment) VALUES (?, ?, ?, ?)');
        for (const row of chatRows) {
          insMsg.run(resolved.name, row.ts, row.user, row.comment);
          insFts.run(resolved.name, row.ts, row.user, row.comment);
        }
      }
    }
    db.exec('COMMIT');
    return true;
  } catch (e) {
    try { db.exec('ROLLBACK'); } catch {}
    throw e;
  }
}

function removeSingleRecording(db, { relName, recordingsDir }) {
  const resolved = resolveRecordingPath(recordingsDir, relName, '.mp4');
  const name = resolved ? resolved.name : String(relName || '');
  if (!name) return false;
  db.exec('BEGIN');
  try {
    db.prepare('DELETE FROM chat_messages WHERE recording = ?').run(name);
    db.prepare('DELETE FROM chat_fts WHERE recording = ?').run(name);
    db.prepare('DELETE FROM recordings WHERE name = ?').run(name);
    db.exec('COMMIT');
    return true;
  } catch (e) {
    try { db.exec('ROLLBACK'); } catch {}
    throw e;
  }
}

function syncRecordingsInDb(db, { files, recordingsDir, maxEventsFileBytes, disableNative = false }) {
  const currentSet = new Set(files);
  let synced = 0;
  for (const relName of files) {
    try {
      if (indexSingleRecording(db, { relName, recordingsDir, maxEventsFileBytes, disableNative })) {
        synced++;
      }
    } catch {}
  }

  const existingRows = db.prepare('SELECT name FROM recordings').all();
  let pruned = 0;
  for (const row of existingRows) {
    if (!currentSet.has(row.name)) {
      try {
        removeSingleRecording(db, { relName: row.name, recordingsDir });
        pruned++;
      } catch {}
    }
  }
  return { synced, pruned };
}

module.exports = {
  openConfiguredDb,
  deriveUsername,
  prepareIndexInput,
  indexSingleRecording,
  removeSingleRecording,
  syncRecordingsInDb,
};
