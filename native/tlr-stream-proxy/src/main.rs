#![deny(clippy::all)]
// native/tlr-stream-proxy/src/main.rs — Local Rust HTTP sidecar for zero-copy HLS proxy, stealth fetch, direct ingest & YouTube 2K/4K pump.

mod framing;
mod ingest_session;
mod m3u8;
mod pump_session;
mod ssrf;
mod stealth_fetch;

use axum::{
    body::Body,
    extract::{Query, Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use bytes::Bytes;
use futures_util::StreamExt;
use ingest_session::IngestSessionManager;
use pump_session::PumpSessionManager;
use reqwest::{Client, Proxy};
use serde::{Deserialize, Serialize};
use ssrf::{
    is_allowed_googlevideo_url, is_allowed_proxy_url, DynamicHostEntry, SsrfSafeDnsResolver,
};
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use url::Url;

const MAX_MANIFEST_BYTES: usize = 2 * 1024 * 1024;
const MAX_DISCOVERED_HEADER_BYTES: usize = 4096;
pub(crate) const MAX_SEGMENT_BYTES: usize = 32 * 1024 * 1024;
const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const SEG_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_PROXY_CLIENTS: usize = 16;

const SAFE_RESPONSE_HEADERS: &[&str] = &[
    "content-type",
    "content-range",
    "accept-ranges",
    "cache-control",
    "etag",
    "last-modified",
];

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) token: Arc<Vec<u8>>,
    pub(crate) direct_client: Client,
    pub(crate) proxy_clients: Arc<Mutex<Vec<(String, Client)>>>,
    pub(crate) pump_sessions: PumpSessionManager,
    pub(crate) ingest_sessions: IngestSessionManager,
}

impl AppState {
    pub(crate) fn client_for(&self, proxy_url: Option<&str>) -> Result<Client, String> {
        let Some(raw) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(self.direct_client.clone());
        };
        if let Ok(guard) = self.proxy_clients.lock() {
            if let Some((_, c)) = guard.iter().find(|(k, _)| k == raw) {
                return Ok(c.clone());
            }
        }
        let proxy = Proxy::all(raw).map_err(|_| "invalid upstream proxy configuration".to_string())?;
        let client = Client::builder()
            .proxy(proxy)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(UPSTREAM_CONNECT_TIMEOUT)
            .build()
            .map_err(|_| "failed to build proxy client".to_string())?;
        if let Ok(mut guard) = self.proxy_clients.lock() {
            if guard.len() >= MAX_PROXY_CLIENTS {
                guard.remove(0);
            }
            guard.push((raw.to_string(), client.clone()));
        }
        Ok(client)
    }
}

async fn auth_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let provided = req
        .headers()
        .get("x-tlr-proxy-token")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.as_bytes())
        .unwrap_or(&[]);
    let expected = state.token.as_slice();
    if provided.len() != expected.len() || provided.ct_eq(expected).unwrap_u8() != 1 {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(next.run(req).await)
}

async fn health() -> impl IntoResponse {
    Json(serde_json::json!({
        "ok": true,
        "pid": std::process::id(),
        "capabilities": {
            "stealthFetch": true,
            "tlsImpersonate": stealth_fetch::IMPERSONATION_COMPILED,
            "directIngest": true,
        }
    }))
}

fn is_blocked_content_type(ct: &str) -> bool {
    let mime = ct
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    matches!(
        mime.as_str(),
        "text/html"
            | "application/xhtml+xml"
            | "image/svg+xml"
            | "application/javascript"
            | "text/javascript"
            | "application/x-javascript"
    )
}

fn is_m3u8_response(status: reqwest::StatusCode, ct: &str, effective_url: &Url) -> bool {
    if !status.is_success() {
        return false;
    }
    let ct_lower = ct.to_ascii_lowercase();
    if ct_lower.contains("mpegurl") || ct_lower.contains("m3u8") {
        return true;
    }
    effective_url
        .path()
        .to_ascii_lowercase()
        .ends_with(".m3u8")
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProxyFetchReq {
    url: String,
    #[serde(default)]
    headers: HashMap<String, String>,
    proxy_url: Option<String>,
    #[serde(default)]
    dynamic_hosts: Vec<DynamicHostEntry>,
}

fn url_origin_key(u: &Url) -> (String, String, Option<u16>) {
    (
        u.scheme().to_ascii_lowercase(),
        ssrf::normalize_host(u.host_str().unwrap_or("")),
        u.port_or_known_default(),
    )
}

fn strip_sensitive_redirect_headers(headers: &mut Vec<(HeaderName, HeaderValue)>) {
    headers.retain(|(name, _)| {
        !matches!(
            name.as_str(),
            "cookie" | "authorization" | "proxy-authorization"
        )
    });
}

fn compact_discovered_origins(discovered: &[String], max_header_bytes: usize) -> Option<String> {
    let mut entries: Vec<(String, Option<u16>, String)> = Vec::new();
    for raw in discovered {
        let Ok(u) = Url::parse(raw) else {
            continue;
        };
        let scheme = u.scheme().to_ascii_lowercase();
        if scheme != "http" && scheme != "https" {
            continue;
        }
        let Some(raw_host) = u.host_str() else {
            continue;
        };
        let host = ssrf::normalize_host(raw_host);
        if host.is_empty() {
            continue;
        }
        let host_part = if host.contains(':') {
            format!("[{host}]")
        } else {
            host.clone()
        };
        let port_part = u.port().map(|p| format!(":{p}")).unwrap_or_default();
        let origin = format!("{scheme}://{host_part}{port_part}/");
        let port_key = u.port();
        if let Some(existing) = entries
            .iter_mut()
            .find(|(h, p, _)| *h == host && *p == port_key)
        {
            if scheme == "http" && existing.2.starts_with("https://") {
                existing.2 = origin;
            }
        } else {
            entries.push((host, port_key, origin));
        }
    }
    if entries.is_empty() {
        return None;
    }
    let mut out_json = String::from("[");
    let mut first = true;
    for (_, _, origin) in entries {
        let Ok(item_json) = serde_json::to_string(&origin) else {
            continue;
        };
        let extra = if first {
            item_json.len()
        } else {
            1 + item_json.len()
        };
        if out_json.len() + extra + 1 > max_header_bytes {
            break;
        }
        if !first {
            out_json.push(',');
        }
        out_json.push_str(&item_json);
        first = false;
    }
    out_json.push(']');
    if first {
        None
    } else {
        Some(out_json)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ManifestReadErr {
    TooLarge,
    Timeout,
    Stream(String),
}

async fn read_stream_with_deadline<S, E>(
    mut stream: S,
    max_bytes: usize,
    timeout: Duration,
) -> Result<Vec<u8>, ManifestReadErr>
where
    S: futures_util::Stream<Item = Result<Bytes, E>> + Unpin,
    E: std::fmt::Display,
{
    let mut buf = Vec::new();
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        match tokio::time::timeout_at(deadline, stream.next()).await {
            Ok(Some(Ok(chunk))) => {
                if buf.len() + chunk.len() > max_bytes {
                    return Err(ManifestReadErr::TooLarge);
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(Some(Err(e))) => {
                return Err(ManifestReadErr::Stream(e.to_string()));
            }
            Ok(None) => return Ok(buf),
            Err(_) => return Err(ManifestReadErr::Timeout),
        }
    }
}

async fn proxy_fetch(
    State(state): State<AppState>,
    Json(payload): Json<ProxyFetchReq>,
) -> Response {
    let dynamic_hosts = payload.dynamic_hosts;
    if !is_allowed_proxy_url(&payload.url, &dynamic_hosts) {
        return (StatusCode::BAD_REQUEST, "invalid url").into_response();
    }
    let client = match state.client_for(payload.proxy_url.as_deref()) {
        Ok(c) => c,
        Err(msg) => return (StatusCode::BAD_GATEWAY, msg).into_response(),
    };

    let mut req_headers = stealth_fetch::sanitize_headers(&payload.headers);
    let mut current_url = payload.url;
    let mut resp_opt = None;
    for hop in 0..=4 {
        if !is_allowed_proxy_url(&current_url, &dynamic_hosts) {
            return (StatusCode::BAD_GATEWAY, "redirect to disallowed host").into_response();
        }
        let mut req_builder = client.get(&current_url);
        for (hn, hv) in &req_headers {
            req_builder = req_builder.header(hn.clone(), hv.clone());
        }
        let resp = match tokio::time::timeout(UPSTREAM_CONNECT_TIMEOUT, req_builder.send()).await {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                return (StatusCode::BAD_GATEWAY, format!("upstream request failed: {e}")).into_response();
            }
            Err(_) => return (StatusCode::BAD_GATEWAY, "upstream timeout").into_response(),
        };

        if resp.status().is_redirection() {
            if let Some(loc) = resp.headers().get(reqwest::header::LOCATION).and_then(|v| v.to_str().ok()) {
                if hop == 4 {
                    return (StatusCode::BAD_GATEWAY, "too many redirects").into_response();
                }
                let Ok(base) = Url::parse(&current_url) else {
                    return (StatusCode::BAD_GATEWAY, "invalid redirect base").into_response();
                };
                match base.join(loc) {
                    Ok(next) => {
                        if url_origin_key(&base) != url_origin_key(&next) {
                            strip_sensitive_redirect_headers(&mut req_headers);
                        }
                        current_url = next.to_string();
                        continue;
                    }
                    Err(_) => {
                        resp_opt = Some(resp);
                        break;
                    }
                }
            }
        }
        resp_opt = Some(resp);
        break;
    }

    let Some(resp) = resp_opt else {
        return (StatusCode::BAD_GATEWAY, "upstream missing").into_response();
    };

    let status = resp.status();
    let ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    if is_blocked_content_type(&ct) {
        return (StatusCode::BAD_GATEWAY, "disallowed upstream content-type").into_response();
    }

    let Ok(effective_url) = Url::parse(&current_url) else {
        return (StatusCode::BAD_GATEWAY, "invalid effective url").into_response();
    };

    let mut out_headers = HeaderMap::new();
    for &safe_name in SAFE_RESPONSE_HEADERS {
        if let Some(val) = resp.headers().get(safe_name) {
            if let Ok(hn) = HeaderName::from_bytes(safe_name.as_bytes()) {
                out_headers.insert(hn, val.clone());
            }
        }
    }
    if let Ok(hv) = HeaderValue::from_str(&current_url) {
        out_headers.insert(HeaderName::from_static("x-final-url"), hv);
    }

    if is_m3u8_response(status, &ct, &effective_url) {
        if let Some(cl) = resp.content_length() {
            if cl as usize > MAX_MANIFEST_BYTES {
                return (StatusCode::BAD_GATEWAY, "manifest too large").into_response();
            }
        }
        let buf = match read_stream_with_deadline(
            resp.bytes_stream(),
            MAX_MANIFEST_BYTES,
            UPSTREAM_CONNECT_TIMEOUT,
        )
        .await
        {
            Ok(b) => b,
            Err(ManifestReadErr::TooLarge) => {
                return (StatusCode::BAD_GATEWAY, "manifest too large").into_response();
            }
            Err(ManifestReadErr::Timeout) => {
                return (StatusCode::BAD_GATEWAY, "manifest timeout").into_response();
            }
            Err(ManifestReadErr::Stream(e)) => {
                return (StatusCode::BAD_GATEWAY, format!("manifest read error: {e}")).into_response();
            }
        };
        let text = String::from_utf8_lossy(&buf);
        let (rewritten, discovered) = m3u8::rewrite_m3u8(&text, &effective_url, &dynamic_hosts);
        out_headers.insert(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("application/vnd.apple.mpegurl"),
        );
        out_headers.insert(
            HeaderName::from_static("cache-control"),
            HeaderValue::from_static("no-store"),
        );
        out_headers.insert(
            HeaderName::from_static("x-tlr-m3u8-rewritten"),
            HeaderValue::from_static("1"),
        );
        if let Some(json_str) = compact_discovered_origins(&discovered, MAX_DISCOVERED_HEADER_BYTES) {
            if let Ok(hv) = HeaderValue::from_str(&json_str) {
                out_headers.insert(HeaderName::from_static("x-tlr-discovered-urls"), hv);
            }
        }
        let axum_status = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::OK);
        return (axum_status, out_headers, rewritten).into_response();
    }

    let upstream_stream = resp.bytes_stream();
    let guarded_stream = futures_util::stream::unfold(upstream_stream, |mut st| async move {
        match tokio::time::timeout(STREAM_IDLE_TIMEOUT, st.next()).await {
            Ok(Some(Ok(chunk))) => Some((Ok::<Bytes, std::io::Error>(chunk), st)),
            Ok(Some(Err(e))) => Some((
                Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, e.to_string())),
                st,
            )),
            Ok(None) => None,
            Err(_) => Some((
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "upstream idle timeout",
                )),
                st,
            )),
        }
    });

    let axum_status = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::OK);
    (axum_status, out_headers, Body::from_stream(guarded_stream)).into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PumpProbeReq {
    url: String,
    user_agent: String,
    proxy_url: Option<String>,
}

async fn pump_probe(
    State(state): State<AppState>,
    Json(payload): Json<PumpProbeReq>,
) -> Response {
    if !is_allowed_googlevideo_url(&payload.url) {
        return (StatusCode::BAD_REQUEST, "disallowed adaptive stream URL").into_response();
    }
    let client = match state.client_for(payload.proxy_url.as_deref()) {
        Ok(c) => c,
        Err(msg) => return (StatusCode::BAD_GATEWAY, msg).into_response(),
    };
    let mut current_url = payload.url;
    for hop in 0..=3 {
        if !is_allowed_googlevideo_url(&current_url) {
            return (StatusCode::BAD_GATEWAY, "disallowed adaptive redirect URL").into_response();
        }
        let resp = match tokio::time::timeout(
            PROBE_TIMEOUT,
            client
                .get(&current_url)
                .header(reqwest::header::USER_AGENT, &payload.user_agent)
                .send(),
        )
        .await
        {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                return (StatusCode::BAD_GATEWAY, format!("probe error: {e}")).into_response();
            }
            Err(_) => return (StatusCode::BAD_GATEWAY, "YouTube 4K head probe timeout").into_response(),
        };

        if resp.status().is_redirection() && hop < 3 {
            if let Some(loc) = resp.headers().get(reqwest::header::LOCATION).and_then(|v| v.to_str().ok()) {
                if let Ok(base) = Url::parse(&current_url) {
                    if let Ok(next) = base.join(loc) {
                        current_url = next.to_string();
                        continue;
                    }
                }
            }
        }
        let status = resp.status().as_u16();
        let head_seq = resp
            .headers()
            .get("x-head-seqnum")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        drop(resp);
        return Json(serde_json::json!({ "status": status, "headSeq": head_seq })).into_response();
    }
    (StatusCode::BAD_GATEWAY, "too many probe redirects").into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PumpSegmentReq {
    url: String,
    user_agent: String,
    proxy_url: Option<String>,
    #[serde(default)]
    is_webm: bool,
    #[serde(default)]
    is_first: bool,
}

async fn pump_segment(
    State(state): State<AppState>,
    Json(payload): Json<PumpSegmentReq>,
) -> Response {
    if !is_allowed_googlevideo_url(&payload.url) {
        return (StatusCode::BAD_REQUEST, "disallowed adaptive stream URL").into_response();
    }
    let client = match state.client_for(payload.proxy_url.as_deref()) {
        Ok(c) => c,
        Err(msg) => return (StatusCode::BAD_GATEWAY, msg).into_response(),
    };
    let mut current_url = payload.url;
    let mut resp_opt = None;
    for hop in 0..=3 {
        if !is_allowed_googlevideo_url(&current_url) {
            return (StatusCode::BAD_GATEWAY, "disallowed adaptive segment redirect URL")
                .into_response();
        }
        let resp = match tokio::time::timeout(
            SEG_TIMEOUT,
            client
                .get(&current_url)
                .header(reqwest::header::USER_AGENT, &payload.user_agent)
                .send(),
        )
        .await
        {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                return (StatusCode::BAD_GATEWAY, format!("segment error: {e}")).into_response();
            }
            Err(_) => {
                return (StatusCode::BAD_GATEWAY, "YouTube 4K segment timeout").into_response();
            }
        };

        if resp.status().is_redirection() && hop < 3 {
            if let Some(loc) = resp.headers().get(reqwest::header::LOCATION).and_then(|v| v.to_str().ok()) {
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
        return (StatusCode::BAD_GATEWAY, "segment missing").into_response();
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
            return (StatusCode::BAD_GATEWAY, "YouTube 4K segment too large").into_response();
        }
    }

    let mut raw = Vec::new();
    let mut stream = resp.bytes_stream();
    let deadline = tokio::time::Instant::now() + SEG_TIMEOUT;
    loop {
        match tokio::time::timeout_at(deadline, stream.next()).await {
            Ok(Some(Ok(chunk))) => {
                if raw.len() + chunk.len() > MAX_SEGMENT_BYTES {
                    return (StatusCode::BAD_GATEWAY, "YouTube 4K segment too large")
                        .into_response();
                }
                raw.extend_from_slice(&chunk);
            }
            Ok(Some(Err(e))) => {
                return (StatusCode::BAD_GATEWAY, format!("segment stream error: {e}"))
                    .into_response();
            }
            Ok(None) => break,
            Err(_) => {
                return (StatusCode::BAD_GATEWAY, "YouTube 4K segment timeout").into_response();
            }
        }
    }

    let framed = if status == 200 && !raw.is_empty() {
        if payload.is_webm {
            framing::prepare_webm_segment(raw, payload.is_first)
        } else {
            framing::prepare_mp4_segment(raw, payload.is_first)
        }
    } else {
        Bytes::from(raw)
    };

    let mut headers = HeaderMap::new();
    if let Ok(hv) = HeaderValue::from_str(&status.to_string()) {
        headers.insert(HeaderName::from_static("x-upstream-status"), hv);
    }
    if let Ok(hv) = HeaderValue::from_str(&head_seq.to_string()) {
        headers.insert(HeaderName::from_static("x-head-seqnum"), hv);
    }
    headers.insert(
        HeaderName::from_static("content-type"),
        HeaderValue::from_static("application/octet-stream"),
    );
    (StatusCode::OK, headers, framed).into_response()
}

#[derive(Deserialize)]
struct SliceQuery {
    format: String,
    #[serde(default)]
    first: u8,
}

async fn pump_slice(Query(q): Query<SliceQuery>, body: Bytes) -> Response {
    if body.len() > MAX_SEGMENT_BYTES {
        return (StatusCode::PAYLOAD_TOO_LARGE, "segment too large").into_response();
    }
    let is_first = q.first == 1;
    let raw = body.to_vec();
    let out = if q.format.eq_ignore_ascii_case("webm") {
        framing::prepare_webm_segment(raw, is_first)
    } else {
        framing::prepare_mp4_segment(raw, is_first)
    };
    (
        StatusCode::OK,
        [(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("application/octet-stream"),
        )],
        out,
    )
        .into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct M3u8RewriteReq {
    text: String,
    effective_url: String,
    #[serde(default)]
    dynamic_hosts: Vec<DynamicHostEntry>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct M3u8RewriteRes {
    rewritten: String,
    discovered_urls: Vec<String>,
}

async fn m3u8_rewrite(Json(payload): Json<M3u8RewriteReq>) -> Response {
    if payload.text.len() > MAX_MANIFEST_BYTES {
        return (StatusCode::PAYLOAD_TOO_LARGE, "manifest too large").into_response();
    }
    let Ok(base) = Url::parse(&payload.effective_url) else {
        return (StatusCode::BAD_REQUEST, "invalid effectiveUrl").into_response();
    };
    let (rewritten, discovered_urls) =
        m3u8::rewrite_m3u8(&payload.text, &base, &payload.dynamic_hosts);
    Json(M3u8RewriteRes {
        rewritten,
        discovered_urls,
    })
    .into_response()
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

#[tokio::main]
async fn main() {
    let token_str = std::env::var("TLR_PROXY_TOKEN").unwrap_or_default();
    if token_str.trim().is_empty() {
        eprintln!("[tlr-stream-proxy] Missing TLR_PROXY_TOKEN env var");
        std::process::exit(2);
    }
    let bind_addr = std::env::var("TLR_PROXY_BIND")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "127.0.0.1:0".to_string());

    let direct_client = Client::builder()
        .dns_resolver(Arc::new(SsrfSafeDnsResolver))
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(UPSTREAM_CONNECT_TIMEOUT)
        .build()
        .expect("direct reqwest client");

    let pump_sessions = PumpSessionManager::new();
    pump_sessions.spawn_reaper();
    let ingest_sessions = IngestSessionManager::new();
    ingest_sessions.spawn_reaper();

    let state = AppState {
        token: Arc::new(token_str.into_bytes()),
        direct_client,
        proxy_clients: Arc::new(Mutex::new(Vec::with_capacity(MAX_PROXY_CLIENTS))),
        pump_sessions: pump_sessions.clone(),
        ingest_sessions: ingest_sessions.clone(),
    };

    let authed_routes = Router::new()
        .route("/health", get(health))
        .route("/proxy/fetch", post(proxy_fetch))
        .route("/api/stealth-fetch", post(stealth_fetch::stealth_fetch))
        .route("/ingest/start", post(ingest_session::start_ingest_session))
        .route("/ingest/{id}/refresh", post(ingest_session::refresh_ingest_session))
        .route("/ingest/{id}/stats", get(ingest_session::get_ingest_stats))
        .route("/ingest/{id}", delete(ingest_session::delete_ingest_session))
        .route("/pump/probe", post(pump_probe))
        .route("/pump/segment", post(pump_segment))
        .route("/pump/slice", post(pump_slice))
        .route("/pump/session", post(pump_session::create_pump_session))
        .route(
            "/pump/session/{id}/refresh",
            post(pump_session::refresh_pump_session),
        )
        .route(
            "/pump/session/{id}/wait-refresh",
            get(pump_session::wait_pump_refresh),
        )
        .route(
            "/pump/session/{id}",
            delete(pump_session::delete_pump_session),
        )
        .route("/m3u8/rewrite", post(m3u8_rewrite))
        .layer(middleware::from_fn_with_state(state.clone(), auth_middleware));

    // Data plane for FFmpeg direct input: authenticated by 128-bit constant-time-verified session ID
    // and bound exclusively to loopback 127.0.0.1 (so FFmpeg never receives TLR_PROXY_TOKEN in args).
    let stream_routes = Router::new()
        .route("/pump/stream/{id}/{track}", get(pump_session::stream_pump_track))
        .route("/ingest/{id}/stream", get(ingest_session::stream_ingest_data));

    let app = Router::new()
        .merge(authed_routes)
        .merge(stream_routes)
        .layer(axum::extract::DefaultBodyLimit::max(MAX_SEGMENT_BYTES + 4096))
        .with_state(state);

    let addr: SocketAddr = bind_addr.parse().unwrap_or_else(|e| {
        eprintln!("[tlr-stream-proxy] Invalid bind address '{bind_addr}': {e}");
        std::process::exit(2);
    });
    let listener = TcpListener::bind(addr).await.unwrap_or_else(|e| {
        eprintln!("[tlr-stream-proxy] Failed to bind {addr}: {e}");
        std::process::exit(1);
    });
    let local_port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
    println!("{{\"ready\":true,\"port\":{local_port}}}");

    let shutdown_pump = pump_sessions;
    let shutdown_ingest = ingest_sessions;
    if let Err(e) = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            shutdown_pump.shutdown_all().await;
            shutdown_ingest.shutdown_all().await;
        })
        .await
    {
        eprintln!("[tlr-stream-proxy] Server error: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_sensitive_headers_only_on_cross_origin_redirect() {
        let mut raw = HashMap::new();
        raw.insert("Cookie".to_string(), "sid=secret".to_string());
        raw.insert("Authorization".to_string(), "Bearer tok".to_string());
        raw.insert("Proxy-Authorization".to_string(), "Basic abc".to_string());
        raw.insert("Referer".to_string(), "https://example.com/".to_string());
        raw.insert("Host".to_string(), "evil.internal".to_string());

        let mut sanitized = stealth_fetch::sanitize_headers(&raw);
        assert!(!sanitized.iter().any(|(n, _)| n.as_str() == "host"));

        let same_a = Url::parse("https://cdn.example.com/a.m3u8").unwrap();
        let same_b = Url::parse("https://cdn.example.com/b.m3u8").unwrap();
        assert_eq!(url_origin_key(&same_a), url_origin_key(&same_b));

        let other = Url::parse("https://other.example.net/c.m3u8").unwrap();
        assert_ne!(url_origin_key(&same_a), url_origin_key(&other));
        strip_sensitive_redirect_headers(&mut sanitized);

        let names: Vec<&str> = sanitized.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, vec!["referer"]);
    }

    #[test]
    fn compacts_discovered_origins_with_http_upgrade_and_size_cap() {
        let mut long_urls = Vec::new();
        let sig = "a".repeat(2500);
        for i in 0..32 {
            long_urls.push(format!("https://edge{i}.cdn.example.com/live/seg.ts?sig={sig}"));
        }
        let compacted = compact_discovered_origins(&long_urls, MAX_DISCOVERED_HEADER_BYTES).unwrap();
        assert!(compacted.len() <= MAX_DISCOVERED_HEADER_BYTES);
        assert!(compacted.contains("https://edge0.cdn.example.com/"));
        assert!(!compacted.contains("sig="));

        let mixed = vec![
            "https://sub.cdn.example.com/a.ts?x=1".to_string(),
            "http://sub.cdn.example.com/b.ts?x=2".to_string(),
        ];
        let upgraded = compact_discovered_origins(&mixed, MAX_DISCOVERED_HEADER_BYTES).unwrap();
        assert_eq!(upgraded, r#"["http://sub.cdn.example.com/"]"#);
    }

    #[tokio::test]
    async fn read_stream_with_deadline_enforces_total_timeout_on_trickle() {
        let slow_stream = futures_util::stream::unfold(0u8, |i| async move {
            tokio::time::sleep(Duration::from_millis(35)).await;
            if i >= 10 {
                None
            } else {
                Some((Ok::<Bytes, std::io::Error>(Bytes::from_static(b"x")), i + 1))
            }
        });
        let pinned = Box::pin(slow_stream);
        let res = read_stream_with_deadline(pinned, 1024, Duration::from_millis(90)).await;
        assert_eq!(res, Err(ManifestReadErr::Timeout));
    }
}
