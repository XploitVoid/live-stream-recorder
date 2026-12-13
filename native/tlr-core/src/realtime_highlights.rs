// native/tlr-core/src/realtime_highlights.rs — O(1) amortized sliding-window realtime spike detector.

use crate::events::{non_empty_str, round1};
use crate::highlights::{classify_chat_reaction_flags, is_bot_or_command_parts};
use ahash::AHashMap;
use napi_derive::napi;
use std::collections::VecDeque;

const WINDOW_MS: f64 = 15_000.0;
const BIG_GIFT_THRESHOLD: f64 = 100.0;
const SPIKE_THRESHOLD: f64 = 50.0;
const SUB_BOMB_THRESHOLD: u32 = 3;
const CALLOUT_THRESHOLD: usize = 3;
const COOLDOWN_MS: f64 = 30_000.0;
const AUTO_CUT_PAD_PRE: f64 = 8.0;
const AUTO_CUT_PAD_POST: f64 = 15.0;
const MAX_AUTO_CLIPS: usize = 10;
const RECALIBRATE_INTERVAL: u64 = 1000;

const W_CHAT: f64 = 1.0;
const W_GIFT: f64 = 8.0;
const W_DIAMOND: f64 = 0.5;
const W_LIKE: f64 = 0.1;
const W_SUBSCRIBE: f64 = 20.0;

#[napi(object)]
#[derive(Clone, Debug)]
pub struct RealtimeEventInput {
    pub ts: f64,
    pub event_type: String,
    pub user_unique_id: Option<String>,
    pub user_nickname: Option<String>,
    pub comment: Option<String>,
    pub diamond_count: Option<f64>,
    pub repeat_count: Option<f64>,
    pub like_count: Option<f64>,
}

#[napi(object)]
#[derive(Clone, Debug, PartialEq)]
pub struct HighlightMark {
    pub ts: f64,
    pub reason: String,
    pub score: f64,
}

#[napi(object)]
#[derive(Clone, Debug, PartialEq)]
pub struct ClipWindow {
    pub start_sec: f64,
    pub end_sec: f64,
    pub reason: String,
    pub score: f64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WindowEventKind {
    Chat,
    Sub,
    Other,
}

struct WindowEvent {
    ts: f64,
    score: f64,
    kind: WindowEventKind,
    user_key: Option<String>,
    is_callout: bool,
}

#[inline]
fn non_neg_opt(val: Option<f64>, fallback: f64) -> f64 {
    match val {
        Some(v) if v.is_finite() && v >= 0.0 => v,
        _ => fallback,
    }
}

#[inline]
fn event_score(ev: &RealtimeEventInput) -> f64 {
    match ev.event_type.as_str() {
        "chat" => W_CHAT,
        "gift" => {
            W_GIFT
                + non_neg_opt(ev.diamond_count, 0.0)
                    * non_neg_opt(ev.repeat_count, 1.0).max(1.0)
                    * W_DIAMOND
        }
        "like" => non_neg_opt(ev.like_count, 1.0).max(1.0) * W_LIKE,
        "subscribe" | "superFan" => W_SUBSCRIBE,
        "envelope" | "superFanBox" => 15.0,
        "goalUpdate" => 10.0,
        "pkTask" | "pkItemCard" => 6.0,
        _ => 0.0,
    }
}

#[inline]
fn dec_map(map: &mut AHashMap<String, u32>, key: &str) {
    if let Some(count) = map.get_mut(key) {
        if *count <= 1 {
            map.remove(key);
        } else {
            *count -= 1;
        }
    }
}

#[napi]
pub struct NativeRealtimeDetector {
    #[allow(dead_code)]
    username: String,
    events: VecDeque<WindowEvent>,
    marks: Vec<HighlightMark>,
    last_trigger_ts: f64,
    last_pushed_ts: f64,
    baseline_ema: f64,
    last_ema_ts: f64,
    window_score: f64,
    sub_count: u32,
    user_chat_counts: AHashMap<String, u32>,
    callout_user_counts: AHashMap<String, u32>,
    pushed_count: u64,
}

#[napi]
impl NativeRealtimeDetector {
    #[napi(constructor)]
    pub fn new(username: String) -> Self {
        Self {
            username,
            events: VecDeque::with_capacity(256),
            marks: Vec::new(),
            last_trigger_ts: 0.0,
            last_pushed_ts: 0.0,
            baseline_ema: 0.0,
            last_ema_ts: 0.0,
            window_score: 0.0,
            sub_count: 0,
            user_chat_counts: AHashMap::new(),
            callout_user_counts: AHashMap::new(),
            pushed_count: 0,
        }
    }

    fn prune_before(&mut self, cutoff: f64) {
        while let Some(front) = self.events.front() {
            if front.ts >= cutoff {
                break;
            }
            let old = self.events.pop_front().expect("checked front");
            self.window_score -= old.score;
            if old.kind == WindowEventKind::Sub {
                self.sub_count = self.sub_count.saturating_sub(1);
            }
            if old.kind == WindowEventKind::Chat {
                if let Some(ref uk) = old.user_key {
                    dec_map(&mut self.user_chat_counts, uk);
                }
            }
            if old.is_callout {
                if let Some(ref uk) = old.user_key {
                    dec_map(&mut self.callout_user_counts, uk);
                }
            }
        }
        if self.events.is_empty() || self.window_score < 0.0 {
            self.window_score = 0.0;
        }
    }

    fn push_window_event(&mut self, ev: WindowEvent) {
        self.window_score += ev.score;
        if ev.kind == WindowEventKind::Sub {
            self.sub_count = self.sub_count.saturating_add(1);
        }
        if ev.kind == WindowEventKind::Chat {
            if let Some(ref uk) = ev.user_key {
                *self.user_chat_counts.entry(uk.clone()).or_insert(0) += 1;
            }
        }
        if ev.is_callout {
            if let Some(ref uk) = ev.user_key {
                *self.callout_user_counts.entry(uk.clone()).or_insert(0) += 1;
            }
        }

        // Fast path: timestamps arrive in non-decreasing order.
        if self.events.back().is_none_or(|back| ev.ts >= back.ts) {
            self.events.push_back(ev);
        } else {
            // Keep VecDeque sorted by ts so pop_front() stays O(1) amortized.
            let mut pos = self.events.len();
            while pos > 0 && self.events[pos - 1].ts > ev.ts {
                pos -= 1;
            }
            self.events.insert(pos, ev);
        }

        self.pushed_count = self.pushed_count.wrapping_add(1);
        if self.pushed_count.is_multiple_of(RECALIBRATE_INTERVAL) {
            self.window_score = self.events.iter().map(|e| e.score).sum();
        }
    }

    fn trigger(&mut self, ts: f64, reason: &str, score: f64) -> Option<HighlightMark> {
        if ts - self.last_trigger_ts < COOLDOWN_MS {
            return None;
        }
        self.last_trigger_ts = ts;
        let mark = HighlightMark {
            ts,
            reason: reason.to_string(),
            score,
        };
        self.marks.push(mark.clone());
        Some(mark)
    }

    #[napi]
    pub fn on_event(&mut self, ev: RealtimeEventInput) -> Option<HighlightMark> {
        if !ev.ts.is_finite() || ev.ts == 0.0 {
            return None;
        }

        if ev.event_type == "pkStart" {
            return self.trigger(ev.ts, "pk_start", BIG_GIFT_THRESHOLD);
        }

        if ev.event_type == "chat"
            && is_bot_or_command_parts(
                &ev.event_type,
                ev.comment.as_deref(),
                ev.user_unique_id.as_deref(),
                ev.user_nickname.as_deref(),
            )
        {
            return None;
        }

        let base_score = event_score(&ev);
        if base_score <= 0.0 {
            return None;
        }

        let cutoff = ev.ts - WINDOW_MS;
        if !self.events.is_empty() && ev.ts < self.last_pushed_ts - WINDOW_MS {
            return None;
        }
        self.prune_before(cutoff);

        let user_key = non_empty_str(ev.user_unique_id.as_deref())
            .or_else(|| non_empty_str(ev.user_nickname.as_deref()))
            .map(|s| s.to_string());

        let mut eff_score = base_score;
        let mut is_callout = false;
        let kind = match ev.event_type.as_str() {
            "chat" => {
                let prev_by_user = user_key
                    .as_deref()
                    .and_then(|k| self.user_chat_counts.get(k).copied())
                    .unwrap_or(0);
                let mult = match prev_by_user {
                    0 => 1.0,
                    1 => 0.65,
                    2 => 0.35,
                    _ => 0.15,
                };
                let trimmed = ev.comment.as_deref().map(str::trim).unwrap_or("");
                let (has_mood, clip_callout, _) = classify_chat_reaction_flags(trimmed);
                is_callout = clip_callout;
                eff_score = (base_score
                    + if has_mood { 0.6 } else { 0.0 }
                    + if is_callout { 3.0 } else { 0.0 })
                    * mult;
                WindowEventKind::Chat
            }
            "subscribe" | "superFan" => WindowEventKind::Sub,
            _ => WindowEventKind::Other,
        };

        self.last_pushed_ts = ev.ts;
        self.push_window_event(WindowEvent {
            ts: ev.ts,
            score: eff_score,
            kind,
            user_key,
            is_callout,
        });

        let window_score = self.window_score;
        if ev.ts - self.last_ema_ts >= WINDOW_MS {
            self.last_ema_ts = ev.ts;
            let base_cap = if self.baseline_ema == 0.0 {
                SPIKE_THRESHOLD
            } else {
                self.baseline_ema * 2.0
            };
            let sample = window_score.min((SPIKE_THRESHOLD * 1.5).max(base_cap));
            self.baseline_ema = if self.baseline_ema == 0.0 {
                sample * 0.5
            } else {
                self.baseline_ema * 0.8 + sample * 0.2
            };
        }

        // 1. Instant big-gift trigger
        if ev.event_type == "gift" {
            let total_diamonds =
                non_neg_opt(ev.diamond_count, 0.0) * non_neg_opt(ev.repeat_count, 1.0).max(1.0);
            if total_diamonds >= BIG_GIFT_THRESHOLD {
                return self.trigger(ev.ts, "big_gift", total_diamonds);
            }
        }

        // 2. Instant sub_bomb trigger
        if self.sub_count >= SUB_BOMB_THRESHOLD {
            return self.trigger(ev.ts, "sub_bomb", (self.sub_count as f64) * W_SUBSCRIBE);
        }

        // 3. Instant clip_callout trigger (>= 3 unique users in window)
        if is_callout && self.callout_user_counts.len() >= CALLOUT_THRESHOLD {
            return self.trigger(
                ev.ts,
                "clip_callout",
                (self.callout_user_counts.len() as f64) * 15.0,
            );
        }

        // 4. Adaptive window score threshold
        let adaptive_threshold = SPIKE_THRESHOLD.max(self.baseline_ema * 2.5);
        if window_score >= adaptive_threshold {
            return self.trigger(ev.ts, "spike", round1(window_score));
        }

        None
    }

    #[napi]
    pub fn on_events_batch(&mut self, events: Vec<RealtimeEventInput>) -> Vec<HighlightMark> {
        let mut out = Vec::new();
        for ev in events {
            if let Some(mark) = self.on_event(ev) {
                out.push(mark);
            }
        }
        out
    }

    #[napi]
    pub fn get_marks(&self) -> Vec<HighlightMark> {
        self.marks.clone()
    }

    #[napi]
    pub fn finalize_marks(
        &self,
        recording_start_ms: f64,
        total_dur_sec: Option<f64>,
    ) -> Vec<ClipWindow> {
        if self.marks.is_empty() || !recording_start_ms.is_finite() {
            return Vec::new();
        }
        let max_dur = total_dur_sec.filter(|v| v.is_finite() && *v > 0.0);

        let mut raw: Vec<ClipWindow> = self
            .marks
            .iter()
            .filter_map(|m| {
                let center_sec = (m.ts - recording_start_ms) / 1000.0;
                let start_sec = (center_sec - AUTO_CUT_PAD_PRE).max(0.0);
                let mut end_sec = center_sec + AUTO_CUT_PAD_POST;
                if let Some(cap) = max_dur {
                    end_sec = end_sec.min(cap);
                }
                if end_sec > start_sec {
                    Some(ClipWindow {
                        start_sec,
                        end_sec,
                        reason: m.reason.clone(),
                        score: m.score,
                    })
                } else {
                    None
                }
            })
            .collect();

        raw.sort_by(|a, b| a.start_sec.total_cmp(&b.start_sec));

        let mut merged: Vec<ClipWindow> = Vec::with_capacity(raw.len());
        for w in raw {
            if let Some(prev) = merged.last_mut() {
                if w.start_sec - prev.end_sec <= 10.0
                    && prev.end_sec.max(w.end_sec) - prev.start_sec <= 90.0
                {
                    prev.end_sec = prev.end_sec.max(w.end_sec);
                    if w.score > prev.score {
                        prev.reason = w.reason.clone();
                    }
                    prev.score = prev.score.max(w.score);
                    continue;
                }
            }
            merged.push(w);
        }

        merged.sort_by(|a, b| b.score.total_cmp(&a.score));
        merged.truncate(MAX_AUTO_CLIPS);
        merged.sort_by(|a, b| a.start_sec.total_cmp(&b.start_sec));
        merged
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat_ev(ts: f64, uid: &str, comment: &str) -> RealtimeEventInput {
        RealtimeEventInput {
            ts,
            event_type: "chat".to_string(),
            user_unique_id: Some(uid.to_string()),
            user_nickname: None,
            comment: Some(comment.to_string()),
            diamond_count: None,
            repeat_count: None,
            like_count: None,
        }
    }

    #[test]
    fn detects_pk_gift_sub_bomb_callout_and_spike_with_cooldown() {
        let mut det = NativeRealtimeDetector::new("tester".to_string());
        let base = 1_700_000_000_000.0;

        let pk = det.on_event(RealtimeEventInput {
            ts: base,
            event_type: "pkStart".to_string(),
            user_unique_id: None,
            user_nickname: None,
            comment: None,
            diamond_count: None,
            repeat_count: None,
            like_count: None,
        });
        assert_eq!(
            pk,
            Some(HighlightMark {
                ts: base,
                reason: "pk_start".to_string(),
                score: 100.0
            })
        );

        // Cooldown suppresses within 30s
        let suppressed = det.on_event(RealtimeEventInput {
            ts: base + 10_000.0,
            event_type: "gift".to_string(),
            user_unique_id: Some("g1".to_string()),
            user_nickname: None,
            comment: None,
            diamond_count: Some(200.0),
            repeat_count: Some(1.0),
            like_count: None,
        });
        assert!(suppressed.is_none());

        // Big gift after cooldown
        let big_gift = det.on_event(RealtimeEventInput {
            ts: base + 35_000.0,
            event_type: "gift".to_string(),
            user_unique_id: Some("g1".to_string()),
            user_nickname: None,
            comment: None,
            diamond_count: Some(20.0),
            repeat_count: Some(6.0),
            like_count: None,
        });
        assert_eq!(
            big_gift,
            Some(HighlightMark {
                ts: base + 35_000.0,
                reason: "big_gift".to_string(),
                score: 120.0
            })
        );

        // Bot/command ignored
        assert!(det.on_event(chat_ev(base + 70_000.0, "nightbot", "ตัดคลิป")).is_none());
        assert!(det.on_event(chat_ev(base + 70_100.0, "u1", "!clip ตัดคลิป")).is_none());

        // 3 unique users saying ตัดคลิป
        assert!(det.on_event(chat_ev(base + 71_000.0, "u1", "ตัดคลิป!")).is_none());
        assert!(det.on_event(chat_ev(base + 71_500.0, "u2", "clip it")).is_none());
        let callout = det.on_event(chat_ev(base + 72_000.0, "u3", "เก็บคลิปเลย"));
        assert_eq!(
            callout,
            Some(HighlightMark {
                ts: base + 72_000.0,
                reason: "clip_callout".to_string(),
                score: 45.0
            })
        );

        // Sub bomb after cooldown
        for i in 0..3 {
            let m = det.on_event(RealtimeEventInput {
                ts: base + 110_000.0 + (i as f64) * 500.0,
                event_type: "subscribe".to_string(),
                user_unique_id: Some(format!("s{i}")),
                user_nickname: None,
                comment: None,
                diamond_count: None,
                repeat_count: None,
                like_count: None,
            });
            if i < 2 {
                assert!(m.is_none());
            } else {
                assert_eq!(
                    m,
                    Some(HighlightMark {
                        ts: base + 111_000.0,
                        reason: "sub_bomb".to_string(),
                        score: 60.0
                    })
                );
            }
        }

        let wins = det.finalize_marks(base - 10_000.0, None);
        assert_eq!(wins.len(), 4);
    }

    #[test]
    fn prunes_sliding_window_and_rejects_stale_out_of_order() {
        let mut det = NativeRealtimeDetector::new("prune".to_string());
        let base = 1_700_000_000_000.0;

        det.on_event(chat_ev(base, "u1", "hello"));
        det.on_event(chat_ev(base + 10_000.0, "u2", "hello"));
        // Stale event (> 15s older than last pushed ts) is ignored
        det.on_event(chat_ev(base - 6_000.0, "u3", "stale"));
        assert_eq!(det.events.len(), 2);

        // Advance past window of first event
        det.on_event(chat_ev(base + 20_000.0, "u1", "fresh"));
        assert_eq!(det.events.len(), 2);
        assert_eq!(det.user_chat_counts.get("u1").copied(), Some(1));
    }
}
