// native/tlr-core/src/search.rs — Streaming fallback chat search across `.events.jsonl` files.

use crate::events::{
    contains_chat_marker, non_empty_str, utf16_slice, Event, DEFAULT_MAX_EVENTS_FILE_BYTES,
};
use napi_derive::napi;
use serde::Deserialize;
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::Path;

const DEFAULT_FALLBACK_SEARCH_MAX_BYTES: u64 = 50 * 1024 * 1024;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchFileEntry {
    pub path: String,
    pub recording: String,
}

pub fn search_chat_fallback(
    entries: &[SearchFileEntry],
    query: &str,
    limit: usize,
    max_file_bytes: Option<u64>,
    max_total_bytes: Option<u64>,
) -> Vec<Value> {
    let q = query.trim().to_lowercase();
    if q.chars().count() < 2 || limit == 0 {
        return Vec::new();
    }

    let max_per_file = max_file_bytes.unwrap_or(DEFAULT_MAX_EVENTS_FILE_BYTES);
    let max_total = max_total_bytes.unwrap_or(DEFAULT_FALLBACK_SEARCH_MAX_BYTES);

    let mut results = Vec::with_capacity(limit.min(200));
    let mut total_bytes_read = 0u64;
    let mut line_buf = Vec::with_capacity(1024);

    for entry in entries {
        if results.len() >= limit {
            break;
        }
        let path = Path::new(&entry.path);
        let Ok(meta) = fs::metadata(path) else {
            continue;
        };
        let size = meta.len();
        if size > max_per_file || total_bytes_read.saturating_add(size) > max_total {
            continue;
        }
        let Ok(file) = File::open(path) else {
            continue;
        };
        total_bytes_read = total_bytes_read.saturating_add(size);

        let mut reader = BufReader::with_capacity(128 * 1024, file);
        loop {
            if results.len() >= limit {
                break;
            }
            line_buf.clear();
            let Ok(n) = reader.read_until(b'\n', &mut line_buf) else {
                break;
            };
            if n == 0 {
                break;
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
            let uname = ev
                .user
                .as_ref()
                .and_then(|u| u.unique_id.as_deref())
                .unwrap_or("");
            let nick = ev
                .user
                .as_ref()
                .and_then(|u| u.nickname.as_deref())
                .unwrap_or("");

            if !comment.to_lowercase().contains(&q)
                && !uname.to_lowercase().contains(&q)
                && !nick.to_lowercase().contains(&q)
            {
                continue;
            }

            let user_label = non_empty_str(Some(uname))
                .or_else(|| non_empty_str(Some(nick)))
                .unwrap_or("?");

            results.push(json!({
                "recording": entry.recording,
                "ts": ev.ts,
                "user": user_label,
                "comment": comment,
            }));
        }
    }

    results
}

#[napi(object)]
pub struct ChatRow {
    pub ts: f64,
    pub user: String,
    pub comment: String,
}

/// Streams `.events.jsonl` and extracts `(ts, user, comment)` rows for SQLite FTS5 indexing.
pub fn extract_chat_rows(
    events_file: &Path,
    fallback_start_ms: f64,
    max_bytes: u64,
) -> Result<Vec<ChatRow>, String> {
    let meta = match fs::metadata(events_file) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("stat events file failed: {e}")),
    };
    if meta.len() > max_bytes {
        return Err(format!("events file exceeds safety limit ({max_bytes} bytes)"));
    }

    let file = match File::open(events_file) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("open events file failed: {e}")),
    };

    let mut rows = Vec::with_capacity((meta.len() as usize / 180).min(500_000));
    let mut reader = BufReader::with_capacity(256 * 1024, file);
    let mut line_buf = Vec::with_capacity(1024);

    loop {
        line_buf.clear();
        let n = reader
            .read_until(b'\n', &mut line_buf)
            .map_err(|e| format!("read events file failed: {e}"))?;
        if n == 0 {
            break;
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
        let Some(comment) = ev.comment else {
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
        let user = utf16_slice(raw_user, 80).to_string();
        let ts = match ev.ts {
            Some(t) if t.is_finite() => t,
            _ => fallback_start_ms,
        };
        rows.push(ChatRow { ts, user, comment });
    }

    Ok(rows)
}
