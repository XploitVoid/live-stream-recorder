// native/tlr-core/src/chat_parsers.rs — High-speed SOOP Korea binary & Twitch IRCv3 chat parsers.

use crate::events::strip_control_chars;
use ahash::AHashMap;
use serde_json::{json, Map, Value};

#[inline]
fn non_empty_slice(s: &str) -> Option<&str> {
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

#[inline]
fn parse_soop_count(raw: Option<&str>) -> f64 {
    let Some(s) = raw else {
        return 1.0;
    };
    let t = s.trim();
    if t.is_empty() {
        return 1.0;
    }
    match t.parse::<f64>() {
        Ok(v) if v.is_finite() && v > 0.0 => v.max(1.0),
        _ => 1.0,
    }
}

fn build_user_value(
    unique_id: Option<&str>,
    nickname: Option<&str>,
    user_id: Option<&str>,
) -> Value {
    let mut m = Map::new();
    if let Some(uid) = unique_id.and_then(non_empty_slice) {
        m.insert("uniqueId".to_string(), Value::String(uid.to_string()));
    }
    if let Some(nick) = nickname.and_then(non_empty_slice) {
        m.insert("nickname".to_string(), Value::String(nick.to_string()));
    }
    if let Some(id) = user_id.and_then(non_empty_slice) {
        m.insert("userId".to_string(), Value::String(id.to_string()));
    }
    Value::Object(m)
}

/// Exact Rust port of `lib/providers/chat/soop-chat.js:parseSoopKoreaPacket`.
pub fn decode_soop_packets(raw: &[u8]) -> Option<Value> {
    if raw.len() < 14 || raw[0] != 0x1b || raw[1] != 0x09 {
        return None;
    }

    let mut packets: Vec<Value> = Vec::new();
    let mut all_events: Vec<Value> = Vec::new();
    let mut offset: usize = 0;

    while offset + 14 <= raw.len() && raw[offset] == 0x1b && raw[offset + 1] == 0x09 {
        let service_code = String::from_utf8_lossy(&raw[offset + 2..offset + 6]).into_owned();
        let len_slice = &raw[offset + 6..offset + 12];
        let parsed_len = if len_slice.iter().all(|b| b.is_ascii_digit()) {
            std::str::from_utf8(len_slice)
                .ok()
                .and_then(|s| s.parse::<usize>().ok())
        } else {
            None
        };

        let body_start = offset + 14;
        let body_end = match parsed_len {
            Some(l) if body_start.saturating_add(l) <= raw.len() => body_start + l,
            _ => raw.len(),
        };

        let body = String::from_utf8_lossy(&raw[body_start..body_end]);
        let trimmed_body = body.strip_prefix('\x0c').unwrap_or(&body);
        let raw_parts: Vec<&str> = trimmed_body.split('\x0c').collect();
        let mut events: Vec<Value> = Vec::new();

        if service_code == "0005" {
            let comment = strip_control_chars(raw_parts.first().copied().unwrap_or(""), 500);
            let p1 = raw_parts.get(1).copied().unwrap_or("");
            let p5 = raw_parts.get(5).copied().unwrap_or("");
            let uid = strip_control_chars(p1, 80).to_lowercase();
            let nick_src = non_empty_slice(p5).or_else(|| non_empty_slice(p1)).unwrap_or("?");
            let nickname_clean = strip_control_chars(nick_src, 80);
            let nickname = non_empty_slice(&nickname_clean).unwrap_or("?");
            if !comment.is_empty() {
                events.push(json!({
                    "type": "chat",
                    "user": build_user_value(Some(&uid), Some(nickname), None),
                    "comment": comment,
                }));
            }
        } else if service_code == "0018" || service_code == "0033" {
            let p0 = raw_parts.first().copied().unwrap_or("");
            let p1 = raw_parts.get(1).copied().unwrap_or("");
            let p2 = raw_parts.get(2).copied().unwrap_or("");
            let uid_src = non_empty_slice(p1).or_else(|| non_empty_slice(p0)).unwrap_or("");
            let uid = strip_control_chars(uid_src, 80).to_lowercase();
            let nick_src = non_empty_slice(p2).or_else(|| non_empty_slice(p1)).unwrap_or("Fan");
            let nickname_clean = strip_control_chars(nick_src, 80);
            let nickname = non_empty_slice(&nickname_clean).unwrap_or("Fan");
            let count = parse_soop_count(raw_parts.get(3).copied());
            events.push(json!({
                "type": "gift",
                "user": build_user_value(Some(&uid), Some(nickname), None),
                "giftName": "Star Balloon",
                "repeatCount": count,
                "diamondCount": 10,
            }));
        }

        let parts_json: Vec<Value> = raw_parts
            .iter()
            .map(|p| Value::String((*p).to_string()))
            .collect();
        all_events.extend(events.iter().cloned());
        packets.push(json!({
            "serviceCode": service_code,
            "parts": parts_json,
            "events": events,
        }));

        if body_end <= offset {
            break;
        }
        offset = body_end;
    }

    if packets.is_empty() {
        return None;
    }
    let first = &packets[0];
    Some(json!({
        "serviceCode": first["serviceCode"],
        "parts": first["parts"],
        "events": all_events,
        "packets": packets,
    }))
}

/// Single-pass IRCv3 tag value unescaper matching `unescapeIrcTag`.
pub fn unescape_irc_tag(val: &str) -> String {
    if !val.as_bytes().contains(&b'\\') {
        return val.to_string();
    }
    let mut out = String::with_capacity(val.len());
    let mut chars = val.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('s') => out.push(' '),
                Some(':') => out.push(';'),
                Some('\\') => out.push('\\'),
                Some('r') => out.push('\r'),
                Some('n') => out.push('\n'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

pub fn parse_twitch_irc_line(raw: &str) -> Option<Value> {
    let line = raw.strip_suffix('\n').unwrap_or(raw);
    let line = line.strip_suffix('\r').unwrap_or(line);
    if line.is_empty() {
        return None;
    }

    let bytes = line.as_bytes();
    let mut idx = 0usize;
    let mut tags: AHashMap<String, String> = AHashMap::new();

    if bytes.first() == Some(&b'@') {
        let sp = line[1..].find(' ').map(|p| p + 1)?;
        let raw_tags = &line[1..sp];
        for part in raw_tags.split(';') {
            if let Some(eq) = part.find('=') {
                tags.insert(part[..eq].to_string(), unescape_irc_tag(&part[eq + 1..]));
            } else {
                tags.insert(part.to_string(), String::new());
            }
        }
        idx = sp + 1;
        while idx < bytes.len() && bytes[idx] == b' ' {
            idx += 1;
        }
    }

    let mut prefix = "";
    if idx < bytes.len() && bytes[idx] == b':' {
        let sp = line[idx + 1..].find(' ').map(|p| idx + 1 + p)?;
        prefix = &line[idx + 1..sp];
        idx = sp + 1;
        while idx < bytes.len() && bytes[idx] == b' ' {
            idx += 1;
        }
    }

    let (head, trailing) = if let Some(rel) = line[idx..].find(" :") {
        (&line[idx..idx + rel], &line[idx + rel + 2..])
    } else {
        (&line[idx..], "")
    };

    let mut parts_iter = head.split_whitespace();
    let command = parts_iter.next()?.to_ascii_uppercase();
    if command.is_empty() {
        return None;
    }
    let params: Vec<Value> = parts_iter.map(|s| Value::String(s.to_string())).collect();

    if command == "PING" {
        return Some(json!({
            "command": "PING",
            "trailing": trailing,
            "events": [],
        }));
    }

    if command == "RECONNECT" {
        return Some(json!({
            "command": "RECONNECT",
            "events": [],
        }));
    }

    let nick_from_prefix = prefix.split('!').next().and_then(non_empty_slice);
    let tag_display = tags
        .get("display-name")
        .map(String::as_str)
        .and_then(non_empty_slice);
    let display_name = tag_display.or(nick_from_prefix);
    let unique_id = nick_from_prefix
        .or(tag_display)
        .map(|s| s.to_lowercase())
        .filter(|s| !s.is_empty());
    let nickname = display_name.or(unique_id.as_deref());
    let user_id = tags
        .get("user-id")
        .map(String::as_str)
        .and_then(non_empty_slice);
    let user_val = build_user_value(unique_id.as_deref(), nickname, user_id);

    let tags_map: Map<String, Value> = tags
        .into_iter()
        .map(|(k, v)| (k, Value::String(v)))
        .collect();
    let tags_val = Value::Object(tags_map);

    if command == "PRIVMSG" {
        let comment = strip_control_chars(trailing, 500);
        let mut events = Vec::new();
        if !comment.is_empty() {
            events.push(json!({
                "type": "chat",
                "user": user_val.clone(),
                "comment": comment,
            }));
        }
        let bits = tags_val
            .get("bits")
            .and_then(|v| v.as_str())
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|b| b.is_finite() && *b > 0.0);
        if let Some(b) = bits {
            events.push(json!({
                "type": "gift",
                "user": user_val,
                "giftName": "Bits",
                "diamondCount": b,
                "repeatCount": 1,
            }));
        }
        return Some(json!({
            "command": command,
            "params": params,
            "tags": tags_val,
            "events": events,
        }));
    }

    if command == "USERNOTICE" {
        let msg_id = tags_val
            .get("msg-id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_lowercase())
            .unwrap_or_default();
        let mut events = Vec::new();
        if matches!(
            msg_id.as_str(),
            "sub" | "resub" | "subgift" | "submysterygift" | "anonsubgift"
        ) {
            let label_src = tags_val
                .get("system-msg")
                .and_then(|v| v.as_str())
                .and_then(non_empty_slice)
                .unwrap_or(&msg_id);
            let label = strip_control_chars(label_src, 200);
            let comment = strip_control_chars(trailing, 500);
            let mut ev_map = Map::new();
            ev_map.insert("type".to_string(), Value::String("subscribe".to_string()));
            ev_map.insert("user".to_string(), user_val);
            ev_map.insert("label".to_string(), Value::String(label));
            if !comment.is_empty() {
                ev_map.insert("comment".to_string(), Value::String(comment));
            }
            events.push(Value::Object(ev_map));
        }
        return Some(json!({
            "command": command,
            "params": params,
            "tags": tags_val,
            "events": events,
        }));
    }

    Some(json!({
        "command": command,
        "params": params,
        "tags": tags_val,
        "events": [],
    }))
}

pub fn parse_twitch_irc_batch(lines: &[String]) -> Vec<Value> {
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        if let Some(parsed) = parse_twitch_irc_line(line) {
            out.push(parsed);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_soop(code: &str, body: &str) -> Vec<u8> {
        let len_str = format!("{:06}", body.len());
        let mut out = Vec::new();
        out.extend_from_slice(b"\x1b\t");
        out.extend_from_slice(code.as_bytes());
        out.extend_from_slice(len_str.as_bytes());
        out.extend_from_slice(b"00");
        out.extend_from_slice(body.as_bytes());
        out
    }

    #[test]
    fn decodes_soop_multi_packets_and_truncated_tail() {
        let mut buf = make_soop("0005", "\x0chello\x07world\x0cAlice_ID\x0c0\x0c0\x0c0\x0c앨리스");
        buf.extend(make_soop("0018", "\x0cbj1\x0csender1\x0cSenderNick\x0c5"));
        let parsed = decode_soop_packets(&buf).unwrap();
        assert_eq!(parsed["serviceCode"], "0005");
        assert_eq!(parsed["packets"].as_array().unwrap().len(), 2);
        let evs = parsed["events"].as_array().unwrap();
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0]["type"], "chat");
        assert_eq!(evs[0]["comment"], "helloworld");
        assert_eq!(evs[0]["user"]["uniqueId"], "alice_id");
        assert_eq!(evs[0]["user"]["nickname"], "앨리스");
        assert_eq!(evs[1]["type"], "gift");
        assert_eq!(evs[1]["repeatCount"], 5.0);

        // Truncated length header falls back to end of buffer cleanly
        let bad = b"\x1b\t000500099900\x0chi\x0cu1\x0c\x0c\x0c\x0cNick1";
        let parsed_bad = decode_soop_packets(bad).unwrap();
        assert_eq!(parsed_bad["events"][0]["comment"], "hi");
    }

    #[test]
    fn parses_twitch_irc_batch_with_escapes_bits_and_usernotice() {
        let lines = vec![
            "@badge-info=;bits=500;display-name=Alice\\sOne;user-id=42 :alice!alice@alice.tmi.twitch.tv PRIVMSG #shroud :PogChamp สวัสดี 🔥".to_string(),
            "@display-name=Bob;msg-id=resub;system-msg=Bob\\ssubscribed\\sfor\\s3\\smonths!;user-id=99 :tmi.twitch.tv USERNOTICE #shroud :love\\sthe stream".to_string(),
            "PING :tmi.twitch.tv".to_string(),
            ":tmi.twitch.tv RECONNECT".to_string(),
            "".to_string(),
        ];
        let parsed = parse_twitch_irc_batch(&lines);
        assert_eq!(parsed.len(), 4);
        assert_eq!(parsed[0]["events"][0]["type"], "chat");
        assert_eq!(parsed[0]["events"][0]["user"]["nickname"], "Alice One");
        assert_eq!(parsed[0]["events"][1]["type"], "gift");
        assert_eq!(parsed[0]["events"][1]["diamondCount"], 500.0);
        assert_eq!(parsed[1]["events"][0]["type"], "subscribe");
        assert_eq!(
            parsed[1]["events"][0]["label"],
            "Bob subscribed for 3 months!"
        );
        assert_eq!(parsed[2]["command"], "PING");
        assert_eq!(parsed[3]["command"], "RECONNECT");
    }
}
