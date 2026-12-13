// native/tlr-launcher/src/main.rs — Fast native launcher for TikTok LIVE Recorder.

#![deny(clippy::all)]

use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::thread;
use std::time::{Duration, Instant};

mod portable;
mod tray;

const LAUNCHER_VERSION: &str = "0.1.0";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedUrls {
    pub(crate) port: u16,
    pub(crate) host: String,
    pub(crate) probe_host: String,
    pub(crate) formatted_host: String,
    pub(crate) open_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StatusInfo {
    pub(crate) active_recordings: u64,
    pub(crate) recordings_dir: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub(crate) struct TrayLaunchConfig {
    pub(crate) urls: ResolvedUrls,
    pub(crate) default_recordings_dir: PathBuf,
    pub(crate) data_dir: PathBuf,
    pub(crate) app_token: Option<String>,
}

fn resolve_port(raw: Option<&str>) -> u16 {
    raw.and_then(|s| s.trim().parse::<u16>().ok())
        .filter(|&p| p >= 1)
        .unwrap_or(3000)
}

fn resolve_urls(raw_host: Option<&str>, raw_port: Option<&str>) -> ResolvedUrls {
    let port = resolve_port(raw_port);
    let host = raw_host
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("127.0.0.1")
        .to_string();
    let is_v6_local = host == "::" || host == "::1";
    let is_local_bind =
        is_v6_local || host == "0.0.0.0" || host == "127.0.0.1" || host == "localhost";
    let probe_host = if is_v6_local {
        "::1".to_string()
    } else if is_local_bind {
        "127.0.0.1".to_string()
    } else {
        host.clone()
    };
    let formatted_host = if probe_host.contains(':') && !probe_host.starts_with('[') {
        format!("[{probe_host}]")
    } else {
        probe_host.clone()
    };
    let display_host = if is_local_bind {
        "localhost".to_string()
    } else {
        formatted_host.clone()
    };
    ResolvedUrls {
        port,
        host,
        probe_host,
        formatted_host,
        open_url: format!("http://{display_host}:{port}"),
    }
}

fn parse_health_response(raw: &str) -> bool {
    let Some((head, body)) = raw.split_once("\r\n\r\n").or_else(|| raw.split_once("\n\n")) else {
        return false;
    };
    let status_ok = head
        .lines()
        .next()
        .is_some_and(|line| line.starts_with("HTTP/") && line.contains(" 200"));
    if !status_ok {
        return false;
    }
    let compact: String = body.chars().filter(|c| !c.is_whitespace()).collect();
    compact.contains("\"ok\":true")
}

fn parse_json_u64_field(body: &str, key: &str) -> Option<u64> {
    let needle = format!("\"{key}\"");
    let idx = body.find(&needle)?;
    let after_key = &body[idx + needle.len()..];
    let colon = after_key.find(':')?;
    let val_start = after_key[colon + 1..].trim_start();
    let digits: String = val_start
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse::<u64>().ok()
    }
}

fn parse_json_str_field(body: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let idx = body.find(&needle)?;
    let after_key = &body[idx + needle.len()..];
    let colon = after_key.find(':')?;
    let val_start = after_key[colon + 1..].trim_start();
    if !val_start.starts_with('"') {
        return None;
    }
    let mut out = String::new();
    let mut chars = val_start[1..].chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                '/' => out.push('/'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                other => out.push(other),
            },
            other => out.push(other),
        }
    }
    None
}

pub(crate) fn parse_status_response(raw: &str) -> Option<StatusInfo> {
    let (head, body) = raw.split_once("\r\n\r\n").or_else(|| raw.split_once("\n\n"))?;
    let status_ok = head
        .lines()
        .next()
        .is_some_and(|line| line.starts_with("HTTP/") && line.contains(" 200"));
    if !status_ok {
        return None;
    }
    let active_recordings = parse_json_u64_field(body, "activeRecordings")?;
    let recordings_dir = parse_json_str_field(body, "recordingsDir")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    Some(StatusInfo {
        active_recordings,
        recordings_dir,
    })
}

pub(crate) fn fetch_status(
    urls: &ResolvedUrls,
    app_token: Option<&str>,
    timeout: Duration,
) -> Option<StatusInfo> {
    let addrs = (urls.probe_host.as_str(), urls.port).to_socket_addrs().ok()?;
    for addr in addrs {
        let Ok(mut stream) = TcpStream::connect_timeout(&addr, timeout) else {
            continue;
        };
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        let token_header = app_token
            .map(|t| t.trim())
            .filter(|t| !t.is_empty() && !t.chars().any(|c| c.is_control()))
            .map(|t| format!("x-app-token: {t}\r\n"))
            .unwrap_or_default();
        let req = format!(
            "GET /api/status HTTP/1.1\r\nHost: {}:{}\r\n{token_header}Connection: close\r\n\r\n",
            urls.formatted_host, urls.port
        );
        if stream.write_all(req.as_bytes()).is_err() {
            continue;
        }
        let mut buf = [0u8; 4096];
        let mut total = Vec::with_capacity(1024);
        let deadline = Instant::now() + timeout;
        while total.len() < 16_384 && Instant::now() < deadline {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => total.extend_from_slice(&buf[..n]),
                Err(_) => break,
            }
        }
        let text = String::from_utf8_lossy(&total);
        if let Some(info) = parse_status_response(&text) {
            return Some(info);
        }
    }
    None
}

pub(crate) fn format_tray_tooltip(open_url: &str, active_recordings: Option<u64>) -> String {
    match active_recordings {
        Some(0) => format!("TikTok LIVE Recorder — Idle ({open_url})"),
        Some(n) => format!("TikTok LIVE Recorder — {n} active ({open_url})"),
        None => format!("TikTok LIVE Recorder ({open_url})"),
    }
}

pub(crate) fn validate_open_dir(path: &Path) -> Option<PathBuf> {
    let raw = path.to_str()?;
    if raw.trim().is_empty() || raw.chars().any(|c| c.is_control()) {
        return None;
    }
    let canon = fs::canonicalize(path).ok()?;
    if canon.is_dir() {
        Some(canon)
    } else {
        None
    }
}

pub(crate) fn open_folder(path: &Path) -> bool {
    let Some(safe_dir) = validate_open_dir(path) else {
        return false;
    };

    #[cfg(target_os = "windows")]
    let mut cmd = {
        // Strip UNC \\?\ prefix returned by fs::canonicalize so explorer.exe opens cleanly
        let s = safe_dir.to_string_lossy();
        let cleaned = s.strip_prefix(r"\\?\").unwrap_or(&s).to_string();
        let mut c = Command::new("explorer.exe");
        c.arg(cleaned);
        c
    };

    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = Command::new("open");
        c.arg(&safe_dir);
        c
    };

    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = {
        let mut c = Command::new("xdg-open");
        c.arg(&safe_dir);
        c
    };

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

fn check_health(urls: &ResolvedUrls, timeout: Duration) -> bool {
    let Ok(addrs) = (urls.probe_host.as_str(), urls.port).to_socket_addrs() else {
        return false;
    };
    for addr in addrs {
        let Ok(mut stream) = TcpStream::connect_timeout(&addr, timeout) else {
            continue;
        };
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        let req = format!(
            "GET /api/health HTTP/1.1\r\nHost: {}:{}\r\nConnection: close\r\n\r\n",
            urls.formatted_host, urls.port
        );
        if stream.write_all(req.as_bytes()).is_err() {
            continue;
        }
        let mut buf = [0u8; 4096];
        let mut total = Vec::with_capacity(1024);
        let deadline = Instant::now() + timeout;
        while total.len() < 16_384 && Instant::now() < deadline {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => total.extend_from_slice(&buf[..n]),
                Err(_) => break,
            }
        }
        let text = String::from_utf8_lossy(&total);
        if parse_health_response(&text) {
            return true;
        }
    }
    false
}

fn is_port_available(host: &str, port: u16) -> bool {
    TcpListener::bind((host, port)).is_ok()
}

fn find_available_port(start_port: u16, host: &str, max_offset: u16) -> Option<u16> {
    let base = start_port.max(1);
    let limit = base.saturating_add(max_offset);
    (base..=limit).find(|&p| is_port_available(host, p))
}

fn find_running_instance(
    raw_host: Option<&str>,
    raw_port: Option<&str>,
    scan_fallback: bool,
) -> Option<ResolvedUrls> {
    let first = resolve_urls(raw_host, raw_port);
    if check_health(&first, Duration::from_millis(600)) {
        return Some(first);
    }
    if !scan_fallback {
        return None;
    }
    let limit = first.port.saturating_add(20);
    for p in (first.port + 1)..=limit {
        if is_port_available(&first.host, p) {
            continue;
        }
        let port_str = p.to_string();
        let cand = resolve_urls(Some(&first.host), Some(&port_str));
        if check_health(&cand, Duration::from_millis(400)) {
            return Some(cand);
        }
    }
    None
}

fn validate_browser_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control()) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let rest = if lower.starts_with("http://") {
        &trimmed[7..]
    } else if lower.starts_with("https://") {
        &trimmed[8..]
    } else {
        return None;
    };
    let host_part = rest.split(['/', '?', '#']).next().unwrap_or("");
    if host_part.is_empty() || host_part.contains('@') {
        return None;
    }
    Some(trimmed.to_string())
}

fn open_browser(raw_url: &str) -> bool {
    let Some(safe_url) = validate_browser_url(raw_url) else {
        return false;
    };

    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = Command::new("rundll32.exe");
        c.args(["url.dll,FileProtocolHandler", &safe_url]);
        c
    };

    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = Command::new("open");
        c.arg(&safe_url);
        c
    };

    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = {
        let mut c = Command::new("xdg-open");
        c.arg(&safe_url);
        c
    };

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

fn parse_dotenv_line(line: &str) -> Option<(String, String)> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let stripped = trimmed.strip_prefix("export ").unwrap_or(trimmed).trim();
    let (raw_key, raw_val) = stripped.split_once('=')?;
    let key = raw_key.trim();
    if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    let mut val = raw_val.trim();
    if val.len() >= 2
        && ((val.starts_with('"') && val.ends_with('"'))
            || (val.starts_with('\'') && val.ends_with('\'')))
    {
        val = &val[1..val.len() - 1];
    }
    Some((key.to_string(), val.to_string()))
}

fn load_dotenv_if_present(data_dir: &Path) {
    let env_path = data_dir.join(".env");
    let Ok(raw) = fs::read_to_string(env_path) else {
        return;
    };
    for line in raw.lines() {
        if let Some((k, v)) = parse_dotenv_line(line) {
            if env::var_os(&k).is_none() {
                env::set_var(k, v);
            }
        }
    }
}

fn resolve_server_js(app_dir_override: Option<&Path>) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(dir) = app_dir_override {
        candidates.push(dir.join("server.js"));
    }
    if let Ok(env_dir) = env::var("TLR_APP_DIR") {
        let p = PathBuf::from(env_dir.trim());
        if !p.as_os_str().is_empty() {
            candidates.push(p.join("server.js"));
        }
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            candidates.push(exe_dir.join("app").join("server.js"));
            candidates.push(exe_dir.join("server.js"));
            if let Some(p1) = exe_dir.parent() {
                candidates.push(p1.join("server.js"));
                if let Some(p2) = p1.parent() {
                    candidates.push(p2.join("server.js"));
                    if let Some(p3) = p2.parent() {
                        candidates.push(p3.join("server.js"));
                        if let Some(p4) = p3.parent() {
                            candidates.push(p4.join("server.js"));
                        }
                    }
                }
            }
        }
    }
    if let Ok(cwd) = env::current_dir() {
        candidates.push(cwd.join("server.js"));
    }

    candidates.into_iter().find(|p| p.is_file())
}

fn resolve_node_bin(node_override: Option<&Path>, app_dir: &Path) -> PathBuf {
    if let Some(n) = node_override {
        return n.to_path_buf();
    }
    if let Ok(env_node) = env::var("TLR_NODE_BIN") {
        let p = PathBuf::from(env_node.trim());
        if !p.as_os_str().is_empty() {
            return p;
        }
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(bundle_root) = app_dir.parent() {
        candidates.push(bundle_root.join("runtime").join("node.exe"));
        candidates.push(bundle_root.join("runtime").join("bin").join("node"));
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            candidates.push(exe_dir.join("runtime").join("node.exe"));
            candidates.push(exe_dir.join("runtime").join("bin").join("node"));
        }
    }
    if let Some(found) = candidates.into_iter().find(|p| p.is_file()) {
        return found;
    }
    PathBuf::from("node")
}

struct CliOpts {
    show_version: bool,
    no_browser: bool,
    probe_only: bool,
    tray: bool,
    app_dir: Option<PathBuf>,
    node_bin: Option<PathBuf>,
}

fn parse_cli() -> Result<CliOpts, String> {
    let mut opts = CliOpts {
        show_version: false,
        no_browser: env::var("NO_BROWSER").ok().as_deref() == Some("1"),
        probe_only: false,
        tray: false,
        app_dir: None,
        node_bin: None,
    };
    let args: Vec<String> = env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--version" | "-v" => opts.show_version = true,
            "--no-browser" => opts.no_browser = true,
            "--probe-only" => opts.probe_only = true,
            "--tray" => opts.tray = true,
            "--app-dir" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Err("--app-dir requires a path".to_string());
                };
                opts.app_dir = Some(PathBuf::from(val));
            }
            "--node" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Err("--node requires a path".to_string());
                };
                opts.node_bin = Some(PathBuf::from(val));
            }
            other => {
                return Err(format!("Unknown argument: {other}"));
            }
        }
        i += 1;
    }
    Ok(opts)
}

fn main() -> ExitCode {
    if let Some(code) = portable::maybe_run_portable() {
        return code;
    }

    let opts = match parse_cli() {
        Ok(o) => o,
        Err(msg) => {
            eprintln!("[tlr-launcher] {msg}");
            return ExitCode::from(2);
        }
    };

    if opts.show_version {
        println!("tlr-launcher {LAUNCHER_VERSION}");
        return ExitCode::SUCCESS;
    }

    let server_js = resolve_server_js(opts.app_dir.as_deref());
    let data_dir = env::var("TLR_DATA_DIR")
        .ok()
        .map(|s| PathBuf::from(s.trim()))
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| server_js.as_ref().and_then(|p| p.parent().map(Path::to_path_buf)))
        .or_else(|| env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    load_dotenv_if_present(&data_dir);

    let env_host = env::var("HOST").ok();
    let env_port = env::var("PORT").ok();
    let explicit_port = env_port.as_deref().is_some_and(|s| !s.trim().is_empty());

    if opts.probe_only {
        if let Some(found) =
            find_running_instance(env_host.as_deref(), env_port.as_deref(), !explicit_port)
        {
            println!("{}", found.open_url);
            return ExitCode::SUCCESS;
        }
        return ExitCode::from(1);
    }

    if let Some(existing) =
        find_running_instance(env_host.as_deref(), env_port.as_deref(), !explicit_port)
    {
        println!("Live Stream Recorder is already running at {}", existing.open_url);
        if !opts.no_browser {
            open_browser(&existing.open_url);
        }
        return ExitCode::SUCCESS;
    }

    let Some(server_path) = server_js else {
        eprintln!("[tlr-launcher] Could not locate server.js (pass --app-dir <dir>)");
        return ExitCode::from(1);
    };
    let app_dir = server_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let node_bin = resolve_node_and_check(opts.node_bin.as_deref(), &app_dir);

    let mut urls = resolve_urls(env_host.as_deref(), env_port.as_deref());
    if !explicit_port && !is_port_available(&urls.host, urls.port) {
        let busy = urls.port;
        if let Some(fallback) = find_available_port(urls.port.saturating_add(1), &urls.host, 20) {
            let p_str = fallback.to_string();
            env::set_var("PORT", &p_str);
            urls = resolve_urls(Some(&urls.host), Some(&p_str));
            println!("[tlr-launcher] Port {busy} is busy; switching to {}", urls.open_url);
        }
    }

    #[cfg(windows)]
    let _child_job = portable::ChildProcessJob::try_create();

    let mut cmd = Command::new(&node_bin);
    cmd.args(["--max-http-header-size=65536"])
        .arg(&server_path)
        .current_dir(&app_dir);
    if opts.tray {
        cmd.stdin(Stdio::piped()).env("TLR_LAUNCHER_IPC", "stdin");
    }

    let mut child = match cmd.spawn()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "[tlr-launcher] Failed to spawn {} {}: {e}",
                node_bin.display(),
                server_path.display()
            );
            return ExitCode::from(1);
        }
    };

    #[cfg(windows)]
    if let Some(ref j) = _child_job {
        j.try_assign(&child);
    }

    for _ in 0..60 {
        if let Ok(Some(status)) = child.try_wait() {
            return ExitCode::from(status.code().unwrap_or(1).clamp(0, 255) as u8);
        }
        if check_health(&urls, Duration::from_millis(500)) {
            if !opts.no_browser {
                println!("[tlr-launcher] Opening browser: {}", urls.open_url);
                open_browser(&urls.open_url);
            }
            break;
        }
        thread::sleep(Duration::from_millis(150));
    }

    if opts.tray {
        let cfg = TrayLaunchConfig {
            urls,
            default_recordings_dir: data_dir.join("recordings"),
            data_dir,
            app_token: env::var("APP_TOKEN")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
        };
        return tray::run_with_tray(child, cfg);
    }

    match child.wait() {
        Ok(status) => ExitCode::from(status.code().unwrap_or(0).clamp(0, 255) as u8),
        Err(e) => {
            eprintln!("[tlr-launcher] Failed waiting for server process: {e}");
            ExitCode::from(1)
        }
    }
}

fn resolve_node_and_check(node_override: Option<&Path>, app_dir: &Path) -> PathBuf {
    resolve_node_bin(node_override, app_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_local_and_ipv6_urls_like_launcher_js() {
        let def = resolve_urls(None, None);
        assert_eq!(def.port, 3000);
        assert_eq!(def.probe_host, "127.0.0.1");
        assert_eq!(def.open_url, "http://localhost:3000");

        let wild = resolve_urls(Some("0.0.0.0"), Some("4567"));
        assert_eq!(wild.probe_host, "127.0.0.1");
        assert_eq!(wild.open_url, "http://localhost:4567");

        let v6 = resolve_urls(Some("::"), Some("3100"));
        assert_eq!(v6.probe_host, "::1");
        assert_eq!(v6.formatted_host, "[::1]");
        assert_eq!(v6.open_url, "http://localhost:3100");
    }

    #[test]
    fn validates_browser_urls_safely() {
        assert_eq!(
            validate_browser_url("http://localhost:3000"),
            Some("http://localhost:3000".to_string())
        );
        assert_eq!(
            validate_browser_url("https://example.com:8443/app"),
            Some("https://example.com:8443/app".to_string())
        );
        assert_eq!(validate_browser_url("javascript:alert(1)"), None);
        assert_eq!(validate_browser_url("file:///C:/Windows/win.ini"), None);
        assert_eq!(validate_browser_url("http://localhost:3000\r\nSet-Cookie: a=b"), None);
        assert_eq!(validate_browser_url("http://localhost:3000\0"), None);
        assert_eq!(validate_browser_url("http://user:pass@localhost:3000"), None);
    }

    #[test]
    fn parses_health_http_response_and_dotenv() {
        assert!(parse_health_response(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"ok\":true,\"uptime\":1}"
        ));
        assert!(parse_health_response(
            "HTTP/1.1 200 OK\r\n\r\n{ \"ok\" : true }"
        ));
        assert!(!parse_health_response(
            "HTTP/1.1 503 Service Unavailable\r\n\r\n{\"ok\":false}"
        ));

        assert_eq!(
            parse_dotenv_line("PORT=\"4321\""),
            Some(("PORT".to_string(), "4321".to_string()))
        );
        assert_eq!(parse_dotenv_line("# comment"), None);
    }

    #[test]
    fn parses_status_response_formats_tooltip_and_validates_dir() {
        let raw = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"ok\":true,\"activeRecordings\":3,\"recordingsDir\":\"C:\\\\app\\\\recordings\"}";
        let st = parse_status_response(raw).expect("parsed status");
        assert_eq!(st.active_recordings, 3);
        assert_eq!(
            st.recordings_dir,
            Some(PathBuf::from("C:\\app\\recordings"))
        );

        assert_eq!(
            format_tray_tooltip("http://localhost:3000", Some(0)),
            "TikTok LIVE Recorder — Idle (http://localhost:3000)"
        );
        assert_eq!(
            format_tray_tooltip("http://localhost:3000", Some(2)),
            "TikTok LIVE Recorder — 2 active (http://localhost:3000)"
        );
        assert_eq!(
            format_tray_tooltip("http://localhost:3000", None),
            "TikTok LIVE Recorder (http://localhost:3000)"
        );

        let cur = env::current_dir().unwrap();
        assert!(validate_open_dir(&cur).is_some());
        assert!(validate_open_dir(Path::new("bad\0dir")).is_none());
    }
}
