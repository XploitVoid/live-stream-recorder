// native/tlr-core/src/subtitles.rs — Exact Rust port of lib/utils/events.js:buildSubtitlesFromEvents + lib/highlights/clipper.js:buildSrtForWindow.

use crate::events::{js_round, utf16_slice, DEFAULT_MAX_EVENTS_FILE_BYTES};
use memchr::memchr_iter;
use rayon::prelude::*;
use regex::Regex;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use serde_json::{json, Value};
use std::fmt;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::LazyLock;

static CAPTION_CTRL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\r\n\x00-\x1f\x7f]+").expect("valid CAPTION_CTRL_RE"));
static SRT_CTRL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\x00-\x1f\x7f<>]+").expect("valid SRT_CTRL_RE"));
static SRT_BRACES_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{[^}]*\}").expect("valid SRT_BRACES_RE"));
static SRT_ESCAPES_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\\[nNh]").expect("valid SRT_ESCAPES_RE"));
static WS_RUN_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").expect("valid WS_RUN_RE"));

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

struct OptStrVisitor;

impl<'de> Visitor<'de> for OptStrVisitor {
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

fn de_opt_str<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    d.deserialize_any(OptStrVisitor)
}

struct OptBoolVisitor;

impl<'de> Visitor<'de> for OptBoolVisitor {
    type Value = Option<bool>;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("optional bool")
    }
    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
        Ok(Some(v))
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
    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(None)
    }
}

fn de_opt_bool<'de, D: Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    d.deserialize_any(OptBoolVisitor)
}

struct SubNumVisitor;

impl<'de> Visitor<'de> for SubNumVisitor {
    type Value = Option<f64>;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("JS Number()-coercible value")
    }
    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(Some(0.0))
    }
    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
        Ok(Some(if v { 1.0 } else { 0.0 }))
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
    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
        let t = v.trim();
        if t.is_empty() {
            Ok(Some(0.0))
        } else {
            Ok(t.parse::<f64>().ok().filter(|n| n.is_finite()))
        }
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut count = 0usize;
        let mut first = None;
        while let Some(elem) = seq.next_element::<SubNum>()? {
            if count == 0 {
                first = elem.0;
            }
            count += 1;
        }
        if count == 0 {
            Ok(Some(0.0))
        } else if count == 1 {
            Ok(first)
        } else {
            Ok(None)
        }
    }
    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(None)
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct SubNum(Option<f64>);

impl<'de> Deserialize<'de> for SubNum {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(SubNumVisitor).map(SubNum)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct SubUser {
    #[serde(deserialize_with = "de_opt_str")]
    unique_id: Option<String>,
    #[serde(deserialize_with = "de_opt_str")]
    nickname: Option<String>,
}

struct OptSubUserVisitor;

impl<'de> Visitor<'de> for OptSubUserVisitor {
    type Value = Option<SubUser>;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("optional SubUser")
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
        SubUser::deserialize(de::value::MapAccessDeserializer::new(map)).map(Some)
    }
}

fn de_opt_sub_user<'de, D: Deserializer<'de>>(d: D) -> Result<Option<SubUser>, D::Error> {
    d.deserialize_any(OptSubUserVisitor)
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct SubEvent {
    #[serde(rename = "type", deserialize_with = "de_opt_str")]
    ev_type: Option<String>,
    ts: SubNum,
    #[serde(deserialize_with = "de_opt_str")]
    text: Option<String>,
    #[serde(deserialize_with = "de_opt_bool")]
    definite: Option<bool>,
    duration_ms: SubNum,
    #[serde(deserialize_with = "de_opt_str")]
    comment: Option<String>,
    #[serde(deserialize_with = "de_opt_sub_user")]
    user: Option<SubUser>,
}

fn read_sub_events_sorted(path: &Path, max_bytes: u64) -> Result<Vec<SubEvent>, String> {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("stat events file failed: {e}")),
    };
    let size = meta.len();
    if size > max_bytes {
        return Err(format!("events file exceeds safety limit ({max_bytes} bytes)"));
    }

    let mut out = if size >= 256 * 1024 {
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
        ranges
            .par_iter()
            .filter_map(|&(s, e)| {
                let slice = trim_ascii_ws(&raw[s..e]);
                if slice.is_empty() || slice[0] != b'{' {
                    return None;
                }
                serde_json::from_slice::<SubEvent>(slice).ok()
            })
            .collect()
    } else {
        let file = match File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(format!("open events file failed: {e}")),
        };
        let mut vec_out = Vec::with_capacity((size as usize / 160).min(1_000_000));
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
            let slice = trim_ascii_ws(&line_buf);
            if slice.is_empty() || slice[0] != b'{' {
                continue;
            }
            if let Ok(ev) = serde_json::from_slice::<SubEvent>(slice) {
                vec_out.push(ev);
            }
        }
        vec_out
    };

    out.sort_by(|a, b| {
        let ta = a.ts.0.filter(|v| v.is_finite() && *v != 0.0).unwrap_or(0.0);
        let tb = b.ts.0.filter(|v| v.is_finite() && *v != 0.0).unwrap_or(0.0);
        ta.total_cmp(&tb)
    });
    Ok(out)
}

fn format_subtitle_ts(total_sec: f64, sep: char) -> String {
    let safe = if total_sec.is_finite() {
        total_sec.max(0.0)
    } else {
        0.0
    };
    let total_ms = js_round(safe * 1000.0) as u64;
    let ms = total_ms % 1000;
    let total_whole = total_ms / 1000;
    let s = total_whole % 60;
    let m = (total_whole / 60) % 60;
    let h = total_whole / 3600;
    format!("{h:02}:{m:02}:{s:02}{sep}{ms:03}")
}

fn format_ass_ts(total_sec: f64) -> String {
    let safe = if total_sec.is_finite() {
        total_sec.max(0.0)
    } else {
        0.0
    };
    let total_cs = js_round(safe * 100.0) as u64;
    let cs = total_cs % 100;
    let total_whole = total_cs / 100;
    let s = total_whole % 60;
    let m = (total_whole / 60) % 60;
    let h = total_whole / 3600;
    format!("{h}:{m:02}:{s:02}.{cs:02}")
}

fn escape_ass_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '{' => out.push_str("\\{"),
            '}' => out.push_str("\\}"),
            '\r' | '\n' => out.push(' '),
            _ => out.push(ch),
        }
    }
    out
}

fn fmt_clip_srt_time(sec: f64) -> String {
    let s = sec.max(0.0);
    let total_whole = s.floor() as u64;
    let hh = total_whole / 3600;
    let mm = (total_whole % 3600) / 60;
    let ss = total_whole % 60;
    let ms = ((s % 1.0) * 1000.0).floor() as u64;
    format!("{hh:02}:{mm:02}:{ss:02},{ms:03}")
}

fn sanitize_srt_text(raw: &str, max_len: usize) -> String {
    let s1 = raw.replace("-->", " ");
    let s2 = SRT_CTRL_RE.replace_all(&s1, " ");
    let s3 = SRT_BRACES_RE.replace_all(&s2, " ");
    let s4 = s3.replace(['{', '}'], " ");
    let s5 = SRT_ESCAPES_RE.replace_all(&s4, " ");
    let s6 = WS_RUN_RE.replace_all(&s5, " ");
    let trimmed = s6.trim();
    utf16_slice(trimmed, max_len).to_string()
}

struct Cue {
    start_sec: f64,
    end_sec: f64,
    text: String,
}

fn build_clip_window_srt(
    events: &[SubEvent],
    start_ms: f64,
    window_start_sec: f64,
    window_dur_sec: f64,
) -> Value {
    if !start_ms.is_finite() || start_ms <= 0.0 || !window_dur_sec.is_finite() || window_dur_sec <= 0.0
    {
        return json!({ "content": "", "count": 0 });
    }
    let win_start_ms = start_ms + window_start_sec * 1000.0;
    let win_end_ms = win_start_ms + window_dur_sec * 1000.0;

    let mut items: Vec<(f64, f64, String)> = Vec::new();
    let captions: Vec<&SubEvent> = events
        .iter()
        .filter(|ev| {
            ev.ev_type.as_deref() == Some("caption")
                && ev.text.as_deref().is_some_and(|t| !t.is_empty())
                && ev.ts.0.is_some_and(|t| t >= win_start_ms && t <= win_end_ms)
        })
        .collect();

    if !captions.is_empty() {
        for ev in captions {
            let ts = ev.ts.0.unwrap_or(0.0);
            let raw_dur = ev.duration_ms.0.filter(|&d| d != 0.0).unwrap_or(2500.0);
            let d = (raw_dur / 1000.0).clamp(1.5, 4.0);
            let text = sanitize_srt_text(ev.text.as_deref().unwrap_or(""), 100);
            if !text.is_empty() {
                items.push(((ts - win_start_ms) / 1000.0, d, text));
            }
        }
    } else {
        for ev in events
            .iter()
            .filter(|ev| {
                ev.ev_type.as_deref() == Some("chat")
                    && ev.comment.as_deref().is_some_and(|c| !c.is_empty())
                    && ev.ts.0.is_some_and(|t| t >= win_start_ms && t <= win_end_ms)
            })
            .take(40)
        {
            let ts = ev.ts.0.unwrap_or(0.0);
            let raw_user = ev
                .user
                .as_ref()
                .and_then(|u| {
                    u.nickname
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .or(u.unique_id.as_deref().filter(|s| !s.is_empty()))
                })
                .unwrap_or("");
            let u = sanitize_srt_text(raw_user, 40);
            let msg = sanitize_srt_text(ev.comment.as_deref().unwrap_or(""), 80);
            let text = if !u.is_empty() {
                format!("{u}: {msg}")
            } else {
                msg
            };
            if !text.is_empty() {
                items.push(((ts - win_start_ms) / 1000.0, 2.5, text));
            }
        }
    }

    if items.is_empty() {
        return json!({ "content": "", "count": 0 });
    }

    let mut lines: Vec<String> = Vec::with_capacity(items.len());
    for i in 0..items.len() {
        let (t, d, ref text) = items[i];
        let next_start = if i + 1 < items.len() {
            items[i + 1].0
        } else {
            window_dur_sec
        };
        let end_t = window_dur_sec.min((t + 0.8).max((t + d).min(next_start - 0.05)));
        if end_t <= t {
            continue;
        }
        lines.push(format!(
            "{}\n{} --> {}\n{}\n",
            lines.len() + 1,
            fmt_clip_srt_time(t),
            fmt_clip_srt_time(end_t),
            text
        ));
    }
    let count = lines.len();
    let content = if count > 0 { lines.join("\n") } else { String::new() };
    json!({ "content": content, "count": count })
}

#[derive(Debug, Clone)]
pub struct BuildSubtitlesOpts {
    pub start_ms: Option<f64>,
    pub format: String,
    pub window_start_sec: Option<f64>,
    pub window_dur_sec: Option<f64>,
    pub max_bytes: u64,
}

pub fn build_subtitles_from_file(path: &Path, opts: BuildSubtitlesOpts) -> Result<Value, String> {
    let max_bytes = if opts.max_bytes > 0 {
        opts.max_bytes
    } else {
        DEFAULT_MAX_EVENTS_FILE_BYTES
    };
    let events = read_sub_events_sorted(path, max_bytes)?;
    if events.is_empty() {
        return Ok(json!({ "content": "", "count": 0 }));
    }

    if let (Some(win_start), Some(win_dur)) = (opts.window_start_sec, opts.window_dur_sec) {
        let s_ms = opts.start_ms.unwrap_or(0.0);
        return Ok(build_clip_window_srt(&events, s_ms, win_start, win_dur));
    }

    let all_captions: Vec<&SubEvent> = events
        .iter()
        .filter(|ev| {
            ev.ev_type.as_deref() == Some("caption")
                && ev.text.as_deref().is_some_and(|t| !t.trim().is_empty())
                && ev.ts.0.is_some()
        })
        .collect();
    if all_captions.is_empty() {
        return Ok(json!({ "content": "", "count": 0 }));
    }

    let has_definite = all_captions.iter().any(|ev| ev.definite == Some(true));
    let source: Vec<&SubEvent> = if has_definite {
        all_captions
            .into_iter()
            .filter(|ev| ev.definite == Some(true))
            .collect()
    } else {
        all_captions
    };

    let mut base_start_ms = opts
        .start_ms
        .filter(|s| s.is_finite() && *s > 0.0)
        .unwrap_or(f64::NAN);
    if !base_start_ms.is_finite() {
        let mut min_ts = f64::INFINITY;
        for ev in &events {
            if let Some(t) = ev.ts.0 {
                if t.is_finite() && t > 0.0 && t < min_ts {
                    min_ts = t;
                }
            }
        }
        base_start_ms = min_ts;
    }
    if !base_start_ms.is_finite() {
        return Ok(json!({ "content": "", "count": 0 }));
    }

    let mut cues: Vec<Cue> = Vec::with_capacity(source.len());
    let mut prev_text = String::new();
    let mut prev_start_sec = -999.0_f64;

    for ev in source {
        let raw_text = ev.text.as_deref().unwrap_or("");
        let replaced_ctrl = CAPTION_CTRL_RE.replace_all(raw_text, " ");
        let replaced_arrow = replaced_ctrl.replace("-->", "->");
        let clean = utf16_slice(replaced_arrow.trim(), 240).to_string();
        if clean.is_empty() {
            continue;
        }
        let ts_val = ev.ts.0.unwrap_or(0.0);
        let start_sec = ((ts_val - base_start_ms) / 1000.0).max(0.0);
        let norm = clean.to_lowercase();
        if norm == prev_text && (start_sec - prev_start_sec) < 1.5 {
            continue;
        }
        prev_text = norm;
        prev_start_sec = start_sec;

        let raw_dur = ev.duration_ms.0.filter(|&d| d > 0.0).unwrap_or(3000.0);
        let dur_sec = (raw_dur / 1000.0).clamp(1.5, 8.0);
        cues.push(Cue {
            start_sec,
            end_sec: start_sec + dur_sec,
            text: clean,
        });
    }

    if cues.is_empty() {
        return Ok(json!({ "content": "", "count": 0 }));
    }

    for i in 0..cues.len().saturating_sub(1) {
        let next_start = cues[i + 1].start_sec;
        if cues[i].end_sec > next_start {
            cues[i].end_sec = (cues[i].start_sec + 0.4).max(next_start - 0.05);
        }
    }

    let fmt_lower = opts.format.to_ascii_lowercase();
    let count = cues.len();
    if fmt_lower == "ass" {
        let mut lines = vec![
            "[Script Info]".to_string(),
            "ScriptType: v4.00+".to_string(),
            "PlayResX: 1280".to_string(),
            "PlayResY: 720".to_string(),
            "WrapStyle: 0".to_string(),
            String::new(),
            "[V4+ Styles]".to_string(),
            "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding".to_string(),
            "Style: Default,Arial,36,&H00FFFFFF,&H000000FF,&H00000000,&H64000000,0,0,0,0,100,100,0,0,1,2,1,2,20,20,24,1".to_string(),
            String::new(),
            "[Events]".to_string(),
            "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text".to_string(),
        ];
        for c in &cues {
            lines.push(format!(
                "Dialogue: 0,{},{},Default,,0,0,0,,{}",
                format_ass_ts(c.start_sec),
                format_ass_ts(c.end_sec),
                escape_ass_text(&c.text)
            ));
        }
        lines.push(String::new());
        return Ok(json!({ "content": lines.join("\n"), "count": count }));
    }

    let is_srt = fmt_lower == "srt";
    let sep = if is_srt { ',' } else { '.' };
    let mut lines: Vec<String> = if is_srt {
        Vec::with_capacity(count * 4)
    } else {
        vec!["WEBVTT".to_string(), String::new()]
    };
    for (idx, c) in cues.iter().enumerate() {
        if is_srt {
            lines.push((idx + 1).to_string());
        }
        lines.push(format!(
            "{} --> {}",
            format_subtitle_ts(c.start_sec, sep),
            format_subtitle_ts(c.end_sec, sep)
        ));
        lines.push(c.text.clone());
        lines.push(String::new());
    }

    Ok(json!({ "content": lines.join("\n"), "count": count }))
}
