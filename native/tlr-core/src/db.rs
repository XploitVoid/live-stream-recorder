// native/tlr-core/src/db.rs — Native SQLite + FTS5 streaming bulk indexer and search engine.

use crate::events::{
    contains_chat_marker, non_empty_str, utf16_len, utf16_slice, Event,
    DEFAULT_MAX_EVENTS_FILE_BYTES,
};
use ahash::AHashSet;

const MAX_EVENT_LINE_BYTES: usize = 2 * 1024 * 1024;
use brotli::Decompressor;
use flate2::read::GzDecoder;
use napi_derive::napi;
use rusqlite::{params, Connection, OptionalExtension, ToSql};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

const SCHEMA_SQL: &str = r#"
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
"#;

#[napi(object)]
#[derive(Clone, Debug)]
pub struct IndexRecordingInput {
    pub name: String,
    pub platform: String,
    pub username: Option<String>,
    pub folder: Option<String>,
    pub size_bytes: f64,
    pub mtime_ms: f64,
    pub duration_sec: Option<f64>,
    pub is_protected: bool,
    pub display_title: Option<String>,
    pub notes: String,
    pub events_file: Option<String>,
    pub events_is_file: bool,
    pub events_mtime_ms: f64,
    pub events_size: f64,
    pub fallback_start_ms: f64,
    pub max_events_file_bytes: Option<f64>,
}

#[napi(object)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncResult {
    pub synced: u32,
    pub pruned: u32,
}

#[napi(object)]
#[derive(Clone, Debug, PartialEq)]
pub struct ChatSearchHit {
    pub recording: String,
    pub ts: Option<f64>,
    pub user: String,
    pub comment: String,
}

#[napi(object)]
#[derive(Clone, Debug, PartialEq)]
pub struct DbIndexStats {
    pub available: bool,
    pub recordings_indexed: u32,
    pub chat_messages_indexed: u32,
    pub db_bytes: f64,
}

fn open_configured_db(db_path: &Path) -> Result<Connection, String> {
    if let Some(parent) = db_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let conn = Connection::open(db_path).map_err(|e| format!("open sqlite db failed: {e}"))?;
    conn.execute_batch(SCHEMA_SQL)
        .map_err(|e| format!("init sqlite schema failed: {e}"))?;
    let _ = conn.execute(
        "ALTER TABLE recordings ADD COLUMN platform TEXT DEFAULT 'tiktok'",
        [],
    );
    Ok(conn)
}

#[inline]
fn f64_to_sql_ts(ts: f64) -> rusqlite::types::Value {
    if !ts.is_finite() {
        return rusqlite::types::Value::Integer(0);
    }
    if ts.fract() == 0.0 && ts >= (i64::MIN as f64) && ts <= (i64::MAX as f64) {
        rusqlite::types::Value::Integer(ts as i64)
    } else {
        rusqlite::types::Value::Real(ts)
    }
}

fn open_events_reader(ev_path: &Path, max_bytes: u64) -> Result<(Box<dyn BufRead>, u64), String> {
    let meta = fs::metadata(ev_path).map_err(|e| format!("stat events failed: {e}"))?;
    if !meta.is_file() {
        return Err("events path is not a regular file".to_string());
    }
    let len = meta.len();
    let file = File::open(ev_path).map_err(|e| format!("open events failed: {e}"))?;
    let lower = ev_path
        .file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    let limit = max_bytes.saturating_add(1);
    let boxed_read: Box<dyn Read> = if lower.ends_with(".gz") {
        Box::new(GzDecoder::new(file).take(limit))
    } else if lower.ends_with(".br") {
        Box::new(Decompressor::new(file, 64 * 1024).take(limit))
    } else {
        Box::new(file.take(limit))
    };
    Ok((Box::new(BufReader::with_capacity(256 * 1024, boxed_read)), len))
}

fn stream_events_into_conn(
    conn: &Connection,
    recording: &str,
    ev_path: &Path,
    fallback_start_ms: f64,
    max_bytes: u64,
) -> Result<u64, String> {
    let (mut reader, file_len) = open_events_reader(ev_path, max_bytes)?;
    if file_len > max_bytes {
        return Err(format!("events file exceeds safety limit ({max_bytes} bytes)"));
    }

    conn.prepare_cached("DELETE FROM chat_messages WHERE recording = ?")
        .and_then(|mut st| st.execute(params![recording]))
        .map_err(|e| format!("delete chat_messages failed: {e}"))?;
    conn.prepare_cached("DELETE FROM chat_fts WHERE recording = ?")
        .and_then(|mut st| st.execute(params![recording]))
        .map_err(|e| format!("delete chat_fts failed: {e}"))?;

    let mut ins_msg = conn
        .prepare_cached(
            "INSERT INTO chat_messages (recording, ts, user, comment) VALUES (?, ?, ?, ?)",
        )
        .map_err(|e| format!("prepare chat_messages failed: {e}"))?;
    let mut ins_fts = conn
        .prepare_cached(
            "INSERT INTO chat_fts (recording, ts, user, comment) VALUES (?, ?, ?, ?)",
        )
        .map_err(|e| format!("prepare chat_fts failed: {e}"))?;

    let mut line_buf = Vec::with_capacity(1024);
    let mut count = 0u64;
    let mut total_read = 0u64;
    let fallback = if fallback_start_ms.is_finite() {
        fallback_start_ms
    } else {
        0.0
    };

    loop {
        line_buf.clear();
        let mut limited = reader.by_ref().take((MAX_EVENT_LINE_BYTES as u64) + 1);
        let n = limited
            .read_until(b'\n', &mut line_buf)
            .map_err(|e| format!("read events failed: {e}"))?;
        if n == 0 {
            break;
        }
        if line_buf.len() > MAX_EVENT_LINE_BYTES && !line_buf.ends_with(b"\n") {
            return Err(format!(
                "events line exceeds safety limit ({MAX_EVENT_LINE_BYTES} bytes)"
            ));
        }
        total_read = total_read.saturating_add(n as u64);
        if total_read > max_bytes {
            return Err(format!("events stream exceeds safety limit ({max_bytes} bytes)"));
        }
        if !contains_chat_marker(&line_buf) {
            continue;
        }
        let Ok(ev) = serde_json::from_slice::<Event>(&line_buf) else {
            continue;
        };
        if ev.type_str() != "chat" {
            continue;
        }
        let Some(comment) = ev.comment.as_deref() else {
            continue;
        };
        let raw_user = ev
            .user
            .as_ref()
            .and_then(|u| {
                non_empty_str(u.unique_id.as_deref())
                    .or_else(|| non_empty_str(u.nickname.as_deref()))
            })
            .unwrap_or("?");
        let user = utf16_slice(raw_user, 80);
        let ts = match ev.ts {
            Some(t) if t.is_finite() => t,
            _ => fallback,
        };
        let ts_val = f64_to_sql_ts(ts);

        ins_msg
            .execute(params![recording, &ts_val, user, comment])
            .map_err(|e| format!("insert chat_messages failed: {e}"))?;
        ins_fts
            .execute(params![recording, &ts_val, user, comment])
            .map_err(|e| format!("insert chat_fts failed: {e}"))?;
        count += 1;
    }

    Ok(count)
}

fn index_one_in_conn(conn: &mut Connection, entry: &IndexRecordingInput) -> Result<bool, String> {
    if entry.name.is_empty() {
        return Ok(false);
    }

    let existing: Option<(f64, f64, i64)> = conn
        .prepare_cached(
            "SELECT events_mtime_ms, events_size, event_count FROM recordings WHERE name = ?",
        )
        .and_then(|mut st| {
            st.query_row(params![&entry.name], |row| {
                Ok((
                    row.get::<_, Option<f64>>(0)?.unwrap_or(0.0),
                    row.get::<_, Option<f64>>(1)?.unwrap_or(0.0),
                    row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                ))
            })
            .optional()
        })
        .map_err(|e| format!("query existing recording failed: {e}"))?;

    let max_bytes = entry
        .max_events_file_bytes
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| v as u64)
        .unwrap_or(DEFAULT_MAX_EVENTS_FILE_BYTES);

    let mut ev_mtime = if entry.events_is_file && entry.events_mtime_ms.is_finite() {
        entry.events_mtime_ms
    } else {
        0.0
    };
    let mut ev_size = if entry.events_is_file && entry.events_size.is_finite() {
        entry.events_size
    } else {
        0.0
    };

    let mut events_changed = match existing {
        None => true,
        Some((ex_m, ex_s, _)) => ex_m != ev_mtime || ex_s != ev_size,
    };
    let mut event_count: i64 = existing.map(|e| e.2).unwrap_or(0);

    let tx = conn
        .transaction()
        .map_err(|e| format!("begin transaction failed: {e}"))?;

    if events_changed {
        if entry.events_file.is_some() && !entry.events_is_file {
            // Preserve existing chat index on transient non-file (e.g. EISDIR)
            ev_mtime = existing.map(|e| e.0).unwrap_or(0.0);
            ev_size = existing.map(|e| e.1).unwrap_or(0.0);
            events_changed = false;
        } else if let Some(ref ev_file) = entry.events_file {
            if entry.events_is_file && ev_size > 0.0 && ev_size <= (max_bytes as f64) {
                tx.execute_batch("SAVEPOINT sp_chat")
                    .map_err(|e| format!("savepoint failed: {e}"))?;
                match stream_events_into_conn(
                    &tx,
                    &entry.name,
                    Path::new(ev_file),
                    entry.fallback_start_ms,
                    max_bytes,
                ) {
                    Ok(cnt) => {
                        tx.execute_batch("RELEASE SAVEPOINT sp_chat")
                            .map_err(|e| format!("release savepoint failed: {e}"))?;
                        event_count = cnt as i64;
                    }
                    Err(_) => {
                        let _ = tx.execute_batch(
                            "ROLLBACK TO SAVEPOINT sp_chat; RELEASE SAVEPOINT sp_chat;",
                        );
                        ev_mtime = existing.map(|e| e.0).unwrap_or(0.0);
                        ev_size = existing.map(|e| e.1).unwrap_or(0.0);
                        event_count = existing.map(|e| e.2).unwrap_or(0);
                    }
                }
            } else {
                // Empty events file or exceeds safety cap: clear stale chat rows if newly emptied
                tx.prepare_cached("DELETE FROM chat_messages WHERE recording = ?")
                    .and_then(|mut st| st.execute(params![&entry.name]))
                    .map_err(|e| format!("delete chat_messages failed: {e}"))?;
                tx.prepare_cached("DELETE FROM chat_fts WHERE recording = ?")
                    .and_then(|mut st| st.execute(params![&entry.name]))
                    .map_err(|e| format!("delete chat_fts failed: {e}"))?;
                event_count = 0;
            }
        } else {
            tx.prepare_cached("DELETE FROM chat_messages WHERE recording = ?")
                .and_then(|mut st| st.execute(params![&entry.name]))
                .map_err(|e| format!("delete chat_messages failed: {e}"))?;
            tx.prepare_cached("DELETE FROM chat_fts WHERE recording = ?")
                .and_then(|mut st| st.execute(params![&entry.name]))
                .map_err(|e| format!("delete chat_fts failed: {e}"))?;
            event_count = 0;
        }
    }
    let _ = events_changed;

    let size_i64 = if entry.size_bytes.is_finite() {
        entry.size_bytes as i64
    } else {
        0
    };
    let protected_i64: i64 = if entry.is_protected { 1 } else { 0 };
    let dur_opt = entry.duration_sec.filter(|v| v.is_finite());

    tx.prepare_cached(
        r#"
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
        "#,
    )
    .and_then(|mut st| {
        st.execute(params![
            &entry.name,
            &entry.platform,
            &entry.username,
            &entry.folder,
            size_i64,
            entry.mtime_ms,
            dur_opt,
            protected_i64,
            &entry.display_title,
            &entry.notes,
            ev_mtime,
            ev_size,
            event_count
        ])
    })
    .map_err(|e| format!("upsert recording failed: {e}"))?;

    tx.commit()
        .map_err(|e| format!("commit recording failed: {e}"))?;
    Ok(true)
}

fn remove_one_in_conn(conn: &mut Connection, rel_name: &str) -> Result<bool, String> {
    if rel_name.is_empty() {
        return Ok(false);
    }
    let tx = conn
        .transaction()
        .map_err(|e| format!("begin remove tx failed: {e}"))?;
    tx.prepare_cached("DELETE FROM chat_messages WHERE recording = ?")
        .and_then(|mut st| st.execute(params![rel_name]))
        .map_err(|e| format!("delete chat_messages failed: {e}"))?;
    tx.prepare_cached("DELETE FROM chat_fts WHERE recording = ?")
        .and_then(|mut st| st.execute(params![rel_name]))
        .map_err(|e| format!("delete chat_fts failed: {e}"))?;
    tx.prepare_cached("DELETE FROM recordings WHERE name = ?")
        .and_then(|mut st| st.execute(params![rel_name]))
        .map_err(|e| format!("delete recording failed: {e}"))?;
    tx.commit()
        .map_err(|e| format!("commit remove failed: {e}"))?;
    Ok(true)
}

pub fn index_recording(db_path: &Path, entry: &IndexRecordingInput) -> Result<bool, String> {
    let mut conn = open_configured_db(db_path)?;
    index_one_in_conn(&mut conn, entry)
}

pub fn remove_recording(db_path: &Path, rel_name: &str) -> Result<bool, String> {
    let mut conn = open_configured_db(db_path)?;
    remove_one_in_conn(&mut conn, rel_name)
}

pub fn sync_all_recordings(
    db_path: &Path,
    entries: &[IndexRecordingInput],
) -> Result<SyncResult, String> {
    let mut conn = open_configured_db(db_path)?;
    let mut current_set: AHashSet<&str> = AHashSet::with_capacity(entries.len());
    let mut synced = 0u32;

    for entry in entries {
        current_set.insert(entry.name.as_str());
        if let Ok(true) = index_one_in_conn(&mut conn, entry) {
            synced += 1;
        }
    }

    let existing_names: Vec<String> = {
        let mut stmt = conn
            .prepare("SELECT name FROM recordings")
            .map_err(|e| format!("select recordings failed: {e}"))?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| format!("query recordings failed: {e}"))?;
        rows.filter_map(Result::ok).collect()
    };

    let mut pruned = 0u32;
    for name in existing_names {
        if !current_set.contains(name.as_str())
            && remove_one_in_conn(&mut conn, &name).unwrap_or(false)
        {
            pruned += 1;
        }
    }

    Ok(SyncResult { synced, pruned })
}

pub fn search_chat_fts(
    db_path: &Path,
    query: &str,
    max_results: u32,
    recording: Option<&str>,
) -> Result<Vec<ChatSearchHit>, String> {
    let cleaned = query.replace('\0', "");
    let trimmed = cleaned.trim();
    let u16_len = utf16_len(trimmed);
    if !(2..=100).contains(&u16_len) {
        return Ok(Vec::new());
    }
    let limit = max_results.clamp(1, 200) as i64;
    let rec_filter = recording.filter(|s| !s.is_empty());

    let conn = open_configured_db(db_path)?;
    let code_point_len = trimmed.chars().count();

    if code_point_len >= 3 {
        let fts_query = format!("\"{}\"", trimmed.replace('"', "\"\""));
        let sql = if rec_filter.is_some() {
            "SELECT recording, ts, user, comment FROM chat_fts WHERE chat_fts MATCH ? AND recording = ? ORDER BY ts DESC LIMIT ?"
        } else {
            "SELECT recording, ts, user, comment FROM chat_fts WHERE chat_fts MATCH ? ORDER BY ts DESC LIMIT ?"
        };
        let mut stmt = conn
            .prepare(sql)
            .map_err(|e| format!("prepare fts search failed: {e}"))?;
        let mut param_refs: Vec<&dyn ToSql> = Vec::with_capacity(3);
        param_refs.push(&fts_query);
        if let Some(ref rf) = rec_filter {
            param_refs.push(rf);
        }
        param_refs.push(&limit);
        let rows = stmt
            .query_map(param_refs.as_slice(), |row| {
                Ok(ChatSearchHit {
                    recording: row.get::<_, String>(0)?,
                    ts: row.get::<_, Option<f64>>(1)?,
                    user: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    comment: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                })
            })
            .map_err(|e| format!("execute fts search failed: {e}"))?;
        return rows
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("collect fts rows failed: {e}"));
    }

    if !trimmed.is_ascii() {
        let lower_q = trimmed.to_lowercase();
        let page_size = 5000i64;
        let mut offset = 0i64;
        let mut hits = Vec::new();
        let sql = if rec_filter.is_some() {
            "SELECT recording, ts, user, comment FROM chat_messages WHERE recording = ? ORDER BY ts DESC, id DESC LIMIT ? OFFSET ?"
        } else {
            "SELECT recording, ts, user, comment FROM chat_messages ORDER BY ts DESC, id DESC LIMIT ? OFFSET ?"
        };
        let mut stmt = conn
            .prepare(sql)
            .map_err(|e| format!("prepare unicode scan failed: {e}"))?;
        let target = limit as usize;

        while hits.len() < target {
            let mut param_refs: Vec<&dyn ToSql> = Vec::with_capacity(3);
            if let Some(ref rf) = rec_filter {
                param_refs.push(rf);
            }
            param_refs.push(&page_size);
            param_refs.push(&offset);

            let candidates: Vec<ChatSearchHit> = stmt
                .query_map(param_refs.as_slice(), |row| {
                    Ok(ChatSearchHit {
                        recording: row.get::<_, String>(0)?,
                        ts: row.get::<_, Option<f64>>(1)?,
                        user: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                        comment: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    })
                })
                .map_err(|e| format!("execute unicode scan failed: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("collect unicode scan failed: {e}"))?;

            let count = candidates.len();
            if count == 0 {
                break;
            }
            for hit in candidates {
                if hit.comment.to_lowercase().contains(&lower_q)
                    || hit.user.to_lowercase().contains(&lower_q)
                {
                    hits.push(hit);
                    if hits.len() >= target {
                        break;
                    }
                }
            }
            if (count as i64) < page_size {
                break;
            }
            offset += page_size;
        }
        return Ok(hits);
    }

    // Short ASCII query (len == 2): escaped LIKE
    let mut escaped = String::with_capacity(trimmed.len() + 4);
    for ch in trimmed.to_lowercase().chars() {
        if ch == '\\' || ch == '%' || ch == '_' {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    let like_pattern = format!("%{escaped}%");
    let sql = if rec_filter.is_some() {
        "SELECT recording, ts, user, comment FROM chat_messages WHERE recording = ? AND (LOWER(comment) LIKE ? ESCAPE '\\' OR LOWER(user) LIKE ? ESCAPE '\\') ORDER BY ts DESC LIMIT ?"
    } else {
        "SELECT recording, ts, user, comment FROM chat_messages WHERE LOWER(comment) LIKE ? ESCAPE '\\' OR LOWER(user) LIKE ? ESCAPE '\\' ORDER BY ts DESC LIMIT ?"
    };
    let mut stmt = conn
        .prepare(sql)
        .map_err(|e| format!("prepare like search failed: {e}"))?;
    let mut param_refs: Vec<&dyn ToSql> = Vec::with_capacity(4);
    if let Some(ref rf) = rec_filter {
        param_refs.push(rf);
    }
    param_refs.push(&like_pattern);
    param_refs.push(&like_pattern);
    param_refs.push(&limit);
    let rows = stmt
        .query_map(param_refs.as_slice(), |row| {
            Ok(ChatSearchHit {
                recording: row.get::<_, String>(0)?,
                ts: row.get::<_, Option<f64>>(1)?,
                user: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                comment: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
            })
        })
        .map_err(|e| format!("execute like search failed: {e}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("collect like rows failed: {e}"))
}

pub fn get_index_stats(db_path: &Path) -> Result<DbIndexStats, String> {
    let conn = open_configured_db(db_path)?;
    let rec_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM recordings", [], |r| r.get(0))
        .unwrap_or(0);
    let msg_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM chat_messages", [], |r| r.get(0))
        .unwrap_or(0);
    drop(conn);

    let db_str = db_path.to_string_lossy();
    let mut db_bytes = 0u64;
    for suffix in ["", "-wal", "-shm"] {
        let p = format!("{db_str}{suffix}");
        if let Ok(m) = fs::metadata(p) {
            db_bytes = db_bytes.saturating_add(m.len());
        }
    }

    Ok(DbIndexStats {
        available: true,
        recordings_indexed: rec_count.max(0) as u32,
        chat_messages_indexed: msg_count.max(0) as u32,
        db_bytes: db_bytes as f64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("tlr_db_test_{label}_{nanos}"));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn indexes_searches_preserves_eisdir_and_prunes() {
        let dir = make_temp_dir("crud");
        let db_path = dir.join("recorder.db");
        let ev_a = dir.join("rec_a.events.jsonl");
        let ev_b = dir.join("rec_b.events.jsonl");

        fs::write(
            &ev_a,
            concat!(
                r#"{"type":"chat","ts":1700000001000,"user":{"uniqueId":"u_thai","nickname":"น้องเอ"},"comment":"สวัสดีครับ 🔥 ดี"}"#,
                "\n",
                r#"{"type":"chat","ts":1700000002000,"user":{"uniqueId":"u_en"},"comment":"ok nice phase four"}"#,
                "\n"
            ),
        )
        .unwrap();
        fs::write(
            &ev_b,
            concat!(
                r#"{"type":"chat","ts":1700000003000,"user":{"uniqueId":"u_b"},"comment":"temporary prune test"}"#,
                "\n"
            ),
        )
        .unwrap();

        let make_entry = |name: &str, ev: &Path| IndexRecordingInput {
            name: name.to_string(),
            platform: "tiktok".to_string(),
            username: Some("tester".to_string()),
            folder: None,
            size_bytes: 100.0,
            mtime_ms: 1700000010000.0,
            duration_sec: Some(60.0),
            is_protected: false,
            display_title: None,
            notes: String::new(),
            events_file: Some(ev.to_string_lossy().to_string()),
            events_is_file: ev.is_file(),
            events_mtime_ms: 1700000005000.0,
            events_size: fs::metadata(ev).map(|m| m.len() as f64).unwrap_or(0.0),
            fallback_start_ms: 1700000000000.0,
            max_events_file_bytes: None,
        };

        let sync1 = sync_all_recordings(
            &db_path,
            &[
                make_entry("rec_a.mp4", &ev_a),
                make_entry("rec_b.mp4", &ev_b),
            ],
        )
        .unwrap();
        assert_eq!(sync1, SyncResult { synced: 2, pruned: 0 });

        // FTS5 Thai trigram search
        let thai_hits = search_chat_fts(&db_path, "สวัสดี", 50, None).unwrap();
        assert_eq!(thai_hits.len(), 1);
        assert_eq!(thai_hits[0].recording, "rec_a.mp4");

        // Recording filter
        let filtered_empty =
            search_chat_fts(&db_path, "สวัสดี", 50, Some("rec_b.mp4")).unwrap();
        assert!(filtered_empty.is_empty());

        // Emoji (UTF-16 len 2, codepoint len 1)
        let fire_hits = search_chat_fts(&db_path, "🔥", 50, None).unwrap();
        assert_eq!(fire_hits.len(), 1);

        // 2-char Thai
        let short_thai = search_chat_fts(&db_path, "ดี", 50, None).unwrap();
        assert_eq!(short_thai.len(), 1);

        // 2-char ASCII
        let short_en = search_chat_fts(&db_path, "ok", 50, None).unwrap();
        assert_eq!(short_en.len(), 1);

        // Adversarial FTS5 queries do not fail
        for adv in [r#""quoted""#, "a*b", "OR AND NEAR", "comment:foo", "50%", "a_b"] {
            assert!(search_chat_fts(&db_path, adv, 50, None).is_ok());
        }

        // Transient EISDIR preserves existing chat rows
        fs::remove_file(&ev_a).unwrap();
        fs::create_dir_all(&ev_a).unwrap();
        assert!(index_recording(&db_path, &make_entry("rec_a.mp4", &ev_a)).unwrap());
        let after_err = search_chat_fts(&db_path, "🔥", 50, None).unwrap();
        assert_eq!(after_err.len(), 1);

        // Prune rec_b
        let sync2 = sync_all_recordings(&db_path, &[make_entry("rec_a.mp4", &ev_a)]).unwrap();
        assert_eq!(sync2, SyncResult { synced: 1, pruned: 1 });
        assert!(search_chat_fts(&db_path, "prune", 50, None)
            .unwrap()
            .is_empty());

        let stats = get_index_stats(&db_path).unwrap();
        assert!(stats.available);
        assert_eq!(stats.recordings_indexed, 1);
        assert_eq!(stats.chat_messages_indexed, 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_gzip_single_line_decompression_bomb() {
        use flate2::write::GzEncoder;
        use flate2::Compression;
        use std::io::Write;

        let dir = make_temp_dir("bomb");
        let db_path = dir.join("recorder.db");
        let gz_path = dir.join("bomb.events.jsonl.gz");

        {
            let f = File::create(&gz_path).unwrap();
            let mut enc = GzEncoder::new(f, Compression::best());
            let payload = vec![b'a'; 16 * 1024];
            enc.write_all(&payload).unwrap();
            enc.finish().unwrap();
        }

        let conn = open_configured_db(&db_path).unwrap();
        let err = stream_events_into_conn(&conn, "bomb.mp4", &gz_path, 0.0, 4096)
            .expect_err("decompression bomb should be rejected");
        assert!(err.contains("exceeds safety limit"), "unexpected err: {err}");

        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }
}
