// native/tlr-core/src/live_chat.rs — Streaming YouTube yt-dlp .live_chat.json -> .events.jsonl converter.

use crate::events::{js_round, strip_control_chars, utf16_len, utf16_slice};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

pub const DEFAULT_MAX_CHAT_JSON_BYTES: u64 = 50 * 1024 * 1024;
pub const DEFAULT_MAX_CHAT_JSON_LINES: usize = 200_000;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThumbEntry {
    url: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccessibilityData {
    label: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccessibilityInfo {
    accessibility_data: Option<AccessibilityData>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EmojiImage {
    thumbnails: Option<Vec<ThumbEntry>>,
    accessibility: Option<AccessibilityInfo>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EmojiInfo {
    emoji_id: Option<String>,
    shortcuts: Option<Vec<String>>,
    is_custom_emoji: Option<bool>,
    image: Option<EmojiImage>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MessageRun {
    text: Option<String>,
    emoji: Option<EmojiInfo>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MessageObj {
    simple_text: Option<String>,
    runs: Option<Vec<MessageRun>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SimpleTextObj {
    simple_text: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChatRenderer {
    author_name: Option<SimpleTextObj>,
    author_external_channel_id: Option<String>,
    message: Option<MessageObj>,
    timestamp_usec: Option<Value>,
    purchase_amount_text: Option<SimpleTextObj>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChatItem {
    live_chat_text_message_renderer: Option<ChatRenderer>,
    live_chat_paid_message_renderer: Option<ChatRenderer>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AddChatItemAction {
    item: Option<ChatItem>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActionEntry {
    add_chat_item_action: Option<AddChatItemAction>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReplayChatItemAction {
    actions: Option<Vec<ActionEntry>>,
    video_offset_time_msec: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LiveChatLine {
    replay_chat_item_action: Option<ReplayChatItemAction>,
    add_chat_item_action: Option<AddChatItemAction>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ParsedEmote {
    emote_id: String,
    code: String,
    image_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<String>,
}

#[inline]
fn clean_text_chunk(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        let cp = ch as u32;
        if cp <= 0x1F || cp == 0x7F {
            continue;
        }
        out.push(ch);
    }
    out
}

fn extract_thumb_url(thumbs: Option<&[ThumbEntry]>) -> Option<String> {
    let list = thumbs?;
    for entry in list.iter().rev() {
        let Some(raw) = entry.url.as_deref() else {
            continue;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let normalized = if trimmed.starts_with("//") {
            format!("https:{trimmed}")
        } else {
            trimmed.to_string()
        };
        if normalized.starts_with("https://") {
            return Some(normalized);
        }
    }
    None
}

fn parse_youtube_message_runs(msg: Option<&MessageObj>, max_len: usize) -> (String, Option<Vec<ParsedEmote>>) {
    let Some(obj) = msg else {
        return (String::new(), None);
    };
    if let Some(simple) = obj.simple_text.as_deref() {
        return (strip_control_chars(simple, max_len), None);
    }
    let Some(runs) = obj.runs.as_deref() else {
        return (String::new(), None);
    };

    let mut out = String::new();
    let mut out_units = 0usize;
    let mut emote_map: IndexMap<String, ParsedEmote> = IndexMap::new();

    for r in runs {
        if let Some(raw_text) = r.text.as_deref() {
            let chunk = clean_text_chunk(raw_text);
            if chunk.is_empty() {
                continue;
            }
            if out_units >= max_len {
                break;
            }
            let remaining = max_len - out_units;
            let chunk_units = utf16_len(&chunk);
            if chunk_units > remaining {
                let sliced = utf16_slice(&chunk, remaining);
                out.push_str(sliced);
                out_units += utf16_len(sliced);
            } else {
                out.push_str(&chunk);
                out_units += chunk_units;
            }
            continue;
        }
        if let Some(em) = r.emoji.as_ref() {
            let emoji_id = clean_text_chunk(em.emoji_id.as_deref().unwrap_or(""))
                .trim()
                .to_string();
            let shortcut_raw = em
                .shortcuts
                .as_deref()
                .and_then(|arr| arr.iter().find(|s| !s.trim().is_empty()))
                .map(String::as_str)
                .unwrap_or("");
            let shortcut = clean_text_chunk(shortcut_raw).trim().to_string();

            let has_ascii_alpha = emoji_id.bytes().any(|b| b.is_ascii_alphabetic());
            let wrapped_colons = emoji_id.starts_with(':') && emoji_id.ends_with(':');
            let is_custom = em.is_custom_emoji.unwrap_or(false)
                || (!emoji_id.is_empty() && (has_ascii_alpha || wrapped_colons))
                || (emoji_id.is_empty() && !shortcut.is_empty());

            if !is_custom && !emoji_id.is_empty() {
                let units = utf16_len(&emoji_id);
                if out_units + units > max_len {
                    break;
                }
                out.push_str(&emoji_id);
                out_units += units;
                continue;
            }

            let code = if !shortcut.is_empty() {
                shortcut
            } else if !emoji_id.is_empty() {
                if wrapped_colons {
                    emoji_id.clone()
                } else {
                    format!(":{emoji_id}:")
                }
            } else {
                ":emoji:".to_string()
            };

            let code_units = utf16_len(&code);
            if out_units + code_units > max_len {
                break;
            }
            out.push_str(&code);
            out_units += code_units;

            if let Some(image_url) = extract_thumb_url(
                em.image
                    .as_ref()
                    .and_then(|img| img.thumbnails.as_deref()),
            ) {
                if !emote_map.contains_key(&code) {
                    let raw_label = em
                        .image
                        .as_ref()
                        .and_then(|img| img.accessibility.as_ref())
                        .and_then(|acc| acc.accessibility_data.as_ref())
                        .and_then(|ad| ad.label.as_deref())
                        .unwrap_or("");
                    let label = strip_control_chars(raw_label, 80);
                    let label_opt = if !label.is_empty() && label != code {
                        Some(label)
                    } else {
                        None
                    };
                    let id_final = if !emoji_id.is_empty() {
                        emoji_id
                    } else {
                        code.clone()
                    };
                    emote_map.insert(
                        code.clone(),
                        ParsedEmote {
                            emote_id: id_final,
                            code,
                            image_url,
                            label: label_opt,
                        },
                    );
                }
            }
        }
    }

    let emotes = if emote_map.is_empty() {
        None
    } else {
        Some(emote_map.into_values().collect())
    };
    (out.trim().to_string(), emotes)
}

fn value_to_js_number(v: Option<&Value>) -> f64 {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => 0.0,
        Some(Value::Bool(true)) => 1.0,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                0.0
            } else {
                t.parse::<f64>().unwrap_or(f64::NAN)
            }
        }
        _ => f64::NAN,
    }
}

fn extract_superchat_amount(label: &str) -> u64 {
    let bytes = label.as_bytes();
    let mut start = None;
    let mut end = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let is_num_char = b.is_ascii_digit() || b == b',' || b == b'.';
        if is_num_char {
            if start.is_none() {
                start = Some(i);
            }
            end = i + 1;
        } else if start.is_some() {
            break;
        }
    }
    let Some(s_idx) = start else {
        return 1;
    };
    let cleaned = label[s_idx..end].replace(',', "");
    if cleaned.is_empty() {
        return 1;
    }
    match cleaned.parse::<f64>() {
        Ok(n) if n.is_finite() => {
            let rounded = js_round(n);
            if rounded >= 1.0 {
                rounded as u64
            } else {
                1
            }
        }
        _ => 1,
    }
}

pub fn convert_live_chat_json(
    live_chat_path: &Path,
    events_out_path: &Path,
    base_start_ms: f64,
    max_bytes: u64,
    max_lines: usize,
) -> Result<Value, String> {
    let meta = match fs::metadata(live_chat_path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(json!({ "convertedCount": 0 }));
        }
        Err(e) => return Err(format!("stat live_chat.json failed: {e}")),
    };

    let cap_bytes = if max_bytes > 0 {
        max_bytes
    } else {
        DEFAULT_MAX_CHAT_JSON_BYTES
    };
    if meta.len() > cap_bytes {
        return Err("live_chat.json exceeds 50 MB safety limit".to_string());
    }
    let cap_lines = if max_lines > 0 {
        max_lines
    } else {
        DEFAULT_MAX_CHAT_JSON_LINES
    };

    let file = File::open(live_chat_path).map_err(|e| format!("open live_chat.json failed: {e}"))?;
    let mut reader = BufReader::with_capacity(256 * 1024, file);
    let mut line_buf = Vec::with_capacity(2048);

    let parent = events_out_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = events_out_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("converted.events.jsonl");
    let nonce = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{nonce}", std::process::id()));

    let mut writer_opt: Option<BufWriter<File>> = None;
    let mut line_count = 0usize;
    let mut next_id = 1u64;
    let mut converted_count = 0usize;

    let write_res: Result<(), String> = (|| {
        loop {
            line_buf.clear();
            let n = reader
                .read_until(b'\n', &mut line_buf)
                .map_err(|e| format!("read live_chat.json failed: {e}"))?;
            if n == 0 {
                break;
            }
            line_count += 1;
            if line_count > cap_lines {
                break;
            }
            let Ok(line_str) = std::str::from_utf8(&line_buf) else {
                continue;
            };
            let trimmed = line_str.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(parsed) = serde_json::from_str::<LiveChatLine>(trimmed) else {
                continue;
            };

            let offset_ms = parsed
                .replay_chat_item_action
                .as_ref()
                .map(|r| value_to_js_number(r.video_offset_time_msec.as_ref()))
                .unwrap_or(f64::NAN);

            let actions: Vec<AddChatItemAction> = if let Some(replay) = parsed.replay_chat_item_action {
                replay
                    .actions
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|a| a.add_chat_item_action)
                    .collect()
            } else if let Some(add_act) = parsed.add_chat_item_action {
                vec![add_act]
            } else {
                Vec::new()
            };

            for act in actions {
                let Some(item) = act.item else {
                    continue;
                };
                let (is_paid, renderer) = if let Some(paid) = item.live_chat_paid_message_renderer {
                    (true, paid)
                } else if let Some(text) = item.live_chat_text_message_renderer {
                    (false, text)
                } else {
                    continue;
                };

                let nickname = renderer
                    .author_name
                    .as_ref()
                    .and_then(|a| a.simple_text.as_deref())
                    .unwrap_or("");
                let unique_id = renderer
                    .author_external_channel_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(nickname);
                let (comment, emotes) = parse_youtube_message_runs(renderer.message.as_ref(), 1000);
                let usec = value_to_js_number(renderer.timestamp_usec.as_ref());

                let ts = if offset_ms.is_finite()
                    && offset_ms >= 0.0
                    && base_start_ms.is_finite()
                    && base_start_ms > 0.0
                {
                    js_round(base_start_ms + offset_ms)
                } else if usec.is_finite() && usec > 0.0 {
                    js_round(usec / 1000.0)
                } else {
                    base_start_ms
                };

                let nick_final = if nickname.is_empty() { "Viewer" } else { nickname };
                let uid_final = if unique_id.is_empty() { "viewer" } else { unique_id };

                let out_obj = if is_paid {
                    let amount_label = renderer
                        .purchase_amount_text
                        .as_ref()
                        .and_then(|a| a.simple_text.as_deref())
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Super Chat");
                    let amount_num = extract_superchat_amount(amount_label);
                    let mut obj = serde_json::Map::new();
                    obj.insert("id".to_string(), json!(next_id));
                    obj.insert("ts".to_string(), json!(ts));
                    obj.insert("type".to_string(), json!("gift"));
                    obj.insert(
                        "user".to_string(),
                        json!({ "nickname": nick_final, "uniqueId": uid_final }),
                    );
                    obj.insert("giftName".to_string(), json!(amount_label));
                    obj.insert("repeatCount".to_string(), json!(1));
                    obj.insert("diamondCount".to_string(), json!(amount_num));
                    if !comment.is_empty() {
                        obj.insert("comment".to_string(), json!(comment));
                    }
                    if let Some(em) = emotes {
                        obj.insert("emotes".to_string(), json!(em));
                    }
                    next_id += 1;
                    Some(Value::Object(obj))
                } else if !comment.is_empty() {
                    let mut obj = serde_json::Map::new();
                    obj.insert("id".to_string(), json!(next_id));
                    obj.insert("ts".to_string(), json!(ts));
                    obj.insert("type".to_string(), json!("chat"));
                    obj.insert(
                        "user".to_string(),
                        json!({ "nickname": nick_final, "uniqueId": uid_final }),
                    );
                    obj.insert("comment".to_string(), json!(comment));
                    if let Some(em) = emotes {
                        obj.insert("emotes".to_string(), json!(em));
                    }
                    next_id += 1;
                    Some(Value::Object(obj))
                } else {
                    None
                };

                if let Some(val) = out_obj {
                    if writer_opt.is_none() {
                        fs::create_dir_all(parent)
                            .map_err(|e| format!("create events output dir failed: {e}"))?;
                        let tmp_f = File::create(&tmp_path)
                            .map_err(|e| format!("create temp events file failed: {e}"))?;
                        writer_opt = Some(BufWriter::with_capacity(256 * 1024, tmp_f));
                    }
                    let writer = writer_opt.as_mut().expect("writer initialized");
                    let line = serde_json::to_string(&val)
                        .map_err(|e| format!("serialize event failed: {e}"))?;
                    writer
                        .write_all(line.as_bytes())
                        .map_err(|e| format!("write event failed: {e}"))?;
                    writer
                        .write_all(b"\n")
                        .map_err(|e| format!("write event newline failed: {e}"))?;
                    converted_count += 1;
                }
            }
        }

        if let Some(mut writer) = writer_opt.take() {
            writer
                .flush()
                .map_err(|e| format!("flush temp events file failed: {e}"))?;
        }
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    if converted_count > 0 {
        if let Err(e) = fs::rename(&tmp_path, events_out_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("rename converted events file failed: {e}"));
        }
    }

    Ok(json!({ "convertedCount": converted_count }))
}
