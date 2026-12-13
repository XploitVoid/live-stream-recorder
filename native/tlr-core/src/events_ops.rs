// native/tlr-core/src/events_ops.rs — Raw JSONL event slicing/pagination, bookmark auto-tags, and multi-part event merge.

use crate::events::{read_events, DEFAULT_MAX_EVENTS_FILE_BYTES};
use memchr::memchr_iter;
use rayon::prelude::*;
use serde_json::{json, Map, Value};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Instant, SystemTime};

const RAW_CACHE_MAX: usize = 4;
const RAW_CACHE_TTL_SECS: u64 = 60;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

struct CachedRawEvents {
    path: PathBuf,
    size: u64,
    modified: Option<SystemTime>,
    sort: bool,
    cached_at: Instant,
    has_captions: bool,
    events: Arc<Vec<Map<String, Value>>>,
}

static RAW_EVENTS_CACHE: LazyLock<Mutex<Vec<CachedRawEvents>>> =
    LazyLock::new(|| Mutex::new(Vec::with_capacity(RAW_CACHE_MAX)));

#[inline]
fn trim_ascii_ws(mut s: &[u8]) -> &[u8] {
    while let Some(&b) = s.first() {
        if b.is_ascii_whitespace() {
            s = &s[1..];
        } else {
            break;
        }
    }
    while let Some(&b) = s.last() {
        if b.is_ascii_whitespace() {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }
    s
}

#[inline]
fn map_ts_or_zero(ev: &Map<String, Value>) -> f64 {
    match ev.get("ts").and_then(Value::as_f64) {
        Some(v) if v.is_finite() => v,
        _ => 0.0,
    }
}

#[inline]
fn is_caption_with_text(ev: &Map<String, Value>) -> bool {
    if ev.get("type").and_then(Value::as_str) != Some("caption") {
        return false;
    }
    ev.get("text")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
}

#[inline]
fn normalize_json_value_numbers(v: &mut Value) {
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                if i < i32::MIN as i64 || i > i32::MAX as i64 {
                    if let Some(num) = serde_json::Number::from_f64(i as f64) {
                        *n = num;
                    }
                }
            } else if let Some(u) = n.as_u64() {
                if u > i32::MAX as u64 {
                    if let Some(num) = serde_json::Number::from_f64(u as f64) {
                        *n = num;
                    }
                }
            }
        }
        Value::Array(arr) => {
            for elem in arr {
                normalize_json_value_numbers(elem);
            }
        }
        Value::Object(map) => {
            for val in map.values_mut() {
                normalize_json_value_numbers(val);
            }
        }
        _ => {}
    }
}

fn parse_raw_object_line(slice: &[u8]) -> Option<Map<String, Value>> {
    let trimmed = trim_ascii_ws(slice);
    if trimmed.is_empty() || trimmed[0] != b'{' {
        return None;
    }
    match serde_json::from_slice::<Value>(trimmed) {
        Ok(Value::Object(mut map)) => {
            for val in map.values_mut() {
                normalize_json_value_numbers(val);
            }
            Some(map)
        }
        _ => None,
    }
}

fn read_raw_events_uncached(path: &Path, size: u64) -> Result<Vec<Map<String, Value>>, String> {
    if size >= 256 * 1024 {
        let raw = fs::read(path).map_err(|e| format!("read events file failed: {e}"))?;
        let mut ranges: Vec<(usize, usize)> =
            Vec::with_capacity((size as usize / 160).min(1_000_000));
        let mut start = 0usize;
        for nl in memchr_iter(b'\n', &raw) {
            if nl > start {
                ranges.push((start, nl));
            }
            start = nl + 1;
        }
        if start < raw.len() {
            ranges.push((start, raw.len()));
        }
        return Ok(ranges
            .par_iter()
            .filter_map(|&(s, e)| parse_raw_object_line(&raw[s..e]))
            .collect());
    }

    let file = File::open(path).map_err(|e| format!("open events file failed: {e}"))?;
    let est_cap = (size as usize / 160).min(1_000_000);
    let mut vec_out = Vec::with_capacity(est_cap);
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
        if let Some(obj) = parse_raw_object_line(&line_buf) {
            vec_out.push(obj);
        }
    }
    Ok(vec_out)
}

type CachedRawEventsResult = (Arc<Vec<Map<String, Value>>>, bool);

fn read_raw_events_cached(
    path: &Path,
    sort: bool,
    max_bytes: u64,
) -> Result<CachedRawEventsResult, String> {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Arc::new(Vec::new()), false));
        }
        Err(e) => return Err(format!("stat events file failed: {e}")),
    };

    let size = meta.len();
    if size > max_bytes {
        return Err(format!("events file exceeds safety limit ({max_bytes} bytes)"));
    }
    let modified = meta.modified().ok();

    if let Ok(mut cache) = RAW_EVENTS_CACHE.lock() {
        let now = Instant::now();
        cache.retain(|e| now.duration_since(e.cached_at).as_secs() <= RAW_CACHE_TTL_SECS);
        if let Some(pos) = cache
            .iter()
            .position(|e| e.path == path && e.size == size && e.modified == modified && e.sort == sort)
        {
            let mut entry = cache.remove(pos);
            entry.cached_at = now;
            let res = Arc::clone(&entry.events);
            let has_captions = entry.has_captions;
            cache.push(entry);
            return Ok((res, has_captions));
        }
    }

    let mut out = match read_raw_events_uncached(path, size) {
        Ok(v) => v,
        Err(_) if !path.exists() => return Ok((Arc::new(Vec::new()), false)),
        Err(e) => return Err(e),
    };

    if sort {
        out.sort_by(|a, b| map_ts_or_zero(a).total_cmp(&map_ts_or_zero(b)));
    }
    let has_captions = out.iter().any(is_caption_with_text);
    let arc_out = Arc::new(out);

    if let Ok(mut cache) = RAW_EVENTS_CACHE.lock() {
        let now = Instant::now();
        cache.retain(|e| {
            !(e.path == path && e.sort == sort)
                && now.duration_since(e.cached_at).as_secs() <= RAW_CACHE_TTL_SECS
        });
        if cache.len() >= RAW_CACHE_MAX {
            cache.remove(0);
        }
        cache.push(CachedRawEvents {
            path: path.to_path_buf(),
            size,
            modified,
            sort,
            cached_at: now,
            has_captions,
            events: Arc::clone(&arc_out),
        });
    }

    Ok((arc_out, has_captions))
}

#[derive(Debug, Clone, Default)]
pub struct ReadEventsSliceOpts {
    pub offset: usize,
    pub limit: Option<usize>,
    pub type_filter: Option<String>,
    pub tail: bool,
    pub start_ms: Option<f64>,
    pub sort: bool,
    pub max_bytes: u64,
}

pub fn read_events_slice(path: &Path, opts: ReadEventsSliceOpts) -> Result<Value, String> {
    let max_bytes = if opts.max_bytes > 0 {
        opts.max_bytes
    } else {
        DEFAULT_MAX_EVENTS_FILE_BYTES
    };
    let (events, has_captions) = read_raw_events_cached(path, opts.sort, max_bytes)?;

    let type_filter = opts
        .type_filter
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let filtered: Vec<&Map<String, Value>> = if let Some(tf) = type_filter {
        events
            .iter()
            .filter(|ev| ev.get("type").and_then(Value::as_str) == Some(tf))
            .collect()
    } else {
        events.iter().collect()
    };

    let total_count = filtered.len();
    let limit = opts.limit.filter(|&l| l > 0);

    let sliced: &[&Map<String, Value>] = if opts.tail {
        if let Some(lim) = limit {
            let start = total_count.saturating_sub(lim);
            &filtered[start..]
        } else {
            let start = opts.offset.min(total_count);
            &filtered[start..]
        }
    } else {
        let start = opts.offset.min(total_count);
        match limit {
            Some(lim) => {
                let end = start.saturating_add(lim).min(total_count);
                &filtered[start..end]
            }
            None => &filtered[start..],
        }
    };

    let valid_start_ms = opts.start_ms.filter(|s| s.is_finite() && *s > 0.0);
    let mut out_events: Vec<Value> = Vec::with_capacity(sliced.len());
    for &ev in sliced {
        let mut cloned = ev.clone();
        if let Some(s_ms) = valid_start_ms {
            if let Some(ts) = cloned.get("ts").and_then(Value::as_f64) {
                if ts.is_finite() && ts != 0.0 {
                    cloned.insert("t".to_string(), json!((ts - s_ms) / 1000.0));
                }
            }
        }
        out_events.push(Value::Object(cloned));
    }

    Ok(json!({
        "events": out_events,
        "totalCount": total_count,
        "hasCaptions": has_captions,
    }))
}

pub fn compute_auto_tags(
    events_file: Option<&Path>,
    highlights_file: Option<&Path>,
    max_bytes: u64,
) -> Result<Vec<String>, String> {
    let mut tags: Vec<String> = Vec::new();
    let cap = if max_bytes > 0 {
        max_bytes
    } else {
        DEFAULT_MAX_EVENTS_FILE_BYTES
    };

    if let Some(hl_path) = highlights_file {
        if let Ok(raw) = fs::read_to_string(hl_path) {
            if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&raw) {
                if let Some(Value::Array(candidates)) = obj.get("candidates") {
                    if candidates
                        .iter()
                        .any(|c| c.get("reason").and_then(Value::as_str) == Some("pk_battle"))
                    {
                        tags.push("PK".to_string());
                    }
                    if candidates
                        .iter()
                        .any(|c| c.get("reason").and_then(Value::as_str) == Some("gift_spike"))
                    {
                        tags.push("gift-spike".to_string());
                    }
                    if candidates.len() > 5 {
                        tags.push("eventful".to_string());
                    }
                }
            }
        }
    }

    if let Some(ev_path) = events_file {
        if let Ok(events) = read_events(ev_path, false, cap) {
            let mut total_diamonds = 0.0_f64;
            let mut has_sub = false;
            for ev in events.iter() {
                let ty = ev.type_str();
                if ty == "gift" {
                    let safe_d = ev.diamond_count.non_neg(0.0);
                    let raw_r = ev.repeat_count.non_neg(0.0);
                    let safe_r = if raw_r > 0.0 { raw_r } else { 1.0 };
                    total_diamonds += safe_d * safe_r;
                }
                if ty == "subscribe" || ty == "superFan" {
                    has_sub = true;
                }
            }
            if total_diamonds >= 1000.0 {
                tags.push("high-diamond".to_string());
            }
            if total_diamonds >= 5000.0 {
                tags.push("whale-stream".to_string());
            }
            if has_sub {
                tags.push("subscriber".to_string());
            }
        }
    }

    Ok(tags)
}

#[derive(Debug, Clone)]
pub struct MergePartInput {
    pub path: String,
    pub ts_shift_ms: f64,
}

#[inline]
fn val_str(v: Option<&Value>) -> &str {
    v.and_then(Value::as_str).unwrap_or("")
}

#[inline]
fn user_unique_id(ev: &Map<String, Value>) -> &str {
    ev.get("user")
        .and_then(Value::as_object)
        .and_then(|u| u.get("uniqueId"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

#[inline]
fn repeat_count_eq(a: &Map<String, Value>, b: &Map<String, Value>) -> bool {
    fn norm(v: Option<&Value>) -> f64 {
        match v {
            None | Some(Value::Null) | Some(Value::Bool(false)) => 0.0,
            Some(Value::Bool(true)) => 1.0,
            Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
            Some(Value::String(s)) if s.is_empty() => 0.0,
            Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(f64::NAN),
            _ => f64::NAN,
        }
    }
    let va = a.get("repeatCount");
    let vb = b.get("repeatCount");
    // Match JS `(prevEv.repeatCount || 0) === (ev.repeatCount || 0)`
    match (va, vb) {
        (Some(Value::String(sa)), Some(Value::String(sb)))
            if !sa.is_empty() && !sb.is_empty() =>
        {
            sa == sb
        }
        (Some(Value::Object(_)), _)
        | (_, Some(Value::Object(_)))
        | (Some(Value::Array(_)), _)
        | (_, Some(Value::Array(_))) => va == vb,
        _ => {
            let na = norm(va);
            let nb = norm(vb);
            if na.is_nan() || nb.is_nan() {
                false
            } else {
                na == nb
            }
        }
    }
}

#[inline]
fn is_adjacent_duplicate(prev: &Map<String, Value>, cur: &Map<String, Value>) -> bool {
    prev.get("ts") == cur.get("ts")
        && prev.get("type") == cur.get("type")
        && user_unique_id(prev) == user_unique_id(cur)
        && val_str(prev.get("comment")) == val_str(cur.get("comment"))
        && val_str(prev.get("giftName")) == val_str(cur.get("giftName"))
        && repeat_count_eq(prev, cur)
}

pub fn merge_events_files(
    parts: &[MergePartInput],
    output_path: &Path,
    max_bytes: u64,
) -> Result<Value, String> {
    let cap = if max_bytes > 0 {
        max_bytes
    } else {
        DEFAULT_MAX_EVENTS_FILE_BYTES
    };
    let mut merged: Vec<Map<String, Value>> = Vec::new();

    for part in parts {
        let p = Path::new(&part.path);
        let Ok(meta) = fs::metadata(p) else {
            continue;
        };
        let size = meta.len();
        if size > cap {
            continue;
        }
        let Ok(mut part_events) = read_raw_events_uncached(p, size) else {
            continue;
        };
        let shift = if part.ts_shift_ms.is_finite() {
            part.ts_shift_ms
        } else {
            0.0
        };
        for ev in &mut part_events {
            if shift != 0.0 {
                if let Some(ts) = ev.get("ts").and_then(Value::as_f64) {
                    if ts.is_finite() {
                        ev.insert("ts".to_string(), json!(ts + shift));
                    }
                }
            }
        }
        merged.extend(part_events);
    }

    if merged.is_empty() {
        return Ok(json!({
            "hasEvents": false,
            "eventCount": 0,
            "capped": false,
        }));
    }

    merged.sort_by(|a, b| map_ts_or_zero(a).total_cmp(&map_ts_or_zero(b)));

    let parent = output_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| format!("create output dir failed: {e}"))?;

    let file_name = output_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("merged.events.jsonl");
    let nonce = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{nonce}", std::process::id()));

    let write_res: Result<(usize, bool), String> = (|| {
        let tmp_file =
            File::create(&tmp_path).map_err(|e| format!("create temp merged file failed: {e}"))?;
        let mut writer = BufWriter::with_capacity(256 * 1024, tmp_file);
        let mut total_bytes: u64 = 0;
        let mut out_count: usize = 0;
        let mut capped = false;
        let mut prev_ev: Option<Map<String, Value>> = None;

        for ev in merged {
            if let Some(ref prev) = prev_ev {
                if is_adjacent_duplicate(prev, &ev) {
                    continue;
                }
            }
            let mut entry = ev.clone();
            entry.insert("id".to_string(), json!(out_count + 1));
            let serialized = serde_json::to_string(&Value::Object(entry))
                .map_err(|e| format!("serialize merged event failed: {e}"))?;
            let line_bytes = (serialized.len() + 1) as u64;
            if total_bytes + line_bytes > cap {
                capped = true;
                break;
            }
            writer
                .write_all(serialized.as_bytes())
                .map_err(|e| format!("write merged event failed: {e}"))?;
            writer
                .write_all(b"\n")
                .map_err(|e| format!("write merged newline failed: {e}"))?;
            total_bytes += line_bytes;
            out_count += 1;
            prev_ev = Some(ev);
        }

        writer
            .flush()
            .map_err(|e| format!("flush merged file failed: {e}"))?;
        drop(writer);
        Ok((out_count, capped))
    })();

    match write_res {
        Ok((out_count, capped)) => {
            if out_count == 0 {
                let _ = fs::remove_file(&tmp_path);
                return Ok(json!({
                    "hasEvents": false,
                    "eventCount": 0,
                    "capped": capped,
                }));
            }
            if let Err(e) = fs::rename(&tmp_path, output_path) {
                let _ = fs::remove_file(&tmp_path);
                return Err(format!("rename merged file failed: {e}"));
            }
            Ok(json!({
                "hasEvents": true,
                "eventCount": out_count,
                "capped": capped,
            }))
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp_path);
            Err(e)
        }
    }
}
