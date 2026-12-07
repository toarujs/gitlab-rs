#![allow(dead_code)]
use axum::{
    body::Body,
    http::{HeaderMap, StatusCode},
    response::Response,
};
use futures_util::StreamExt;
use serde::Deserialize;
use std::time::Duration;

/// Maximum number of redirects followed by `send-url`.
const MAX_SEND_URL_REDIRECTS: usize = 5;

/// Send-URL parameters compatible with Go Workhorse format
/// Go uses PascalCase field names, so we support both via aliases
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SendUrlParams {
    pub url: String,
    #[serde(default, alias = "Method")]
    pub method: Option<String>,
    #[serde(default, alias = "AllowRedirects")]
    pub allow_redirects: Option<bool>,
    #[serde(default, alias = "AllowLocalhost")]
    pub allow_localhost: Option<bool>,
    #[serde(default, alias = "AllowedEndpoints")]
    pub allowed_endpoints: Option<Vec<String>>,
    #[serde(default, alias = "SSRFFilter")]
    pub ssrf_filter: Option<bool>,
    #[serde(default, alias = "DialTimeout")]
    pub dial_timeout: Option<String>,
    #[serde(default, alias = "ResponseHeaderTimeout")]
    pub response_header_timeout: Option<String>,
    #[serde(default, alias = "ErrorResponseStatus")]
    pub error_response_status: Option<u16>,
    #[serde(default, alias = "TimeoutResponseStatus")]
    pub timeout_response_status: Option<u16>,
    #[serde(default, alias = "Body")]
    pub body: Option<String>,
    #[serde(default, alias = "Header")]
    pub header: Option<std::collections::HashMap<String, Vec<String>>>,
    #[serde(default, alias = "ResponseHeaders")]
    pub response_headers: Option<std::collections::HashMap<String, String>>,
}

/// Parse Go duration format (e.g., "10s", "1m30s", "500ms") to seconds
fn parse_go_duration(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.ends_with("ms") {
        let ms: f64 = s[..s.len() - 2].parse().ok()?;
        Some((ms / 1000.0).ceil() as u64)
    } else if s.ends_with('s') {
        let secs: f64 = s[..s.len() - 1].parse().ok()?;
        Some(secs.ceil() as u64)
    } else if s.ends_with('m') {
        let mins: f64 = s[..s.len() - 1].parse().ok()?;
        Some((mins * 60.0).ceil() as u64)
    } else if s.ends_with('h') {
        let hours: f64 = s[..s.len() - 1].parse().ok()?;
        Some((hours * 3600.0).ceil() as u64)
    } else {
        let secs: f64 = s.parse().ok()?;
        Some(secs.ceil() as u64)
    }
}

fn is_ssrf_safe(url_str: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url_str) else {
        return false;
    };

    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return false;
    }

    let host = parsed.host_str().unwrap_or("");
    if host.is_empty() {
        return false;
    }

    let host_lower = host.to_ascii_lowercase();
    let blocked_hosts = [
        "127.0.0.1",
        "0.0.0.0",
        "::1",
        "localhost",
        "localhost.localdomain",
        "169.254.169.254",
        "metadata.google.internal",
        "version.gitlab.com",
        "version.gitlab.cn",
    ];
    if blocked_hosts.contains(&host_lower.as_str()) || host_lower.ends_with(".localhost") {
        return false;
    }

    if host_lower.starts_with("127.") || host_lower.starts_with("10.") || host_lower.starts_with("192.168.") {
        return false;
    }

    if let Some(first_octet) = host_lower.split('.').next().and_then(|s| s.parse::<u16>().ok()) {
        if first_octet == 172
            && host_lower
                .split('.')
                .nth(1)
                .and_then(|s| s.parse::<u16>().ok())
                .is_some_and(|o| (16..=31).contains(&o))
        {
            return false;
        }
    }

    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        if is_blocked_ip(ip) {
            return false;
        }
    } else if let Ok(n) = host.parse::<u32>() {
        if is_blocked_ip(std::net::IpAddr::V4(std::net::Ipv4Addr::from(n))) {
            return false;
        }
    }

    match parsed.host() {
        Some(url::Host::Ipv4(v4)) if is_blocked_ip(std::net::IpAddr::V4(v4)) => return false,
        Some(url::Host::Ipv6(v6)) if is_blocked_ip(std::net::IpAddr::V6(v6)) => return false,
        _ => {}
    }

    if parsed.port().is_some_and(|p| {
        matches!(p, 22 | 25 | 465 | 587 | 3306 | 5432 | 6379 | 11211 | 27017)
    }) {
        return false;
    }

    true
}

fn is_blocked_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.octets()[0] == 169 && v4.octets()[1] == 254
        }
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
                || v6
                    .to_ipv4_mapped()
                    .map(|v4| is_blocked_ip(std::net::IpAddr::V4(v4)))
                    .unwrap_or(false)
        }
    }
}

/// Reject when any resolved address is in a blocked range. A DNS name can pass
/// the literal check above yet resolve to an internal address (DNS rebinding),
/// so every address it resolves to must also be validated.
fn resolved_ips_are_safe(ips: &[std::net::IpAddr]) -> bool {
    !ips.is_empty() && ips.iter().all(|ip| !is_blocked_ip(*ip))
}

/// Resolve the URL host and return the validated addresses. IP literals are
/// checked directly; domain names are resolved and every address must be safe.
async fn resolve_safe_ips(url: &url::Url) -> Result<Vec<std::net::IpAddr>, ()> {
    let host = url.host_str().filter(|h| !h.is_empty()).ok_or(())?;
    let port = url.port_or_known_default().ok_or(())?;

    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return if is_blocked_ip(ip) { Err(()) } else { Ok(vec![ip]) };
    }

    let ips: Vec<std::net::IpAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|_| ())?
        .map(|sa| sa.ip())
        .collect();
    if !resolved_ips_are_safe(&ips) {
        return Err(());
    }
    Ok(ips)
}

/// Build a client that pins `host` to a specific validated address so DNS cannot
/// rebind the name to an internal IP between the check and the connection.
fn build_pinned_client(host: &str, addr: std::net::SocketAddr) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .resolve(host, addr)
        .build()
}

fn to_response(response: reqwest::Response, status: StatusCode) -> Response {
    let mut response_headers = HeaderMap::new();
    for (key, value) in response.headers() {
        if let Ok(name) = key.to_string().parse::<axum::http::HeaderName>() {
            if let Ok(val) = value.to_str().unwrap_or("").parse::<axum::http::HeaderValue>() {
                response_headers.insert(name, val);
            }
        }
    }
    let stream = response.bytes_stream().map(|chunk| {
        chunk.map_err(|e| {
            let boxed: Box<dyn std::error::Error + Send + Sync> = Box::new(e);
            boxed
        })
    });
    let mut resp = Response::new(Body::from_stream(stream));
    *resp.status_mut() = status;
    *resp.headers_mut() = response_headers;
    resp
}

pub async fn send_url_inject(
    json_data: String,
    _headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let params: SendUrlParams = serde_json::from_str(&json_data).map_err(|e| {
        tracing::error!("Failed to parse send-url params: {}", e);
        StatusCode::BAD_REQUEST
    })?;

    if !is_ssrf_safe(&params.url) {
        tracing::warn!("SSRF blocked: {}", params.url);
        return Err(StatusCode::FORBIDDEN);
    }

    // Parse timeout from Go duration format (e.g., "10s", "1m30s")
    let timeout = params.response_header_timeout.as_deref()
        .and_then(parse_go_duration)
        .unwrap_or(30);
    let allow_redirects = params.allow_redirects.unwrap_or(true);
    let mut method = params.method.as_deref().unwrap_or("GET").to_uppercase();
    let mut current = url::Url::parse(&params.url).map_err(|e| {
        tracing::error!("Send-url invalid URL: {}", e);
        StatusCode::BAD_REQUEST
    })?;

    // Follow redirects manually so each hop is resolved and validated against
    // the SSRF policy, and the connection is pinned to the validated address.
    for _hop in 0..=MAX_SEND_URL_REDIRECTS {
        let ips = match resolve_safe_ips(&current).await {
            Ok(ips) => ips,
            Err(()) => {
                tracing::warn!("SSRF blocked (resolved to internal address): {}", current);
                return Err(StatusCode::FORBIDDEN);
            }
        };
        let host = current.host_str().unwrap_or("").to_string();
        let port = current.port_or_known_default().unwrap_or(80);
        let client = build_pinned_client(&host, std::net::SocketAddr::new(ips[0], port)).map_err(|e| {
            tracing::error!("Failed to create send-url client: {}", e);
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

        let req = match method.as_str() {
            "GET" => client.get(current.clone()),
            "POST" => client.post(current.clone()),
            "PUT" => client.put(current.clone()),
            "DELETE" => client.delete(current.clone()),
            "HEAD" => client.head(current.clone()),
            _ => return Err(StatusCode::METHOD_NOT_ALLOWED),
        };

        let response = req
            .timeout(Duration::from_secs(timeout))
            .send()
            .await
            .map_err(|e| {
                tracing::error!("Send-url request failed: {}", e);
                StatusCode::BAD_GATEWAY
            })?;

        let status = StatusCode::from_u16(response.status().as_u16())
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);

        if allow_redirects && status.is_redirection() {
            if let Some(location) = response.headers().get(reqwest::header::LOCATION) {
                let location = match location.to_str() {
                    Ok(v) => v,
                    Err(_) => return Err(StatusCode::BAD_GATEWAY),
                };
                let next = match current.join(location) {
                    Ok(u) => u,
                    Err(_) => return Err(StatusCode::BAD_GATEWAY),
                };
                if !is_ssrf_safe(next.as_str()) {
                    tracing::warn!("SSRF redirect blocked: {}", next);
                    return Err(StatusCode::FORBIDDEN);
                }
                if matches!(status.as_u16(), 301 | 302 | 303) {
                    method = "GET".to_string();
                }
                current = next;
                continue;
            }
        }

        return Ok(to_response(response, status));
    }

    tracing::warn!("Send-url too many redirects: {}", params.url);
    Err(StatusCode::BAD_GATEWAY)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ssrf_safe_urls() {
        assert!(is_ssrf_safe("https://example.com/file.txt"));
        assert!(is_ssrf_safe("http://gitlab.com/api/v4/test"));
        assert!(is_ssrf_safe("https://cdn.example.com/assets/image.png"));
    }

    #[test]
    fn test_ssrf_block_localhost() {
        assert!(!is_ssrf_safe("http://127.0.0.1:8080/admin"));
        assert!(!is_ssrf_safe("http://localhost/test"));
        assert!(!is_ssrf_safe("https://127.0.0.1/secret"));
    }

    #[test]
    fn test_ssrf_block_private_ips() {
        assert!(!is_ssrf_safe("http://10.0.0.1/api"));
        assert!(!is_ssrf_safe("http://192.168.1.1/admin"));
        assert!(!is_ssrf_safe("http://172.16.0.1/test"));
    }

    #[test]
    fn test_ssrf_block_metadata() {
        assert!(!is_ssrf_safe("http://169.254.169.254/latest/meta-data"));
    }

    #[test]
    fn test_ssrf_block_dangerous_ports() {
        assert!(!is_ssrf_safe("http://example.com:3306/"));
        assert!(!is_ssrf_safe("http://example.com:6379/"));
        assert!(!is_ssrf_safe("http://example.com:22/"));
    }

    #[test]
    fn test_ssrf_block_non_http_scheme() {
        assert!(!is_ssrf_safe("file:///etc/passwd"));
        assert!(!is_ssrf_safe("ftp://example.com/file"));
        assert!(!is_ssrf_safe("gopher://localhost/test"));
    }

    #[test]
    fn test_block_official_version_check_host() {
        assert!(!is_ssrf_safe("https://version.gitlab.com/check.json"));
        assert!(!is_ssrf_safe("https://version.gitlab.cn/check.svg"));
    }

    #[test]
    fn test_ssrf_rejects_unparseable_and_ipv6_loopback() {
        assert!(!is_ssrf_safe("not a url"));
        assert!(!is_ssrf_safe("http://[::1]/secret"));
        assert!(!is_ssrf_safe("http://2130706433/"));
        assert!(!is_ssrf_safe("http://app.localhost/internal"));
    }

    #[test]
    fn test_resolved_ips_reject_any_internal() {
        use std::net::IpAddr;
        let public: IpAddr = "93.184.216.34".parse().unwrap();
        let public2: IpAddr = "2606:2800:220:1:248:1893:25c8:1946".parse().unwrap();
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        let private: IpAddr = "10.0.0.5".parse().unwrap();
        let metadata: IpAddr = "169.254.169.254".parse().unwrap();

        assert!(resolved_ips_are_safe(&[public]));
        assert!(resolved_ips_are_safe(&[public, public2]));
        // A name resolving to any internal address must be refused even if it
        // also has a public record (classic DNS-rebinding setup).
        assert!(!resolved_ips_are_safe(&[public, loopback]));
        assert!(!resolved_ips_are_safe(&[private]));
        assert!(!resolved_ips_are_safe(&[metadata]));
        assert!(!resolved_ips_are_safe(&[]));
    }
}
