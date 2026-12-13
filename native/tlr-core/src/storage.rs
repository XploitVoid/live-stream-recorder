// native/tlr-core/src/storage.rs — Parallel recordings catalog scanner and disk byte accounting.

use napi_derive::napi;
use rayon::prelude::*;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const RESERVED_SUBDIRS: &[&str] = &["thumbs", "audio", "highlights"];
const MAX_META_JSON_BYTES: u64 = 256 * 1024;
const MAX_HIGHLIGHTS_JSON_BYTES: u64 = 4 * 1024 * 1024;

#[napi(object)]
#[derive(Clone, Debug)]
pub struct ScannedRecordingEntry {
    pub name: String,
    pub folder: Option<String>,
    pub size_bytes: f64,
    pub mtime_ms: f64,
    pub has_events: bool,
    pub events_size: f64,
    pub events_mtime_ms: f64,
    pub highlight_count: u32,
    pub meta_json: Option<String>,
    pub has_thumb: bool,
    pub sprite_json: Option<String>,
}

#[inline]
fn is_symlink_or_reparse(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return true;
    };
    meta.file_type().is_symlink()
}

#[inline]
fn is_inside_real_dir(real_base: &Path, candidate: &Path) -> bool {
    if is_symlink_or_reparse(candidate) {
        return false;
    }
    let Ok(real_cand) = fs::canonicalize(candidate) else {
        return false;
    };
    real_cand != real_base && real_cand.starts_with(real_base)
}

#[inline]
fn system_time_to_ms(t: Option<SystemTime>) -> f64 {
    t.and_then(|st| st.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

#[inline]
fn strip_last_extension(file_name: &str) -> &str {
    match file_name.rfind('.') {
        Some(idx) if idx > 0 => &file_name[..idx],
        _ => file_name,
    }
}

#[inline]
fn replace_ext_suffix(full_path: &Path, want_ext_len: usize, new_suffix: &str) -> PathBuf {
    let s = full_path.to_string_lossy();
    let byte_len = s.len();
    if byte_len >= want_ext_len {
        let mut out = String::with_capacity(byte_len - want_ext_len + new_suffix.len());
        out.push_str(&s[..byte_len - want_ext_len]);
        out.push_str(new_suffix);
        PathBuf::from(out)
    } else {
        PathBuf::from(format!("{s}{new_suffix}"))
    }
}

struct CandidateFile {
    rel_name: String,
    folder: Option<String>,
    full_path: PathBuf,
    artifact_stem: String,
}

fn read_bounded_utf8(path: &Path, max_bytes: u64) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    fs::read_to_string(path).ok()
}

pub fn scan_recordings_catalog(
    recordings_dir: &Path,
    ext: &str,
    include_meta: bool,
) -> Vec<ScannedRecordingEntry> {
    let Ok(real_base) = fs::canonicalize(recordings_dir) else {
        return Vec::new();
    };
    let want_ext = if ext.is_empty() {
        ".mp4".to_string()
    } else {
        ext.to_ascii_lowercase()
    };

    let Ok(root_entries) = fs::read_dir(recordings_dir) else {
        return Vec::new();
    };

    let mut candidates: Vec<CandidateFile> = Vec::new();

    for entry in root_entries.flatten() {
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let entry_path = entry.path();
        if is_symlink_or_reparse(&entry_path) {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if ft.is_file() {
            if lower.ends_with(&want_ext) {
                let stem = strip_last_extension(name).to_string();
                candidates.push(CandidateFile {
                    rel_name: name.to_string(),
                    folder: None,
                    full_path: entry_path,
                    artifact_stem: stem,
                });
            }
        } else if ft.is_dir() && !RESERVED_SUBDIRS.contains(&lower.as_str()) {
            if !is_inside_real_dir(&real_base, &entry_path) {
                continue;
            }
            let Ok(sub_entries) = fs::read_dir(&entry_path) else {
                continue;
            };
            for sub in sub_entries.flatten() {
                let sub_os = sub.file_name();
                let Some(sub_name) = sub_os.to_str() else {
                    continue;
                };
                if sub_name.starts_with('.') {
                    continue;
                }
                let sub_path = sub.path();
                if is_symlink_or_reparse(&sub_path) {
                    continue;
                }
                let Ok(sub_ft) = sub.file_type() else {
                    continue;
                };
                if sub_ft.is_file() && sub_name.to_ascii_lowercase().ends_with(&want_ext) {
                    let sub_stem = strip_last_extension(sub_name);
                    candidates.push(CandidateFile {
                        rel_name: format!("{name}/{sub_name}"),
                        folder: Some(name.to_string()),
                        full_path: sub_path,
                        artifact_stem: format!("{name}__{sub_stem}"),
                    });
                }
            }
        }
    }

    let thumbs_dir = recordings_dir.join("thumbs");
    let real_thumbs = if include_meta && want_ext == ".mp4" && !is_symlink_or_reparse(&thumbs_dir) {
        fs::canonicalize(&thumbs_dir)
            .ok()
            .filter(|rt| *rt != real_base && rt.starts_with(&real_base))
    } else {
        None
    };

    candidates
        .par_iter()
        .filter_map(|cand| {
            if !is_inside_real_dir(&real_base, &cand.full_path) {
                return None;
            }
            let st = fs::metadata(&cand.full_path).ok()?;
            if !st.is_file() {
                return None;
            }
            let size_bytes = st.len() as f64;
            let mtime_ms = system_time_to_ms(st.modified().ok());

            if !include_meta {
                return Some(ScannedRecordingEntry {
                    name: cand.rel_name.clone(),
                    folder: cand.folder.clone(),
                    size_bytes,
                    mtime_ms,
                    has_events: false,
                    events_size: 0.0,
                    events_mtime_ms: 0.0,
                    highlight_count: 0,
                    meta_json: None,
                    has_thumb: false,
                    sprite_json: None,
                });
            }

            let ext_len = want_ext.len();

            // .events.jsonl sidecar
            let ev_path = replace_ext_suffix(&cand.full_path, ext_len, ".events.jsonl");
            let (has_events, events_size, events_mtime_ms) =
                if is_inside_real_dir(&real_base, &ev_path) {
                    match fs::metadata(&ev_path) {
                        Ok(em) if em.is_file() => (
                            true,
                            em.len() as f64,
                            system_time_to_ms(em.modified().ok()),
                        ),
                        _ => (false, 0.0, 0.0),
                    }
                } else {
                    (false, 0.0, 0.0)
                };

            // .highlights.json sidecar
            let hl_path = replace_ext_suffix(&cand.full_path, ext_len, ".highlights.json");
            let highlight_count = if is_inside_real_dir(&real_base, &hl_path) {
                read_bounded_utf8(&hl_path, MAX_HIGHLIGHTS_JSON_BYTES)
                    .and_then(|txt| serde_json::from_str::<Value>(&txt).ok())
                    .and_then(|v| {
                        v.get("candidates")
                            .and_then(|c| c.as_array())
                            .map(|a| a.len() as u32)
                    })
                    .unwrap_or(0)
            } else {
                0
            };

            // .meta.json sidecar
            let meta_path = replace_ext_suffix(&cand.full_path, ext_len, ".meta.json");
            let meta_json = if is_inside_real_dir(&real_base, &meta_path) {
                read_bounded_utf8(&meta_path, MAX_META_JSON_BYTES)
            } else {
                None
            };

            // Thumbnail and sprite sidecars
            let (has_thumb, sprite_json) = if let Some(ref rt) = real_thumbs {
                let thumb_file = thumbs_dir.join(format!("{}.jpg", cand.artifact_stem));
                let has_t = is_inside_real_dir(rt, &thumb_file)
                    && fs::metadata(&thumb_file).map(|m| m.is_file()).unwrap_or(false);

                let sprite_img = thumbs_dir.join(format!("{}_sprite.jpg", cand.artifact_stem));
                let sprite_json_path =
                    thumbs_dir.join(format!("{}_sprite.json", cand.artifact_stem));
                let sp_json = if is_inside_real_dir(rt, &sprite_img)
                    && is_inside_real_dir(rt, &sprite_json_path)
                    && fs::metadata(&sprite_img).map(|m| m.is_file()).unwrap_or(false)
                {
                    read_bounded_utf8(&sprite_json_path, MAX_META_JSON_BYTES)
                } else {
                    None
                };
                (has_t, sp_json)
            } else {
                (false, None)
            };

            Some(ScannedRecordingEntry {
                name: cand.rel_name.clone(),
                folder: cand.folder.clone(),
                size_bytes,
                mtime_ms,
                has_events,
                events_size,
                events_mtime_ms,
                highlight_count,
                meta_json,
                has_thumb,
                sprite_json,
            })
        })
        .collect()
}

fn sum_dir_bytes_inner(dir: &Path, real_base: &Path, is_root: bool) -> u64 {
    if !is_root && !is_inside_real_dir(real_base, dir) {
        return 0;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut file_bytes: u64 = 0;
    let mut subdirs: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        if is_symlink_or_reparse(&p) {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_file() {
            if let Ok(m) = entry.metadata() {
                file_bytes = file_bytes.saturating_add(m.len());
            }
        } else if ft.is_dir() {
            subdirs.push(p);
        }
    }
    let sub_bytes: u64 = subdirs
        .par_iter()
        .map(|sd| sum_dir_bytes_inner(sd, real_base, false))
        .sum();
    file_bytes.saturating_add(sub_bytes)
}

pub fn sum_dir_bytes(dir: &Path) -> u64 {
    let Ok(real_base) = fs::canonicalize(dir) else {
        return 0;
    };
    sum_dir_bytes_inner(dir, &real_base, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("tlr_storage_test_{label}_{nanos}"));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn scans_flat_and_subfolder_skips_reserved_and_dotfiles_and_sums_bytes() {
        let root = make_temp_dir("basic");
        let creator = root.join("alice");
        let thumbs = root.join("thumbs");
        let audio = root.join("audio");
        let highlights = root.join("highlights");
        fs::create_dir_all(&creator).unwrap();
        fs::create_dir_all(&thumbs).unwrap();
        fs::create_dir_all(&audio).unwrap();
        fs::create_dir_all(&highlights).unwrap();

        fs::write(root.join("flat_20261117.mp4"), b"12345").unwrap();
        fs::write(root.join("flat_20261117.events.jsonl"), b"{}\n").unwrap();
        fs::write(
            root.join("flat_20261117.highlights.json"),
            br#"{"candidates":[{"id":1},{"id":2}]}"#,
        )
        .unwrap();
        fs::write(
            root.join("flat_20261117.meta.json"),
            br#"{"displayTitle":"Flat"}"#,
        )
        .unwrap();
        fs::write(thumbs.join("flat_20261117.jpg"), b"jpg").unwrap();

        fs::write(creator.join("sub_20261117.mp4"), b"abcdef").unwrap();
        fs::write(root.join(".hidden.mp4"), b"skip").unwrap();
        fs::write(creator.join(".tmp_part.mp4"), b"skip").unwrap();
        fs::write(thumbs.join("bad.mp4"), b"skip").unwrap();
        fs::write(audio.join("bad.mp4"), b"skip").unwrap();
        fs::write(highlights.join("bad.mp4"), b"skip").unwrap();

        let entries = scan_recordings_catalog(&root, ".mp4", true);
        assert_eq!(entries.len(), 2);

        let flat = entries.iter().find(|e| e.name == "flat_20261117.mp4").unwrap();
        assert_eq!(flat.folder, None);
        assert_eq!(flat.size_bytes, 5.0);
        assert!(flat.has_events);
        assert_eq!(flat.highlight_count, 2);
        assert!(flat.has_thumb);
        assert!(flat.meta_json.as_deref().unwrap().contains("Flat"));

        let sub = entries
            .iter()
            .find(|e| e.name == "alice/sub_20261117.mp4")
            .unwrap();
        assert_eq!(sub.folder.as_deref(), Some("alice"));
        assert_eq!(sub.size_bytes, 6.0);

        let total = sum_dir_bytes(&root);
        assert!(total > 0);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn canonical_root_works_and_rejects_outside_paths_and_symlinks() {
        let root = make_temp_dir("reparse_root");
        let outside = make_temp_dir("reparse_outside");
        let inside_sub = root.join("creator");
        fs::create_dir_all(&inside_sub).unwrap();
        fs::write(inside_sub.join("ok.mp4"), b"1234567").unwrap();
        fs::write(outside.join("leak.mp4"), b"secret").unwrap();

        let real_base = fs::canonicalize(&root).unwrap();
        assert!(!is_inside_real_dir(&real_base, &root));
        assert!(is_inside_real_dir(&real_base, &inside_sub));
        assert!(!is_inside_real_dir(&real_base, &outside));
        assert!(!is_symlink_or_reparse(&inside_sub));

        #[cfg(unix)]
        {
            let link_dir = root.join("escape_link");
            std::os::unix::fs::symlink(&outside, &link_dir).unwrap();
            assert!(is_symlink_or_reparse(&link_dir));
            assert!(!is_inside_real_dir(&real_base, &link_dir));
        }

        let entries = scan_recordings_catalog(&root, ".mp4", false);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "creator/ok.mp4");
        assert_eq!(sum_dir_bytes(&root), 7);

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }
}
