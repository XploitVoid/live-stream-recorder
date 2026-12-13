// native/tlr-core/src/highlights.rs — Exact Rust port of lib/highlights/scoring.js + analyzer.js scoring loop.

use crate::events::{
    non_empty_str, read_events, round1, utf16_len, utf16_slice, Event,
    DEFAULT_MAX_EVENTS_FILE_BYTES,
};
use ahash::{AHashMap, AHashSet, RandomState};
use aho_corasick::{AhoCorasick, AhoCorasickBuilder, MatchKind};
use indexmap::IndexMap;
use memchr::memchr;
use rayon::prelude::*;
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

const BUCKET_SEC: f64 = 5.0;
const CONTEXT_RADIUS_BUCKETS: usize = 24;
const EXCLUDE_RADIUS_BUCKETS: usize = 2;
const SPIKE_RATIO: f64 = 2.0;
const ABSOLUTE_FLOOR: f64 = 3.0;
const MIN_BUCKET_EVENTS: usize = 2;
const MERGE_GAP_SEC: f64 = 18.0;
const MIN_CLIP_SEC: f64 = 15.0;
const MAX_CLIP_SEC: f64 = 90.0;
const MAX_HIGHLIGHTS: usize = 30;
const FALLBACK_TOP_N: usize = 5;

const MAX_ANALYSIS_DUR_SEC: f64 = 24.0 * 3600.0;
const MAX_ANALYSIS_BUCKETS: usize = 17_280; // Math.ceil(86400 / 5)

const W_CHAT: f64 = 1.0;
const W_GIFT_BASE: f64 = 8.0;
const W_DIAMOND: f64 = 0.5;
const W_LIKE: f64 = 0.1;
const W_FOLLOW: f64 = 3.0;
const W_SHARE: f64 = 2.0;
const W_SUBSCRIBE: f64 = 20.0;
const W_ENVELOPE: f64 = 15.0;
const W_QUESTION: f64 = 2.0;
const W_CLIP_CALLOUT: f64 = 3.0;
const W_REACTION_BONUS: f64 = 0.6;
const W_EMPHASIS_BONUS: f64 = 0.25;

const PK_PRE_PAD_SEC: f64 = 5.0;
const PK_POST_PAD_SEC: f64 = 8.0;
const PK_MIN_DUR_SEC: f64 = 30.0;
const PK_MAX_DUR_SEC: f64 = 240.0;

#[derive(Clone, Copy)]
struct SensitivityPreset {
    name: &'static str,
    spike_ratio: f64,
    z_threshold: f64,
    absolute_floor: f64,
    min_events: usize,
    audio_db_delta: f64,
    audio_z: f64,
}

const PRESET_STRICT: SensitivityPreset = SensitivityPreset {
    name: "strict",
    spike_ratio: 2.6,
    z_threshold: 3.2,
    absolute_floor: 5.0,
    min_events: 3,
    audio_db_delta: 7.5,
    audio_z: 3.0,
};

const PRESET_BALANCED: SensitivityPreset = SensitivityPreset {
    name: "balanced",
    spike_ratio: SPIKE_RATIO,
    z_threshold: 2.1,
    absolute_floor: ABSOLUTE_FLOOR,
    min_events: MIN_BUCKET_EVENTS,
    audio_db_delta: 5.5,
    audio_z: 2.3,
};

const PRESET_SENSITIVE: SensitivityPreset = SensitivityPreset {
    name: "sensitive",
    spike_ratio: 1.55,
    z_threshold: 1.4,
    absolute_floor: 2.5,
    min_events: MIN_BUCKET_EVENTS,
    audio_db_delta: 4.0,
    audio_z: 1.7,
};

fn get_preset(name: Option<&str>) -> SensitivityPreset {
    match name {
        Some("strict") => PRESET_STRICT,
        Some("sensitive") => PRESET_SENSITIVE,
        _ => PRESET_BALANCED,
    }
}

static KNOWN_BOTS: &[&str] = &[
    "nightbot",
    "streamelements",
    "moobot",
    "fossabot",
    "streamlabs",
    "kickbot",
    "botrix",
    "wizebot",
    "sery_bot",
];

static BOT_CMD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^![a-z0-9_]+").expect("valid BOT_CMD_RE"));

static REACTION_FUNNY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?iu)(555+|ฮ่า+|ก๊าก|ขำ|ลั่น|ปั่น|ฮา+|lmao|lmfao|rofl|kekw|lulw?|omegalul|icant|pepelaugh|(?-u:\b)xd+(?-u:\b)|[😂🤣💀])")
        .expect("valid REACTION_FUNNY")
});

static REACTION_HYPE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?iu)(โหด|ตึง|สุดยอด|เทพ|ปัง|จีจี|ชนะแล้ว|เก่งมาก|(?-u:\b)pog(?:gers|champ)?(?-u:\b)|(?-u:\b)clutch(?-u:\b)|(?-u:\b)insane(?-u:\b)|(?-u:\b)goat(?-u:\b)|let'?s\s*go|(?-u:\b)gg(?-u:\b)|(?-u:\b)ez(?-u:\b)|(?-u:\b)holy(?-u:\b)|[🔥🐐👑⚡🎉💪])")
        .expect("valid REACTION_HYPE")
});

static REACTION_SHOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?iu)(เห้ย|เฮ้ย|ช็อก|ว้าย|อ้าว|จริงดิ|ไม่จริง|ฉิบหาย|ชิบหาย|บ้าไปแล้ว|(?-u:\b)wtf(?-u:\b)|(?-u:\b)omg(?-u:\b)|no\s*way|bro\s+what|(?-u:\b)bruh(?-u:\b)|[😱🤯😳])")
        .expect("valid REACTION_SHOCK")
});

static REACTION_LOVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?iu)(น่ารัก|ซึ้ง|ร้องไห้|รักมาก|สวยมาก|หล่อมาก|(?-u:\b)aww+(?-u:\b)|(?-u:\b)wholesome(?-u:\b)|peepolove|biblethump|[❤️🥺💖])")
        .expect("valid REACTION_LOVE")
});

static CLIP_CALLOUT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?iu)(clip\s*(?:it|that|this)|(?-u:\b)clipped(?-u:\b)|ตัดคลิป|เก็บคลิป|ไฮไลท์|(?-u:\b)highlight(?-u:\b))")
        .expect("valid CLIP_CALLOUT_RE")
});

const MASK_FUNNY: u8 = 1 << 0;
const MASK_HYPE: u8 = 1 << 1;
const MASK_SHOCK: u8 = 1 << 2;
const MASK_LOVE: u8 = 1 << 3;
const MASK_CLIP: u8 = 1 << 5;

struct AcPrefilter {
    ac: AhoCorasick,
    masks: Vec<u8>,
}

static AC_PREFILTER: LazyLock<AcPrefilter> = LazyLock::new(|| {
    let entries: &[(&str, u8)] = &[
        // Rule 0: Funny
        ("555", MASK_FUNNY),
        ("ฮ่า", MASK_FUNNY),
        ("ก๊าก", MASK_FUNNY),
        ("ขำ", MASK_FUNNY),
        ("ลั่น", MASK_FUNNY),
        ("ปั่น", MASK_FUNNY),
        ("ฮา", MASK_FUNNY),
        ("lmao", MASK_FUNNY),
        ("lmfao", MASK_FUNNY),
        ("rofl", MASK_FUNNY),
        ("kekw", MASK_FUNNY),
        ("lul", MASK_FUNNY),
        ("omegalul", MASK_FUNNY),
        ("icant", MASK_FUNNY),
        ("pepelaugh", MASK_FUNNY),
        ("xd", MASK_FUNNY),
        ("😂", MASK_FUNNY),
        ("🤣", MASK_FUNNY),
        ("💀", MASK_FUNNY),
        // Rule 1: Hype
        ("โหด", MASK_HYPE),
        ("ตึง", MASK_HYPE),
        ("สุดยอด", MASK_HYPE),
        ("เทพ", MASK_HYPE),
        ("ปัง", MASK_HYPE),
        ("จีจี", MASK_HYPE),
        ("ชนะแล้ว", MASK_HYPE),
        ("เก่งมาก", MASK_HYPE),
        ("pog", MASK_HYPE),
        ("clutch", MASK_HYPE),
        ("insane", MASK_HYPE),
        ("goat", MASK_HYPE),
        ("let", MASK_HYPE),
        ("gg", MASK_HYPE),
        ("ez", MASK_HYPE),
        ("holy", MASK_HYPE),
        ("🔥", MASK_HYPE),
        ("🐐", MASK_HYPE),
        ("👑", MASK_HYPE),
        ("⚡", MASK_HYPE),
        ("🎉", MASK_HYPE),
        ("💪", MASK_HYPE),
        // Rule 2: Shock
        ("เห้ย", MASK_SHOCK),
        ("เฮ้ย", MASK_SHOCK),
        ("ช็อก", MASK_SHOCK),
        ("ว้าย", MASK_SHOCK),
        ("อ้าว", MASK_SHOCK),
        ("จริงดิ", MASK_SHOCK),
        ("ไม่จริง", MASK_SHOCK),
        ("ฉิบหาย", MASK_SHOCK),
        ("ชิบหาย", MASK_SHOCK),
        ("บ้าไปแล้ว", MASK_SHOCK),
        ("wtf", MASK_SHOCK),
        ("omg", MASK_SHOCK),
        ("no", MASK_SHOCK),
        ("bro", MASK_SHOCK),
        ("bruh", MASK_SHOCK),
        ("😱", MASK_SHOCK),
        ("🤯", MASK_SHOCK),
        ("😳", MASK_SHOCK),
        // Rule 3: Love (includes both U+2764 and U+FE0F matching [❤️🥺💖])
        ("น่ารัก", MASK_LOVE),
        ("ซึ้ง", MASK_LOVE),
        ("ร้องไห้", MASK_LOVE),
        ("รักมาก", MASK_LOVE),
        ("สวยมาก", MASK_LOVE),
        ("หล่อมาก", MASK_LOVE),
        ("aww", MASK_LOVE),
        ("wholesome", MASK_LOVE),
        ("peepolove", MASK_LOVE),
        ("biblethump", MASK_LOVE),
        ("\u{2764}", MASK_LOVE),
        ("\u{FE0F}", MASK_LOVE),
        ("🥺", MASK_LOVE),
        ("💖", MASK_LOVE),
        // Rule 5: Clip callout
        ("clip", MASK_CLIP),
        ("ตัดคลิป", MASK_CLIP),
        ("เก็บคลิป", MASK_CLIP),
        ("ไฮไลท์", MASK_CLIP),
        ("highlight", MASK_CLIP),
    ];
    let patterns: Vec<&str> = entries.iter().map(|e| e.0).collect();
    let masks: Vec<u8> = entries.iter().map(|e| e.1).collect();
    let ac = AhoCorasickBuilder::new()
        .ascii_case_insensitive(true)
        .match_kind(MatchKind::Standard)
        .build(patterns)
        .expect("valid AC_PREFILTER");
    AcPrefilter { ac, masks }
});

static ONLY_FIVES_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^5+$").expect("valid ONLY_FIVES_RE"));

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mood {
    Funny,
    Hype,
    Shock,
    Love,
}

impl Mood {
    #[inline]
    fn idx(self) -> usize {
        match self {
            Mood::Funny => 0,
            Mood::Hype => 1,
            Mood::Shock => 2,
            Mood::Love => 3,
        }
    }

    #[inline]
    fn as_str(self) -> &'static str {
        match self {
            Mood::Funny => "funny",
            Mood::Hype => "hype",
            Mood::Shock => "shock",
            Mood::Love => "love",
        }
    }
}

#[derive(Clone)]
struct Reaction {
    mood: Option<Mood>,
    clip_callout: bool,
    emphasis: bool,
    tokens: Vec<String>,
}

#[inline]
fn is_known_bot_name(s: &str) -> bool {
    let trimmed = s.trim();
    !trimmed.is_empty() && KNOWN_BOTS.iter().any(|b| b.eq_ignore_ascii_case(trimmed))
}

pub(crate) fn is_bot_or_command_parts(
    ev_type: &str,
    comment: Option<&str>,
    unique_id: Option<&str>,
    nickname: Option<&str>,
) -> bool {
    if ev_type != "chat" {
        return false;
    }
    let text = comment.map(str::trim).unwrap_or("");
    if text.starts_with('!') && BOT_CMD_RE.is_match(text) {
        return true;
    }
    let uid = unique_id.unwrap_or("");
    let nick = nickname.unwrap_or("");
    is_known_bot_name(uid) || is_known_bot_name(nick)
}

fn is_bot_or_command(ev: &Event) -> bool {
    let uid = ev.user.as_ref().and_then(|u| u.unique_id.as_deref());
    let nick = ev.user.as_ref().and_then(|u| u.nickname.as_deref());
    is_bot_or_command_parts(ev.type_str(), ev.comment.as_deref(), uid, nick)
}

fn push_unique_token(tokens: &mut Vec<String>, tok: String) {
    if !tokens.iter().any(|t| t == &tok) {
        tokens.push(tok);
    }
}

#[inline]
fn is_ascii_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Fast O(n) byte scanner matching `(?i):([a-z0-9_]{2,24}):` without invoking regex engine.
fn extract_custom_emotes(text: &str, tokens: &mut Vec<String>) {
    let bytes = text.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() && tokens.len() < 4 {
        let Some(rel) = memchr(b':', &bytes[pos..]) else {
            break;
        };
        let open = pos + rel;
        let mut j = open + 1;
        while j < bytes.len() && j - (open + 1) <= 24 && is_ascii_word(bytes[j]) {
            j += 1;
        }
        let inner_len = j - (open + 1);
        if (2..=24).contains(&inner_len) && j < bytes.len() && bytes[j] == b':' {
            let tok = text[open + 1..j].to_ascii_lowercase();
            push_unique_token(tokens, tok);
            pos = j + 1;
        } else {
            pos = open + 1;
        }
    }
}

/// Fast O(n) byte scanner matching `([!?]{2,}|5{4,}|(?-u:\b)[A-Z]{3,}(?-u:\b))`.
#[inline]
fn has_emphasis_bytes(bytes: &[u8]) -> bool {
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        let b = bytes[i];
        if b == b'!' || b == b'?' {
            if i + 1 < len && (bytes[i + 1] == b'!' || bytes[i + 1] == b'?') {
                return true;
            }
            i += 1;
        } else if b == b'5' {
            let mut run = 1usize;
            while i + run < len && bytes[i + run] == b'5' {
                run += 1;
                if run >= 4 {
                    return true;
                }
            }
            i += run;
        } else if b.is_ascii_uppercase() {
            let prev_ok = i == 0 || !is_ascii_word(bytes[i - 1]);
            let mut run = 1usize;
            while i + run < len && bytes[i + run].is_ascii_uppercase() {
                run += 1;
            }
            if prev_ok && run >= 3 {
                let next_ok = i + run >= len || !is_ascii_word(bytes[i + run]);
                if next_ok {
                    return true;
                }
            }
            i += run;
        } else {
            i += 1;
        }
    }
    false
}

fn classify_chat_reaction(comment: &str) -> Reaction {
    let text = comment.trim();
    if text.is_empty() {
        return Reaction {
            mood: None,
            clip_callout: false,
            emphasis: false,
            tokens: Vec::new(),
        };
    }

    let bytes = text.as_bytes();
    let mut candidate_mask = 0u8;
    for m in AC_PREFILTER.ac.find_overlapping_iter(bytes) {
        candidate_mask |= AC_PREFILTER.masks[m.pattern().as_usize()];
        if candidate_mask == (MASK_FUNNY | MASK_HYPE | MASK_SHOCK | MASK_LOVE | MASK_CLIP) {
            break;
        }
    }
    let has_colon = memchr(b':', bytes).is_some();
    let emphasis = has_emphasis_bytes(bytes);

    if candidate_mask == 0 && !has_colon && !emphasis {
        return Reaction {
            mood: None,
            clip_callout: false,
            emphasis: false,
            tokens: Vec::new(),
        };
    }

    let mut best_mood: Option<Mood> = None;
    let mut best_hits = 0usize;
    let mut tokens: Vec<String> = Vec::with_capacity(4);

    let rules: [(u8, Mood, &Regex); 4] = [
        (MASK_FUNNY, Mood::Funny, &REACTION_FUNNY),
        (MASK_HYPE, Mood::Hype, &REACTION_HYPE),
        (MASK_SHOCK, Mood::Shock, &REACTION_SHOCK),
        (MASK_LOVE, Mood::Love, &REACTION_LOVE),
    ];

    for (mask_bit, mood, re) in rules {
        if (candidate_mask & mask_bit) == 0 {
            continue;
        }
        let mut count = 0usize;
        for m in re.find_iter(text) {
            if count < 2 {
                let clean = m.as_str().trim().to_lowercase();
                if utf16_len(&clean) <= 24 {
                    let tok = if ONLY_FIVES_RE.is_match(&clean) {
                        "555".to_string()
                    } else {
                        clean
                    };
                    push_unique_token(&mut tokens, tok);
                }
            }
            count += 1;
        }
        if count > 0 && count > best_hits {
            best_hits = count;
            best_mood = Some(mood);
        }
    }

    if has_colon && tokens.len() < 4 {
        extract_custom_emotes(text, &mut tokens);
    }

    let clip_callout = (candidate_mask & MASK_CLIP) != 0 && CLIP_CALLOUT_RE.is_match(text);
    if clip_callout {
        push_unique_token(&mut tokens, "clip".to_string());
    }
    tokens.truncate(4);

    Reaction {
        mood: best_mood,
        clip_callout,
        emphasis,
        tokens,
    }
}

/// Zero-allocation fast-path classifier used during bucket scoring.
/// Full tokens/mood extraction runs lazily only for winning spike windows.
#[inline]
pub(crate) fn classify_chat_reaction_flags(text: &str) -> (bool, bool, bool) {
    if text.is_empty() {
        return (false, false, false);
    }
    let bytes = text.as_bytes();
    let mut candidate_mask = 0u8;
    for m in AC_PREFILTER.ac.find_overlapping_iter(bytes) {
        candidate_mask |= AC_PREFILTER.masks[m.pattern().as_usize()];
        if candidate_mask == (MASK_FUNNY | MASK_HYPE | MASK_SHOCK | MASK_LOVE | MASK_CLIP) {
            break;
        }
    }
    let emphasis = has_emphasis_bytes(bytes);
    if candidate_mask == 0 {
        return (false, false, emphasis);
    }
    let has_mood = ((candidate_mask & MASK_FUNNY) != 0 && REACTION_FUNNY.is_match(text))
        || ((candidate_mask & MASK_HYPE) != 0 && REACTION_HYPE.is_match(text))
        || ((candidate_mask & MASK_SHOCK) != 0 && REACTION_SHOCK.is_match(text))
        || ((candidate_mask & MASK_LOVE) != 0 && REACTION_LOVE.is_match(text));
    let clip_callout = (candidate_mask & MASK_CLIP) != 0 && CLIP_CALLOUT_RE.is_match(text);
    (has_mood, clip_callout, emphasis)
}

#[inline]
fn eq_lowercase(a: &str, b: &str) -> bool {
    if a.is_ascii() && b.is_ascii() {
        return a.eq_ignore_ascii_case(b);
    }
    a.chars()
        .flat_map(char::to_lowercase)
        .eq(b.chars().flat_map(char::to_lowercase))
}

#[inline]
fn event_score(ev: &Event) -> f64 {
    match ev.type_str() {
        "chat" => W_CHAT,
        "gift" => {
            W_GIFT_BASE
                + ev.diamond_count.non_neg(0.0)
                    * ev.repeat_count.non_neg(1.0).max(1.0)
                    * W_DIAMOND
        }
        "like" => ev.like_count.non_neg(1.0).max(1.0) * W_LIKE,
        "follow" | "social" => W_FOLLOW,
        "share" => W_SHARE,
        "subscribe" | "superFan" => W_SUBSCRIBE,
        "superFanBox" | "envelope" => W_ENVELOPE,
        "question" | "poll" | "shopping" => W_QUESTION,
        "goalUpdate" => 10.0,
        "pkTask" | "pkItemCard" => 6.0,
        _ => 0.0,
    }
}

#[inline]
fn user_diminishing_multiplier(count_in_bucket: usize) -> f64 {
    if count_in_bucket <= 1 {
        1.0
    } else if count_in_bucket == 2 {
        0.65
    } else if count_in_bucket == 3 {
        0.35
    } else {
        0.15
    }
}

fn median(arr: &[f64]) -> f64 {
    if arr.is_empty() {
        return 0.0;
    }
    let mut sorted = arr.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        (sorted[mid - 1] + sorted[mid]) / 2.0
    }
}

struct WrappedEvent {
    ev_idx: usize,
    eff_score: f64,
    reaction: Option<Reaction>,
}

struct Bucket<'a> {
    start_sec: f64,
    end_sec: f64,
    score: f64,
    chats: u64,
    gifts: u64,
    subscribes: u64,
    event_count: usize,
    unique_users: AHashSet<&'a str>,
    user_chat_counts: AHashMap<&'a str, usize>,
    user_last_text: AHashMap<&'a str, &'a str>,
    events_in_bucket: Vec<WrappedEvent>,
}

fn process_bucket_events<'a>(
    bucket_idx: usize,
    event_indices: &[usize],
    events: &'a [Event],
) -> Bucket<'a> {
    let mut b = Bucket {
        start_sec: (bucket_idx as f64) * BUCKET_SEC,
        end_sec: ((bucket_idx + 1) as f64) * BUCKET_SEC,
        score: 0.0,
        chats: 0,
        gifts: 0,
        subscribes: 0,
        event_count: 0,
        unique_users: AHashSet::new(),
        user_chat_counts: AHashMap::new(),
        user_last_text: AHashMap::new(),
        events_in_bucket: Vec::new(),
    };

    for &ev_idx in event_indices {
        let ev = &events[ev_idx];
        let ty = ev.type_str();
        if ty == "chat" && is_bot_or_command(ev) {
            continue;
        }

        let base_score = event_score(ev);
        if base_score <= 0.0 {
            continue;
        }

        let uname = ev.uname();
        if let Some(u) = uname {
            b.unique_users.insert(u);
        }

        let mut effective_score = base_score;
        let mut is_clip_callout = false;

        if ty == "chat" {
            let comment = ev.comment.as_deref().map(str::trim).unwrap_or("");
            let (has_mood, clip_callout, emphasis) = classify_chat_reaction_flags(comment);
            is_clip_callout = clip_callout;

            let mut mult = 1.0;
            if let Some(u) = uname {
                let count = b.user_chat_counts.get(u).copied().unwrap_or(0) + 1;
                b.user_chat_counts.insert(u, count);
                mult = user_diminishing_multiplier(count);
                if !comment.is_empty() {
                    if b.user_last_text
                        .get(u)
                        .is_some_and(|&prev| eq_lowercase(prev, comment))
                    {
                        mult *= 0.1;
                    }
                    b.user_last_text.insert(u, comment);
                }
            }

            let reaction_bonus = (if has_mood { W_REACTION_BONUS } else { 0.0 })
                + (if emphasis { W_EMPHASIS_BONUS } else { 0.0 })
                + (if clip_callout { W_CLIP_CALLOUT } else { 0.0 });

            effective_score = (base_score + reaction_bonus) * mult;
            b.chats += 1;
        } else if ty == "gift" {
            b.gifts += 1;
        } else if ty == "subscribe" || ty == "superFan" {
            b.subscribes += 1;
        }

        b.score += effective_score;
        b.event_count += 1;

        let is_priority =
            ty == "gift" || ty == "subscribe" || ty == "superFan" || is_clip_callout;

        if b.events_in_bucket.len() < 400 || is_priority {
            b.events_in_bucket.push(WrappedEvent {
                ev_idx,
                eff_score: effective_score,
                reaction: None,
            });
        }
    }

    if b.chats > 0 && b.gifts == 0 && b.subscribes == 0 {
        let uniq = b.unique_users.len();
        if uniq <= 1 && b.chats >= 3 {
            b.score *= 0.75;
        } else if uniq >= 3 {
            b.score *= 1.0 + ((uniq as f64).log2() * 0.16).min(0.65);
        }
    }

    b
}

fn bucketize<'a>(events: &'a [Event], start_ms: f64, duration_sec: f64) -> Vec<Bucket<'a>> {
    let safe_dur = if duration_sec.is_finite() && duration_sec > 0.0 {
        duration_sec.min(MAX_ANALYSIS_DUR_SEC)
    } else {
        60.0
    };
    let bucket_count =
        ((safe_dur / BUCKET_SEC).ceil() as usize).clamp(1, MAX_ANALYSIS_BUCKETS);

    let upper_sec = (bucket_count as f64) * BUCKET_SEC;
    if events.len() >= 2000 {
        let mut bucket_indices: Vec<Vec<usize>> = vec![Vec::new(); bucket_count];
        for (ev_idx, ev) in events.iter().enumerate() {
            let Some(ts) = ev.ts_nonzero() else {
                continue;
            };
            let t_sec = (ts - start_ms) / 1000.0;
            if t_sec < 0.0 || t_sec >= upper_sec {
                continue;
            }
            let idx = (t_sec / BUCKET_SEC).floor() as usize;
            if let Some(slot) = bucket_indices.get_mut(idx) {
                slot.push(ev_idx);
            }
        }
        return bucket_indices
            .par_iter()
            .enumerate()
            .map(|(i, idxs)| process_bucket_events(i, idxs, events))
            .collect();
    }

    let mut buckets: Vec<Bucket> = (0..bucket_count)
        .map(|i| Bucket {
            start_sec: (i as f64) * BUCKET_SEC,
            end_sec: ((i + 1) as f64) * BUCKET_SEC,
            score: 0.0,
            chats: 0,
            gifts: 0,
            subscribes: 0,
            event_count: 0,
            unique_users: AHashSet::new(),
            user_chat_counts: AHashMap::new(),
            user_last_text: AHashMap::new(),
            events_in_bucket: Vec::new(),
        })
        .collect();

    for (ev_idx, ev) in events.iter().enumerate() {
        let Some(ts) = ev.ts_nonzero() else {
            continue;
        };
        let t_sec = (ts - start_ms) / 1000.0;
        if t_sec < 0.0 || t_sec >= upper_sec {
            continue;
        }
        let idx = (t_sec / BUCKET_SEC).floor() as usize;
        let Some(b) = buckets.get_mut(idx) else {
            continue;
        };

        let ty = ev.type_str();
        if ty == "chat" && is_bot_or_command(ev) {
            continue;
        }

        let base_score = event_score(ev);
        if base_score <= 0.0 {
            continue;
        }

        let uname = ev.uname();
        if let Some(u) = uname {
            b.unique_users.insert(u);
        }

        let mut effective_score = base_score;
        let mut is_clip_callout = false;

        if ty == "chat" {
            let comment = ev.comment.as_deref().map(str::trim).unwrap_or("");
            let (has_mood, clip_callout, emphasis) = classify_chat_reaction_flags(comment);
            is_clip_callout = clip_callout;

            let mut mult = 1.0;
            if let Some(u) = uname {
                let count = b.user_chat_counts.get(u).copied().unwrap_or(0) + 1;
                b.user_chat_counts.insert(u, count);
                mult = user_diminishing_multiplier(count);
                if !comment.is_empty() {
                    if b.user_last_text
                        .get(u)
                        .is_some_and(|&prev| eq_lowercase(prev, comment))
                    {
                        mult *= 0.1;
                    }
                    b.user_last_text.insert(u, comment);
                }
            }

            let reaction_bonus = (if has_mood { W_REACTION_BONUS } else { 0.0 })
                + (if emphasis { W_EMPHASIS_BONUS } else { 0.0 })
                + (if clip_callout { W_CLIP_CALLOUT } else { 0.0 });

            effective_score = (base_score + reaction_bonus) * mult;
            b.chats += 1;
        } else if ty == "gift" {
            b.gifts += 1;
        } else if ty == "subscribe" || ty == "superFan" {
            b.subscribes += 1;
        }

        b.score += effective_score;
        b.event_count += 1;

        let is_priority =
            ty == "gift" || ty == "subscribe" || ty == "superFan" || is_clip_callout;

        if b.events_in_bucket.len() < 400 || is_priority {
            b.events_in_bucket.push(WrappedEvent {
                ev_idx,
                eff_score: effective_score,
                reaction: None,
            });
        }
    }

    for b in &mut buckets {
        if b.chats > 0 && b.gifts == 0 && b.subscribes == 0 {
            let uniq = b.unique_users.len();
            if uniq <= 1 && b.chats >= 3 {
                b.score *= 0.75;
            } else if uniq >= 3 {
                b.score *= 1.0 + ((uniq as f64).log2() * 0.16).min(0.65);
            }
        }
    }

    buckets
}

#[derive(Clone, Copy)]
struct Spike {
    idx: usize,
    score: f64,
    baseline: f64,
    ratio: f64,
    z_score: f64,
}

fn find_spike_buckets(buckets: &[Bucket], preset: SensitivityPreset) -> Vec<Spike> {
    let n = buckets.len();
    let mut smoothed = vec![0.0; n];
    for i in 0..n {
        let s = buckets[i].score;
        if s <= 0.0 {
            continue;
        }
        let prev = if i > 0 { buckets[i - 1].score } else { 0.0 };
        let next = if i + 1 < n { buckets[i + 1].score } else { 0.0 };
        smoothed[i] = s + prev * 0.35 + next * 0.35;
    }

    let active_smoothed: Vec<f64> = smoothed.iter().copied().filter(|&s| s > 0.0).collect();
    let global_median = median(&active_smoothed);
    let global_devs: Vec<f64> = active_smoothed
        .iter()
        .map(|&s| (s - global_median).abs())
        .collect();
    let global_mad = median(&global_devs);

    let mut spikes = Vec::new();
    let mut ctx = Vec::with_capacity(CONTEXT_RADIUS_BUCKETS * 2);
    let mut devs = Vec::with_capacity(CONTEXT_RADIUS_BUCKETS * 2);

    for i in 0..n {
        let b = &buckets[i];
        if b.score < preset.absolute_floor {
            continue;
        }
        if b.event_count < 1 {
            continue;
        }
        let next_events = if i + 1 < n {
            buckets[i + 1].event_count
        } else {
            0
        };
        let neighbor_events = b.event_count + next_events;
        if b.event_count < preset.min_events && neighbor_events < preset.min_events {
            continue;
        }

        ctx.clear();
        let left_start = i.saturating_sub(CONTEXT_RADIUS_BUCKETS);
        let left_end = i.saturating_sub(EXCLUDE_RADIUS_BUCKETS);
        for &val in smoothed.iter().take(left_end).skip(left_start) {
            ctx.push(val);
        }
        let right_start = i + EXCLUDE_RADIUS_BUCKETS + 1;
        let right_end = (i + CONTEXT_RADIUS_BUCKETS).min(n.saturating_sub(1));
        if right_start <= right_end {
            for &val in smoothed.iter().take(right_end + 1).skip(right_start) {
                ctx.push(val);
            }
        }

        let local_median = median(&ctx);
        devs.clear();
        devs.extend(ctx.iter().map(|&x| (x - local_median).abs()));
        let local_mad = median(&devs);
        let baseline_eff = local_median
            .max(global_median * 0.5)
            .max(preset.absolute_floor / preset.spike_ratio);
        let ratio = smoothed[i] / baseline_eff;
        let mad_eff = local_mad.max(global_mad * 0.5).max(1.5);
        let z_score = (0.6745 * (smoothed[i] - local_median)) / mad_eff;

        let passes_balanced = ratio >= preset.spike_ratio && z_score >= preset.z_threshold;
        let passes_extreme =
            ratio >= preset.spike_ratio * 1.45 && b.score >= preset.absolute_floor * 2.0;
        if !passes_balanced && !passes_extreme {
            continue;
        }

        spikes.push(Spike {
            idx: i,
            score: b.score,
            baseline: local_median,
            ratio,
            z_score,
        });
    }
    spikes
}

fn top_moment_buckets(buckets: &[Bucket]) -> Vec<Spike> {
    let mut eligible: Vec<(usize, f64)> = buckets
        .iter()
        .enumerate()
        .filter(|(_, b)| b.score > 0.0 && b.event_count >= MIN_BUCKET_EVENTS)
        .map(|(idx, b)| (idx, b.score))
        .collect();
    eligible.sort_by(|a, b| b.1.total_cmp(&a.1));
    eligible.truncate(FALLBACK_TOP_N);
    eligible.sort_by_key(|a| a.0);
    eligible
        .into_iter()
        .map(|(idx, score)| Spike {
            idx,
            score,
            baseline: 0.0,
            ratio: 1.0,
            z_score: 0.0,
        })
        .collect()
}

struct WindowSummary {
    chats: u64,
    gifts: u64,
    likes: u64,
    diamonds: f64,
    follows: u64,
    shares: u64,
    subscribes: u64,
    unique_users: usize,
    total_score: f64,
    clip_callouts: u64,
    mood_counts: [u64; 4],
    top_gift: Option<(String, f64)>,
    top_user: Option<(String, f64, Option<String>)>,
    top_keywords: Vec<String>,
    sample_quotes: Vec<(String, String)>,
}

struct QuoteCandidate {
    priority: u32,
    user: String,
    text: String,
    len: usize,
}

fn summarize_events_for_window<'a, I>(items: I, events: &[Event]) -> WindowSummary
where
    I: Iterator<Item = (&'a Event, Option<&'a Reaction>, Option<f64>)>,
{
    let mut chats = 0u64;
    let mut gifts = 0u64;
    let mut likes = 0u64;
    let mut diamonds = 0.0f64;
    let mut follows = 0u64;
    let mut shares = 0u64;
    let mut subscribes = 0u64;
    let mut total_score = 0.0f64;
    let mut clip_callouts = 0u64;
    let mut mood_counts = [0u64; 4];

    let mut keyword_counts: IndexMap<String, u64, RandomState> = IndexMap::default();
    let mut gift_counts: IndexMap<String, f64, RandomState> = IndexMap::default();
    let mut user_scores: IndexMap<String, f64, RandomState> = IndexMap::default();
    let mut user_avatars: AHashMap<String, String> = AHashMap::new();
    let mut unique_users: AHashSet<String> = AHashSet::new();
    let mut quote_candidates: Vec<QuoteCandidate> = Vec::new();
    let mut seen_quotes: AHashSet<String> = AHashSet::new();
    let _ = events;

    for (ev, pre_reaction, pre_eff) in items {
        let ty = ev.type_str();
        if ty == "chat" && is_bot_or_command(ev) {
            continue;
        }
        let score = match pre_eff {
            Some(v) if v.is_finite() => v,
            _ => event_score(ev),
        };
        total_score += score;

        if ty == "chat" {
            chats += 1;
            let owned_reaction;
            let reaction = match pre_reaction {
                Some(r) => r,
                None => {
                    owned_reaction = classify_chat_reaction(ev.comment.as_deref().unwrap_or(""));
                    &owned_reaction
                }
            };
            if let Some(m) = reaction.mood {
                mood_counts[m.idx()] += 1;
            }
            if reaction.clip_callout {
                clip_callouts += 1;
            }
            for tok in &reaction.tokens {
                *keyword_counts.entry(tok.clone()).or_insert(0) += 1;
            }
            let raw_text = ev.comment.as_deref().map(str::trim).unwrap_or("");
            let norm_text = raw_text.to_lowercase();
            let raw_len = utf16_len(raw_text);
            if raw_len >= 2 && seen_quotes.insert(norm_text) {
                let priority = (if reaction.clip_callout { 3 } else { 0 })
                    + (if reaction.mood.is_some() { 2 } else { 0 })
                    + (if reaction.emphasis { 1 } else { 0 });
                let user_label = ev
                    .user
                    .as_ref()
                    .and_then(|u| {
                        non_empty_str(u.nickname.as_deref())
                            .or_else(|| non_empty_str(u.unique_id.as_deref()))
                    })
                    .unwrap_or("viewer")
                    .to_string();
                quote_candidates.push(QuoteCandidate {
                    priority,
                    user: user_label,
                    text: utf16_slice(raw_text, 80).to_string(),
                    len: raw_len,
                });
            }
        } else if ty == "gift" {
            let cnt = ev.repeat_count.non_neg(1.0).max(1.0);
            gifts += 1;
            diamonds += ev.diamond_count.non_neg(0.0) * cnt;
            if let Some(gname) = non_empty_str(ev.gift_name.as_deref()) {
                *gift_counts.entry(gname.to_string()).or_insert(0.0) += cnt;
            }
        } else if ty == "like" {
            likes += ev.like_count.non_neg(1.0).max(1.0) as u64;
        } else if ty == "follow" || ty == "social" {
            follows += 1;
        } else if ty == "share" {
            shares += 1;
        } else if ty == "subscribe" || ty == "superFan" {
            subscribes += 1;
        }

        if let Some(uname) = ev.uname() {
            unique_users.insert(uname.to_string());
            *user_scores.entry(uname.to_string()).or_insert(0.0) += score;
            if let Some(pic) = ev
                .user
                .as_ref()
                .and_then(|u| non_empty_str(u.profile_picture_url.as_deref()))
            {
                user_avatars
                    .entry(uname.to_string())
                    .or_insert_with(|| pic.to_string());
            }
        }
    }

    let mut gift_vec: Vec<(String, f64)> = gift_counts.into_iter().collect();
    gift_vec.sort_by(|a, b| b.1.total_cmp(&a.1));
    let top_gift = gift_vec.into_iter().next();

    let mut user_vec: Vec<(String, f64)> = user_scores.into_iter().collect();
    user_vec.sort_by(|a, b| b.1.total_cmp(&a.1));
    let top_user = user_vec.into_iter().next().map(|(name, sc)| {
        let avatar = user_avatars.get(&name).cloned();
        (name, round1(sc), avatar)
    });

    let mut kw_vec: Vec<(String, u64)> = keyword_counts.into_iter().collect();
    kw_vec.sort_by_key(|a| std::cmp::Reverse(a.1));
    let top_keywords: Vec<String> = kw_vec.into_iter().take(3).map(|(k, _)| k).collect();

    quote_candidates.sort_by(|a, b| b.priority.cmp(&a.priority).then_with(|| b.len.cmp(&a.len)));
    let sample_quotes: Vec<(String, String)> = quote_candidates
        .into_iter()
        .take(2)
        .map(|q| (q.user, q.text))
        .collect();

    WindowSummary {
        chats,
        gifts,
        likes,
        diamonds,
        follows,
        shares,
        subscribes,
        unique_users: unique_users.len(),
        total_score,
        clip_callouts,
        mood_counts,
        top_gift,
        top_user,
        top_keywords,
        sample_quotes,
    }
}

fn summary_to_json(stats: &WindowSummary) -> Value {
    let top_gift_val = match &stats.top_gift {
        Some((name, count)) => json!({ "name": name, "count": count }),
        None => Value::Null,
    };
    let top_user_val = match &stats.top_user {
        Some((name, score, avatar)) => json!({
            "name": name,
            "score": score,
            "avatar": avatar,
        }),
        None => Value::Null,
    };
    let quotes_val: Vec<Value> = stats
        .sample_quotes
        .iter()
        .map(|(u, t)| json!({ "user": u, "text": t }))
        .collect();

    json!({
        "chats": stats.chats,
        "gifts": stats.gifts,
        "likes": stats.likes,
        "diamonds": stats.diamonds,
        "follows": stats.follows,
        "shares": stats.shares,
        "subscribes": stats.subscribes,
        "uniqueUsers": stats.unique_users,
        "topGift": top_gift_val,
        "topUser": top_user_val,
        "topKeywords": stats.top_keywords,
        "sampleQuotes": quotes_val,
    })
}

#[derive(Clone, Copy)]
struct AudioStats {
    med: f64,
    mad: f64,
    active_count: usize,
}

fn compute_audio_stats(audio_rms: Option<&[f64]>) -> Option<AudioStats> {
    let arr = audio_rms?;
    if arr.is_empty() {
        return None;
    }
    let active: Vec<f64> = arr
        .iter()
        .copied()
        .filter(|&db| db.is_finite() && db > -70.0)
        .collect();
    if active.len() < 5 {
        return None;
    }
    let med = median(&active);
    let devs: Vec<f64> = active.iter().map(|&db| (db - med).abs()).collect();
    let mad = median(&devs).max(1.2);
    Some(AudioStats {
        med,
        mad,
        active_count: active.len(),
    })
}

fn find_audio_peak_in_window(
    audio_rms: Option<&[f64]>,
    from_sec: f64,
    to_sec: f64,
    preset: SensitivityPreset,
    precomputed: Option<AudioStats>,
) -> Option<(usize, f64)> {
    let arr = audio_rms?;
    if arr.is_empty() {
        return None;
    }
    let stats = precomputed?;
    let start = (from_sec.floor() as isize).max(0);
    let end = (to_sec.ceil() as isize).min((arr.len() as isize) - 1);
    if start > end {
        return None;
    }

    let mut best_sec: isize = -1;
    let mut best_db = f64::NEG_INFINITY;
    for s in start..=end {
        let db = arr[s as usize];
        if !db.is_finite() || db <= -26.0 {
            continue;
        }
        let z = (0.6745 * (db - stats.med)) / stats.mad;
        if db >= stats.med + preset.audio_db_delta && z >= preset.audio_z && db > best_db {
            best_db = db;
            best_sec = s;
        }
    }
    if best_sec >= 0 {
        Some((best_sec as usize, best_db))
    } else {
        None
    }
}

struct SpikeGroup {
    first_idx: usize,
    last_idx: usize,
    members: Vec<Spike>,
}

#[derive(Clone)]
struct CandidateItem {
    id: String,
    start_sec: f64,
    end_sec: f64,
    score: f64,
    json: Value,
}

#[allow(clippy::too_many_arguments)]
fn merge_spikes(
    spike_buckets: &[Spike],
    buckets: &[Bucket],
    events: &[Event],
    duration_sec: f64,
    start_ms: f64,
    preset: SensitivityPreset,
    audio_rms: Option<&[f64]>,
    audio_stats: Option<AudioStats>,
) -> Vec<CandidateItem> {
    if spike_buckets.is_empty() {
        return Vec::new();
    }
    let mut sorted_spikes = spike_buckets.to_vec();
    sorted_spikes.sort_by_key(|s| s.idx);

    let gap_buckets = (MERGE_GAP_SEC / BUCKET_SEC).ceil() as usize;
    let mut groups: Vec<SpikeGroup> = Vec::new();

    for s in sorted_spikes {
        let should_new = match groups.last() {
            None => true,
            Some(cur) => s.idx.saturating_sub(cur.last_idx) > gap_buckets,
        };
        if should_new {
            groups.push(SpikeGroup {
                first_idx: s.idx,
                last_idx: s.idx,
                members: vec![s],
            });
        } else if let Some(cur) = groups.last_mut() {
            cur.last_idx = cur.last_idx.max(s.idx);
            cur.members.push(s);
        }
    }

    let mut out: Vec<CandidateItem> = groups
        .into_iter()
        .map(|g| {
            let mut window_events: Vec<&WrappedEvent> = Vec::new();
            for bkt in buckets.iter().take(g.last_idx + 1).skip(g.first_idx) {
                for wev in &bkt.events_in_bucket {
                    window_events.push(wev);
                }
            }

            let stats = summarize_events_for_window(
                window_events
                    .iter()
                    .map(|w| (&events[w.ev_idx], w.reaction.as_ref(), Some(w.eff_score))),
                events,
            );

            let min_sec = buckets[g.first_idx].start_sec.floor() as isize;
            let max_sec = buckets[g.last_idx].end_sec.ceil() as isize;
            let span_len = (max_sec - min_sec).max(1) as usize;
            let mut sec_scores = vec![0.0; span_len];

            for w in &window_events {
                let Some(ts) = events[w.ev_idx].ts_nonzero() else {
                    continue;
                };
                if start_ms == 0.0 {
                    continue;
                }
                let rel = ((ts - start_ms) / 1000.0).floor() as isize - min_sec;
                if rel >= 0 && (rel as usize) < span_len {
                    sec_scores[rel as usize] += w.eff_score;
                }
            }

            let mut best_roll = -1.0f64;
            let mut best_offset = 0usize;
            let mut max_single_sec_score = 0.0f64;
            for s in 0..span_len {
                if sec_scores[s] > max_single_sec_score {
                    max_single_sec_score = sec_scores[s];
                }
                let prev = if s > 0 { sec_scores[s - 1] } else { 0.0 };
                let next = if s + 1 < span_len {
                    sec_scores[s + 1]
                } else {
                    0.0
                };
                let roll = prev + sec_scores[s] + next;
                if roll > best_roll {
                    best_roll = roll;
                    best_offset = s;
                }
            }

            let mut onset_sec = buckets[g.first_idx].start_sec;
            let mut tail_sec = buckets[g.last_idx].end_sec;
            let mut peak_sec = (min_sec + best_offset as isize) as f64;

            if max_single_sec_score > 0.0 {
                let active_thresh = max_single_sec_score * 0.25;
                if let Some(first_active) = sec_scores.iter().position(|&v| v >= active_thresh) {
                    onset_sec = (min_sec + first_active as isize) as f64;
                }
                let mut last_active = span_len - 1;
                while last_active > 0 && sec_scores[last_active] == 0.0 {
                    last_active -= 1;
                }
                tail_sec = (min_sec + last_active as isize + 1) as f64;
            } else {
                let peak_member = g
                    .members
                    .iter()
                    .skip(1)
                    .fold(g.members[0], |p, &c| if c.score > p.score { c } else { p });
                peak_sec = crate::events::js_round(
                    (buckets[peak_member.idx].start_sec + buckets[peak_member.idx].end_sec) / 2.0,
                );
            }

            let peak = g
                .members
                .iter()
                .skip(1)
                .fold(g.members[0], |p, &c| if c.score > p.score { c } else { p });
            let peak_baseline = peak.baseline;
            let peak_ratio = peak.ratio;
            let peak_z = peak.z_score;

            let gift_score = (stats.gifts as f64) * W_GIFT_BASE + stats.diamonds * W_DIAMOND;
            let sub_score = (stats.subscribes as f64) * W_SUBSCRIBE;
            let chat_score = (stats.chats as f64) * W_CHAT;
            let total_mood_hits: u64 = stats.mood_counts.iter().sum();

            let reason = if gift_score > stats.total_score * 0.45 {
                "gift_spike"
            } else if sub_score > stats.total_score * 0.45 || stats.subscribes >= 3 {
                "sub_spike"
            } else if chat_score >= stats.total_score * 0.4 || total_mood_hits >= 3 {
                "chat_spike"
            } else {
                "activity_spike"
            };

            let mood = if reason == "gift_spike" {
                "gift"
            } else if reason == "sub_spike" {
                "sub"
            } else {
                let moods = [Mood::Funny, Mood::Hype, Mood::Shock, Mood::Love];
                let mut entries: [(Mood, u64); 4] = [
                    (moods[0], stats.mood_counts[0]),
                    (moods[1], stats.mood_counts[1]),
                    (moods[2], stats.mood_counts[2]),
                    (moods[3], stats.mood_counts[3]),
                ];
                entries.sort_by_key(|a| std::cmp::Reverse(a.1));
                if entries[0].1 >= 2 {
                    entries[0].0.as_str()
                } else {
                    "activity"
                }
            };

            let audio_match = find_audio_peak_in_window(
                audio_rms,
                onset_sec - 10.0,
                peak_sec + 2.0,
                preset,
                audio_stats,
            );
            let has_audio_peak = audio_match.is_some();
            if let Some((sec, _)) = audio_match {
                onset_sec = onset_sec.min(sec as f64);
            }

            let pre_pad = if reason == "chat_spike" {
                9.0
            } else if reason == "gift_spike" || reason == "sub_spike" {
                6.0
            } else {
                7.0
            };
            let post_pad = if reason == "chat_spike" { 11.0 } else { 13.0 };

            let mut start_sec = (onset_sec - pre_pad).max(0.0);
            let mut raw_end = (tail_sec + post_pad).min(duration_sec);
            if raw_end - start_sec > MAX_CLIP_SEC {
                if peak_sec > start_sec + MAX_CLIP_SEC - 5.0 {
                    start_sec = (peak_sec - (MAX_CLIP_SEC * 0.65).floor())
                        .min(raw_end - MAX_CLIP_SEC)
                        .max(0.0);
                }
                raw_end = (start_sec + MAX_CLIP_SEC).min(duration_sec);
            }
            let end_sec = raw_end.max(start_sec + MIN_CLIP_SEC).min(duration_sec);
            if end_sec - start_sec < MIN_CLIP_SEC && duration_sec >= MIN_CLIP_SEC {
                start_sec = (end_sec - MIN_CLIP_SEC).max(0.0);
            }

            let confidence = crate::events::js_round(
                25.0
                    + (peak_ratio * 7.0).min(35.0)
                    + (peak_z.max(0.0) * 4.0).min(20.0)
                    + ((stats.unique_users as f64) * 1.5).min(12.0)
                    + (if has_audio_peak { 12.0 } else { 0.0 })
                    + (if stats.clip_callouts > 0 { 10.0 } else { 0.0 }),
            )
            .min(99.0);

            let start_rounded = round1(start_sec);
            let end_rounded = round1(end_sec);
            let score_rounded = round1(stats.total_score);
            let id = format!("h_{}", start_sec.floor() as i64);

            let obj = json!({
                "id": id,
                "startSec": start_rounded,
                "endSec": end_rounded,
                "peakSec": round1(peak_sec),
                "score": score_rounded,
                "peakScore": round1(peak.score),
                "baseline": round1(peak_baseline),
                "ratio": round1(peak_ratio),
                "confidence": confidence,
                "reason": reason,
                "mood": mood,
                "hasAudioPeak": has_audio_peak,
                "summary": summary_to_json(&stats),
            });

            CandidateItem {
                id,
                start_sec: start_rounded,
                end_sec: end_rounded,
                score: score_rounded,
                json: obj,
            }
        })
        .collect();

    out.sort_by(|a, b| b.score.total_cmp(&a.score));
    out.truncate(MAX_HIGHLIGHTS);
    out.sort_by(|a, b| a.start_sec.total_cmp(&b.start_sec));
    out
}

struct PkOpen {
    ts: f64,
    battle_id: Option<String>,
    battle_users: Vec<crate::events::EventUser>,
}

struct PkWindow {
    start_ts: f64,
    end_ts: f64,
    battle_id: Option<String>,
    battle_users: Vec<crate::events::EventUser>,
    duration_sec: f64,
    explicit_end: bool,
}

fn find_pk_windows(
    events: &[Event],
    start_ms: f64,
    audio_rms: Option<&[f64]>,
    preset: SensitivityPreset,
    audio_stats: Option<AudioStats>,
    duration_sec: f64,
) -> Vec<CandidateItem> {
    let mut opens: Vec<PkOpen> = Vec::new();
    let mut windows: Vec<PkWindow> = Vec::new();

    let close_window = |windows: &mut Vec<PkWindow>, open: PkOpen, end_ts: f64, explicit_end: bool| {
        let duration = (end_ts - open.ts) / 1000.0;
        if !duration.is_finite() || duration <= 0.0 {
            return;
        }
        windows.push(PkWindow {
            start_ts: open.ts,
            end_ts,
            battle_id: open.battle_id,
            battle_users: open.battle_users,
            duration_sec: duration,
            explicit_end,
        });
    };

    for ev in events {
        let Some(ts) = ev.ts_nonzero() else {
            continue;
        };
        let ty = ev.type_str();
        if ty == "pkStart" {
            opens.push(PkOpen {
                ts,
                battle_id: non_empty_str(ev.battle_id.as_deref()).map(str::to_string),
                battle_users: ev.battle_users.clone().unwrap_or_default(),
            });
        } else if ty == "pkEnd" {
            let ev_bid = non_empty_str(ev.battle_id.as_deref());
            let mut match_idx: isize = -1;
            if let Some(bid) = ev_bid {
                if let Some(pos) = opens.iter().position(|o| o.battle_id.as_deref() == Some(bid)) {
                    match_idx = pos as isize;
                }
            }
            if match_idx == -1 && !opens.is_empty() {
                match_idx = (opens.len() - 1) as isize;
            }
            if match_idx >= 0 {
                let open = opens.remove(match_idx as usize);
                close_window(&mut windows, open, ts, true);
            }
        }
    }

    if !opens.is_empty() {
        let last_ts = events.last().and_then(|e| e.ts_nonzero()).unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as f64)
                .unwrap_or(0.0)
        });
        for open in opens {
            close_window(&mut windows, open, last_ts, false);
        }
    }

    let mut candidates = Vec::new();
    for w in windows {
        let start_sec_raw = (w.start_ts - start_ms) / 1000.0;
        let end_sec_raw = (w.end_ts - start_ms) / 1000.0;
        if !start_sec_raw.is_finite() || !end_sec_raw.is_finite() {
            continue;
        }
        let pad_start = (start_sec_raw - PK_PRE_PAD_SEC).max(0.0);
        let mut pad_end = (end_sec_raw + PK_POST_PAD_SEC).min(duration_sec);
        let dur = pad_end - pad_start;
        if dur < PK_MIN_DUR_SEC {
            continue;
        }
        if dur > PK_MAX_DUR_SEC {
            pad_end = pad_start + PK_MAX_DUR_SEC;
        }

        let stats = summarize_events_for_window(
            events
                .iter()
                .filter(|ev| ev.ts_nonzero().is_some_and(|t| t >= w.start_ts && t <= w.end_ts))
                .map(|ev| (ev, None, None)),
            events,
        );

        let opponents: Vec<String> = w
            .battle_users
            .iter()
            .filter_map(|u| {
                non_empty_str(u.nickname.as_deref())
                    .or_else(|| non_empty_str(u.unique_id.as_deref()))
                    .map(str::to_string)
            })
            .collect();

        let audio_match =
            find_audio_peak_in_window(audio_rms, pad_start, pad_end, preset, audio_stats);

        let start_rounded = round1(pad_start);
        let end_rounded = round1(pad_end);
        let score_rounded = round1(stats.total_score);
        let confidence = crate::events::js_round(
            70.0 + (stats.total_score.sqrt() * 1.5).min(20.0)
                + (if audio_match.is_some() { 8.0 } else { 0.0 }),
        )
        .min(99.0);
        let id = format!("pk_{}", pad_start.floor() as i64);
        let battle_id_val = match w.battle_id {
            Some(bid) => Value::String(bid),
            None => Value::Null,
        };

        let obj = json!({
            "id": id,
            "startSec": start_rounded,
            "endSec": end_rounded,
            "peakSec": round1((pad_start + pad_end) / 2.0),
            "score": score_rounded,
            "peakScore": score_rounded,
            "baseline": 0,
            "ratio": 0,
            "confidence": confidence,
            "reason": "pk_battle",
            "mood": "pk",
            "hasAudioPeak": audio_match.is_some(),
            "pk": {
                "battleId": battle_id_val,
                "opponents": opponents,
                "durationSec": round1(w.duration_sec),
                "explicitEnd": w.explicit_end,
            },
            "summary": summary_to_json(&stats),
        });

        candidates.push(CandidateItem {
            id,
            start_sec: start_rounded,
            end_sec: end_rounded,
            score: score_rounded,
            json: obj,
        });
    }

    candidates
}

fn dedupe_spikes_against_pks(
    spike_candidates: Vec<CandidateItem>,
    pk_candidates: &[CandidateItem],
) -> Vec<CandidateItem> {
    if pk_candidates.is_empty() {
        return spike_candidates;
    }
    spike_candidates
        .into_iter()
        .filter(|s| {
            !pk_candidates
                .iter()
                .any(|p| s.start_sec >= p.start_sec && s.end_sec <= p.end_sec)
        })
        .collect()
}

struct LoudSec {
    sec: usize,
    db: f64,
    delta: f64,
    z: f64,
}

struct LoudCluster {
    first_sec: usize,
    last_sec: usize,
    items: Vec<LoudSec>,
}

fn find_audio_only_candidates(
    audio_rms: Option<&[f64]>,
    existing_candidates: &[CandidateItem],
    duration_sec: f64,
    preset: SensitivityPreset,
    precomputed: Option<AudioStats>,
) -> Vec<CandidateItem> {
    let Some(arr) = audio_rms else {
        return Vec::new();
    };
    let Some(stats) = precomputed else {
        return Vec::new();
    };
    if stats.active_count < 10 {
        return Vec::new();
    }

    let threshold_db = stats.med + preset.audio_db_delta;
    let mut loud_secs = Vec::new();
    for (s, &db) in arr.iter().enumerate() {
        if !db.is_finite() || db <= -26.0 {
            continue;
        }
        let z = (0.6745 * (db - stats.med)) / stats.mad;
        if db >= threshold_db && z >= preset.audio_z {
            loud_secs.push(LoudSec {
                sec: s,
                db,
                delta: db - stats.med,
                z,
            });
        }
    }
    if loud_secs.is_empty() {
        return Vec::new();
    }

    let mut clusters: Vec<LoudCluster> = Vec::new();
    for item in loud_secs {
        let should_new = match clusters.last() {
            None => true,
            Some(cur) => item.sec.saturating_sub(cur.last_sec) > 15,
        };
        if should_new {
            clusters.push(LoudCluster {
                first_sec: item.sec,
                last_sec: item.sec,
                items: vec![item],
            });
        } else if let Some(cur) = clusters.last_mut() {
            cur.last_sec = item.sec;
            cur.items.push(item);
        }
    }

    let mut out = Vec::new();
    for cl in clusters {
        let peak = cl
            .items
            .iter()
            .skip(1)
            .fold(&cl.items[0], |p, c| if c.db > p.db { c } else { p });
        let mut start_sec = ((cl.first_sec as f64) - 5.0).max(0.0);
        let mut raw_end = ((cl.last_sec as f64) + 10.0).min(duration_sec);
        if raw_end - start_sec > MAX_CLIP_SEC {
            if (peak.sec as f64) > start_sec + MAX_CLIP_SEC - 5.0 {
                start_sec = ((peak.sec as f64) - (MAX_CLIP_SEC * 0.65).floor())
                    .min(raw_end - MAX_CLIP_SEC)
                    .max(0.0);
            }
            raw_end = (start_sec + MAX_CLIP_SEC).min(duration_sec);
        }
        let end_sec = raw_end.max(start_sec + MIN_CLIP_SEC).min(duration_sec);
        if end_sec - start_sec < MIN_CLIP_SEC && duration_sec >= MIN_CLIP_SEC {
            start_sec = (end_sec - MIN_CLIP_SEC).max(0.0);
        }

        let overlaps_existing = existing_candidates.iter().any(|c| {
            let ov = end_sec.min(c.end_sec) - start_sec.max(c.start_sec);
            ov >= 5.0
        });
        if overlaps_existing {
            continue;
        }

        let score = crate::events::js_round(peak.delta * 3.0 + (cl.items.len() as f64) * 2.0);
        let ratio = round1(peak.delta / preset.audio_db_delta.max(2.0));
        let confidence =
            crate::events::js_round(45.0 + peak.delta * 3.5 + (peak.z * 3.0).min(18.0)).min(95.0);
        let start_rounded = round1(start_sec);
        let end_rounded = round1(end_sec);
        let id = format!("a_{}", start_sec.floor() as i64);

        let obj = json!({
            "id": id,
            "startSec": start_rounded,
            "endSec": end_rounded,
            "peakSec": peak.sec,
            "score": score,
            "peakScore": round1(peak.delta),
            "baseline": round1(stats.med),
            "ratio": ratio.max(1.5),
            "confidence": confidence,
            "reason": "audio_spike",
            "mood": "audio",
            "hasAudioPeak": true,
            "summary": {
                "chats": 0,
                "gifts": 0,
                "likes": 0,
                "diamonds": 0,
                "follows": 0,
                "shares": 0,
                "subscribes": 0,
                "uniqueUsers": 0,
                "topGift": Value::Null,
                "topUser": Value::Null,
                "topKeywords": [format!("+{}dB", round1(peak.delta))],
                "sampleQuotes": [],
            },
        });

        out.push(CandidateItem {
            id,
            start_sec: start_rounded,
            end_sec: end_rounded,
            score,
            json: obj,
        });
    }

    out.sort_by(|a, b| b.score.total_cmp(&a.score));
    out.truncate(8);
    out
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalyzeOpts {
    pub start_ms: Option<f64>,
    #[serde(default)]
    pub meta_dur_sec: f64,
    #[serde(default)]
    pub mtime_ms: f64,
    pub sensitivity: Option<String>,
    pub audio_rms_by_sec: Option<Vec<f64>>,
    pub max_bytes: Option<u64>,
}

pub fn analyze_highlights(events_file: &Path, opts: AnalyzeOpts) -> Result<Value, String> {
    let preset = get_preset(opts.sensitivity.as_deref());
    let max_bytes = opts.max_bytes.unwrap_or(DEFAULT_MAX_EVENTS_FILE_BYTES);
    let events = read_events(events_file, true, max_bytes)?;

    let first_event_ts = events
        .iter()
        .find_map(|e| e.ts.filter(|&t| t.is_finite() && t > 0.0))
        .unwrap_or(0.0);

    let start_ms = match opts.start_ms.filter(|&s| s.is_finite() && s != 0.0) {
        Some(s) => s,
        None => {
            if opts.meta_dur_sec > 0.0 {
                crate::events::js_round(opts.mtime_ms - opts.meta_dur_sec * 1000.0)
            } else if first_event_ts > 0.0 {
                first_event_ts
            } else {
                crate::events::js_round(opts.mtime_ms)
            }
        }
    };

    let raw_mtime_dur = (opts.mtime_ms - start_ms) / 1000.0;
    let mtime_dur_sec = if raw_mtime_dur.is_finite() && raw_mtime_dur > 0.0 {
        raw_mtime_dur.min(MAX_ANALYSIS_DUR_SEC)
    } else {
        0.0
    };

    let last_event_ts = events
        .iter()
        .rev()
        .find_map(|e| e.ts.filter(|&t| t.is_finite()))
        .unwrap_or(0.0);

    let last_event_sec = if last_event_ts > start_ms {
        ((last_event_ts - start_ms) / 1000.0).min(MAX_ANALYSIS_DUR_SEC)
    } else {
        0.0
    };

    let audio_rms = opts.audio_rms_by_sec.as_deref();
    let audio_dur_sec = audio_rms.map(|a| a.len() as f64).unwrap_or(0.0);
    let base_dur = if opts.meta_dur_sec > 0.0 {
        opts.meta_dur_sec
    } else if audio_dur_sec > 0.0 {
        audio_dur_sec
    } else {
        mtime_dur_sec.max(60.0)
    };
    let duration_sec = audio_dur_sec
        .max(base_dur)
        .max(last_event_sec)
        .min(MAX_ANALYSIS_DUR_SEC);

    let audio_stats = compute_audio_stats(audio_rms);

    if events.len() < 5 {
        let mut audio_candidates = if audio_rms.is_some() {
            find_audio_only_candidates(audio_rms, &[], duration_sec, preset, audio_stats)
        } else {
            Vec::new()
        };
        if !audio_candidates.is_empty() {
            audio_candidates.sort_by(|a, b| a.start_sec.total_cmp(&b.start_sec));
            let cands: Vec<Value> = audio_candidates.into_iter().map(|c| c.json).collect();
            let stats = json!({
                "totalEvents": events.len(),
                "durationSec": crate::events::js_round(duration_sec),
                "bucketCount": 0,
                "spikeBuckets": 0,
                "pkWindows": 0,
                "audioPeaksCount": cands.len(),
                "audioAnalyzed": true,
                "sensitivity": preset.name,
                "usedFallback": false,
            });
            return Ok(json!({
                "ok": true,
                "candidates": cands,
                "usedFallback": false,
                "audioOnly": true,
                "stats": stats,
            }));
        }
        let saved_stats = json!({
            "totalEvents": events.len(),
            "durationSec": duration_sec,
            "sensitivity": preset.name,
            "audioAnalyzed": audio_rms.is_some(),
        });
        return Ok(json!({
            "ok": true,
            "candidates": [],
            "reason": "too few events",
            "_savedStats": saved_stats,
        }));
    }

    let buckets = bucketize(&events, start_ms, duration_sec);
    let mut spikes = find_spike_buckets(&buckets, preset);
    let mut used_fallback = false;
    if spikes.is_empty() {
        spikes = top_moment_buckets(&buckets);
        used_fallback = !spikes.is_empty();
    }

    let spike_candidates = merge_spikes(
        &spikes,
        &buckets,
        &events,
        duration_sec,
        start_ms,
        preset,
        audio_rms,
        audio_stats,
    );

    let pk_candidates = find_pk_windows(
        &events,
        start_ms,
        audio_rms,
        preset,
        audio_stats,
        duration_sec,
    );
    let deduped_spikes = dedupe_spikes_against_pks(spike_candidates, &pk_candidates);

    let mut base_candidates = Vec::with_capacity(pk_candidates.len() + deduped_spikes.len());
    base_candidates.extend(pk_candidates.iter().cloned());
    base_candidates.extend(deduped_spikes);

    let audio_candidates = if audio_rms.is_some() {
        find_audio_only_candidates(
            audio_rms,
            &base_candidates,
            duration_sec,
            preset,
            audio_stats,
        )
    } else {
        Vec::new()
    };

    let audio_peaks_count = audio_candidates.len();
    let pk_windows_count = pk_candidates.len();
    let mut raw_candidates = base_candidates;
    raw_candidates.extend(audio_candidates);
    raw_candidates.sort_by(|a, b| a.start_sec.total_cmp(&b.start_sec));

    let mut seen_ids: AHashSet<String> = AHashSet::new();
    let mut candidates = Vec::with_capacity(raw_candidates.len());
    for mut c in raw_candidates {
        let mut id = c.id.clone();
        let mut n = 2usize;
        while seen_ids.contains(&id) {
            id = format!("{}_{}", c.id, n);
            n += 1;
        }
        seen_ids.insert(id.clone());
        if id != c.id {
            if let Some(obj) = c.json.as_object_mut() {
                obj.insert("id".to_string(), Value::String(id));
            }
        }
        candidates.push(c.json);
    }

    let stats = json!({
        "totalEvents": events.len(),
        "durationSec": crate::events::js_round(duration_sec),
        "bucketCount": buckets.len(),
        "spikeBuckets": spikes.len(),
        "pkWindows": pk_windows_count,
        "audioPeaksCount": audio_peaks_count,
        "audioAnalyzed": audio_rms.is_some(),
        "sensitivity": preset.name,
        "usedFallback": used_fallback,
    });

    Ok(json!({
        "ok": true,
        "candidates": candidates,
        "usedFallback": used_fallback,
        "stats": stats,
    }))
}
