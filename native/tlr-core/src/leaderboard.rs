// native/tlr-core/src/leaderboard.rs — Exact Rust port of lib/leaderboard.js (single-pass zero-copy borrowing).

use crate::events::{non_empty_str, read_events, round1, Event, DEFAULT_MAX_EVENTS_FILE_BYTES};
use ahash::RandomState;
use indexmap::IndexMap;
use serde_json::{json, Value};
use std::path::Path;

const TOP_LIMIT: usize = 10;
const TOP_LIMIT_OVERALL: usize = 15;

const W_CHAT: f64 = 1.0;
const W_GIFT: f64 = 8.0;
const W_DIAMD: f64 = 0.5;
const W_LIKE: f64 = 0.1;
const W_FOLLOW: f64 = 3.0;
const W_SHARE: f64 = 2.0;
const W_SUBSCRIBE: f64 = 20.0;
const W_ENVELOPE: f64 = 15.0;

#[inline]
fn is_active_user_event(ty: &str) -> bool {
    matches!(
        ty,
        "chat"
            | "gift"
            | "like"
            | "follow"
            | "social"
            | "share"
            | "subscribe"
            | "superFan"
            | "envelope"
            | "superFanBox"
    )
}

#[inline]
fn event_score(ev: &Event) -> f64 {
    match ev.type_str() {
        "chat" => W_CHAT,
        "gift" => {
            W_GIFT
                + ev.diamond_count.non_neg(0.0)
                    * ev.repeat_count.non_neg(1.0).max(1.0)
                    * W_DIAMD
        }
        "like" => ev.like_count.non_neg(1.0).max(1.0) * W_LIKE,
        "follow" | "social" => W_FOLLOW,
        "share" => W_SHARE,
        "subscribe" | "superFan" => W_SUBSCRIBE,
        "envelope" | "superFanBox" => W_ENVELOPE,
        _ => 0.0,
    }
}

struct UserAgg<'a> {
    unique_id: Option<&'a str>,
    nickname: &'a str,
    avatar: Option<&'a str>,
    chats: u64,
    gifts: f64,
    diamonds: f64,
    likes: u64,
    follows: u64,
    shares: u64,
    score: f64,
    top_gift_name: Option<(&'a str, f64)>,
    gift_counts: IndexMap<&'a str, f64, RandomState>,
}

impl<'a> UserAgg<'a> {
    fn stripped_json(&self) -> Value {
        let top_gift_val = match &self.top_gift_name {
            Some((name, cnt)) => json!({ "name": name, "count": cnt }),
            None => Value::Null,
        };
        json!({
            "uniqueId": self.unique_id,
            "nickname": self.nickname,
            "avatar": self.avatar,
            "chats": self.chats,
            "gifts": self.gifts,
            "diamonds": self.diamonds,
            "likes": self.likes,
            "follows": self.follows,
            "shares": self.shares,
            "score": self.score,
            "topGiftName": top_gift_val,
        })
    }
}

struct GiftSummaryEntry<'a> {
    name: &'a str,
    count: f64,
    diamonds: f64,
}

#[derive(Clone, Copy)]
enum SortMetric {
    Score,
    Diamonds,
    Chats,
    Likes,
    Follows,
}

impl SortMetric {
    #[inline]
    fn get(self, e: &UserAgg) -> f64 {
        match self {
            SortMetric::Score => e.score,
            SortMetric::Diamonds => e.diamonds,
            SortMetric::Chats => e.chats as f64,
            SortMetric::Likes => e.likes as f64,
            SortMetric::Follows => e.follows as f64,
        }
    }
}

fn top_by(entries: &[UserAgg], metric: SortMetric, limit: usize) -> Vec<Value> {
    let mut filtered: Vec<&UserAgg> = entries.iter().filter(|e| metric.get(e) > 0.0).collect();
    filtered.sort_by(|a, b| metric.get(b).total_cmp(&metric.get(a)));
    filtered
        .into_iter()
        .take(limit)
        .map(|e| e.stripped_json())
        .collect()
}

pub fn build_leaderboard(
    events_file: &Path,
    recording_name: &str,
    start_ms: Option<f64>,
    max_bytes: Option<u64>,
) -> Result<Value, String> {
    let max_b = max_bytes.unwrap_or(DEFAULT_MAX_EVENTS_FILE_BYTES);
    let events = read_events(events_file, true, max_b)?;

    let mut users: IndexMap<&str, UserAgg, RandomState> = IndexMap::default();
    let mut total_gifts = 0.0f64;
    let mut total_diamonds = 0.0f64;
    let mut gift_breakdown: IndexMap<&str, GiftSummaryEntry, RandomState> = IndexMap::default();

    for ev in events.iter() {
        let ty = ev.type_str();
        if ty == "gift" {
            let cnt = ev.repeat_count.non_neg(1.0).max(1.0);
            let dmd = ev.diamond_count.non_neg(0.0) * cnt;
            total_gifts += cnt;
            total_diamonds += dmd;
            if let Some(gname) = non_empty_str(ev.gift_name.as_deref()) {
                let cur = gift_breakdown
                    .entry(gname)
                    .or_insert(GiftSummaryEntry {
                        name: gname,
                        count: 0.0,
                        diamonds: 0.0,
                    });
                cur.count += cnt;
                cur.diamonds += dmd;
            }
        }

        if !is_active_user_event(ty) {
            continue;
        }
        let Some(u) = ev.user.as_ref() else {
            continue;
        };
        let uid = non_empty_str(u.unique_id.as_deref());
        let nick = non_empty_str(u.nickname.as_deref());
        let Some(key) = uid.or(nick) else {
            continue;
        };

        let entry = users.entry(key).or_insert_with(|| UserAgg {
            unique_id: uid,
            nickname: nick.or(uid).unwrap_or("?"),
            avatar: non_empty_str(u.profile_picture_url.as_deref()),
            chats: 0,
            gifts: 0.0,
            diamonds: 0.0,
            likes: 0,
            follows: 0,
            shares: 0,
            score: 0.0,
            top_gift_name: None,
            gift_counts: IndexMap::default(),
        });

        if let Some(pic) = non_empty_str(u.profile_picture_url.as_deref()) {
            entry.avatar = Some(pic);
        }
        if let Some(n) = nick {
            entry.nickname = n;
        }
        if entry.unique_id.is_none() {
            if let Some(id) = uid {
                entry.unique_id = Some(id);
            }
        }

        match ty {
            "chat" => entry.chats += 1,
            "gift" => {
                let cnt = ev.repeat_count.non_neg(1.0).max(1.0);
                let diamonds = ev.diamond_count.non_neg(0.0) * cnt;
                entry.gifts += cnt;
                entry.diamonds += diamonds;
                if let Some(gname) = non_empty_str(ev.gift_name.as_deref()) {
                    *entry.gift_counts.entry(gname).or_insert(0.0) += cnt;
                }
            }
            "like" => entry.likes += ev.like_count.non_neg(1.0).max(1.0) as u64,
            "follow" | "social" => entry.follows += 1,
            "share" => entry.shares += 1,
            "subscribe" | "superFan" | "envelope" | "superFanBox" => {}
            _ => continue,
        }
        entry.score += event_score(ev);
    }

    let mut entries: Vec<UserAgg> = users.into_values().collect();
    let mut total_chats = 0u64;
    let mut total_likes = 0u64;
    let mut total_follows = 0u64;
    let mut total_shares = 0u64;

    for e in &mut entries {
        if !e.gift_counts.is_empty() {
            let mut top: Option<(&str, f64)> = None;
            for (name, cnt) in e.gift_counts.drain(..) {
                if top.as_ref().is_none_or(|t| cnt > t.1) {
                    top = Some((name, cnt));
                }
            }
            e.top_gift_name = top;
        }
        e.score = round1(e.score);
        total_chats += e.chats;
        total_likes += e.likes;
        total_follows += e.follows;
        total_shares += e.shares;
    }

    let mut gift_summary_vec: Vec<GiftSummaryEntry> = gift_breakdown.into_values().collect();
    gift_summary_vec.sort_by(|a, b| {
        b.diamonds
            .total_cmp(&a.diamonds)
            .then_with(|| b.count.total_cmp(&a.count))
    });
    let gift_summary: Vec<Value> = gift_summary_vec
        .into_iter()
        .take(8)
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
        "startMs": start_ms,
        "totals": {
            "diamonds": total_diamonds,
            "chats": total_chats,
            "gifts": total_gifts,
            "likes": total_likes,
            "follows": total_follows,
            "shares": total_shares,
            "uniqueUsers": entries.len(),
            "eventCount": events.len(),
        },
        "giftSummary": gift_summary,
        "overall": top_by(&entries, SortMetric::Score, TOP_LIMIT_OVERALL),
        "topGifters": top_by(&entries, SortMetric::Diamonds, TOP_LIMIT),
        "topChatters": top_by(&entries, SortMetric::Chats, TOP_LIMIT),
        "topLikers": top_by(&entries, SortMetric::Likes, TOP_LIMIT),
        "topFollowers": top_by(&entries, SortMetric::Follows, TOP_LIMIT),
    }))
}
