// native/tlr-core/src/bilibili.rs — High-throughput binary Danmaku packet framing & zlib/brotli decoder.

use crate::events::{js_round, strip_control_chars};
use flate2::read::ZlibDecoder;
use serde_json::{json, Map, Value};
use std::io::Read;

const MAX_DECOMPRESS_BYTES: usize = 2 * 1024 * 1024;
const MAX_DEPTH: usize = 3;

fn is_allowed_bilibili_host(hostname: &str) -> bool {
    let h = hostname.trim().to_ascii_lowercase();
    const SUFFIXES: &[&str] = &[
        "bilibili.com",
        "bilivideo.com",
        "bilivideo.cn",
        "hdslb.com",
        "bilicdn1.com",
    ];
    SUFFIXES
        .iter()
        .any(|d| h == *d || (h.len() > d.len() && h.ends_with(d) && h.as_bytes()[h.len() - d.len() - 1] == b'.'))
}

fn normalize_bili_face_url(raw: Option<&Value>) -> Option<String> {
    let s = raw?.as_str()?.trim();
    if s.is_empty() || s.bytes().any(|b| b == b'\\' || b <= 0x20 || b == 0x7f) {
        return None;
    }
    let normalized = if s.starts_with("//") {
        format!("https:{s}")
    } else if s.len() >= 7 && s[..7].eq_ignore_ascii_case("http://") {
        format!("https://{}", &s[7..])
    } else if s.len() >= 8 && s[..8].eq_ignore_ascii_case("https://") {
        format!("https://{}", &s[8..])
    } else {
        return None;
    };
    let u = url::Url::parse(&normalized).ok()?;
    if u.scheme() != "https" || !u.username().is_empty() || u.password().is_some() {
        return None;
    }
    let host = u.host_str()?;
    if host.starts_with('[') {
        return None;
    }
    if is_allowed_bilibili_host(host) {
        Some(u.to_string())
    } else {
        None
    }
}

fn value_to_str(val: Option<&Value>) -> Option<String> {
    match val? {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(if *b { "true" } else { "false" }.to_string()),
        other => Some(other.to_string()),
    }
}

fn value_to_f64(val: Option<&Value>) -> Option<f64> {
    match val? {
        Value::Null => Some(0.0),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Number(n) => n.as_f64().filter(|v| v.is_finite()),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                Some(0.0)
            } else {
                t.parse::<f64>().ok().filter(|v| v.is_finite())
            }
        }
        _ => None,
    }
}

fn parse_danmaku_json_event(pkt: &Value, out: &mut Vec<Value>) {
    let Some(obj) = pkt.as_object() else {
        return;
    };
    let raw_cmd = value_to_str(obj.get("cmd")).unwrap_or_default();
    let base_cmd = raw_cmd.split(':').next().unwrap_or("");

    match base_cmd {
        "DANMU_MSG" => {
            let info = obj.get("info").and_then(Value::as_array);
            let raw_comment = info
                .and_then(|arr| arr.get(1))
                .and_then(|v| value_to_str(Some(v)))
                .unwrap_or_default();
            let comment = strip_control_chars(&raw_comment, 500);
            let user_arr = info.and_then(|arr| arr.get(2)).and_then(Value::as_array);
            let uid = user_arr
                .and_then(|u| u.first())
                .and_then(|v| value_to_str(Some(v)))
                .unwrap_or_default();
            let raw_nick = user_arr
                .and_then(|u| u.get(1))
                .and_then(|v| value_to_str(Some(v)))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    if uid.is_empty() {
                        "Viewer".to_string()
                    } else {
                        uid.clone()
                    }
                });
            let nick_clean = strip_control_chars(&raw_nick, 64);
            let nickname = if nick_clean.is_empty() {
                "Viewer".to_string()
            } else {
                nick_clean
            };
            if !comment.is_empty() {
                let unique_id = if uid.is_empty() {
                    nickname.clone()
                } else {
                    uid
                };
                out.push(json!({
                    "type": "chat",
                    "user": { "uniqueId": unique_id, "nickname": nickname },
                    "comment": comment,
                }));
            }
        }
        "SEND_GIFT" => {
            let d = obj.get("data").and_then(Value::as_object);
            let uid = d
                .and_then(|m| value_to_str(m.get("uid")))
                .unwrap_or_default();
            let raw_nick = d
                .and_then(|m| value_to_str(m.get("uname")))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    if uid.is_empty() {
                        "Viewer".to_string()
                    } else {
                        uid.clone()
                    }
                });
            let nick_clean = strip_control_chars(&raw_nick, 64);
            let nickname = if nick_clean.is_empty() {
                "Viewer".to_string()
            } else {
                nick_clean
            };
            let raw_gname = d
                .and_then(|m| value_to_str(m.get("giftName")))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Gift".to_string());
            let gname_clean = strip_control_chars(&raw_gname, 64);
            let gift_name = if gname_clean.is_empty() {
                "Gift".to_string()
            } else {
                gname_clean
            };
            let repeat_raw = d
                .and_then(|m| value_to_f64(m.get("num")))
                .unwrap_or(1.0)
                .floor();
            let repeat_count = if repeat_raw >= 1.0 {
                repeat_raw as u64
            } else {
                1
            };
            let raw_unit = d.and_then(|m| value_to_f64(m.get("price")));
            let raw_total = d.and_then(|m| value_to_f64(m.get("total_coin")));
            let unit_coin = match raw_unit {
                Some(p) if p > 0.0 => p,
                _ => match raw_total {
                    Some(t) if t > 0.0 => t / (repeat_count as f64),
                    _ => 0.0,
                },
            };
            let is_silver = d
                .and_then(|m| m.get("coin_type"))
                .and_then(Value::as_str)
                == Some("silver");
            let diamond_count = if is_silver || unit_coin <= 0.0 {
                0.0
            } else {
                js_round(unit_coin / 100.0).max(1.0)
            };
            let unique_id = if uid.is_empty() {
                nickname.clone()
            } else {
                uid
            };
            out.push(json!({
                "type": "gift",
                "user": { "uniqueId": unique_id, "nickname": nickname },
                "giftName": gift_name,
                "repeatCount": repeat_count,
                "diamondCount": diamond_count,
            }));
        }
        "SUPER_CHAT_MESSAGE" => {
            let d = obj.get("data").and_then(Value::as_object);
            let u = d.and_then(|m| m.get("user_info")).and_then(Value::as_object);
            let uid = d
                .and_then(|m| value_to_str(m.get("uid")))
                .unwrap_or_default();
            let raw_nick = u
                .and_then(|m| value_to_str(m.get("uname")))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    if uid.is_empty() {
                        "Viewer".to_string()
                    } else {
                        uid.clone()
                    }
                });
            let nick_clean = strip_control_chars(&raw_nick, 64);
            let nickname = if nick_clean.is_empty() {
                "Viewer".to_string()
            } else {
                nick_clean
            };
            let face = normalize_bili_face_url(u.and_then(|m| m.get("face")));
            let price = d
                .and_then(|m| value_to_f64(m.get("price")))
                .unwrap_or(0.0);
            let raw_msg = d
                .and_then(|m| value_to_str(m.get("message")))
                .unwrap_or_default();
            let comment = strip_control_chars(&raw_msg, 500);
            let unique_id = if uid.is_empty() {
                nickname.clone()
            } else {
                uid
            };
            let mut user_obj = Map::new();
            user_obj.insert("uniqueId".to_string(), Value::String(unique_id));
            user_obj.insert("nickname".to_string(), Value::String(nickname));
            if let Some(f) = face {
                user_obj.insert("profilePictureUrl".to_string(), Value::String(f));
            }
            out.push(json!({
                "type": "gift",
                "user": Value::Object(user_obj),
                "giftName": "Super Chat",
                "repeatCount": 1,
                "diamondCount": js_round(price * 10.0).max(1.0),
                "comment": comment,
            }));
        }
        "INTERACT_WORD" => {
            let d = obj.get("data").and_then(Value::as_object);
            let uid = d
                .and_then(|m| value_to_str(m.get("uid")))
                .unwrap_or_default();
            let raw_nick = d
                .and_then(|m| value_to_str(m.get("uname")))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    if uid.is_empty() {
                        "Viewer".to_string()
                    } else {
                        uid.clone()
                    }
                });
            let nick_clean = strip_control_chars(&raw_nick, 64);
            let nickname = if nick_clean.is_empty() {
                "Viewer".to_string()
            } else {
                nick_clean
            };
            let ev_type = if d.and_then(|m| value_to_f64(m.get("msg_type"))) == Some(2.0) {
                "follow"
            } else {
                "member"
            };
            let unique_id = if uid.is_empty() {
                nickname.clone()
            } else {
                uid
            };
            out.push(json!({
                "type": ev_type,
                "user": { "uniqueId": unique_id, "nickname": nickname },
            }));
        }
        "WATCHED_CHANGE" => {
            let d = obj.get("data").and_then(Value::as_object);
            if let Some(num) = d.and_then(|m| value_to_f64(m.get("num"))) {
                out.push(json!({
                    "type": "roomUser",
                    "viewerCount": num,
                }));
            }
        }
        _ => {}
    }
}

fn decode_into(buf: &[u8], depth: usize, remaining: &mut usize, out: &mut Vec<Value>) {
    if depth > MAX_DEPTH || *remaining == 0 {
        return;
    }
    let mut offset = 0usize;
    while offset + 16 <= buf.len() {
        let total_len = u32::from_be_bytes([
            buf[offset],
            buf[offset + 1],
            buf[offset + 2],
            buf[offset + 3],
        ]) as usize;
        let header_len = u16::from_be_bytes([buf[offset + 4], buf[offset + 5]]) as usize;
        let proto_ver = u16::from_be_bytes([buf[offset + 6], buf[offset + 7]]);
        let op = u32::from_be_bytes([
            buf[offset + 8],
            buf[offset + 9],
            buf[offset + 10],
            buf[offset + 11],
        ]);
        if total_len < 16 || header_len < 16 || header_len > total_len || offset + total_len > buf.len()
        {
            break;
        }
        let body = &buf[offset + header_len..offset + total_len];
        if op == 3 && body.len() >= 4 {
            let count = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
            out.push(json!({ "type": "roomUser", "viewerCount": count }));
        } else if op == 5 {
            if proto_ver == 0 || proto_ver == 1 {
                if let Ok(parsed) = serde_json::from_slice::<Value>(body) {
                    parse_danmaku_json_event(&parsed, out);
                }
            } else if proto_ver == 2 {
                if *remaining == 0 {
                    break;
                }
                let mut dec = ZlibDecoder::new(body).take((*remaining + 1) as u64);
                let mut inflated = Vec::new();
                if dec.read_to_end(&mut inflated).is_ok() && inflated.len() <= *remaining {
                    *remaining -= inflated.len();
                    decode_into(&inflated, depth + 1, remaining, out);
                }
            } else if proto_ver == 3 {
                if *remaining == 0 {
                    break;
                }
                let mut dec =
                    brotli::Decompressor::new(body, 4096).take((*remaining + 1) as u64);
                let mut inflated = Vec::new();
                if dec.read_to_end(&mut inflated).is_ok() && inflated.len() <= *remaining {
                    *remaining -= inflated.len();
                    decode_into(&inflated, depth + 1, remaining, out);
                }
            }
        }
        offset += total_len;
    }
}

pub fn decode_bilibili_packets(raw_buf: &[u8]) -> Vec<Value> {
    let mut events = Vec::new();
    let mut remaining = MAX_DECOMPRESS_BYTES;
    decode_into(raw_buf, 0, &mut remaining, &mut events);
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_packet(proto_ver: u16, op: u32, body: &[u8]) -> Vec<u8> {
        let total_len = (16 + body.len()) as u32;
        let mut out = Vec::with_capacity(total_len as usize);
        out.extend_from_slice(&total_len.to_be_bytes());
        out.extend_from_slice(&16u16.to_be_bytes());
        out.extend_from_slice(&proto_ver.to_be_bytes());
        out.extend_from_slice(&op.to_be_bytes());
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn enforces_cumulative_decompression_budget_across_subpackets() {
        use flate2::{write::ZlibEncoder, Compression};
        use std::io::Write;

        let inner_json = br#"{"cmd":"DANMU_MSG","info":[[],"hello",[1,"tester"]]}"#;
        let mut inner_stream = encode_packet(0, 5, inner_json);
        let pad_len = (MAX_DECOMPRESS_BYTES / 2) + 1024;
        inner_stream.extend_from_slice(&encode_packet(0, 99, &vec![0u8; pad_len]));

        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&inner_stream).unwrap();
        let compressed = enc.finish().unwrap();

        let mut outer = encode_packet(2, 5, &compressed);
        outer.extend_from_slice(&encode_packet(2, 5, &compressed));

        let decoded = decode_bilibili_packets(&outer);
        assert_eq!(
            decoded.len(),
            1,
            "second compressed sub-packet exceeding cumulative MAX_DECOMPRESS_BYTES must be rejected"
        );
    }

    #[test]
    fn rejects_backslash_and_control_chars_in_face_url() {
        assert!(normalize_bili_face_url(Some(&json!("https://evil.example\\.hdslb.com/a.jpg"))).is_none());
        assert!(normalize_bili_face_url(Some(&json!("https://evil.example\\@i0.hdslb.com/a.jpg"))).is_none());
        assert!(normalize_bili_face_url(Some(&json!("https://user:pass@i0.hdslb.com/a.jpg"))).is_none());
        assert!(normalize_bili_face_url(Some(&json!("https://evil.example\t.hdslb.com/a.jpg"))).is_none());
        assert!(normalize_bili_face_url(Some(&json!("https://i0.hdslb.com/bfs/face/ok.jpg"))).is_some());
        assert_eq!(
            normalize_bili_face_url(Some(&json!("//i0.hdslb.com/bfs/face/ok.jpg"))).as_deref(),
            Some("https://i0.hdslb.com/bfs/face/ok.jpg")
        );
        assert_eq!(
            normalize_bili_face_url(Some(&json!("http://i0.hdslb.com/bfs/face/ok.jpg"))).as_deref(),
            Some("https://i0.hdslb.com/bfs/face/ok.jpg")
        );
    }
}
