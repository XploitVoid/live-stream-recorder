// native/tlr-stream-proxy/src/stealth_fetch.rs — Stealth HTTP fetch endpoint with SSRF guards,
// proxy kill-switch, strict header sanitization, and optional BoringSSL TLS/H2 browser impersonation.

use crate::ssrf::is_private_hostname;
use crate::AppState;
use axum::{
    extract::State,
    http::{HeaderName, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use base64::{engine::general_purpose::STANDARD as BASE64_STD, Engine as _};
use futures_util::StreamExt;
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};
use url::Url;

const DEFAULT_TIMEOUT_MS: u64 = 15_000;
const MIN_TIMEOUT_MS: u64 = 500;
const MAX_TIMEOUT_MS: u64 = 60_000;

const DEFAULT_MAX_BYTES: usize = 8 * 1024 * 1024;
const MIN_MAX_BYTES: usize = 1024;
const MAX_MAX_BYTES: usize = 16 * 1024 * 1024;

#[cfg(feature = "tls-impersonate")]
pub const IMPERSONATION_COMPILED: bool = true;
#[cfg(not(feature = "tls-impersonate"))]
pub const IMPERSONATION_COMPILED: bool = false;

#[cfg(test)]
type TestStealthUrlValidator = std::sync::Arc<dyn Fn(&str) -> bool + Send + Sync>;

#[cfg(test)]
static TEST_STEALTH_URL_VALIDATOR: std::sync::OnceLock<
    std::sync::Mutex<Option<TestStealthUrlValidator>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
pub fn set_test_stealth_url_validator(v: Option<TestStealthUrlValidator>) {
    let lock = TEST_STEALTH_URL_VALIDATOR.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        *guard = v;
    }
}

pub fn is_allowed_stealth_url(raw: &str) -> bool {
    #[cfg(test)]
    if let Some(lock) = TEST_STEALTH_URL_VALIDATOR.get() {
        if let Ok(guard) = lock.lock() {
            if let Some(ref f) = *guard {
                return f(raw);
            }
        }
    }
    if raw.len() > 8192 {
        return false;
    }
    let Ok(u) = Url::parse(raw) else {
        return false;
    };
    if u.scheme() != "https" {
        return false;
    }
    if !u.username().is_empty() || u.password().is_some() {
        return false;
    }
    let Some(host) = u.host_str() else {
        return false;
    };
    !(host.trim().is_empty() || is_private_hostname(host))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StealthFetchReq {
    pub url: String,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub body_base64: Option<String>,
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub proxy_url: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub max_bytes: Option<usize>,
    #[serde(default)]
    pub require_proxy: Option<bool>,
}

fn parse_allowed_method(raw: Option<&str>) -> Option<Method> {
    let m = raw.unwrap_or("GET").trim().to_ascii_uppercase();
    match m.as_str() {
        "GET" => Some(Method::GET),
        "POST" => Some(Method::POST),
        "HEAD" => Some(Method::HEAD),
        "PUT" => Some(Method::PUT),
        "DELETE" => Some(Method::DELETE),
        "OPTIONS" => Some(Method::OPTIONS),
        "PATCH" => Some(Method::PATCH),
        _ => None,
    }
}

fn is_hop_by_hop_or_managed(lower_name: &str) -> bool {
    matches!(
        lower_name,
        "host"
            | "content-length"
            | "connection"
            | "transfer-encoding"
            | "proxy-connection"
            | "keep-alive"
            | "te"
            | "trailer"
            | "upgrade"
    )
}

pub(crate) fn sanitize_headers(raw: &HashMap<String, String>) -> Vec<(HeaderName, HeaderValue)> {
    let mut out = Vec::with_capacity(raw.len());
    let mut seen = HashSet::with_capacity(raw.len());
    for (k, v) in raw {
        if k.chars().any(|c| c.is_control()) || v.chars().any(|c| c.is_control()) {
            continue;
        }
        let clean_key = k.trim();
        let lower = clean_key.to_ascii_lowercase();
        if clean_key.is_empty() || is_hop_by_hop_or_managed(&lower) || !seen.insert(lower) {
            continue;
        }
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(clean_key.as_bytes()),
            HeaderValue::from_str(v.trim()),
        ) {
            out.push((hn, hv));
        }
    }
    out
}

#[cfg(feature = "tls-impersonate")]
fn map_wreq_emulation(profile: Option<&str>) -> wreq_util::Emulation {
    let norm = profile
        .unwrap_or("chrome_131")
        .trim()
        .to_ascii_lowercase()
        .replace(['-', ' '], "_");
    match norm.as_str() {
        "firefox" | "firefox_133" | "firefox133" => wreq_util::Emulation::Firefox133,
        "firefox_135" | "firefox135" => wreq_util::Emulation::Firefox135,
        "firefox_136" | "firefox136" => wreq_util::Emulation::Firefox136,
        "edge" | "edge_131" | "edge131" => wreq_util::Emulation::Edge131,
        "edge_134" | "edge134" => wreq_util::Emulation::Edge134,
        "safari" | "safari_18" | "safari18" => wreq_util::Emulation::Safari18,
        "chrome_133" | "chrome133" => wreq_util::Emulation::Chrome133,
        "chrome_134" | "chrome134" => wreq_util::Emulation::Chrome134,
        "chrome_136" | "chrome136" => wreq_util::Emulation::Chrome136,
        _ => wreq_util::Emulation::Chrome131,
    }
}

#[cfg(feature = "tls-impersonate")]
async fn verify_public_dns_for_direct(
    url: &str,
) -> Result<(String, Vec<std::net::SocketAddr>), String> {
    let parsed = Url::parse(url).map_err(|_| "invalid url".to_string())?;
    let Some(host) = parsed.host_str() else {
        return Err("missing host".to_string());
    };
    let clean = crate::ssrf::normalize_host(host);
    if crate::ssrf::is_private_hostname(&clean) {
        return Err("disallowed host".to_string());
    }
    if let Ok(ip) = clean.parse::<std::net::IpAddr>() {
        if crate::ssrf::is_private_or_reserved_ip(ip) {
            return Err("disallowed ip".to_string());
        }
        return Ok((clean, Vec::new()));
    }
    let port = parsed.port_or_known_default().unwrap_or(443);
    let resolved: Vec<std::net::SocketAddr> = tokio::net::lookup_host((clean.as_str(), port))
        .await
        .map_err(|_| "dns lookup failed".to_string())?
        .collect();
    if resolved.is_empty() {
        return Err("dns returned no addresses".to_string());
    }
    for addr in &resolved {
        if crate::ssrf::is_private_or_reserved_ip(addr.ip()) {
            return Err("dns resolved to private ip".to_string());
        }
    }
    Ok((clean, resolved))
}

struct UpstreamRequestParams<'a> {
    method: Method,
    url: &'a str,
    headers: Vec<(HeaderName, HeaderValue)>,
    body: Option<Vec<u8>>,
    #[cfg_attr(not(feature = "tls-impersonate"), allow(dead_code))]
    profile: Option<&'a str>,
    proxy_url: Option<&'a str>,
    timeout: Duration,
    max_bytes: usize,
}

#[cfg(feature = "tls-impersonate")]
async fn execute_with_wreq(
    params: UpstreamRequestParams<'_>,
) -> Result<(u16, HashMap<String, String>, Vec<u8>), (StatusCode, String)> {
    let UpstreamRequestParams {
        method,
        url,
        headers,
        body,
        profile,
        proxy_url,
        timeout,
        max_bytes,
    } = params;
    let emu = map_wreq_emulation(profile);
    let mut builder = wreq::Client::builder()
        .emulation(emu)
        .redirect(wreq::redirect::Policy::none())
        .connect_timeout(timeout);
    if proxy_url.is_none() {
        #[cfg(not(test))]
        {
            builder = builder.dns_resolver(std::sync::Arc::new(crate::ssrf::SsrfSafeDnsResolver));
            let (pinned_host, pinned_addrs) = verify_public_dns_for_direct(url)
                .await
                .map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;
            if !pinned_addrs.is_empty() {
                builder = builder.resolve_to_addrs(pinned_host, pinned_addrs);
            }
        }
    }
    if let Some(proxy_raw) = proxy_url {
        let proxy = wreq::Proxy::all(proxy_raw)
            .map_err(|_| (StatusCode::BAD_GATEWAY, "invalid upstream proxy".to_string()))?;
        builder = builder.proxy(proxy);
    }
    let client = builder
        .build()
        .map_err(|_| (StatusCode::BAD_GATEWAY, "failed to build wreq client".to_string()))?;

    let w_method = wreq::Method::from_bytes(method.as_str().as_bytes())
        .map_err(|_| (StatusCode::BAD_REQUEST, "invalid method".to_string()))?;
    let mut req = client.request(w_method, url);
    for (hn, hv) in headers {
        if let (Ok(wn), Ok(wv)) = (
            wreq::header::HeaderName::from_bytes(hn.as_str().as_bytes()),
            wreq::header::HeaderValue::from_bytes(hv.as_bytes()),
        ) {
            req = req.header(wn, wv);
        }
    }
    if let Some(b) = body {
        req = req.body(b);
    }

    let resp = tokio::time::timeout(timeout, req.send())
        .await
        .map_err(|_| (StatusCode::GATEWAY_TIMEOUT, "upstream timeout".to_string()))?
        .map_err(|_| (StatusCode::BAD_GATEWAY, "upstream fetch failed".to_string()))?;

    let status = resp.status().as_u16();
    let mut resp_headers = HashMap::new();
    for (k, v) in resp.headers() {
        if let Ok(s) = v.to_str() {
            resp_headers.insert(k.as_str().to_ascii_lowercase(), s.to_string());
        }
    }

    let mut out = Vec::new();
    let mut stream = resp.bytes_stream();
    let read_fut = async {
        while let Some(item) = stream.next().await {
            let chunk = item.map_err(|_| ())?;
            let remaining = max_bytes.saturating_sub(out.len());
            if remaining == 0 {
                break;
            }
            if chunk.len() > remaining {
                out.extend_from_slice(&chunk[..remaining]);
                break;
            }
            out.extend_from_slice(&chunk);
        }
        Ok::<(), ()>(())
    };
    match tokio::time::timeout(timeout, read_fut).await {
        Ok(Ok(())) => Ok((status, resp_headers, out)),
        Ok(Err(())) => Err((StatusCode::BAD_GATEWAY, "upstream body read error".to_string())),
        Err(_) => Err((StatusCode::GATEWAY_TIMEOUT, "upstream body timeout".to_string())),
    }
}

async fn execute_with_reqwest(
    state: &AppState,
    params: UpstreamRequestParams<'_>,
) -> Result<(u16, HashMap<String, String>, Vec<u8>), (StatusCode, String)> {
    let UpstreamRequestParams {
        method,
        url,
        headers,
        body,
        profile: _,
        proxy_url,
        timeout,
        max_bytes,
    } = params;
    let client = state
        .client_for(proxy_url)
        .map_err(|msg| (StatusCode::BAD_GATEWAY, msg))?;
    let mut req = client.request(method, url);
    for (hn, hv) in headers {
        req = req.header(hn, hv);
    }
    if let Some(b) = body {
        req = req.body(b);
    }

    let resp = tokio::time::timeout(timeout, req.send())
        .await
        .map_err(|_| (StatusCode::GATEWAY_TIMEOUT, "upstream timeout".to_string()))?
        .map_err(|_| (StatusCode::BAD_GATEWAY, "upstream fetch failed".to_string()))?;

    let status = resp.status().as_u16();
    let mut resp_headers = HashMap::new();
    for (k, v) in resp.headers() {
        if let Ok(s) = v.to_str() {
            resp_headers.insert(k.as_str().to_ascii_lowercase(), s.to_string());
        }
    }

    let mut out = Vec::new();
    let mut stream = resp.bytes_stream();
    let read_fut = async {
        while let Some(item) = stream.next().await {
            let chunk = item.map_err(|_| ())?;
            let remaining = max_bytes.saturating_sub(out.len());
            if remaining == 0 {
                break;
            }
            if chunk.len() > remaining {
                out.extend_from_slice(&chunk[..remaining]);
                break;
            }
            out.extend_from_slice(&chunk);
        }
        Ok::<(), ()>(())
    };
    match tokio::time::timeout(timeout, read_fut).await {
        Ok(Ok(())) => {}
        Ok(Err(())) => {
            return Err((StatusCode::BAD_GATEWAY, "upstream body read error".to_string()))
        }
        Err(_) => return Err((StatusCode::GATEWAY_TIMEOUT, "upstream body timeout".to_string())),
    }

    Ok((status, resp_headers, out))
}

pub async fn stealth_fetch(
    State(state): State<AppState>,
    Json(payload): Json<StealthFetchReq>,
) -> Response {
    if !is_allowed_stealth_url(&payload.url) {
        return (StatusCode::BAD_REQUEST, "invalid or disallowed url").into_response();
    }

    let Some(method) = parse_allowed_method(payload.method.as_deref()) else {
        return (StatusCode::BAD_REQUEST, "unsupported http method").into_response();
    };

    let clean_proxy = payload
        .proxy_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if payload.require_proxy.unwrap_or(false) && clean_proxy.is_none() {
        return (
            StatusCode::FORBIDDEN,
            "stealth proxy kill-switch: upstream proxy is required",
        )
            .into_response();
    }

    let body = match payload.body_base64.as_deref() {
        Some(raw) if !raw.is_empty() => match BASE64_STD.decode(raw) {
            Ok(bytes) => Some(bytes),
            Err(_) => return (StatusCode::BAD_REQUEST, "invalid base64 body").into_response(),
        },
        _ => None,
    };

    let timeout_ms = payload
        .timeout_ms
        .unwrap_or(DEFAULT_TIMEOUT_MS)
        .clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS);
    let max_bytes = payload
        .max_bytes
        .unwrap_or(DEFAULT_MAX_BYTES)
        .clamp(MIN_MAX_BYTES, MAX_MAX_BYTES);
    let timeout = Duration::from_millis(timeout_ms);
    let clean_headers = sanitize_headers(&payload.headers);
    let profile_label = payload
        .profile
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("chrome_131")
        .to_string();

    let req_params = UpstreamRequestParams {
        method,
        url: &payload.url,
        headers: clean_headers,
        body,
        profile: Some(&profile_label),
        proxy_url: clean_proxy,
        timeout,
        max_bytes,
    };

    #[cfg(feature = "tls-impersonate")]
    let res = execute_with_wreq(req_params).await;

    #[cfg(not(feature = "tls-impersonate"))]
    let res = execute_with_reqwest(&state, req_params).await;

    let (status, resp_headers, resp_body) = match res {
        Ok(tuple) => tuple,
        Err((code, msg)) => return (code, msg).into_response(),
    };

    let body_b64 = BASE64_STD.encode(&resp_body);
    Json(serde_json::json!({
        "ok": true,
        "status": status,
        "headers": resp_headers,
        "bodyBase64": body_b64,
        "impersonated": IMPERSONATION_COMPILED,
        "profile": profile_label,
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        http::HeaderMap,
        routing::{get, post},
        Router,
    };
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn make_test_state() -> AppState {
        let direct_client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        AppState {
            token: Arc::new(b"test-token".to_vec()),
            direct_client,
            proxy_clients: Arc::new(Mutex::new(Vec::new())),
            pump_sessions: crate::pump_session::PumpSessionManager::new(),
            ingest_sessions: crate::ingest_session::IngestSessionManager::new(),
        }
    }

    #[tokio::test]
    async fn stealth_url_guard_enforces_https_and_blocks_private() {
        let _guard = TEST_LOCK.lock().await;
        set_test_stealth_url_validator(None);
        assert!(is_allowed_stealth_url("https://www.tiktok.com/@live"));
        assert!(!is_allowed_stealth_url("http://www.tiktok.com/@live"));
        assert!(!is_allowed_stealth_url("https://127.0.0.1/api"));
        assert!(!is_allowed_stealth_url("https://169.254.169.254/latest"));
        assert!(!is_allowed_stealth_url("https://user:pass@www.tiktok.com/"));
        assert!(!is_allowed_stealth_url("https://localhost:8443/"));
    }

    #[test]
    fn sanitize_headers_drops_crlf_and_hop_by_hop() {
        let mut raw = HashMap::new();
        raw.insert("User-Agent".into(), "Mozilla/5.0".into());
        raw.insert("X-Evil".into(), "foo\r\nX-Injected: bar".into());
        raw.insert("Host".into(), "evil.example".into());
        raw.insert("Transfer-Encoding".into(), "chunked".into());

        let clean = sanitize_headers(&raw);
        let names: Vec<String> = clean.iter().map(|(k, _)| k.as_str().to_string()).collect();
        assert_eq!(names, vec!["user-agent".to_string()]);
    }

    #[tokio::test]
    async fn stealth_fetch_blocks_redirects_sanitizes_headers_and_enforces_kill_switch() {
        let _guard = TEST_LOCK.lock().await;
        let captured = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let cap_clone = Arc::clone(&captured);

        let app = Router::new()
            .route(
                "/echo",
                post(move |headers: HeaderMap, body: bytes::Bytes| {
                    let c = Arc::clone(&cap_clone);
                    async move {
                        let mut g = c.lock().unwrap();
                        for (k, v) in &headers {
                            if let Ok(s) = v.to_str() {
                                g.push((k.as_str().to_string(), s.to_string()));
                            }
                        }
                        Json(serde_json::json!({ "len": body.len() }))
                    }
                }),
            )
            .route(
                "/redir",
                get(|| async {
                    (
                        StatusCode::FOUND,
                        [("location", "http://127.0.0.1:9999/secret")],
                        "redirecting",
                    )
                }),
            )
            .route(
                "/slow",
                get(|| async {
                    tokio::time::sleep(Duration::from_millis(800)).await;
                    "too late"
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        set_test_stealth_url_validator(Some(Arc::new(move |u| {
            u.starts_with(&format!("http://{addr}/"))
        })));

        let state = make_test_state();

        // 1. Kill-switch: requireProxy without proxyUrl -> 403
        let resp = stealth_fetch(
            State(state.clone()),
            Json(StealthFetchReq {
                url: format!("http://{addr}/echo"),
                method: None,
                headers: HashMap::new(),
                body_base64: None,
                profile: None,
                proxy_url: None,
                timeout_ms: None,
                max_bytes: None,
                require_proxy: Some(true),
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // 2. Sanitized POST with base64 body
        let mut hdrs = HashMap::new();
        hdrs.insert("X-Ok".into(), "clean".into());
        hdrs.insert("X-Injected".into(), "a\r\nb".into());
        let resp = stealth_fetch(
            State(state.clone()),
            Json(StealthFetchReq {
                url: format!("http://{addr}/echo"),
                method: Some("POST".into()),
                headers: hdrs,
                body_base64: Some(BASE64_STD.encode(b"hello-stealth")),
                profile: Some("chrome_131".into()),
                proxy_url: None,
                timeout_ms: Some(2000),
                max_bytes: Some(65536),
                require_proxy: Some(false),
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body_bytes = axum::body::to_bytes(resp.into_body(), 65536).await.unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
        assert_eq!(parsed["status"], 200);
        let decoded = BASE64_STD
            .decode(parsed["bodyBase64"].as_str().unwrap())
            .unwrap();
        assert!(String::from_utf8_lossy(&decoded).contains("\"len\":13"));
        {
            let g = captured.lock().unwrap();
            assert!(g.iter().any(|(k, v)| k == "x-ok" && v == "clean"));
            assert!(!g.iter().any(|(k, _)| k == "x-injected"));
        }

        // 3. Redirect is NOT automatically followed (returns 302 + location header)
        let redir_resp = stealth_fetch(
            State(state.clone()),
            Json(StealthFetchReq {
                url: format!("http://{addr}/redir"),
                method: None,
                headers: HashMap::new(),
                body_base64: None,
                profile: None,
                proxy_url: None,
                timeout_ms: Some(2000),
                max_bytes: None,
                require_proxy: None,
            }),
        )
        .await;
        assert_eq!(redir_resp.status(), StatusCode::OK);
        let redir_bytes = axum::body::to_bytes(redir_resp.into_body(), 65536)
            .await
            .unwrap();
        let redir_json: serde_json::Value = serde_json::from_slice(&redir_bytes).unwrap();
        assert_eq!(redir_json["status"], 302);
        assert_eq!(
            redir_json["headers"]["location"],
            "http://127.0.0.1:9999/secret"
        );

        // 4. Timeout -> 504
        let slow_resp = stealth_fetch(
            State(state),
            Json(StealthFetchReq {
                url: format!("http://{addr}/slow"),
                method: None,
                headers: HashMap::new(),
                body_base64: None,
                profile: None,
                proxy_url: None,
                timeout_ms: Some(500),
                max_bytes: None,
                require_proxy: None,
            }),
        )
        .await;
        assert_eq!(slow_resp.status(), StatusCode::GATEWAY_TIMEOUT);

        set_test_stealth_url_validator(None);
    }
}
