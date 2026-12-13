// native/tlr-core/src/events.rs — Zero-Value-allocation JSONL parser, bounded LRU cache, and JS-compatible numeric/rounding helpers.

use memchr::{memchr, memchr_iter};
use rayon::prelude::*;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use std::fmt;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Instant, SystemTime};

pub const DEFAULT_MAX_EVENTS_FILE_BYTES: u64 = 50 * 1024 * 1024;
const EVENTS_CACHE_MAX: usize = 4;
const EVENTS_CACHE_TTL_SECS: u64 = 60;

/// Matches JS `Math.round(x)` (rounds half toward +infinity) and avoids `-0.0`.
#[inline]
pub fn js_round(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let r = (x + 0.5).floor();
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

/// Matches JS `Math.round(x * 10) / 10`.
#[inline]
pub fn round1(x: f64) -> f64 {
    let r = js_round(x * 10.0) / 10.0;
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

/// Counts UTF-16 code units (matching JS `String.prototype.length`).
#[inline]
pub fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Slices up to `max_units` UTF-16 code units (matching JS `String.prototype.slice(0, max_units)`
/// without splitting surrogate pairs or invalidating UTF-8).
pub fn utf16_slice(s: &str, max_units: usize) -> &str {
    let mut units = 0usize;
    for (idx, ch) in s.char_indices() {
        let ch_units = ch.len_utf16();
        if units + ch_units > max_units {
            return &s[..idx];
        }
        units += ch_units;
    }
    s
}

/// Matches `lib/utils/paths.js:stripControlChars(str, maxLen)`:
/// removes ASCII control chars (0x00..=0x1F, 0x7F), trims, and truncates to `max_len` UTF-16 units.
pub fn strip_control_chars(s: &str, max_len: usize) -> String {
    let mut cleaned = String::with_capacity(s.len());
    for ch in s.chars() {
        let cp = ch as u32;
        if cp <= 0x1F || cp == 0x7F {
            continue;
        }
        cleaned.push(ch);
    }
    let trimmed = cleaned.trim();
    utf16_slice(trimmed, max_len).to_string()
}

#[inline]
pub fn non_empty_str(s: Option<&str>) -> Option<&str> {
    s.filter(|v| !v.is_empty())
}

/// Represents a field deserialized with JS `Number(val)` semantics so missing vs `null` vs invalid values
/// match `nonNegNum(val, fallback)` 100%.
#[derive(Debug, Clone, Copy, Default)]
pub enum JsNum {
    #[default]
    Absent,
    Value(f64),
    Invalid,
}

impl JsNum {
    #[inline]
    pub fn non_neg(self, fallback: f64) -> f64 {
        match self {
            JsNum::Absent | JsNum::Invalid => fallback,
            JsNum::Value(v) => {
                if v.is_finite() && v >= 0.0 {
                    v
                } else {
                    fallback
                }
            }
        }
    }
}

struct JsNumVisitor;

impl<'de> Visitor<'de> for JsNumVisitor {
    type Value = JsNum;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("any JSON value coercible like JS Number()")
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(JsNum::Value(0.0))
    }

    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
        Ok(JsNum::Value(if v { 1.0 } else { 0.0 }))
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
        Ok(JsNum::Value(v as f64))
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
        Ok(JsNum::Value(v as f64))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
        Ok(JsNum::Value(v))
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
        let t = v.trim();
        if t.is_empty() {
            Ok(JsNum::Value(0.0))
        } else {
            match t.parse::<f64>() {
                Ok(n) if n.is_finite() => Ok(JsNum::Value(n)),
                _ => Ok(JsNum::Invalid),
            }
        }
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut count = 0usize;
        let mut first = JsNum::Absent;
        while let Some(elem) = seq.next_element::<JsNum>()? {
            if count == 0 {
                first = elem;
            }
            count += 1;
        }
        if count == 0 {
            Ok(JsNum::Value(0.0))
        } else if count == 1 {
            Ok(first)
        } else {
            Ok(JsNum::Invalid)
        }
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(JsNum::Invalid)
    }
}

impl<'de> Deserialize<'de> for JsNum {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(JsNumVisitor)
    }
}

struct OptStringVisitor;

impl<'de> Visitor<'de> for OptStringVisitor {
    type Value = Option<String>;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("optional string")
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
        Ok(Some(v.to_owned()))
    }
    fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
        Ok(Some(v))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(None)
    }
    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(None)
    }
}

fn de_opt_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    deserializer.deserialize_any(OptStringVisitor)
}

struct OptF64Visitor;

impl<'de> Visitor<'de> for OptF64Visitor {
    type Value = Option<f64>;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("optional finite number")
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
        Ok(Some(v as f64))
    }
    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
        Ok(Some(v as f64))
    }
    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
        Ok(if v.is_finite() { Some(v) } else { None })
    }
    fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(None)
    }
    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(None)
    }
}

fn de_opt_f64<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<f64>, D::Error> {
    deserializer.deserialize_any(OptF64Visitor)
}

struct OptUserVisitor;

impl<'de> Visitor<'de> for OptUserVisitor {
    type Value = Option<EventUser>;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("optional EventUser object")
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(None)
    }
    fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
        EventUser::deserialize(de::value::MapAccessDeserializer::new(map)).map(Some)
    }
}

fn de_opt_user<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<EventUser>, D::Error> {
    deserializer.deserialize_any(OptUserVisitor)
}

struct PermissiveEventUser(EventUser);

impl<'de> Deserialize<'de> for PermissiveEventUser {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(PermissiveEventUser(
            deserializer
                .deserialize_any(OptUserVisitor)?
                .unwrap_or_default(),
        ))
    }
}

struct OptBattleUsersVisitor;

impl<'de> Visitor<'de> for OptBattleUsersVisitor {
    type Value = Option<Vec<EventUser>>;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("optional battleUsers array")
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(None)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut out = Vec::new();
        while let Some(elem) = seq.next_element::<PermissiveEventUser>()? {
            out.push(elem.0);
        }
        Ok(Some(out))
    }
}

fn de_opt_battle_users<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<EventUser>>, D::Error> {
    deserializer.deserialize_any(OptBattleUsersVisitor)
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct EventUser {
    #[serde(deserialize_with = "de_opt_string")]
    pub unique_id: Option<String>,
    #[serde(deserialize_with = "de_opt_string")]
    pub nickname: Option<String>,
    #[serde(deserialize_with = "de_opt_string")]
    pub profile_picture_url: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Event {
    #[serde(rename = "type", deserialize_with = "de_opt_string")]
    pub ev_type: Option<String>,
    #[serde(deserialize_with = "de_opt_f64")]
    pub ts: Option<f64>,
    #[serde(deserialize_with = "de_opt_string")]
    pub comment: Option<String>,
    #[serde(deserialize_with = "de_opt_user")]
    pub user: Option<EventUser>,
    pub diamond_count: JsNum,
    pub repeat_count: JsNum,
    pub like_count: JsNum,
    #[serde(deserialize_with = "de_opt_string")]
    pub gift_name: Option<String>,
    #[serde(deserialize_with = "de_opt_string")]
    pub battle_id: Option<String>,
    #[serde(deserialize_with = "de_opt_battle_users")]
    pub battle_users: Option<Vec<EventUser>>,
}

impl Event {
    #[inline]
    pub fn type_str(&self) -> &str {
        self.ev_type.as_deref().unwrap_or("")
    }

    #[inline]
    pub fn ts_nonzero(&self) -> Option<f64> {
        self.ts.filter(|&v| v.is_finite() && v != 0.0)
    }

    #[inline]
    pub fn uname(&self) -> Option<&str> {
        let u = self.user.as_ref()?;
        non_empty_str(u.unique_id.as_deref()).or_else(|| non_empty_str(u.nickname.as_deref()))
    }
}

struct CachedEvents {
    path: PathBuf,
    size: u64,
    modified: Option<SystemTime>,
    cached_at: Instant,
    events: Arc<Vec<Event>>,
}

static EVENTS_CACHE: LazyLock<Mutex<Vec<CachedEvents>>> =
    LazyLock::new(|| Mutex::new(Vec::with_capacity(EVENTS_CACHE_MAX)));

/// Streaming `.events.jsonl` reader matching `lib/utils/events.js:readEvents` with bounded LRU cache.
/// Never panics on malformed or truncated trailing lines.
pub fn read_events(path: &Path, sort: bool, max_bytes: u64) -> Result<Arc<Vec<Event>>, String> {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Arc::new(Vec::new())),
        Err(e) => return Err(format!("stat events file failed: {e}")),
    };

    let size = meta.len();
    if size > max_bytes {
        return Err(format!("events file exceeds safety limit ({max_bytes} bytes)"));
    }
    let modified = meta.modified().ok();

    if sort {
        if let Ok(mut cache) = EVENTS_CACHE.lock() {
            let now = Instant::now();
            cache.retain(|e| now.duration_since(e.cached_at).as_secs() <= EVENTS_CACHE_TTL_SECS);
            if let Some(pos) = cache
                .iter()
                .position(|e| e.path == path && e.size == size && e.modified == modified)
            {
                let mut entry = cache.remove(pos);
                entry.cached_at = now;
                let res = Arc::clone(&entry.events);
                cache.push(entry);
                return Ok(res);
            }
        }
    }

    let mut out = if size >= 256 * 1024 {
        let raw = fs::read(path).map_err(|e| format!("read events file failed: {e}"))?;
        let mut ranges: Vec<(usize, usize)> = Vec::with_capacity((size as usize / 160).min(1_000_000));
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
        ranges
            .par_iter()
            .filter_map(|&(s, e)| {
                let slice = trim_ascii_and_ws(&raw[s..e]);
                if slice.is_empty() || slice[0] != b'{' {
                    return None;
                }
                serde_json::from_slice::<Event>(slice).ok()
            })
            .collect()
    } else {
        let file = match File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Arc::new(Vec::new())),
            Err(e) => return Err(format!("open events file failed: {e}")),
        };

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
            let slice = trim_ascii_and_ws(&line_buf);
            if slice.is_empty() || slice[0] != b'{' {
                continue;
            }
            if let Ok(ev) = serde_json::from_slice::<Event>(slice) {
                vec_out.push(ev);
            }
        }
        vec_out
    };

    if sort {
        out.sort_by(|a, b| {
            let ta = a.ts_nonzero().unwrap_or(0.0);
            let tb = b.ts_nonzero().unwrap_or(0.0);
            ta.total_cmp(&tb)
        });
    }

    let arc_out = Arc::new(out);
    if sort {
        if let Ok(mut cache) = EVENTS_CACHE.lock() {
            let now = Instant::now();
            cache.retain(|e| {
                e.path != path && now.duration_since(e.cached_at).as_secs() <= EVENTS_CACHE_TTL_SECS
            });
            if cache.len() >= EVENTS_CACHE_MAX {
                cache.remove(0);
            }
            cache.push(CachedEvents {
                path: path.to_path_buf(),
                size,
                modified,
                cached_at: now,
                events: Arc::clone(&arc_out),
            });
        }
    }

    Ok(arc_out)
}

#[inline]
fn trim_ascii_and_ws(mut s: &[u8]) -> &[u8] {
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

/// Fast byte-level check used by fallback search before JSON deserialization.
#[inline]
pub fn contains_chat_marker(line: &[u8]) -> bool {
    let needle = b"\"chat\"";
    let mut pos = 0usize;
    while pos + needle.len() <= line.len() {
        if let Some(found) = memchr(b'"', &line[pos..]) {
            let start = pos + found;
            if line[start..].starts_with(needle) {
                return true;
            }
            pos = start + 1;
        } else {
            return false;
        }
    }
    false
}
