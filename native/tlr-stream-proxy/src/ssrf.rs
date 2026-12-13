// native/tlr-stream-proxy/src/ssrf.rs — SSRF IP/DNS guards, CDN allowlist, and pinned DNS resolver.

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use serde::Deserialize;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::str::FromStr;
use url::Url;

pub const ALLOWED_CDN_DOMAINS: &[&str] = &[
    "tiktokcdn.com",
    "tiktokcdn-eu.com",
    "tiktokcdn-us.com",
    "tiktokv.com",
    "byteoversea.com",
    "bytefcdn-oversea.com",
    "tiktokcdn-cgla.com",
    "ttvnw.net",
    "jtvnw.net",
    "googlevideo.com",
    "ytimg.com",
    "ggpht.com",
    "live-video.net",
    "kick.com",
    "sooplive.co.kr",
    "sooplive.com",
    "sooplive-cdn.com",
    "afreecatv.com",
    "afreeca.tv",
    "chzzk.naver.com",
    "pstatic.net",
    "navercdn.com",
    "ncloudstorage.com",
    "livecloud-thumb.akamaized.net",
    "bilibili.com",
    "bilivideo.com",
    "bilivideo.cn",
    "hdslb.com",
    "bilicdn1.com",
    "twitcasting.tv",
    "twitcasting.jp",
    "rumble.com",
    "rumble.cloud",
    "rmbl.ws",
    "1a-1791.com",
    "17.live",
    "17app.co",
    "17media.jp",
    "17media.tw",
    "17cdn.net",
    "younow.com",
    "younow.tv",
    "mixch.tv",
    "mixch.jp",
    "rutube.ru",
    "rtbcdn.ru",
    "rutubelist.ru",
    "twimg.com",
    "pscp.tv",
    "periscope.tv",
    "x.com",
    "twitter.com",
    "douyin.com",
    "douyincdn.com",
    "douyinpic.com",
    "douyinvod.com",
    "bytecdn.cn",
    "bytedance.com",
    "douyu.com",
    "douyucdn.cn",
    "douyucdn2.cn",
    "douyuscdn.com",
    "huya.com",
    "msstatic.com",
    "hycdn.cn",
    "kwai.com",
    "kuaishou.com",
    "yximgs.com",
    "kwimgs.com",
    "kwaicdn.com",
    "pandalive.co.kr",
    "pandalive.tv",
    "flextv.co.kr",
    "flextv.tv",
    "popkontv.com",
    "popkon.com",
    "rplay.live",
];

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DynamicHostEntry {
    pub host: String,
    #[serde(default)]
    pub allow_http: bool,
}

pub fn strip_ip_brackets(host: &str) -> String {
    let mut h = host.trim().to_ascii_lowercase();
    if h.starts_with('[') && h.ends_with(']') && h.len() >= 2 {
        h = h[1..h.len() - 1].to_string();
    }
    if let Some(idx) = h.find('%') {
        h.truncate(idx);
    }
    h
}

pub fn normalize_host(host: &str) -> String {
    strip_ip_brackets(host)
        .trim_end_matches('.')
        .to_string()
}

pub fn is_private_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    if a == 0 {
        return true; // 0.0.0.0/8
    }
    if a == 10 {
        return true; // 10.0.0.0/8
    }
    if a == 100 && (64..=127).contains(&b) {
        return true; // 100.64.0.0/10 CGNAT
    }
    if a == 127 {
        return true; // 127.0.0.0/8 loopback
    }
    if a == 169 && b == 254 {
        return true; // 169.254.0.0/16 link-local / cloud metadata
    }
    if a == 172 && (16..=31).contains(&b) {
        return true; // 172.16.0.0/12
    }
    if a == 192 && b == 0 && c == 0 {
        return true; // 192.0.0.0/24
    }
    if a == 192 && b == 0 && c == 2 {
        return true; // 192.0.2.0/24 TEST-NET-1
    }
    if a == 192 && b == 168 {
        return true; // 192.168.0.0/16
    }
    if a == 198 && (b == 18 || b == 19) {
        return true; // 198.18.0.0/15
    }
    if a == 198 && b == 51 && c == 100 {
        return true; // 198.51.100.0/24 TEST-NET-2
    }
    if a == 203 && b == 0 && c == 113 {
        return true; // 203.0.113.0/24 TEST-NET-3
    }
    if a >= 224 {
        return true; // 224.0.0.0/4+ multicast & reserved
    }
    false
}

pub fn is_private_ipv6(ip: Ipv6Addr) -> bool {
    let h = ip.segments();
    // ::/128, ::1/128, ::/96 IPv4-compatible
    if h[0] == 0 && h[1] == 0 && h[2] == 0 && h[3] == 0 && h[4] == 0 && h[5] == 0 {
        return true;
    }
    // ::ffff:0:0/96 IPv4-mapped IPv6
    if h[0] == 0 && h[1] == 0 && h[2] == 0 && h[3] == 0 && h[4] == 0 && h[5] == 0xffff {
        let v4 = Ipv4Addr::new((h[6] >> 8) as u8, h[6] as u8, (h[7] >> 8) as u8, h[7] as u8);
        return is_private_ipv4(v4);
    }
    // ::ffff:0:0:0/96 SIIT IPv4-translated
    if h[0] == 0 && h[1] == 0 && h[2] == 0 && h[3] == 0 && h[4] == 0xffff && h[5] == 0 {
        return true;
    }
    // 64:ff9b::/96 & 64:ff9b:1::/48 NAT64
    if h[0] == 0x0064
        && h[1] == 0xff9b
        && ((h[2] == 0 && h[3] == 0 && h[4] == 0 && h[5] == 0) || h[2] == 0x0001)
    {
        return true;
    }
    // 100::/64
    if h[0] == 0x0100 && h[1] == 0 && h[2] == 0 && h[3] == 0 {
        return true;
    }
    // 2001:db8::/32
    if h[0] == 0x2001 && h[1] == 0x0db8 {
        return true;
    }
    // 2002::/16 (6to4)
    if h[0] == 0x2002 {
        return true;
    }
    if (h[0] & 0xfe00) == 0xfc00 {
        return true; // fc00::/7
    }
    if (h[0] & 0xffc0) == 0xfe80 {
        return true; // fe80::/10
    }
    if (h[0] & 0xffc0) == 0xfec0 {
        return true; // fec0::/10
    }
    if (h[0] & 0xff00) == 0xff00 {
        return true; // ff00::/8
    }
    false
}

pub fn is_private_or_reserved_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_ipv4(v4),
        IpAddr::V6(v6) => is_private_ipv6(v6),
    }
}

pub fn is_private_hostname(hostname: &str) -> bool {
    let host = normalize_host(hostname);
    if host.is_empty() {
        return true;
    }
    if host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
    {
        return true;
    }
    if let Ok(ip) = IpAddr::from_str(&host) {
        return is_private_or_reserved_ip(ip);
    }
    false
}

pub fn is_valid_stream_url(raw: &str) -> bool {
    if raw.len() > 4096 {
        return false;
    }
    let Ok(u) = Url::parse(raw) else {
        return false;
    };
    if !matches!(u.scheme(), "http" | "https") {
        return false;
    }
    if !u.username().is_empty() || u.password().is_some() {
        return false;
    }
    let Some(host) = u.host_str() else {
        return false;
    };
    !is_private_hostname(host)
}

pub fn is_allowed_cdn_url(raw: &str) -> bool {
    if raw.len() > 4096 {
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
    let Some(raw_host) = u.host_str() else {
        return false;
    };
    let host = normalize_host(raw_host);
    if is_private_hostname(&host) || IpAddr::from_str(&host).is_ok() {
        return false;
    }
    ALLOWED_CDN_DOMAINS
        .iter()
        .any(|d| host == *d || (host.len() > d.len() && host.ends_with(d) && host.as_bytes()[host.len() - d.len() - 1] == b'.'))
}

pub fn is_authorized_dynamic_cdn_url(raw: &str, dynamic_hosts: &[DynamicHostEntry]) -> bool {
    if !is_valid_stream_url(raw) {
        return false;
    }
    let Ok(u) = Url::parse(raw) else {
        return false;
    };
    let Some(raw_host) = u.host_str() else {
        return false;
    };
    let host = normalize_host(raw_host);
    if host.is_empty() || is_private_hostname(&host) || IpAddr::from_str(&host).is_ok() {
        return false;
    }
    let Some(entry) = dynamic_hosts.iter().find(|e| normalize_host(&e.host) == host) else {
        return false;
    };
    !(u.scheme() == "http" && !entry.allow_http)
}

pub fn is_allowed_proxy_url(raw: &str, dynamic_hosts: &[DynamicHostEntry]) -> bool {
    is_allowed_cdn_url(raw) || is_authorized_dynamic_cdn_url(raw, dynamic_hosts)
}

pub fn is_allowed_googlevideo_url(raw: &str) -> bool {
    let Ok(u) = Url::parse(raw) else {
        return false;
    };
    if u.scheme() != "https" || !u.username().is_empty() || u.password().is_some() {
        return false;
    }
    let Some(raw_host) = u.host_str() else {
        return false;
    };
    let host = normalize_host(raw_host);
    host == "googlevideo.com" || host.ends_with(".googlevideo.com")
}

/// Custom reqwest DNS resolver that checks all resolved IPs against private/reserved ranges
/// and pins the verified SocketAddrs directly so DNS rebinding cannot occur.
#[derive(Clone, Default)]
pub struct SsrfSafeDnsResolver;

async fn resolve_public_addrs(
    host: String,
) -> Result<Addrs, Box<dyn std::error::Error + Send + Sync>> {
    let clean = normalize_host(&host);
    if is_private_hostname(&clean) {
        return Err(Box::new(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "disallowed host",
        )));
    }
    if let Ok(ip) = IpAddr::from_str(&clean) {
        if is_private_or_reserved_ip(ip) {
            return Err(Box::new(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "disallowed IP",
            )));
        }
        let addrs: Vec<SocketAddr> = vec![SocketAddr::new(ip, 0)];
        let iter: Addrs = Box::new(addrs.into_iter());
        return Ok(iter);
    }

    let resolved: Vec<SocketAddr> = tokio::net::lookup_host((clean.as_str(), 0))
        .await?
        .collect();

    if resolved.is_empty() {
        return Err(Box::new(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "DNS lookup returned no addresses",
        )));
    }
    for addr in &resolved {
        if is_private_or_reserved_ip(addr.ip()) {
            return Err(Box::new(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "DNS resolved to private IP",
            )));
        }
    }
    let iter: Addrs = Box::new(resolved.into_iter());
    Ok(iter)
}

impl Resolve for SsrfSafeDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(resolve_public_addrs(name.as_str().to_owned()))
    }
}

#[cfg(feature = "tls-impersonate")]
impl wreq::dns::Resolve for SsrfSafeDnsResolver {
    fn resolve(&self, name: wreq::dns::Name) -> wreq::dns::Resolving {
        Box::pin(resolve_public_addrs(name.as_str().to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_private_ipv4_and_ipv6() {
        assert!(is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert!(is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))));
        assert!(is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 1, 1))));
        assert!(is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))));
        assert!(is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1))));
        assert!(is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))));
        assert!(!is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));

        assert!(is_private_or_reserved_ip("::1".parse().unwrap()));
        assert!(is_private_or_reserved_ip("::ffff:127.0.0.1".parse().unwrap()));
        assert!(is_private_or_reserved_ip("fe80::1".parse().unwrap()));
        assert!(is_private_or_reserved_ip("fc00::1".parse().unwrap()));
        assert!(!is_private_or_reserved_ip("2606:4700:4700::1111".parse().unwrap()));
    }

    #[test]
    fn validates_cdn_and_dynamic_hosts() {
        assert!(is_allowed_proxy_url("https://pull-f5.tiktokcdn.com/live/a.m3u8", &[]));
        assert!(!is_allowed_proxy_url("http://pull-f5.tiktokcdn.com/live/a.m3u8", &[]));
        assert!(!is_allowed_proxy_url("https://user:pass@pull-f5.tiktokcdn.com/live/a.m3u8", &[]));
        assert!(!is_allowed_proxy_url("http://127.0.0.1:3000/api/health", &[]));
        assert!(!is_allowed_proxy_url("https://evil.example.com/a.m3u8", &[]));

        let dyn_hosts = vec![DynamicHostEntry {
            host: "edge.custom-cdn.example".to_string(),
            allow_http: false,
        }];
        assert!(is_allowed_proxy_url("https://edge.custom-cdn.example/s.ts", &dyn_hosts));
        assert!(!is_allowed_proxy_url("http://edge.custom-cdn.example/s.ts", &dyn_hosts));

        assert!(is_allowed_googlevideo_url("https://rr1---sn.googlevideo.com/videoplayback"));
        assert!(!is_allowed_googlevideo_url("http://rr1---sn.googlevideo.com/videoplayback"));
        assert!(!is_allowed_googlevideo_url("https://evil.com/videoplayback"));
    }

    #[tokio::test]
    async fn resolve_public_addrs_blocks_private_hosts() {
        for host in ["localhost", "127.0.0.1", "169.254.169.254", "::1"] {
            assert!(
                resolve_public_addrs(host.to_string()).await.is_err(),
                "expected private host {host} to be rejected"
            );
        }
    }
}
