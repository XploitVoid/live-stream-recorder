// native/tlr-stream-proxy/src/ingest_session.rs — Bounded-backpressure Direct HLS / FLV / TS Ingest Engine.

use crate::ssrf::{is_allowed_proxy_url, DynamicHostEntry};
use crate::stealth_fetch::sanitize_headers;
use crate::{AppState, MAX_SEGMENT_BYTES, SEG_TIMEOUT, UPSTREAM_CONNECT_TIMEOUT};
use axum::{
    body::Body,
    extract::{Path, State},
    http::{HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use bytes::Bytes;
use futures_util::{
    stream::{FuturesOrdered, Stream},
    StreamExt,
};
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use tokio::sync::{mpsc, watch, Notify, OwnedSemaphorePermit, RwLock, Semaphore};
use url::Url;

const MAX_INGEST_SESSIONS: usize = 32;
const DEFAULT_BUFFER_BYTES: usize = 16 * 1024 * 1024;
const MIN_BUFFER_BYTES: usize = 2 * 1024 * 1024;
const MAX_BUFFER_BYTES: usize = 32 * 1024 * 1024;
const MPSC_CAP: usize = 256;
const MAX_REDIRECTS: usize = 3;
const MAX_DEDUP_SEGMENTS: usize = 512;
const MAX_CONSECUTIVE_PLAYLIST_ERRS: usize = 12;
const MAX_CONTINUOUS_RECONNECTS: usize = 25;
const FLV_IDLE_READ_TIMEOUT: Duration = Duration::from_secs(20);
const IDLE_UNATTACHED_TTL: Duration = Duration::from_secs(45);

#[cfg(test)]
type TestIngestUrlValidator = Arc<dyn Fn(&str) -> bool + Send + Sync>;

#[cfg(test)]
static TEST_INGEST_URL_VALIDATOR: std::sync::OnceLock<Mutex<Option<TestIngestUrlValidator>>> =
    std::sync::OnceLock::new();

#[cfg(test)]
pub fn set_test_ingest_url_validator(v: Option<TestIngestUrlValidator>) {
    let lock = TEST_INGEST_URL_VALIDATOR.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        *guard = v;
    }
}

#[inline]
pub fn validate_ingest_url(raw: &str, dynamic_hosts: &[DynamicHostEntry]) -> bool {
    #[cfg(test)]
    if let Some(lock) = TEST_INGEST_URL_VALIDATOR.get() {
        if let Ok(guard) = lock.lock() {
            if let Some(ref f) = *guard {
                return f(raw);
            }
        }
    }
    is_allowed_proxy_url(raw, dynamic_hosts)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum IngestMode {
    Hls,
    Flv,
    Ts,
}

impl IngestMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Hls => "hls",
            Self::Flv => "flv",
            Self::Ts => "ts",
        }
    }
}

pub struct BufferedChunk {
    data: Bytes,
    _permit: OwnedSemaphorePermit,
}

#[derive(Clone)]
struct IngestConfig {
    url: String,
    headers: Vec<(HeaderName, HeaderValue)>,
    proxies: Vec<Option<String>>,
    dynamic_hosts: Vec<DynamicHostEntry>,
    version: u64,
}

struct IngestStats {
    bytes_streamed: AtomicU64,
    segments_fetched: AtomicU64,
    segments_failed: AtomicU64,
    ads_skipped: AtomicU64,
    reconnects: AtomicU64,
    proxy_rotations: AtomicU64,
    active_proxy_idx: AtomicUsize,
    attached: AtomicBool,
    error: Mutex<Option<String>>,
}

impl IngestStats {
    fn new() -> Self {
        Self {
            bytes_streamed: AtomicU64::new(0),
            segments_fetched: AtomicU64::new(0),
            segments_failed: AtomicU64::new(0),
            ads_skipped: AtomicU64::new(0),
            reconnects: AtomicU64::new(0),
            proxy_rotations: AtomicU64::new(0),
            active_proxy_idx: AtomicUsize::new(0),
            attached: AtomicBool::new(false),
            error: Mutex::new(None),
        }
    }

    fn set_error(&self, msg: String) {
        if let Ok(mut g) = self.error.lock() {
            *g = Some(msg);
        }
    }
}

pub struct IngestSession {
    #[allow(dead_code)]
    pub id: String,
    mode: IngestMode,
    segment_concurrency: usize,
    skip_ads: bool,
    buffer_bytes: usize,
    budget: Arc<Semaphore>,
    config: RwLock<IngestConfig>,
    stats: IngestStats,
    closed_tx: watch::Sender<bool>,
    refresh_notify: Notify,
    rx: Mutex<Option<mpsc::Receiver<BufferedChunk>>>,
    created_at: Instant,
}

impl IngestSession {
    fn is_closed(&self) -> bool {
        *self.closed_tx.borrow()
    }

    fn close(&self) {
        let _ = self.closed_tx.send(true);
        self.refresh_notify.notify_waiters();
    }
}

#[derive(Clone, Default)]
pub struct IngestSessionManager {
    sessions: Arc<RwLock<HashMap<String, Arc<IngestSession>>>>,
}

impl IngestSessionManager {
    pub fn new() -> Self {
        Self {
            sessions: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub fn spawn_reaper(&self) {
        let mgr = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(15));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                mgr.reap_idle().await;
            }
        });
    }

    async fn reap_idle(&self) {
        let now = Instant::now();
        let mut to_close = Vec::new();
        {
            let mut guard = self.sessions.write().await;
            let keys: Vec<String> = guard
                .iter()
                .filter_map(|(k, sess)| {
                    if sess.is_closed() {
                        return Some(k.clone());
                    }
                    let attached = sess.stats.attached.load(Ordering::Acquire);
                    if !attached && now.duration_since(sess.created_at) > IDLE_UNATTACHED_TTL {
                        return Some(k.clone());
                    }
                    None
                })
                .collect();
            for k in keys {
                if let Some(sess) = guard.remove(&k) {
                    to_close.push(sess);
                }
            }
        }
        for s in to_close {
            s.close();
        }
    }

    async fn get_constant_time(&self, id: &str) -> Option<Arc<IngestSession>> {
        let guard = self.sessions.read().await;
        let id_bytes = id.as_bytes();
        let mut matched = None;
        for (k, v) in guard.iter() {
            let kb = k.as_bytes();
            if kb.len() == id_bytes.len() && kb.ct_eq(id_bytes).unwrap_u8() == 1 {
                matched = Some(Arc::clone(v));
            }
        }
        matched
    }

    async fn remove_constant_time(&self, id: &str) -> Option<Arc<IngestSession>> {
        let mut guard = self.sessions.write().await;
        let id_bytes = id.as_bytes();
        let mut key_found = None;
        for k in guard.keys() {
            let kb = k.as_bytes();
            if kb.len() == id_bytes.len() && kb.ct_eq(id_bytes).unwrap_u8() == 1 {
                key_found = Some(k.clone());
            }
        }
        key_found.and_then(|k| guard.remove(&k))
    }

    pub async fn shutdown_all(&self) {
        let mut guard = self.sessions.write().await;
        for (_, sess) in guard.drain() {
            sess.close();
        }
    }
}

fn gen_session_id() -> Result<String, &'static str> {
    let mut buf = [0u8; 16];
    getrandom::getrandom(&mut buf).map_err(|_| "entropy source unavailable")?;
    let mut out = String::with_capacity(32);
    for b in buf {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IngestStartReq {
    pub url: String,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub proxy_url: Option<String>,
    #[serde(default)]
    pub proxy_urls: Vec<String>,
    #[serde(default)]
    pub dynamic_hosts: Vec<DynamicHostEntry>,
    #[serde(default)]
    pub buffer_bytes: Option<usize>,
    #[serde(default)]
    pub segment_concurrency: Option<usize>,
    #[serde(default)]
    pub skip_ads: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IngestRefreshReq {
    pub url: Option<String>,
    pub headers: Option<HashMap<String, String>>,
    pub proxy_url: Option<String>,
    pub proxy_urls: Option<Vec<String>>,
    pub dynamic_hosts: Option<Vec<DynamicHostEntry>>,
}

fn build_proxy_list(proxy_url: Option<&str>, proxy_urls: &[String]) -> Vec<Option<String>> {
    let mut list: Vec<Option<String>> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push_clean = |raw: &str| {
        let t = raw.trim();
        if !t.is_empty() && seen.insert(t.to_string()) {
            list.push(Some(t.to_string()));
        }
    };
    if let Some(p) = proxy_url {
        push_clean(p);
    }
    for p in proxy_urls {
        push_clean(p);
    }
    if list.is_empty() {
        list.push(None);
    }
    list
}

fn same_host(a: &str, b: &str) -> bool {
    let ha = Url::parse(a).ok().and_then(|u| u.host_str().map(|s| s.to_ascii_lowercase()));
    let hb = Url::parse(b).ok().and_then(|u| u.host_str().map(|s| s.to_ascii_lowercase()));
    ha.is_some() && ha == hb
}

async fn send_with_ssrf_redirects(
    state: &AppState,
    url: &str,
    headers: &[(HeaderName, HeaderValue)],
    proxy: Option<&str>,
    dynamic_hosts: &[DynamicHostEntry],
    timeout: Duration,
) -> Result<(reqwest::Response, String), (u16, String)> {
    let client = state
        .client_for(proxy)
        .map_err(|msg| (502u16, msg))?;
    let mut current = url.to_string();
    let origin_url = current.clone();

    for _ in 0..=MAX_REDIRECTS {
        if !validate_ingest_url(&current, dynamic_hosts) {
            return Err((400, "disallowed ingest target host".to_string()));
        }
        let cross_host = !same_host(&origin_url, &current);
        let mut req = client.get(&current);
        for (k, v) in headers {
            let lower = k.as_str();
            if cross_host && (lower == "cookie" || lower == "authorization" || lower == "proxy-authorization") {
                continue;
            }
            req = req.header(k, v.clone());
        }
        let resp = tokio::time::timeout(timeout, req.send())
            .await
            .map_err(|_| (504u16, "upstream connect timeout".to_string()))?
            .map_err(|_| (502u16, "upstream request failed".to_string()))?;

        let status = resp.status();
        if status.is_redirection() {
            let Some(loc) = resp.headers().get("location").and_then(|v| v.to_str().ok()) else {
                return Err((502, "redirect missing location".to_string()));
            };
            let base = Url::parse(&current).map_err(|_| (400u16, "invalid redirect base".to_string()))?;
            let resolved = base
                .join(loc.trim())
                .map_err(|_| (400u16, "invalid redirect target".to_string()))?;
            current = resolved.to_string();
            continue;
        }
        if !status.is_success() {
            return Err((status.as_u16(), format!("upstream status {}", status.as_u16())));
        }
        return Ok((resp, current));
    }
    Err((502, "too many redirects".to_string()))
}

struct ParsedSegment {
    seq: u64,
    uri: String,
    is_ad: bool,
}

struct ParsedPlaylist {
    target_duration_secs: f64,
    endlist: bool,
    segments: Vec<ParsedSegment>,
}

fn check_unsupported_hls_tag(line: &str) -> Option<&'static str> {
    if let Some(rest) = line.strip_prefix("#EXT-X-KEY:") {
        let upper = rest.to_ascii_uppercase();
        if !upper.contains("METHOD=NONE") {
            return Some("encrypted HLS stream (#EXT-X-KEY)");
        }
    }
    if line.starts_with("#EXT-X-MAP:") {
        return Some("fMP4 init segment (#EXT-X-MAP)");
    }
    if line.starts_with("#EXT-X-STREAM-INF:") {
        return Some("HLS master playlist (#EXT-X-STREAM-INF)");
    }
    None
}

fn is_ad_uri_or_title(uri: &str, inf_title: &str) -> bool {
    let u = uri.to_ascii_lowercase();
    let t = inf_title.to_ascii_lowercase();
    u.contains("stitched-ad")
        || u.contains("amazon-adsystem")
        || u.contains("doubleclick")
        || u.contains("/ad/")
        || u.contains("/ads/")
        || u.contains("ad_segment")
        || t.contains("amazon")
        || t.contains("stitched-ad")
        || t.contains("live-ad")
}

fn parse_daterange_duration(attrs: &str) -> Option<f64> {
    for key in ["DURATION=", "PLANNED-DURATION="] {
        if let Some(pos) = attrs.to_ascii_uppercase().find(key) {
            let after = &attrs[pos + key.len()..];
            let trimmed = after.trim_start_matches('"');
            let val_str = trimmed
                .split([',', '"', ' ', '\t'])
                .next()
                .unwrap_or("");
            if let Ok(d) = val_str.parse::<f64>() {
                if d.is_finite() && d > 0.0 {
                    return Some(d);
                }
            }
        }
    }
    None
}

fn parse_media_playlist(
    body: &str,
    base_url: &Url,
    skip_ads: bool,
) -> Result<ParsedPlaylist, String> {
    let mut target_duration = 4.0f64;
    let mut next_seq = 0u64;
    let mut endlist = false;
    let mut in_cue_ad = false;
    let mut daterange_ad_remaining_secs = 0.0f64;
    let mut daterange_scte_open = false;
    let mut after_discontinuity = false;
    let mut last_inf_title = String::new();
    let mut last_inf_duration = 0.0f64;
    let mut segments = Vec::new();

    for raw_line in body.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('#') {
            if let Some(reason) = check_unsupported_hls_tag(line) {
                return Err(reason.to_string());
            }
            if let Some(val) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
                if let Ok(d) = val.trim().parse::<f64>() {
                    if d.is_finite() && d > 0.2 {
                        target_duration = d;
                    }
                }
            } else if let Some(val) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
                if let Ok(seq) = val.trim().parse::<u64>() {
                    next_seq = seq;
                }
            } else if line == "#EXT-X-ENDLIST" {
                endlist = true;
            } else if line.starts_with("#EXT-X-CUE-OUT") {
                in_cue_ad = true;
            } else if line == "#EXT-X-CUE-IN" {
                in_cue_ad = false;
                daterange_ad_remaining_secs = 0.0;
                daterange_scte_open = false;
                after_discontinuity = false;
            } else if line == "#EXT-X-DISCONTINUITY" {
                after_discontinuity = true;
                if !in_cue_ad {
                    daterange_ad_remaining_secs = 0.0;
                    daterange_scte_open = false;
                }
            } else if let Some(rest) = line.strip_prefix("#EXT-X-DATERANGE:") {
                let lower = rest.to_ascii_lowercase();
                let dur = parse_daterange_duration(rest);
                if lower.contains("scte35-in") || (lower.contains("end-date=") && dur.is_none()) {
                    in_cue_ad = false;
                    daterange_ad_remaining_secs = 0.0;
                    daterange_scte_open = false;
                } else if lower.contains("stitched-ad") || lower.contains("scte35") || lower.contains("ad_id") {
                    if let Some(d) = dur {
                        daterange_ad_remaining_secs = d.min(300.0);
                    } else if lower.contains("scte35-out") {
                        daterange_scte_open = true;
                    }
                }
            } else if let Some(rest) = line.strip_prefix("#EXTINF:") {
                let (dur_part, title_part) = rest
                    .split_once(',')
                    .map(|(d, t)| (d.trim(), t.trim()))
                    .unwrap_or((rest.trim(), ""));
                last_inf_duration = dur_part
                    .parse::<f64>()
                    .ok()
                    .filter(|d| d.is_finite() && *d > 0.0)
                    .unwrap_or(0.0);
                last_inf_title = title_part.to_string();
            }
            continue;
        }

        let resolved = base_url
            .join(line)
            .map_err(|_| "invalid segment uri".to_string())?
            .to_string();
        let uri_ad = is_ad_uri_or_title(&resolved, &last_inf_title);
        let in_daterange_ad = daterange_ad_remaining_secs > 0.05 || daterange_scte_open;
        let is_ad = skip_ads
            && (in_cue_ad
                || in_daterange_ad
                || uri_ad
                || (after_discontinuity && !last_inf_title.is_empty() && uri_ad));
        segments.push(ParsedSegment {
            seq: next_seq,
            uri: resolved,
            is_ad,
        });
        next_seq = next_seq.saturating_add(1);
        if daterange_ad_remaining_secs > 0.0 {
            let step = if last_inf_duration > 0.0 {
                last_inf_duration
            } else {
                target_duration
            };
            daterange_ad_remaining_secs = (daterange_ad_remaining_secs - step).max(0.0);
        }
        last_inf_title.clear();
        last_inf_duration = 0.0;
        if !in_cue_ad && !in_daterange_ad {
            after_discontinuity = false;
        }
    }

    Ok(ParsedPlaylist {
        target_duration_secs: target_duration,
        endlist,
        segments,
    })
}

async fn push_bytes_with_backpressure(
    session: &IngestSession,
    tx: &mpsc::Sender<BufferedChunk>,
    mut closed_rx: watch::Receiver<bool>,
    mut data: Bytes,
) -> bool {
    let cap = session.buffer_bytes;
    while !data.is_empty() {
        if *closed_rx.borrow() {
            return false;
        }
        let take = data.len().min(cap);
        let chunk = data.split_to(take);
        let permit = tokio::select! {
            res = session.budget.clone().acquire_many_owned(take as u32) => {
                match res {
                    Ok(p) => p,
                    Err(_) => return false,
                }
            }
            _ = closed_rx.changed() => {
                return false;
            }
        };
        tokio::select! {
            res = tx.send(BufferedChunk { data: chunk, _permit: permit }) => {
                if res.is_err() {
                    return false;
                }
            }
            _ = closed_rx.changed() => {
                return false;
            }
        }
        session.stats.bytes_streamed.fetch_add(take as u64, Ordering::Relaxed);
    }
    true
}

async fn read_bounded_bytes(resp: reqwest::Response, limit: usize) -> Result<Bytes, ()> {
    let mut buf = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(item) = stream.next().await {
        let chunk = item.map_err(|_| ())?;
        if buf.len().saturating_add(chunk.len()) > limit {
            return Err(());
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(buf))
}

async fn fetch_segment_with_retries(
    state: &AppState,
    session: &IngestSession,
    cfg: &IngestConfig,
    seg_url: &str,
) -> Result<Bytes, ()> {
    let num_proxies = cfg.proxies.len().max(1);
    let max_attempts = num_proxies.clamp(3, 6);
    for attempt in 0..max_attempts {
        if session.is_closed() {
            return Err(());
        }
        let idx = session.stats.active_proxy_idx.load(Ordering::Relaxed) % num_proxies;
        let proxy = cfg.proxies.get(idx).and_then(|p| p.as_deref());
        match send_with_ssrf_redirects(
            state,
            seg_url,
            &cfg.headers,
            proxy,
            &cfg.dynamic_hosts,
            SEG_TIMEOUT,
        )
        .await
        {
            Ok((resp, _)) => {
                if let Ok(Ok(bytes)) = tokio::time::timeout(SEG_TIMEOUT, read_bounded_bytes(resp, MAX_SEGMENT_BYTES)).await {
                    session.stats.segments_fetched.fetch_add(1, Ordering::Relaxed);
                    return Ok(bytes);
                }
            }
            Err((400, _)) => {
                session.stats.segments_failed.fetch_add(1, Ordering::Relaxed);
                return Err(());
            }
            Err(_) => {}
        }
        if num_proxies > 1 {
            session.stats.active_proxy_idx.fetch_add(1, Ordering::Relaxed);
            session.stats.proxy_rotations.fetch_add(1, Ordering::Relaxed);
        }
        if attempt + 1 < max_attempts {
            tokio::time::sleep(Duration::from_millis(150 * (attempt as u64 + 1))).await;
        }
    }
    session.stats.segments_failed.fetch_add(1, Ordering::Relaxed);
    Err(())
}

async fn run_hls_ingest(
    state: AppState,
    session: Arc<IngestSession>,
    tx: mpsc::Sender<BufferedChunk>,
    initial_playlist: Option<(String, String)>,
) {
    let mut dedup_order: VecDeque<String> = VecDeque::with_capacity(MAX_DEDUP_SEGMENTS);
    let mut dedup_set: HashSet<String> = HashSet::with_capacity(MAX_DEDUP_SEGMENTS);
    let mut consecutive_errs = 0usize;
    let mut cached_initial = initial_playlist;
    let mut closed_rx = session.closed_tx.subscribe();

    loop {
        if *closed_rx.borrow() || tx.is_closed() {
            break;
        }

        let cfg = session.config.read().await.clone();
        let (playlist_text, effective_url) = if let Some(init) = cached_initial.take() {
            init
        } else {
            let num_proxies = cfg.proxies.len().max(1);
            let idx = session.stats.active_proxy_idx.load(Ordering::Relaxed) % num_proxies;
            let proxy = cfg.proxies.get(idx).and_then(|p| p.as_deref());
            match send_with_ssrf_redirects(
                &state,
                &cfg.url,
                &cfg.headers,
                proxy,
                &cfg.dynamic_hosts,
                UPSTREAM_CONNECT_TIMEOUT,
            )
            .await
            {
                Ok((resp, eff)) => {
                    match tokio::time::timeout(SEG_TIMEOUT, read_bounded_bytes(resp, 2 * 1024 * 1024)).await {
                        Ok(Ok(bytes)) => match String::from_utf8(bytes.to_vec()) {
                            Ok(s) => (s, eff),
                            Err(_) => {
                                consecutive_errs += 1;
                                if consecutive_errs >= MAX_CONSECUTIVE_PLAYLIST_ERRS {
                                    session.stats.set_error("invalid utf8 playlist".to_string());
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(500)).await;
                                continue;
                            }
                        },
                        _ => {
                            consecutive_errs += 1;
                            if num_proxies > 1 {
                                session.stats.active_proxy_idx.fetch_add(1, Ordering::Relaxed);
                                session.stats.proxy_rotations.fetch_add(1, Ordering::Relaxed);
                            }
                            if consecutive_errs >= MAX_CONSECUTIVE_PLAYLIST_ERRS {
                                session.stats.set_error("playlist fetch timeout".to_string());
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(500)).await;
                            continue;
                        }
                    }
                }
                Err((status, msg)) => {
                    consecutive_errs += 1;
                    if status == 400 {
                        session.stats.set_error(msg);
                        break;
                    }
                    if num_proxies > 1 {
                        session.stats.active_proxy_idx.fetch_add(1, Ordering::Relaxed);
                        session.stats.proxy_rotations.fetch_add(1, Ordering::Relaxed);
                    }
                    if consecutive_errs >= MAX_CONSECUTIVE_PLAYLIST_ERRS {
                        session.stats.set_error(msg);
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    continue;
                }
            }
        };

        let Ok(base_url) = Url::parse(&effective_url) else {
            session.stats.set_error("invalid playlist base url".to_string());
            break;
        };
        let parsed = match parse_media_playlist(&playlist_text, &base_url, session.skip_ads) {
            Ok(p) => {
                consecutive_errs = 0;
                p
            }
            Err(reason) => {
                session.stats.set_error(reason);
                break;
            }
        };

        let mut new_uris = Vec::new();
        for seg in parsed.segments {
            let key = format!("{}|{}", seg.seq, seg.uri);
            if dedup_set.contains(&key) {
                continue;
            }
            if dedup_order.len() >= MAX_DEDUP_SEGMENTS {
                if let Some(old) = dedup_order.pop_front() {
                    dedup_set.remove(&old);
                }
            }
            dedup_order.push_back(key.clone());
            dedup_set.insert(key);
            if seg.is_ad {
                session.stats.ads_skipped.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            new_uris.push(seg.uri);
        }

        // Bounded concurrent fetch while preserving strict playlist segment order.
        let conc = session.segment_concurrency.clamp(1, 4);
        for batch in new_uris.chunks(conc) {
            let mut futs = FuturesOrdered::new();
            for uri in batch {
                let st = state.clone();
                let sess = Arc::clone(&session);
                let c = cfg.clone();
                let u = uri.clone();
                futs.push_back(async move { fetch_segment_with_retries(&st, &sess, &c, &u).await });
            }
            while let Some(res) = futs.next().await {
                if let Ok(seg_bytes) = res {
                    if !push_bytes_with_backpressure(&session, &tx, session.closed_tx.subscribe(), seg_bytes).await {
                        session.close();
                        return;
                    }
                }
            }
        }

        if parsed.endlist {
            break;
        }

        let sleep_secs = (parsed.target_duration_secs * 0.5).clamp(0.25, 4.0);
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs_f64(sleep_secs)) => {}
            _ = session.refresh_notify.notified() => {}
            _ = closed_rx.changed() => { break; }
        }
    }
    session.close();
}

async fn run_continuous_ingest(
    state: AppState,
    session: Arc<IngestSession>,
    tx: mpsc::Sender<BufferedChunk>,
) {
    let mut reconnects = 0usize;
    let mut sent_header_before = false;
    let mut closed_rx = session.closed_tx.subscribe();

    loop {
        if *closed_rx.borrow() || tx.is_closed() {
            break;
        }

        let cfg = session.config.read().await.clone();
        let num_proxies = cfg.proxies.len().max(1);
        let idx = session.stats.active_proxy_idx.load(Ordering::Relaxed) % num_proxies;
        let proxy = cfg.proxies.get(idx).and_then(|p| p.as_deref());

        let (resp, _) = match send_with_ssrf_redirects(
            &state,
            &cfg.url,
            &cfg.headers,
            proxy,
            &cfg.dynamic_hosts,
            UPSTREAM_CONNECT_TIMEOUT,
        )
        .await
        {
            Ok(ok) => ok,
            Err((400, msg)) => {
                session.stats.set_error(msg);
                break;
            }
            Err((_, msg)) => {
                reconnects += 1;
                session.stats.reconnects.fetch_add(1, Ordering::Relaxed);
                if num_proxies > 1 {
                    session.stats.active_proxy_idx.fetch_add(1, Ordering::Relaxed);
                    session.stats.proxy_rotations.fetch_add(1, Ordering::Relaxed);
                }
                if reconnects > MAX_CONTINUOUS_RECONNECTS {
                    session.stats.set_error(msg);
                    break;
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                    _ = session.refresh_notify.notified() => {}
                    _ = closed_rx.changed() => { break; }
                }
                continue;
            }
        };

        let mut stream = resp.bytes_stream();
        let mut flv_header_buf: Vec<u8> = Vec::with_capacity(16);
        let mut stripped_reconnect_flv_header = !sent_header_before || session.mode != IngestMode::Flv;
        let stream_version = cfg.version;
        let stream_started = Instant::now();
        let mut sent_bytes_this_conn = 0usize;
        let mut config_refreshed = false;
        let mut clean_eof = false;

        loop {
            if session.config.read().await.version != stream_version {
                config_refreshed = true;
                break;
            }
            let next_chunk = tokio::select! {
                res = tokio::time::timeout(FLV_IDLE_READ_TIMEOUT, stream.next()) => res,
                _ = session.refresh_notify.notified() => {
                    if session.config.read().await.version != stream_version {
                        config_refreshed = true;
                        break;
                    }
                    continue;
                }
                _ = closed_rx.changed() => {
                    session.close();
                    return;
                }
            };
            let item = match next_chunk {
                Ok(Some(res)) => res,
                Ok(None) => {
                    clean_eof = true;
                    break;
                }
                Err(_) => {
                    // Idle read timeout triggered -> reconnect & rotate proxy.
                    break;
                }
            };
            let chunk = match item {
                Ok(c) => c,
                Err(_) => break,
            };
            if chunk.is_empty() {
                continue;
            }

            let out_chunk = if !stripped_reconnect_flv_header {
                flv_header_buf.extend_from_slice(&chunk);
                if flv_header_buf.len() < 13 {
                    continue;
                }
                stripped_reconnect_flv_header = true;
                if &flv_header_buf[..3] == b"FLV" {
                    Bytes::from(flv_header_buf.split_off(13))
                } else {
                    Bytes::from(std::mem::take(&mut flv_header_buf))
                }
            } else {
                chunk
            };

            if !out_chunk.is_empty() {
                let out_len = out_chunk.len();
                sent_header_before = true;
                if !push_bytes_with_backpressure(&session, &tx, session.closed_tx.subscribe(), out_chunk).await {
                    session.close();
                    return;
                }
                sent_bytes_this_conn = sent_bytes_this_conn.saturating_add(out_len);
                if stream_started.elapsed() >= Duration::from_secs(30) {
                    reconnects = 0;
                }
            }
        }

        if config_refreshed || session.config.read().await.version != stream_version {
            continue;
        }
        if sent_bytes_this_conn > 0 && stream_started.elapsed() >= Duration::from_secs(30) {
            reconnects = 0;
        }
        if clean_eof && reconnects == 0 && !sent_header_before {
            break;
        }
        reconnects += 1;
        session.stats.reconnects.fetch_add(1, Ordering::Relaxed);
        if num_proxies > 1 {
            session.stats.active_proxy_idx.fetch_add(1, Ordering::Relaxed);
            session.stats.proxy_rotations.fetch_add(1, Ordering::Relaxed);
        }
        if reconnects > MAX_CONTINUOUS_RECONNECTS {
            session.stats.set_error("max continuous stream reconnects exceeded".to_string());
            break;
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            _ = session.refresh_notify.notified() => {}
            _ = closed_rx.changed() => { break; }
        }
    }
    session.close();
}

pub async fn start_ingest_session(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(payload): Json<IngestStartReq>,
) -> Response {
    if !validate_ingest_url(&payload.url, &payload.dynamic_hosts) {
        return (StatusCode::BAD_REQUEST, "invalid or disallowed stream url").into_response();
    }

    {
        let guard = state.ingest_sessions.sessions.read().await;
        if guard.len() >= MAX_INGEST_SESSIONS {
            return (StatusCode::TOO_MANY_REQUESTS, "too many active ingest sessions").into_response();
        }
    }

    let host_header = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("127.0.0.1");

    let clean_headers = sanitize_headers(&payload.headers);
    let proxies = build_proxy_list(payload.proxy_url.as_deref(), &payload.proxy_urls);
    let buffer_bytes = payload
        .buffer_bytes
        .unwrap_or(DEFAULT_BUFFER_BYTES)
        .clamp(MIN_BUFFER_BYTES, MAX_BUFFER_BYTES);
    let segment_concurrency = payload.segment_concurrency.unwrap_or(2).clamp(1, 4);
    let skip_ads = payload.skip_ads.unwrap_or(true);

    let mode_hint = payload
        .mode
        .as_deref()
        .unwrap_or("auto")
        .trim()
        .to_ascii_lowercase();

    let url_lower = Url::parse(&payload.url)
        .map(|u| u.path().to_ascii_lowercase())
        .unwrap_or_default();

    let is_hls_hint = mode_hint == "hls" || (mode_hint == "auto" && url_lower.ends_with(".m3u8"));
    let mut initial_playlist: Option<(String, String)> = None;
    let resolved_mode = if is_hls_hint {
        let proxy = proxies.first().and_then(|p| p.as_deref());
        let (resp, eff) = match send_with_ssrf_redirects(
            &state,
            &payload.url,
            &clean_headers,
            proxy,
            &payload.dynamic_hosts,
            UPSTREAM_CONNECT_TIMEOUT,
        )
        .await
        {
            Ok(v) => v,
            Err((code, msg)) => {
                let st = StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_GATEWAY);
                return (st, msg).into_response();
            }
        };
        let Ok(Ok(bytes)) = tokio::time::timeout(SEG_TIMEOUT, read_bounded_bytes(resp, 2 * 1024 * 1024)).await else {
            return (StatusCode::BAD_GATEWAY, "failed to read initial hls playlist").into_response();
        };
        let Ok(text) = String::from_utf8(bytes.to_vec()) else {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({
                    "ok": false,
                    "fallback": true,
                    "reason": "playlist is not utf8 text"
                })),
            )
                .into_response();
        };
        let Ok(base) = Url::parse(&eff) else {
            return (StatusCode::BAD_GATEWAY, "invalid effective playlist url").into_response();
        };
        if let Err(reason) = parse_media_playlist(&text, &base, skip_ads) {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({
                    "ok": false,
                    "fallback": true,
                    "reason": reason
                })),
            )
                .into_response();
        }
        initial_playlist = Some((text, eff));
        IngestMode::Hls
    } else if mode_hint == "flv" || url_lower.ends_with(".flv") {
        IngestMode::Flv
    } else {
        IngestMode::Ts
    };

    let Ok(id) = gen_session_id() else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "id generation failed").into_response();
    };
    let (tx, rx) = mpsc::channel::<BufferedChunk>(MPSC_CAP);
    let (closed_tx, _) = watch::channel(false);

    let sess = Arc::new(IngestSession {
        id: id.clone(),
        mode: resolved_mode,
        segment_concurrency,
        skip_ads,
        buffer_bytes,
        budget: Arc::new(Semaphore::new(buffer_bytes)),
        config: RwLock::new(IngestConfig {
            url: payload.url,
            headers: clean_headers,
            proxies,
            dynamic_hosts: payload.dynamic_hosts,
            version: 1,
        }),
        stats: IngestStats::new(),
        closed_tx,
        refresh_notify: Notify::new(),
        rx: Mutex::new(Some(rx)),
        created_at: Instant::now(),
    });

    {
        let mut guard = state.ingest_sessions.sessions.write().await;
        guard.insert(id.clone(), Arc::clone(&sess));
    }

    let bg_state = state.clone();
    let bg_sess = Arc::clone(&sess);
    tokio::spawn(async move {
        match resolved_mode {
            IngestMode::Hls => run_hls_ingest(bg_state, bg_sess, tx, initial_playlist).await,
            IngestMode::Flv | IngestMode::Ts => run_continuous_ingest(bg_state, bg_sess, tx).await,
        }
    });

    Json(serde_json::json!({
        "ok": true,
        "sessionId": id,
        "streamUrl": format!("http://{host_header}/ingest/{id}/stream"),
        "mode": resolved_mode.as_str(),
    }))
    .into_response()
}

pub async fn refresh_ingest_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(payload): Json<IngestRefreshReq>,
) -> Response {
    let Some(sess) = state.ingest_sessions.get_constant_time(&id).await else {
        return (StatusCode::NOT_FOUND, "session not found").into_response();
    };
    {
        let mut cfg = sess.config.write().await;
        let next_hosts = payload.dynamic_hosts.unwrap_or_else(|| cfg.dynamic_hosts.clone());
        if let Some(ref next_url) = payload.url {
            if !validate_ingest_url(next_url, &next_hosts) {
                return (StatusCode::BAD_REQUEST, "invalid or disallowed stream url").into_response();
            }
            cfg.url = next_url.clone();
        }
        cfg.dynamic_hosts = next_hosts;
        if let Some(ref hdrs) = payload.headers {
            cfg.headers = sanitize_headers(hdrs);
        }
        if payload.proxy_url.is_some() || payload.proxy_urls.is_some() {
            let plist = payload.proxy_urls.unwrap_or_default();
            cfg.proxies = build_proxy_list(payload.proxy_url.as_deref(), &plist);
            sess.stats.active_proxy_idx.store(0, Ordering::Relaxed);
        }
        cfg.version = cfg.version.saturating_add(1);
    }
    sess.refresh_notify.notify_waiters();
    Json(serde_json::json!({ "ok": true })).into_response()
}

pub async fn get_ingest_stats(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let Some(sess) = state.ingest_sessions.get_constant_time(&id).await else {
        return (StatusCode::NOT_FOUND, "session not found").into_response();
    };
    let buffered = sess
        .buffer_bytes
        .saturating_sub(sess.budget.available_permits());
    let err = sess.stats.error.lock().ok().and_then(|g| g.clone());
    Json(serde_json::json!({
        "ok": true,
        "sessionId": sess.id,
        "mode": sess.mode.as_str(),
        "bytesStreamed": sess.stats.bytes_streamed.load(Ordering::Relaxed),
        "segmentsFetched": sess.stats.segments_fetched.load(Ordering::Relaxed),
        "segmentsFailed": sess.stats.segments_failed.load(Ordering::Relaxed),
        "adsSkipped": sess.stats.ads_skipped.load(Ordering::Relaxed),
        "reconnects": sess.stats.reconnects.load(Ordering::Relaxed),
        "proxyRotations": sess.stats.proxy_rotations.load(Ordering::Relaxed),
        "activeProxyIndex": sess.stats.active_proxy_idx.load(Ordering::Relaxed),
        "bufferedBytes": buffered,
        "attached": sess.stats.attached.load(Ordering::Acquire),
        "closed": sess.is_closed(),
        "error": err,
    }))
    .into_response()
}

pub async fn delete_ingest_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let Some(sess) = state.ingest_sessions.remove_constant_time(&id).await else {
        return (StatusCode::NOT_FOUND, "session not found").into_response();
    };
    sess.close();
    Json(serde_json::json!({ "ok": true })).into_response()
}

struct IngestBodyStream {
    rx: mpsc::Receiver<BufferedChunk>,
    manager: IngestSessionManager,
    session: Arc<IngestSession>,
}

impl Stream for IngestBodyStream {
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match Pin::new(&mut self.rx).poll_recv(cx) {
            Poll::Ready(Some(chunk)) => Poll::Ready(Some(Ok(chunk.data))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for IngestBodyStream {
    fn drop(&mut self) {
        self.session.close();
        let mgr = self.manager.clone();
        let id = self.session.id.clone();
        tokio::spawn(async move {
            let _ = mgr.remove_constant_time(&id).await;
        });
    }
}

pub async fn stream_ingest_data(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let Some(sess) = state.ingest_sessions.get_constant_time(&id).await else {
        return (StatusCode::NOT_FOUND, "session not found").into_response();
    };
    let rx_opt = sess.rx.lock().ok().and_then(|mut g| g.take());
    let Some(rx) = rx_opt else {
        return (StatusCode::CONFLICT, "stream already attached").into_response();
    };
    sess.stats.attached.store(true, Ordering::Release);

    let ct = match sess.mode {
        IngestMode::Flv => "video/x-flv",
        IngestMode::Hls | IngestMode::Ts => "video/mp2t",
    };
    let stream = IngestBodyStream {
        rx,
        manager: state.ingest_sessions.clone(),
        session: Arc::clone(&sess),
    };
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", ct)
        .header("cache-control", "no-store")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::HeaderMap, routing::get, Router};
    use tokio::net::TcpListener;

    static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn make_state() -> AppState {
        let direct_client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        AppState {
            token: Arc::new(b"test-token".to_vec()),
            direct_client,
            proxy_clients: Arc::new(Mutex::new(Vec::new())),
            pump_sessions: crate::pump_session::PumpSessionManager::new(),
            ingest_sessions: IngestSessionManager::new(),
        }
    }

    #[tokio::test]
    async fn hls_ingest_retries_segments_skips_ads_and_cleans_up_on_drop() {
        let _guard = TEST_LOCK.lock().await;
        let seg1_hits = Arc::new(AtomicUsize::new(0));
        let ad_hits = Arc::new(AtomicUsize::new(0));
        let seg1_hits_clone = Arc::clone(&seg1_hits);
        let ad_hits_clone = Arc::clone(&ad_hits);

        let app = Router::new()
            .route(
                "/live.m3u8",
                get(|| async {
                    "#EXTM3U\n\
                     #EXT-X-VERSION:3\n\
                     #EXT-X-TARGETDURATION:1\n\
                     #EXT-X-MEDIA-SEQUENCE:10\n\
                     #EXTINF:1.0,\n\
                     seg1.ts\n\
                     #EXT-X-CUE-OUT:2.0\n\
                     #EXTINF:2.0,Amazon\n\
                     ad.ts\n\
                     #EXT-X-CUE-IN\n\
                     #EXTINF:1.0,\n\
                     seg2.ts\n\
                     #EXT-X-ENDLIST\n"
                }),
            )
            .route(
                "/seg1.ts",
                get(move || {
                    let hits = Arc::clone(&seg1_hits_clone);
                    async move {
                        let n = hits.fetch_add(1, Ordering::Relaxed);
                        if n == 0 {
                            (StatusCode::SERVICE_UNAVAILABLE, "retry me").into_response()
                        } else {
                            (StatusCode::OK, b"SEG1-DATA".as_slice()).into_response()
                        }
                    }
                }),
            )
            .route(
                "/ad.ts",
                get(move || {
                    let hits = Arc::clone(&ad_hits_clone);
                    async move {
                        hits.fetch_add(1, Ordering::Relaxed);
                        (StatusCode::OK, b"AD-DATA".as_slice())
                    }
                }),
            )
            .route(
                "/seg2.ts",
                get(|| async { (StatusCode::OK, b"SEG2-DATA".as_slice()) }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        set_test_ingest_url_validator(Some(Arc::new(move |u| {
            u.starts_with(&format!("http://{addr}/"))
        })));

        let state = make_state();
        let req_headers = HeaderMap::new();
        let start_resp = start_ingest_session(
            State(state.clone()),
            req_headers,
            Json(IngestStartReq {
                url: format!("http://{addr}/live.m3u8"),
                mode: Some("hls".into()),
                headers: HashMap::new(),
                proxy_url: None,
                proxy_urls: Vec::new(),
                dynamic_hosts: Vec::new(),
                buffer_bytes: Some(2 * 1024 * 1024),
                segment_concurrency: Some(2),
                skip_ads: Some(true),
            }),
        )
        .await;
        assert_eq!(start_resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(start_resp.into_body(), 65536).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let id = json["sessionId"].as_str().unwrap().to_string();

        let stream_resp = stream_ingest_data(State(state.clone()), Path(id.clone())).await;
        assert_eq!(stream_resp.status(), StatusCode::OK);
        let output = axum::body::to_bytes(stream_resp.into_body(), 65536)
            .await
            .unwrap();
        assert_eq!(output.as_ref(), b"SEG1-DATASEG2-DATA");
        assert_eq!(ad_hits.load(Ordering::Relaxed), 0);
        assert!(seg1_hits.load(Ordering::Relaxed) >= 2);

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(state.ingest_sessions.get_constant_time(&id).await.is_none());

        set_test_ingest_url_validator(None);
    }

    #[tokio::test]
    async fn encrypted_hls_returns_422_fallback() {
        let _guard = TEST_LOCK.lock().await;
        let app = Router::new().route(
            "/enc.m3u8",
            get(|| async {
                "#EXTM3U\n\
                 #EXT-X-TARGETDURATION:2\n\
                 #EXT-X-KEY:METHOD=AES-128,URI=\"https://example.com/key\"\n\
                 #EXTINF:2.0,\n\
                 seg.ts\n"
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        set_test_ingest_url_validator(Some(Arc::new(move |u| {
            u.starts_with(&format!("http://{addr}/"))
        })));

        let state = make_state();
        let resp = start_ingest_session(
            State(state),
            HeaderMap::new(),
            Json(IngestStartReq {
                url: format!("http://{addr}/enc.m3u8"),
                mode: Some("hls".into()),
                headers: HashMap::new(),
                proxy_url: None,
                proxy_urls: Vec::new(),
                dynamic_hosts: Vec::new(),
                buffer_bytes: None,
                segment_concurrency: None,
                skip_ads: None,
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        set_test_ingest_url_validator(None);
    }

    #[tokio::test]
    async fn flv_reconnect_strips_duplicate_header_and_client_drop_stops_session() {
        let _guard = TEST_LOCK.lock().await;
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);

        let app = Router::new().route(
            "/live.flv",
            get(move || {
                let h = Arc::clone(&hits_clone);
                async move {
                    let n = h.fetch_add(1, Ordering::Relaxed);
                    let mut payload = Vec::new();
                    payload.extend_from_slice(b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00");
                    if n == 0 {
                        payload.extend_from_slice(b"TAG1");
                    } else {
                        payload.extend_from_slice(b"TAG2");
                    }
                    (StatusCode::OK, payload)
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        set_test_ingest_url_validator(Some(Arc::new(move |u| {
            u.starts_with(&format!("http://{addr}/"))
        })));

        let state = make_state();
        let start_resp = start_ingest_session(
            State(state.clone()),
            HeaderMap::new(),
            Json(IngestStartReq {
                url: format!("http://{addr}/live.flv"),
                mode: Some("flv".into()),
                headers: HashMap::new(),
                proxy_url: None,
                proxy_urls: Vec::new(),
                dynamic_hosts: Vec::new(),
                buffer_bytes: None,
                segment_concurrency: None,
                skip_ads: None,
            }),
        )
        .await;
        assert_eq!(start_resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(start_resp.into_body(), 65536).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let id = json["sessionId"].as_str().unwrap().to_string();

        let stream_resp = stream_ingest_data(State(state.clone()), Path(id.clone())).await;
        let mut s = stream_resp.into_body().into_data_stream();
        let mut received = Vec::new();
        while received.len() < 13 + 8 {
            if let Some(Ok(chunk)) = s.next().await {
                received.extend_from_slice(&chunk);
            } else {
                break;
            }
        }
        drop(s);

        assert!(received.starts_with(b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00TAG1TAG2"));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(state.ingest_sessions.get_constant_time(&id).await.is_none());

        set_test_ingest_url_validator(None);
    }

    #[test]
    fn daterange_ad_respects_duration_and_does_not_latch_permanently() {
        let base = Url::parse("https://cdn.example.com/live.m3u8").unwrap();
        let with_dur = "\
#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-DATERANGE:ID=\"ad1\",CLASS=\"stitched-ad\",DURATION=4.0
#EXTINF:2.0,
ad1.ts
#EXTINF:2.0,
ad2.ts
#EXTINF:2.0,
content1.ts
";
        let parsed = parse_media_playlist(with_dur, &base, true).unwrap();
        assert_eq!(parsed.segments.len(), 3);
        assert!(parsed.segments[0].is_ad);
        assert!(parsed.segments[1].is_ad);
        assert!(!parsed.segments[2].is_ad);

        let bare_daterange = "\
#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-DATERANGE:ID=\"ad2\",CLASS=\"stitched-ad\"
#EXTINF:2.0,
content_after.ts
";
        let parsed_bare = parse_media_playlist(bare_daterange, &base, true).unwrap();
        assert_eq!(parsed_bare.segments.len(), 1);
        assert!(!parsed_bare.segments[0].is_ad);
    }

    #[tokio::test]
    async fn flv_refresh_does_not_count_as_reconnect_or_skip_proxy_zero() {
        let _guard = TEST_LOCK.lock().await;
        let app = Router::new()
            .route(
                "/stream1.flv",
                get(|| async {
                    let body = futures_util::stream::unfold(0u8, |step| async move {
                        if step == 0 {
                            let mut payload = Vec::new();
                            payload.extend_from_slice(b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00");
                            payload.extend_from_slice(b"OLD1");
                            Some((Ok::<Bytes, std::io::Error>(Bytes::from(payload)), 1))
                        } else {
                            tokio::time::sleep(Duration::from_secs(30)).await;
                            None
                        }
                    });
                    (StatusCode::OK, Body::from_stream(body))
                }),
            )
            .route(
                "/stream2.flv",
                get(|| async {
                    let body = futures_util::stream::unfold(0u8, |step| async move {
                        if step == 0 {
                            let mut payload = Vec::new();
                            payload.extend_from_slice(b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00");
                            payload.extend_from_slice(b"NEW2");
                            Some((Ok::<Bytes, std::io::Error>(Bytes::from(payload)), 1))
                        } else {
                            tokio::time::sleep(Duration::from_secs(30)).await;
                            None
                        }
                    });
                    (StatusCode::OK, Body::from_stream(body))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        set_test_ingest_url_validator(Some(Arc::new(move |u| {
            u.starts_with(&format!("http://{addr}/"))
        })));

        let state = make_state();
        let start_resp = start_ingest_session(
            State(state.clone()),
            HeaderMap::new(),
            Json(IngestStartReq {
                url: format!("http://{addr}/stream1.flv"),
                mode: Some("flv".into()),
                headers: HashMap::new(),
                proxy_url: None,
                proxy_urls: Vec::new(),
                dynamic_hosts: Vec::new(),
                buffer_bytes: None,
                segment_concurrency: None,
                skip_ads: None,
            }),
        )
        .await;
        assert_eq!(start_resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(start_resp.into_body(), 65536).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let id = json["sessionId"].as_str().unwrap().to_string();

        let stream_resp = stream_ingest_data(State(state.clone()), Path(id.clone())).await;
        let mut s = stream_resp.into_body().into_data_stream();
        let mut received = Vec::new();
        while received.len() < 17 {
            if let Some(Ok(chunk)) = s.next().await {
                received.extend_from_slice(&chunk);
            } else {
                break;
            }
        }
        assert!(received.starts_with(b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00OLD1"));

        let refresh_resp = refresh_ingest_session(
            State(state.clone()),
            Path(id.clone()),
            Json(IngestRefreshReq {
                url: Some(format!("http://{addr}/stream2.flv")),
                headers: None,
                proxy_url: None,
                proxy_urls: None,
                dynamic_hosts: None,
            }),
        )
        .await;
        assert_eq!(refresh_resp.status(), StatusCode::OK);

        while received.len() < 21 {
            if let Some(Ok(chunk)) = s.next().await {
                received.extend_from_slice(&chunk);
            } else {
                break;
            }
        }
        assert!(received.starts_with(b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00OLD1NEW2"));

        let stats_resp = get_ingest_stats(State(state.clone()), Path(id.clone())).await;
        let stats_bytes = axum::body::to_bytes(stats_resp.into_body(), 65536).await.unwrap();
        let stats_json: serde_json::Value = serde_json::from_slice(&stats_bytes).unwrap();
        assert_eq!(stats_json["reconnects"], 0);
        assert_eq!(stats_json["activeProxyIndex"], 0);

        drop(s);
        tokio::time::sleep(Duration::from_millis(50)).await;
        set_test_ingest_url_validator(None);
    }
}
