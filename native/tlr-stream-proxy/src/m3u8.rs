// native/tlr-stream-proxy/src/m3u8.rs — Rewrite HLS .m3u8 playlists identically to routes/proxy.js.

use crate::ssrf::{is_allowed_proxy_url, is_valid_stream_url, normalize_host, DynamicHostEntry};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use url::Url;

/// Matches JS `encodeURIComponent`: leaves A-Z a-z 0-9 - _ . ! ~ * ' ( ) unencoded.
const JS_ENCODE_URI_COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

#[inline]
fn encode_uri_component(s: &str) -> String {
    utf8_percent_encode(s, JS_ENCODE_URI_COMPONENT).to_string()
}

fn rewrite_proxy_uri(
    raw_uri: &str,
    base_url: &Url,
    dynamic_hosts: &mut Vec<DynamicHostEntry>,
    discovered_urls: &mut Vec<String>,
) -> Option<String> {
    let abs = base_url.join(raw_uri).ok()?;
    let abs_str = abs.to_string();
    if !is_allowed_proxy_url(&abs_str, dynamic_hosts) {
        if !is_valid_stream_url(&abs_str) {
            return None;
        }
        // Only surface valid public non-IP domain URLs for Node's registerDynamicCdnUrl.
        let host = abs.host_str()?;
        let clean_host = normalize_host(host);
        if clean_host.parse::<std::net::IpAddr>().is_err() {
            let allow_http = abs.scheme() == "http";
            if let Some(existing) = dynamic_hosts
                .iter_mut()
                .find(|e| e.host.eq_ignore_ascii_case(&clean_host))
            {
                if allow_http && !existing.allow_http {
                    existing.allow_http = true;
                }
            } else {
                dynamic_hosts.push(DynamicHostEntry {
                    host: clean_host,
                    allow_http,
                });
            }
            if discovered_urls.len() < 32 && !discovered_urls.iter().any(|u| u == &abs_str) {
                discovered_urls.push(abs_str.clone());
            }
        }
        if !is_allowed_proxy_url(&abs_str, dynamic_hosts) {
            return None;
        }
    }
    Some(format!("/api/proxy?url={}", encode_uri_component(&abs_str)))
}

fn rewrite_tag_uris(
    line: &str,
    base_url: &Url,
    dynamic_hosts: &mut Vec<DynamicHostEntry>,
    discovered_urls: &mut Vec<String>,
) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(pos) = rest.find("URI=\"") {
        let prefix_end = pos + 5;
        out.push_str(&rest[..prefix_end]);
        let after = &rest[prefix_end..];
        if let Some(close_q) = after.find('"') {
            let raw_uri = &after[..close_q];
            if !raw_uri.is_empty() {
                if let Some(proxied) = rewrite_proxy_uri(raw_uri, base_url, dynamic_hosts, discovered_urls) {
                    out.push_str(&proxied);
                } else {
                    out.push_str(raw_uri);
                }
            }
            out.push('"');
            rest = &after[close_q + 1..];
        } else {
            out.push_str(after);
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out
}

/// Rewrites an `.m3u8` playlist text so media segments and `URI="..."` attributes
/// route through `/api/proxy?url=...` while blocking private/disallowed URLs.
pub fn rewrite_m3u8(
    text: &str,
    effective_url: &Url,
    initial_dynamic_hosts: &[DynamicHostEntry],
) -> (String, Vec<String>) {
    let mut dynamic_hosts = initial_dynamic_hosts.to_vec();
    let mut discovered_urls = Vec::new();

    let lines: Vec<&str> = text.split('\n').collect();
    let mut out_lines = Vec::with_capacity(lines.len());

    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            if line.contains("URI=\"") {
                out_lines.push(rewrite_tag_uris(
                    line,
                    effective_url,
                    &mut dynamic_hosts,
                    &mut discovered_urls,
                ));
            } else {
                out_lines.push(line.to_string());
            }
        } else if let Some(proxied) =
            rewrite_proxy_uri(trimmed, effective_url, &mut dynamic_hosts, &mut discovered_urls)
        {
            out_lines.push(proxied);
        } else {
            out_lines.push("# disallowed segment skipped".to_string());
        }
    }

    (out_lines.join("\n"), discovered_urls)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_relative_segments_tags_and_blocks_private() {
        let m3u8 = [
            "#EXTM3U",
            "#EXT-X-MAP:URI=\"init.mp4?t=1\"",
            "#EXTINF:2.0,",
            "seg001.ts?token=abc",
            "#EXTINF:2.0,",
            "http://127.0.0.1:8080/secret.ts",
        ]
        .join("\n");
        let base = Url::parse("https://pull-f5.tiktokcdn.com/live/master.m3u8").unwrap();
        let (rewritten, discovered) = rewrite_m3u8(&m3u8, &base, &[]);
        assert!(discovered.is_empty());
        let out: Vec<&str> = rewritten.split('\n').collect();
        assert_eq!(
            out[1],
            "#EXT-X-MAP:URI=\"/api/proxy?url=https%3A%2F%2Fpull-f5.tiktokcdn.com%2Flive%2Finit.mp4%3Ft%3D1\""
        );
        assert_eq!(
            out[3],
            "/api/proxy?url=https%3A%2F%2Fpull-f5.tiktokcdn.com%2Flive%2Fseg001.ts%3Ftoken%3Dabc"
        );
        assert_eq!(out[5], "# disallowed segment skipped");
    }

    #[test]
    fn skips_ipv6_literal_and_upgrades_allow_http_parity() {
        let m3u8_ipv6 = "#EXTM3U\n#EXTINF:2.0,\nhttps://[2001:db8::1]/seg.ts\n";
        let base = Url::parse("https://pull-f5.tiktokcdn.com/live/master.m3u8").unwrap();
        let (rewritten_v6, discovered_v6) = rewrite_m3u8(m3u8_ipv6, &base, &[]);
        assert!(discovered_v6.is_empty());
        assert!(rewritten_v6.contains("# disallowed segment skipped"));

        let initial_hosts = vec![DynamicHostEntry {
            host: "cdn.new-example.org".to_string(),
            allow_http: false,
        }];
        let m3u8_http = "#EXTM3U\n#EXTINF:2.0,\nhttp://cdn.new-example.org/seg1.ts\n";
        let (rewritten_http, discovered_http) = rewrite_m3u8(m3u8_http, &base, &initial_hosts);
        assert_eq!(
            discovered_http,
            vec!["http://cdn.new-example.org/seg1.ts".to_string()]
        );
        assert!(rewritten_http.contains("/api/proxy?url=http%3A%2F%2Fcdn.new-example.org%2Fseg1.ts"));
    }
}
