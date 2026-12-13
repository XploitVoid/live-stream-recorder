// native/tlr-stream-proxy/src/pump_session.rs — Zero-Node-Hop YouTube 2K/4K Adaptive Pump sessions.

use crate::framing;
use crate::ssrf::is_allowed_googlevideo_url;
use crate::{AppState, MAX_SEGMENT_BYTES, SEG_TIMEOUT};
use axum::{
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use bytes::Bytes;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use tokio::sync::{mpsc, watch, Notify, RwLock};
use url::Url;

const MAX_PUMP_SESSIONS: usize = 32;
const MAX_REDIRECTS: usize = 3;
const MAX_CONSECUTIVE_MISSES: usize = 25;
const MAX_CONSECUTIVE_AUTH_ERRORS: usize = 4;
const MAX_HEAD_LAG_SEGS: u64 = 10;
const REFRESH_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const LONG_POLL_REFRESH_TIMEOUT: Duration = Duration::from_secs(15);
const IDLE_SESSION_TTL: Duration = Duration::from_secs(120);

#[cfg(test)]
type TestUrlValidator = Arc<dyn Fn(&str) -> bool + Send + Sync>;

#[cfg(test)]
static TEST_URL_VALIDATOR: std::sync::OnceLock<std::sync::Mutex<Option<TestUrlValidator>>> =
    std::sync::OnceLock::new();

#[cfg(test)]
pub fn set_test_url_validator(v: Option<TestUrlValidator>) {
    let lock = TEST_URL_VALIDATOR.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        *guard = v;
    }
}

#[inline]
pub fn validate_pump_url(raw: &str) -> bool {
    #[cfg(test)]
    if let Some(lock) = TEST_URL_VALIDATOR.get() {
        if let Ok(guard) = lock.lock() {
            if let Some(ref f) = *guard {
                return f(raw);
            }
        }
    }
    is_allowed_googlevideo_url(raw)
}

#[derive(Clone)]
struct TrackUrls {
    video_url: Option<String>,
    audio_url: Option<String>,
    user_agent: String,
    version: u64,
}

pub struct PumpSession {
    #[allow(dead_code)]
    pub id: String,
    urls: RwLock<TrackUrls>,
    video_is_webm: bool,
    audio_is_webm: bool,
    start_seq: u64,
    proxy_url: Option<String>,
    closed_tx: watch::Sender<bool>,
    refresh_pending: AtomicBool,
    refresh_needed: Notify,
    url_updated: Notify,
    last_activity: std::sync::Mutex<Instant>,
    active_streams: AtomicUsize,
}

impl PumpSession {
    fn touch(&self) {
        if let Ok(mut g) = self.last_activity.lock() {
            *g = Instant::now();
        }
    }

    fn is_closed(&self) -> bool {
        *self.closed_tx.borrow()
    }

    fn close(&self) {
        let _ = self.closed_tx.send(true);
        self.refresh_needed.notify_waiters();
        self.url_updated.notify_waiters();
    }
}

#[derive(Clone, Default)]
pub struct PumpSessionManager {
    sessions: Arc<RwLock<HashMap<String, Arc<PumpSession>>>>,
}

impl PumpSessionManager {
    pub fn new() -> Self {
        Self {
            sessions: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub fn spawn_reaper(&self) {
        let mgr = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(30));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                mgr.reap_idle().await;
            }
        });
    }

    async fn reap_idle(&self) {
        let now = Instant::now();
        let mut stale: Vec<String> = Vec::new();
        {
            let map = self.sessions.read().await;
            for (id, sess) in map.iter() {
                if sess.active_streams.load(Ordering::Acquire) == 0 {
                    let expired = sess
                        .last_activity
                        .lock()
                        .map(|t| now.duration_since(*t) > IDLE_SESSION_TTL)
                        .unwrap_or(false);
                    if expired || sess.is_closed() {
                        stale.push(id.clone());
                    }
                }
            }
        }
        if !stale.is_empty() {
            let mut map = self.sessions.write().await;
            for id in stale {
                if let Some(sess) = map.get(&id) {
                    if sess.active_streams.load(Ordering::Acquire) == 0 {
                        sess.close();
                        map.remove(&id);
                    }
                }
            }
        }
    }

    async fn lookup_ct(&self, provided_id: &str) -> Option<Arc<PumpSession>> {
        let map = self.sessions.read().await;
        let p_bytes = provided_id.as_bytes();
        let mut found: Option<Arc<PumpSession>> = None;
        for (k, v) in map.iter() {
            let k_bytes = k.as_bytes();
            if k_bytes.len() == p_bytes.len() && k_bytes.ct_eq(p_bytes).unwrap_u8() == 1 {
                found = Some(Arc::clone(v));
            }
        }
        found.filter(|s| !s.is_closed())
    }

    pub async fn shutdown_all(&self) {
        let all: Vec<Arc<PumpSession>> = {
            let mut map = self.sessions.write().await;
            map.drain().map(|(_, v)| v).collect()
        };
        for sess in all {
            sess.close();
        }
    }
}

fn generate_session_id() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).map_err(|e| format!("rng failed: {e}"))?;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(32);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    Ok(out)
}

fn append_sq_param(base_url: &str, value: u64) -> String {
    let sep = if base_url.contains('?') { '&' } else { '?' };
    format!("{base_url}{sep}sq={value}")
}

fn is_auth_error_status(status: u16) -> bool {
    status == 401 || status == 403 || status == 410
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatePumpSessionReq {
    video_url: Option<String>,
    audio_url: Option<String>,
    #[serde(default = "default_true")]
    video_is_webm: bool,
    #[serde(default)]
    audio_is_webm: bool,
    #[serde(default)]
    start_seq: u64,
    user_agent: String,
    proxy_url: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CreatePumpSessionRes {
    id: String,
    video_path: Option<String>,
    audio_path: Option<String>,
}

pub async fn create_pump_session(
    State(state): State<AppState>,
    Json(payload): Json<CreatePumpSessionReq>,
) -> Response {
    let video_url = payload
        .video_url
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let audio_url = payload
        .audio_url
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    if video_url.is_none() && audio_url.is_none() {
        return (StatusCode::BAD_REQUEST, "missing adaptive stream URL").into_response();
    }
    if let Some(ref vu) = video_url {
        if !validate_pump_url(vu) {
            return (StatusCode::BAD_REQUEST, "disallowed adaptive stream URL").into_response();
        }
    }
    if let Some(ref au) = audio_url {
        if !validate_pump_url(au) {
            return (StatusCode::BAD_REQUEST, "disallowed adaptive stream URL").into_response();
        }
    }
    if let Err(msg) = state.client_for(payload.proxy_url.as_deref()) {
        return (StatusCode::BAD_GATEWAY, msg).into_response();
    }

    let id = match generate_session_id() {
        Ok(id) => id,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    };

    let (closed_tx, _) = watch::channel(false);
    let sess = Arc::new(PumpSession {
        id: id.clone(),
        urls: RwLock::new(TrackUrls {
            video_url: video_url.clone(),
            audio_url: audio_url.clone(),
            user_agent: payload.user_agent,
            version: 1,
        }),
        video_is_webm: payload.video_is_webm,
        audio_is_webm: payload.audio_is_webm,
        start_seq: payload.start_seq,
        proxy_url: payload.proxy_url.filter(|s| !s.trim().is_empty()),
        closed_tx,
        refresh_pending: AtomicBool::new(false),
        refresh_needed: Notify::new(),
        url_updated: Notify::new(),
        last_activity: std::sync::Mutex::new(Instant::now()),
        active_streams: AtomicUsize::new(0),
    });

    {
        let mut map = state.pump_sessions.sessions.write().await;
        if map.len() >= MAX_PUMP_SESSIONS {
            return (StatusCode::TOO_MANY_REQUESTS, "too many active pump sessions").into_response();
        }
        map.insert(id.clone(), sess);
    }

    let video_path = video_url.map(|_| format!("/pump/stream/{id}/video"));
    let audio_path = audio_url.map(|_| format!("/pump/stream/{id}/audio"));
    Json(CreatePumpSessionRes {
        id,
        video_path,
        audio_path,
    })
    .into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefreshPumpSessionReq {
    video_url: Option<String>,
    audio_url: Option<String>,
    user_agent: Option<String>,
}

pub async fn refresh_pump_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(payload): Json<RefreshPumpSessionReq>,
) -> Response {
    let Some(sess) = state.pump_sessions.lookup_ct(&id).await else {
        return (StatusCode::NOT_FOUND, "session not found").into_response();
    };
    let video_url = payload
        .video_url
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let audio_url = payload
        .audio_url
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    if let Some(ref vu) = video_url {
        if !validate_pump_url(vu) {
            return (StatusCode::BAD_REQUEST, "disallowed adaptive stream URL").into_response();
        }
    }
    if let Some(ref au) = audio_url {
        if !validate_pump_url(au) {
            return (StatusCode::BAD_REQUEST, "disallowed adaptive stream URL").into_response();
        }
    }

    let version = {
        let mut urls = sess.urls.write().await;
        if let Some(vu) = video_url {
            urls.video_url = Some(vu);
        }
        if let Some(au) = audio_url {
            urls.audio_url = Some(au);
        }
        if let Some(ua) = payload.user_agent.filter(|s| !s.trim().is_empty()) {
            urls.user_agent = ua;
        }
        urls.version += 1;
        urls.version
    };
    sess.touch();
    sess.refresh_pending.store(false, Ordering::SeqCst);
    sess.url_updated.notify_waiters();
    Json(serde_json::json!({ "ok": true, "version": version })).into_response()
}

pub async fn wait_pump_refresh(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let Some(sess) = state.pump_sessions.lookup_ct(&id).await else {
        return (StatusCode::NOT_FOUND, "session not found").into_response();
    };
    let mut closed_rx = sess.closed_tx.subscribe();
    if *closed_rx.borrow() {
        return Json(serde_json::json!({ "needsRefresh": false, "closed": true })).into_response();
    }

    let notified = sess.refresh_needed.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    if sess.refresh_pending.swap(false, Ordering::SeqCst) {
        sess.touch();
        return Json(serde_json::json!({ "needsRefresh": !sess.is_closed(), "closed": sess.is_closed() }))
            .into_response();
    }

    let res = tokio::select! {
        _ = &mut notified => {
            sess.refresh_pending.store(false, Ordering::SeqCst);
            serde_json::json!({ "needsRefresh": !sess.is_closed(), "closed": sess.is_closed() })
        }
        _ = closed_rx.changed() => {
            serde_json::json!({ "needsRefresh": false, "closed": true })
        }
        _ = tokio::time::sleep(LONG_POLL_REFRESH_TIMEOUT) => {
            serde_json::json!({ "needsRefresh": false, "closed": sess.is_closed() })
        }
    };
    sess.touch();
    Json(res).into_response()
}

pub async fn delete_pump_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let removed = {
        let mut map = state.pump_sessions.sessions.write().await;
        let p_bytes = id.as_bytes();
        let matched_key = map
            .keys()
            .find(|k| {
                let kb = k.as_bytes();
                kb.len() == p_bytes.len() && kb.ct_eq(p_bytes).unwrap_u8() == 1
            })
            .cloned();
        matched_key.and_then(|k| map.remove(&k))
    };
    if let Some(sess) = removed {
        sess.close();
    }
    Json(serde_json::json!({ "ok": true })).into_response()
}

struct ActiveStreamGuard(Arc<PumpSession>);

impl Drop for ActiveStreamGuard {
    fn drop(&mut self) {
        self.0.active_streams.fetch_sub(1, Ordering::AcqRel);
        self.0.touch();
    }
}

#[derive(Clone, Copy)]
enum TrackKind {
    Video,
    Audio,
}

struct SegmentResult {
    status: u16,
    head_seq: u64,
    raw: Vec<u8>,
}

async fn fetch_segment_once(
    client: &reqwest::Client,
    initial_url: &str,
    user_agent: &str,
) -> Result<SegmentResult, String> {
    let mut current_url = initial_url.to_string();
    let mut resp_opt = None;
    for hop in 0..=MAX_REDIRECTS {
        if !validate_pump_url(&current_url) {
            return Err("disallowed adaptive segment redirect URL".to_string());
        }
        let resp = tokio::time::timeout(
            SEG_TIMEOUT,
            client
                .get(&current_url)
                .header(reqwest::header::USER_AGENT, user_agent)
                .send(),
        )
        .await
        .map_err(|_| "segment timeout".to_string())?
        .map_err(|e| format!("segment request error: {e}"))?;

        if resp.status().is_redirection() && hop < MAX_REDIRECTS {
            if let Some(loc) = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
            {
                if let Ok(base) = Url::parse(&current_url) {
                    if let Ok(next) = base.join(loc) {
                        current_url = next.to_string();
                        continue;
                    }
                }
            }
        }
        resp_opt = Some(resp);
        break;
    }

    let Some(resp) = resp_opt else {
        return Err("segment missing".to_string());
    };
    let status = resp.status().as_u16();
    let head_seq = resp
        .headers()
        .get("x-head-seqnum")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);

    if let Some(cl) = resp.content_length() {
        if cl as usize > MAX_SEGMENT_BYTES {
            return Err("YouTube 4K segment too large".to_string());
        }
    }

    let mut raw = Vec::new();
    let mut stream = resp.bytes_stream();
    let deadline = tokio::time::Instant::now() + SEG_TIMEOUT;
    loop {
        match tokio::time::timeout_at(deadline, stream.next()).await {
            Ok(Some(Ok(chunk))) => {
                if raw.len() + chunk.len() > MAX_SEGMENT_BYTES {
                    return Err("YouTube 4K segment too large".to_string());
                }
                raw.extend_from_slice(&chunk);
            }
            Ok(Some(Err(e))) => return Err(format!("segment stream error: {e}")),
            Ok(None) => break,
            Err(_) => return Err("segment body timeout".to_string()),
        }
    }

    Ok(SegmentResult {
        status,
        head_seq,
        raw,
    })
}

async fn sleep_or_closed(dur: Duration, closed_rx: &mut watch::Receiver<bool>) -> bool {
    if *closed_rx.borrow() {
        return true;
    }
    tokio::select! {
        _ = tokio::time::sleep(dur) => *closed_rx.borrow(),
        _ = closed_rx.changed() => true,
    }
}

async fn run_track_pump(
    state: AppState,
    sess: Arc<PumpSession>,
    kind: TrackKind,
    is_webm: bool,
    tx: mpsc::Sender<Result<Bytes, std::io::Error>>,
) {
    let _guard = ActiveStreamGuard(Arc::clone(&sess));
    let Ok(client) = state.client_for(sess.proxy_url.as_deref()) else {
        return;
    };
    let mut closed_rx = sess.closed_tx.subscribe();
    let mut seq = sess.start_seq;
    let mut first = true;
    let mut misses = 0usize;
    let mut auth_errors = 0usize;

    while !*closed_rx.borrow() && !tx.is_closed() {
        let (track_url, user_agent, url_version) = {
            let urls = sess.urls.read().await;
            let u = match kind {
                TrackKind::Video => urls.video_url.clone(),
                TrackKind::Audio => urls.audio_url.clone(),
            };
            (u, urls.user_agent.clone(), urls.version)
        };

        let Some(current_url) = track_url else {
            break;
        };

        let seg_url = append_sq_param(&current_url, seq);
        let seg_res = tokio::select! {
            r = fetch_segment_once(&client, &seg_url, &user_agent) => Some(r),
            _ = closed_rx.changed() => None,
            _ = tx.closed() => None,
        };
        let Some(seg_res) = seg_res else {
            break;
        };
        sess.touch();

        match seg_res {
            Ok(seg) if seg.status == 200 && !seg.raw.is_empty() => {
                misses = 0;
                auth_errors = 0;
                let payload = if is_webm {
                    framing::prepare_webm_segment(seg.raw, first)
                } else {
                    framing::prepare_mp4_segment(seg.raw, first)
                };
                first = false;

                if seg.head_seq > 0 && seg.head_seq.saturating_sub(seq) > MAX_HEAD_LAG_SEGS {
                    seq = (seq + 1).max(seg.head_seq.saturating_sub(2));
                } else {
                    seq += 1;
                }

                if !payload.is_empty() {
                    let send_ok = tokio::select! {
                        res = tx.send(Ok(payload)) => res.is_ok(),
                        _ = closed_rx.changed() => false,
                    };
                    if !send_ok {
                        break;
                    }
                }
            }
            Ok(seg) if is_auth_error_status(seg.status) => {
                auth_errors += 1;
                if auth_errors > MAX_CONSECUTIVE_AUTH_ERRORS {
                    break;
                }
                sess.refresh_pending.store(true, Ordering::SeqCst);
                sess.refresh_needed.notify_waiters();
                let updated = tokio::select! {
                    _ = sess.url_updated.notified() => true,
                    _ = tokio::time::sleep(REFRESH_WAIT_TIMEOUT) => false,
                    _ = closed_rx.changed() => break,
                    _ = tx.closed() => break,
                };
                if updated {
                    let cur_ver = sess.urls.read().await.version;
                    if cur_ver != url_version {
                        auth_errors = 0;
                    }
                }
            }
            Ok(seg) => {
                if seg.head_seq > 0
                    && (seq < seg.head_seq.saturating_sub(MAX_HEAD_LAG_SEGS)
                        || seq > seg.head_seq + 1)
                {
                    seq = seg.head_seq.saturating_sub(2);
                }
                misses += 1;
                if misses >= MAX_CONSECUTIVE_MISSES {
                    break;
                }
                if sleep_or_closed(Duration::from_secs(1), &mut closed_rx).await {
                    break;
                }
            }
            Err(_) => {
                misses += 1;
                if misses >= MAX_CONSECUTIVE_MISSES {
                    break;
                }
                if sleep_or_closed(Duration::from_secs(1), &mut closed_rx).await {
                    break;
                }
            }
        }
    }
}

pub async fn stream_pump_track(
    State(state): State<AppState>,
    Path((id, track)): Path<(String, String)>,
) -> Response {
    let Some(sess) = state.pump_sessions.lookup_ct(&id).await else {
        return (StatusCode::NOT_FOUND, "session not found").into_response();
    };
    let (kind, is_webm, has_track) = {
        let urls = sess.urls.read().await;
        match track.as_str() {
            "video" => (TrackKind::Video, sess.video_is_webm, urls.video_url.is_some()),
            "audio" => (TrackKind::Audio, sess.audio_is_webm, urls.audio_url.is_some()),
            _ => return (StatusCode::NOT_FOUND, "unknown track").into_response(),
        }
    };
    if !has_track {
        return (StatusCode::NOT_FOUND, "track not configured").into_response();
    }

    sess.active_streams.fetch_add(1, Ordering::AcqRel);
    sess.touch();

    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    tokio::spawn(run_track_pump(state, sess, kind, is_webm, tx));

    let body_stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });

    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("content-type"),
        HeaderValue::from_static(if is_webm { "video/webm" } else { "audio/mp4" }),
    );
    headers.insert(
        HeaderName::from_static("cache-control"),
        HeaderValue::from_static("no-store"),
    );

    (StatusCode::OK, headers, Body::from_stream(body_stream)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::to_bytes,
        extract::Query,
        routing::{delete, get, post},
        Router,
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize as StdAtomicUsize};
    use tokio::net::TcpListener;

    #[test]
    fn production_validator_enforces_googlevideo_https() {
        set_test_url_validator(None);
        assert!(validate_pump_url(
            "https://rr1---sn.googlevideo.com/videoplayback?itag=313"
        ));
        assert!(!validate_pump_url(
            "http://rr1---sn.googlevideo.com/videoplayback"
        ));
        assert!(!validate_pump_url("https://127.0.0.1/videoplayback"));
        assert!(!validate_pump_url("https://evil.example.com/videoplayback"));
    }

    #[tokio::test]
    async fn direct_pump_session_streams_refreshes_and_closes() {
        let expired = Arc::new(AtomicBool::new(true));
        let req_count = Arc::new(StdAtomicUsize::new(0));
        let expired_clone = Arc::clone(&expired);
        let count_clone = Arc::clone(&req_count);

        let mock_upstream = Router::new()
            .route(
                "/video",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let exp = expired_clone.load(Ordering::Relaxed);
                    let cnt = count_clone.fetch_add(1, Ordering::Relaxed);
                    async move {
                        let sq: u64 = q.get("sq").and_then(|s| s.parse().ok()).unwrap_or(0);
                        if exp && sq == 1 {
                            return (
                                StatusCode::FORBIDDEN,
                                [("x-head-seqnum", "5")],
                                Bytes::new(),
                            )
                                .into_response();
                        }
                        if sq == 0 {
                            let webm0 = vec![
                                0x1A, 0x45, 0xDF, 0xA3, 0x01, 0x00, 0x00, 0x00, 0x18, 0x53, 0x80,
                                0x67, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x1F, 0x43,
                                0xB6, 0x75, 0xAA,
                            ];
                            return (StatusCode::OK, [("x-head-seqnum", "2")], Bytes::from(webm0))
                                .into_response();
                        }
                        if sq == 1 && !exp {
                            let webm1 = vec![
                                0x18, 0x53, 0x80, 0x67, 0x85, 0x1F, 0x43, 0xB6, 0x75, 0xBB, 0xCC,
                            ];
                            return (StatusCode::OK, [("x-head-seqnum", "2")], Bytes::from(webm1))
                                .into_response();
                        }
                        let _ = cnt;
                        (
                            StatusCode::NOT_FOUND,
                            [("x-head-seqnum", "2")],
                            Bytes::new(),
                        )
                            .into_response()
                    }
                }),
            )
            .route(
                "/video_fresh",
                get(move |Query(q): Query<HashMap<String, String>>| async move {
                    let sq: u64 = q.get("sq").and_then(|s| s.parse().ok()).unwrap_or(0);
                    if sq == 1 {
                        let webm1 = vec![
                            0x18, 0x53, 0x80, 0x67, 0x85, 0x1F, 0x43, 0xB6, 0x75, 0xBB, 0xCC,
                        ];
                        return (StatusCode::OK, [("x-head-seqnum", "2")], Bytes::from(webm1))
                            .into_response();
                    }
                    (
                        StatusCode::NOT_FOUND,
                        [("x-head-seqnum", "2")],
                        Bytes::new(),
                    )
                        .into_response()
                }),
            );

        let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = up_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(up_listener, mock_upstream).await;
        });

        set_test_url_validator(Some(Arc::new(move |raw: &str| {
            raw.starts_with(&format!("http://{up_addr}/"))
        })));

        let state = AppState {
            token: Arc::new(b"test-token".to_vec()),
            direct_client: reqwest::Client::new(),
            proxy_clients: Arc::new(std::sync::Mutex::new(Vec::new())),
            pump_sessions: PumpSessionManager::new(),
            ingest_sessions: crate::ingest_session::IngestSessionManager::new(),
        };

        let app = Router::new()
            .route("/pump/session", post(create_pump_session))
            .route("/pump/session/{id}/refresh", post(refresh_pump_session))
            .route("/pump/session/{id}/wait-refresh", get(wait_pump_refresh))
            .route("/pump/session/{id}", delete(delete_pump_session))
            .route("/pump/stream/{id}/{track}", get(stream_pump_track))
            .with_state(state.clone());

        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(proxy_listener, app).await;
        });

        let http = reqwest::Client::new();
        let create_body = serde_json::to_vec(&serde_json::json!({
            "videoUrl": format!("http://{up_addr}/video"),
            "videoIsWebm": true,
            "startSeq": 0,
            "userAgent": "test-ua"
        }))
        .unwrap();
        let create_bytes = http
            .post(format!("http://{proxy_addr}/pump/session"))
            .header("content-type", "application/json")
            .body(create_body)
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let create_res: serde_json::Value = serde_json::from_slice(&create_bytes).unwrap();
        let sess_id = create_res["id"].as_str().unwrap().to_string();
        let video_path = create_res["videoPath"].as_str().unwrap().to_string();

        let http_wait = http.clone();
        let sess_id_wait = sess_id.clone();
        let refresh_handle = tokio::spawn(async move {
            let w_bytes = http_wait
                .get(format!(
                    "http://{proxy_addr}/pump/session/{sess_id_wait}/wait-refresh"
                ))
                .send()
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap();
            let w: serde_json::Value = serde_json::from_slice(&w_bytes).unwrap();
            assert_eq!(w["needsRefresh"], true);
            expired.store(false, Ordering::Relaxed);
            let refresh_body = serde_json::to_vec(&serde_json::json!({
                "videoUrl": format!("http://{up_addr}/video_fresh")
            }))
            .unwrap();
            let r_bytes = http_wait
                .post(format!(
                    "http://{proxy_addr}/pump/session/{sess_id_wait}/refresh"
                ))
                .header("content-type", "application/json")
                .body(refresh_body)
                .send()
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap();
            let r: serde_json::Value = serde_json::from_slice(&r_bytes).unwrap();
            assert_eq!(r["ok"], true);
        });

        let stream_resp = http
            .get(format!("http://{proxy_addr}{video_path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(stream_resp.status(), 200);
        let mut body_stream = stream_resp.bytes_stream();
        let mut collected = Vec::new();
        while let Some(chunk_res) = body_stream.next().await {
            let chunk = chunk_res.unwrap();
            collected.extend_from_slice(&chunk);
            if collected.len() >= 32 {
                break;
            }
        }
        refresh_handle.await.unwrap();

        // First segment has patched VINT (0x01, 0xFF..), second segment sliced cleanly at Cluster (0x1F 0x43 0xB6 0x75 0xBB 0xCC)
        assert!(collected.windows(8).any(|w| w == [0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]));
        assert!(collected.ends_with(&[0x1F, 0x43, 0xB6, 0x75, 0xBB, 0xCC]));

        // Delete session cleanly
        let del_res = http
            .delete(format!("http://{proxy_addr}/pump/session/{sess_id}"))
            .send()
            .await
            .unwrap();
        assert_eq!(del_res.status(), 200);
        let gone_res = http
            .get(format!("http://{proxy_addr}{video_path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(gone_res.status(), 404);

        let _ = to_bytes(Body::empty(), 0).await;
        set_test_url_validator(None);
    }

    #[tokio::test]
    async fn wait_pump_refresh_observes_signal_fired_before_poll() {
        let state = AppState {
            token: Arc::new(b"test-token".to_vec()),
            direct_client: reqwest::Client::new(),
            proxy_clients: Arc::new(std::sync::Mutex::new(Vec::new())),
            pump_sessions: PumpSessionManager::new(),
            ingest_sessions: crate::ingest_session::IngestSessionManager::new(),
        };
        let (closed_tx, _) = watch::channel(false);
        let sess = Arc::new(PumpSession {
            id: "pre-refresh-sess".to_string(),
            urls: RwLock::new(TrackUrls {
                video_url: Some("https://rr1---sn-test.googlevideo.com/videoplayback".to_string()),
                audio_url: None,
                user_agent: "Mozilla/5.0".to_string(),
                version: 1,
            }),
            video_is_webm: false,
            audio_is_webm: false,
            start_seq: 0,
            proxy_url: None,
            closed_tx,
            refresh_pending: AtomicBool::new(false),
            refresh_needed: Notify::new(),
            url_updated: Notify::new(),
            last_activity: std::sync::Mutex::new(Instant::now()),
            active_streams: AtomicUsize::new(0),
        });
        state
            .pump_sessions
            .sessions
            .write()
            .await
            .insert("pre-refresh-sess".to_string(), sess.clone());

        // Signal refresh BEFORE wait_pump_refresh starts polling
        sess.refresh_pending.store(true, Ordering::SeqCst);
        sess.refresh_needed.notify_waiters();

        let resp = wait_pump_refresh(State(state), Path("pre-refresh-sess".to_string())).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), 4096).await.unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["needsRefresh"], true);
        assert_eq!(parsed["closed"], false);
    }
}
