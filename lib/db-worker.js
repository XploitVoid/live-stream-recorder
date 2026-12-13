// lib/db-worker.js — Worker thread runner for non-blocking SQLite FTS5 bulk indexing.

const { parentPort } = require('node:worker_threads');
const { openConfiguredDb, indexSingleRecording, syncRecordingsInDb } = require('./db-core');

let DatabaseSync = null;
try {
  ({ DatabaseSync } = require('node:sqlite'));
} catch {
  DatabaseSync = null;
}

if (parentPort) {
  parentPort.on('message', (msg) => {
    const { id, op, dbPath } = msg || {};
    if (!DatabaseSync) {
      parentPort.postMessage({ id, ok: false, error: 'node:sqlite unavailable' });
      return;
    }

    let db = null;
    try {
      db = openConfiguredDb(DatabaseSync, dbPath);
      if (op === 'indexRecording') {
        const result = indexSingleRecording(db, msg);
        parentPort.postMessage({ id, ok: true, result });
      } else if (op === 'syncAllRecordings') {
        const result = syncRecordingsInDb(db, msg);
        parentPort.postMessage({ id, ok: true, result });
      } else {
        parentPort.postMessage({ id, ok: false, error: `unknown db-worker op: ${op}` });
      }
    } catch (err) {
      parentPort.postMessage({ id, ok: false, error: err?.message || String(err) });
    } finally {
      if (db) {
        try { db.close(); } catch {}
      }
    }
  });
}
