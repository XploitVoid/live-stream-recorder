// native/tlr-core/src/analytics.rs — Gift economy, word frequency, and O(n) spam score (no backreferences).

use crate::events::{
    js_round, non_empty_str, read_events, round1, utf16_len, DEFAULT_MAX_EVENTS_FILE_BYTES,
};
use ahash::{AHashMap, AHashSet, RandomState};
use indexmap::IndexMap;
use rayon::prelude::*;
use regex::Regex;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::LazyLock;

const HEATMAP_BUCKET_SEC: f64 = 30.0;
const MAX_ANALYTICS_DUR_SEC: f64 = 24.0 * 3600.0;
const MAX_HEATMAP_BUCKETS: usize = 2_880; // Math.ceil(86400 / 30)

const MIN_WORD_LEN: usize = 2;
const MAX_PHRASES: usize = 50;

#[inline]
fn is_word_delimiter(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            ',' | '!'
                | '?'
                | '.'
                | ';'
                | ':'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '"'
                | '\''
                | '`'
                | '~'
                | '@'
                | '#'
                | '$'
                | '%'
                | '^'
                | '&'
                | '*'
                | '+'
                | '='
                | '|'
                | '\\'
                | '/'
                | '<'
                | '>'
        )
}

static URL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)https?://").expect("valid URL_RE"));

static CTA_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?-u:\b)(follow|subscribe|check|click|link|bio)(?-u:\b)").expect("valid CTA_RE")
});

static STOP_WORDS: LazyLock<AHashSet<&'static str>> = LazyLock::new(|| {
    [
        // English
        "the", "a", "an", "is", "are", "was", "were", "be", "been", "being", "have", "has",
        "had", "do", "does", "did", "will", "would", "could", "should", "may", "might", "shall",
        "can", "need", "dare", "ought", "used", "to", "of", "in", "for", "on", "with", "at", "by",
        "from", "as", "into", "through", "during", "before", "after", "above", "below", "between",
        "out", "off", "over", "under", "again", "further", "then", "once", "here", "there", "when",
        "where", "why", "how", "all", "each", "every", "both", "few", "more", "most", "other",
        "some", "such", "no", "nor", "not", "only", "own", "same", "so", "than", "too", "very",
        "just", "because", "but", "and", "or", "if", "while", "about", "up", "it", "its", "he",
        "she", "they", "we", "you", "i", "me", "my", "your", "his", "her", "our", "their", "this",
        "that", "these", "those", "what", "which", "who", "whom", "am", "im", "dont", "cant",
        "wont", // Thai common particles/stop words
        "ครับ", "ค่ะ", "คะ", "นะ", "จ้า", "จ๊ะ", "ๆ", "ก็", "แล้ว", "ด้วย", "ที่", "ของ", "ใน",
        "จะ", "ได้", "ไม่", "มี", "เป็น", "ให้", "กับ", "อยู่", "คือ", "แต่", "หรือ", "ถ้า", "เลย",
        "มาก", "ดี", "ไป", "มา", "อัน", "ว่า", "กัน", "เอา", "ทำ", "อะ", "เนี่ย", "นะคะ",
        "นะครับ", "จ้ะ", "ฮะ", "ฮ่ะ", "อ่ะ", "เหรอ", "หรอ", "ป่ะ", "มั้ย", "ไหม", "บ้าง",
        "ด้วยนะ", "สิ", "ซิ", "เถอะ", "ละ", "ล่ะ", "น่ะ", // Common chat noise
        "haha", "lol", "lmao", "omg", "wow", "yes", "no", "ok", "okay", "555", "5555", "55555",
        "hahaha", "hihi", "kk", "gg",
    ]
    .into_iter()
    .collect()
});

struct GiftBreakdownEntry<'a> {
    name: &'a str,
    count: f64,
    diamonds: f64,
}

type WordChunkPartial = (u64, AHashMap<String, (u64, u64)>);

#[inline]
fn to_lowercase_into(src: &str, buf: &mut String) {
    buf.clear();
    if src.is_ascii() {
        buf.push_str(src);
        buf.make_ascii_lowercase();
    } else {
        for ch in src.chars() {
            for lc in ch.to_lowercase() {
                buf.push(lc);
            }
        }
    }
}

pub fn build_gift_economy(
    events_file: &Path,
    recording_name: &str,
    start_ms: f64,
    max_bytes: Option<u64>,
) -> Result<Value, String> {
    let max_b = max_bytes.unwrap_or(DEFAULT_MAX_EVENTS_FILE_BYTES);
    let events = read_events(events_file, true, max_b)?;
    if events.is_empty() {
        return Ok(json!({ "ok": false, "error": "no events" }));
    }

    let last_ts = events
        .iter()
        .rev()
        .find_map(|e| e.ts.filter(|&t| t.is_finite()))
        .unwrap_or(start_ms);

    let raw_dur_sec = (last_ts - start_ms) / 1000.0;
    let duration_sec = (if raw_dur_sec.is_finite() {
        raw_dur_sec
    } else {
        60.0
    })
    .clamp(60.0, MAX_ANALYTICS_DUR_SEC);

    let bucket_count =
        ((duration_sec / HEATMAP_BUCKET_SEC).ceil() as usize).clamp(1, MAX_HEATMAP_BUCKETS);

    let mut gift_buckets = vec![0.0f64; bucket_count];
    let mut chat_buckets = vec![0u64; bucket_count];
    let mut total_diamonds = 0.0f64;
    let mut total_gifts = 0.0f64;
    let mut peak_diamond_bucket = 0usize;
    let mut peak_diamond_value = 0.0f64;
    let mut gift_breakdown: IndexMap<&str, GiftBreakdownEntry, RandomState> = IndexMap::default();

    for ev in events.iter() {
        let Some(ts) = ev.ts else {
            continue;
        };
        if !ts.is_finite() {
            continue;
        }
        let t_sec = (ts - start_ms) / 1000.0;
        let raw_idx = (t_sec / HEATMAP_BUCKET_SEC).floor() as isize;
        let clamped_idx =
            if raw_idx == bucket_count as isize && t_sec <= duration_sec + 0.001 {
                (bucket_count - 1) as isize
            } else {
                raw_idx
            };
        let idx: Option<usize> =
            if t_sec >= -5.0 && clamped_idx < bucket_count as isize {
                Some(clamped_idx.max(0) as usize)
            } else {
                None
            };

        let ty = ev.type_str();
        if ty == "chat" {
            if let Some(i) = idx {
                chat_buckets[i] += 1;
            }
        } else if ty == "gift" {
            let cnt = ev.repeat_count.non_neg(1.0).max(1.0);
            let diamonds = ev.diamond_count.non_neg(0.0) * cnt;
            if let Some(i) = idx {
                gift_buckets[i] += diamonds;
                if gift_buckets[i] > peak_diamond_value {
                    peak_diamond_value = gift_buckets[i];
                    peak_diamond_bucket = i;
                }
            }
            total_diamonds += diamonds;
            total_gifts += cnt;

            let name = non_empty_str(ev.gift_name.as_deref()).unwrap_or("unknown");
            let cur = gift_breakdown.entry(name).or_insert(GiftBreakdownEntry {
                name,
                count: 0.0,
                diamonds: 0.0,
            });
            cur.count += cnt;
            cur.diamonds += diamonds;
        }
    }

    let avg_diamond_per_min = if duration_sec > 0.0 {
        round1(total_diamonds / (duration_sec / 60.0))
    } else {
        0.0
    };

    let mut breakdown_vec: Vec<GiftBreakdownEntry> = gift_breakdown.into_values().collect();
    breakdown_vec.sort_by(|a, b| b.diamonds.total_cmp(&a.diamonds));
    let top_breakdown: Vec<Value> = breakdown_vec
        .into_iter()
        .take(15)
        .map(|g| {
            json!({
                "name": g.name,
                "count": g.count,
                "diamonds": g.diamonds,
            })
        })
        .collect();

    Ok(json!({
        "ok": true,
        "recording": recording_name,
        "durationSec": js_round(duration_sec),
        "bucketSec": HEATMAP_BUCKET_SEC,
        "giftHeatmap": gift_buckets,
        "chatHeatmap": chat_buckets,
        "totals": {
            "diamonds": total_diamonds,
            "gifts": total_gifts,
            "avgDiamondPerMin": avg_diamond_per_min,
            "peakMomentSec": (peak_diamond_bucket as f64) * HEATMAP_BUCKET_SEC,
            "peakDiamonds": peak_diamond_value,
        },
        "giftBreakdown": top_breakdown,
    }))
}

pub fn build_word_frequency(
    events_file: &Path,
    recording_name: &str,
    max_bytes: Option<u64>,
) -> Result<Value, String> {
    let max_b = max_bytes.unwrap_or(DEFAULT_MAX_EVENTS_FILE_BYTES);
    let events = read_events(events_file, true, max_b)?;

    let (total_messages, entries): (u64, Vec<(String, u64)>) = if events.len() >= 4000 {
        const CHUNK_SIZE: usize = 4096;
        let partials: Vec<WordChunkPartial> = events
            .par_chunks(CHUNK_SIZE)
            .enumerate()
            .map(|(chunk_idx, chunk)| {
                let mut local_map: AHashMap<String, (u64, u64)> = AHashMap::new();
                let mut local_msgs = 0u64;
                let mut lower_buf = String::with_capacity(256);
                let mut seen_ranges: Vec<(usize, usize)> = Vec::with_capacity(16);
                let base_ev = (chunk_idx * CHUNK_SIZE) as u64;
                for (local_idx, ev) in chunk.iter().enumerate() {
                    if ev.type_str() != "chat" {
                        continue;
                    }
                    let Some(raw_comment) = ev.comment.as_deref() else {
                        continue;
                    };
                    if raw_comment.is_empty() {
                        continue;
                    }
                    local_msgs += 1;
                    to_lowercase_into(raw_comment, &mut lower_buf);
                    let trimmed = lower_buf.trim();
                    let base_ptr = lower_buf.as_ptr() as usize;
                    let ev_order = (base_ev + local_idx as u64) << 16;

                    seen_ranges.clear();
                    for (word_pos, w) in trimmed.split(is_word_delimiter).enumerate() {
                        if utf16_len(w) < MIN_WORD_LEN || STOP_WORDS.contains(w) {
                            continue;
                        }
                        if seen_ranges
                            .iter()
                            .any(|&(s, e)| &lower_buf[s..e] == w)
                        {
                            continue;
                        }
                        let start_off = (w.as_ptr() as usize) - base_ptr;
                        seen_ranges.push((start_off, start_off + w.len()));
                        let order_key = ev_order | (word_pos as u64).min(0xFFFF);
                        if let Some(e) = local_map.get_mut(w) {
                            e.0 += 1;
                            if order_key < e.1 {
                                e.1 = order_key;
                            }
                        } else {
                            local_map.insert(w.to_string(), (1, order_key));
                        }
                    }
                }
                (local_msgs, local_map)
            })
            .collect();

        let mut merged: AHashMap<String, (u64, u64)> = AHashMap::new();
        let mut total_msgs = 0u64;
        for (msgs, map) in partials {
            total_msgs += msgs;
            for (word, (cnt, order_key)) in map {
                merged
                    .entry(word)
                    .and_modify(|e| {
                        e.0 += cnt;
                        if order_key < e.1 {
                            e.1 = order_key;
                        }
                    })
                    .or_insert((cnt, order_key));
            }
        }

        let mut ranked: Vec<(String, u64, u64)> = merged
            .into_iter()
            .filter(|(_, (cnt, _))| *cnt >= 2)
            .map(|(w, (cnt, ord))| (w, cnt, ord))
            .collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.2.cmp(&b.2)));
        let list = ranked.into_iter().map(|(w, cnt, _)| (w, cnt)).collect();
        (total_msgs, list)
    } else {
        let mut word_counts: IndexMap<String, u64, RandomState> = IndexMap::default();
        let mut total_msgs = 0u64;
        let mut lower_buf = String::with_capacity(256);
        let mut seen_ranges: Vec<(usize, usize)> = Vec::with_capacity(16);

        for ev in events.iter() {
            if ev.type_str() != "chat" {
                continue;
            }
            let Some(raw_comment) = ev.comment.as_deref() else {
                continue;
            };
            if raw_comment.is_empty() {
                continue;
            }
            total_msgs += 1;
            to_lowercase_into(raw_comment, &mut lower_buf);
            let trimmed = lower_buf.trim();
            let base_ptr = lower_buf.as_ptr() as usize;

            seen_ranges.clear();
            for w in trimmed.split(is_word_delimiter) {
                if utf16_len(w) < MIN_WORD_LEN || STOP_WORDS.contains(w) {
                    continue;
                }
                if seen_ranges
                    .iter()
                    .any(|&(s, e)| &lower_buf[s..e] == w)
                {
                    continue;
                }
                let start_off = (w.as_ptr() as usize) - base_ptr;
                seen_ranges.push((start_off, start_off + w.len()));
                if let Some(cnt) = word_counts.get_mut(w) {
                    *cnt += 1;
                } else {
                    word_counts.insert(w.to_string(), 1);
                }
            }
        }

        let mut list: Vec<(String, u64)> = word_counts
            .into_iter()
            .filter(|(_, count)| *count >= 2)
            .collect();
        list.sort_by_key(|a| std::cmp::Reverse(a.1));
        (total_msgs, list)
    };
    let phrases: Vec<Value> = entries
        .into_iter()
        .take(MAX_PHRASES)
        .map(|(word, count)| {
            let pct = if total_messages > 0 {
                js_round(((count as f64) / (total_messages as f64)) * 1000.0) / 10.0
            } else {
                0.0
            };
            json!({
                "word": word,
                "count": count,
                "pct": pct,
            })
        })
        .collect();

    Ok(json!({
        "ok": true,
        "recording": recording_name,
        "totalMessages": total_messages,
        "phrases": phrases,
    }))
}

#[inline]
fn is_js_line_terminator(unit: u16) -> bool {
    matches!(unit, 0x000A | 0x000D | 0x2028 | 0x2029)
}

#[inline]
fn is_emoji_scalar(c: char) -> bool {
    let cp = c as u32;
    matches!(
        cp,
        0x1F600..=0x1F64F
            | 0x1F300..=0x1F5FF
            | 0x1F680..=0x1F6FF
            | 0x1F1E0..=0x1F1FF
            | 0x2600..=0x26FF
            | 0x2700..=0x27BF
            | 0xFE00..=0xFE0F
            | 0x1F900..=0x1F9FF
            | 0x1FA00..=0x1FA6F
            | 0x1FA70..=0x1FAFF
    )
}

/// O(n) spam score matching `lib/analytics.js:spamScore` without regex backreferences.
pub fn spam_score(comment: &str) -> u32 {
    let text = comment.trim();
    if text.is_empty() {
        return 0;
    }

    let utf16_units: Vec<u16> = text.encode_utf16().collect();
    let len = utf16_units.len();
    let mut score = 0u32;

    // 1. Very short repetitive messages: len <= 3 && /^(.)\1+$/.test(text)
    if (2..=3).contains(&len) {
        let first = utf16_units[0];
        if !is_js_line_terminator(first) && utf16_units.iter().all(|&u| u == first) {
            score += 40;
        }
    }

    // 2. Excessive emoji ratio (>70% emoji characters)
    let mut emoji_count = 0usize;
    let mut char_count = 0usize;
    for ch in text.chars() {
        char_count += 1;
        if is_emoji_scalar(ch) {
            emoji_count += 1;
        }
    }
    let emoji_ratio = (emoji_count as f64) / (char_count.max(1) as f64);
    if emoji_ratio > 0.7 && len > 4 {
        score += 30;
    }

    // 3. Repeated characters: /(.)\1{5,}/.test(text) (6+ consecutive identical non-line-terminator UTF-16 units)
    let mut run = 0usize;
    let mut prev_u = 0u16;
    let mut has_long_repeat = false;
    for &u in &utf16_units {
        if is_js_line_terminator(u) {
            run = 0;
            continue;
        }
        if run > 0 && u == prev_u {
            run += 1;
            if run >= 6 {
                has_long_repeat = true;
                break;
            }
        } else {
            prev_u = u;
            run = 1;
        }
    }
    if has_long_repeat {
        score += 25;
    }

    // 4. All caps (English) and long
    if len > 10 && text == text.to_uppercase() && text.bytes().any(|b| b.is_ascii_uppercase()) {
        score += 15;
    }

    // 5. Looks like a bot link
    let has_url = URL_RE.is_match(text);
    if has_url {
        score += 50;
        if CTA_RE.is_match(text) {
            score += 30;
        }
    }

    // 6. Repeated word pattern (e.g. "hi hi hi hi")
    let mut word_count = 0usize;
    let mut unique_words: AHashSet<String> = AHashSet::new();
    for w in text.split_whitespace() {
        word_count += 1;
        unique_words.insert(w.to_lowercase());
    }
    if word_count >= 4 && unique_words.len() <= 2 {
        score += 35;
    }

    score.min(100)
}
