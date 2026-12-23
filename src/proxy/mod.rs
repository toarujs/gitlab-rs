#![allow(dead_code)]
use axum::{
    body::Body,
    extract::{
        ws::{Message as ClientMessage, WebSocket, WebSocketUpgrade},
        State,
    },
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use http_body_util::BodyExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::io;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::RwLock;
use tokio_stream::wrappers::ReceiverStream;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame as BackendCloseFrame;
use tokio_tungstenite::tungstenite::Message as BackendMessage;
use tokio_tungstenite::{client_async, connect_async, MaybeTlsStream, WebSocketStream};
use url::Url;

use super::forwardheaders;
use super::gitaly;
use super::secret;
use super::senddata;
use super::state::AppState;
use super::transport;

/// Generate optimized cache key - strip cache-busting query params for static assets
fn generate_cache_key(method: &Method, uri: &Uri) -> String {
    let path = uri.path();
    let pq = uri.path_and_query().map(|pq| pq.as_str()).unwrap_or(path);

    if is_static_asset_path(path) {
        if let Some(query) = uri.query() {
            // Strip common cache-busting params (v, timestamp, hash)
            let params: Vec<&str> = query.split('&')
                .filter(|p| {
                    let key = p.split('=').next().unwrap_or("");
                    !matches!(key, "v" | "_" | "timestamp" | "hash" | "cb")
                })
                .collect();
            if params.is_empty() {
                format!("{}:{}", method.as_str(), path)
            } else {
                format!("{}:{}?{}", method.as_str(), path, params.join("&"))
            }
        } else {
            format!("{}:{}", method.as_str(), path)
        }
    } else {
        format!("{}:{}", method.as_str(), pq)
    }
}

fn should_cache_response(method: &Method, path: &str) -> bool {
    *method == Method::GET
        && is_static_asset_path(path)
        && !path.starts_with("/api/")
        && !crate::webide_nls::is_nls_messages_path(path)
}

/// Repository blobs, raw files, and OIDC discovery must never be treated as
/// hashed `/assets/*` files. Suffix-only matching would cache
/// `/:ns/:project/-/raw/:ref/app.js` (CVE-2026-14814 class) and could pin a
/// poisoned OAuth discovery document (CVE-2026-112212 class).
fn is_uncacheable_content_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.contains("/-/")
        || lower.contains("/raw/")
        || lower.contains("/blob/")
        || lower.starts_with("/.well-known/")
        || lower.starts_with("/oauth/")
}

fn is_static_asset_path(path: &str) -> bool {
    if is_uncacheable_content_path(path) {
        return false;
    }
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".js")
        || lower.ends_with(".css")
        || lower.ends_with(".map")
        || lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".gif")
        || lower.ends_with(".svg")
        || lower.ends_with(".ico")
        || lower.ends_with(".webp")
        || lower.ends_with(".woff")
        || lower.ends_with(".woff2")
        || lower.ends_with(".ttf")
        || lower.ends_with(".eot")
        || lower.ends_with(".wasm")
}

fn honors_browser_conditional_get(path: &str) -> bool {
    is_static_asset_path(path) || !path.contains("/-/")
}

fn strip_browser_conditional_get_headers(path: &str, headers: &mut HeaderMap) {
    if !honors_browser_conditional_get(path) {
        headers.remove("if-none-match");
        headers.remove("if-modified-since");
    }
}

fn response_allows_shared_cache(headers: &HeaderMap) -> bool {
    if headers.get("set-cookie").is_some() {
        return false;
    }
    if let Some(cc) = headers.get("cache-control").and_then(|v| v.to_str().ok()) {
        let cc = cc.to_ascii_lowercase();
        if cc.contains("no-store") || cc.contains("private") || cc.contains("no-cache") {
            return false;
        }
    }
    true
}

fn is_hop_by_hop_header(name: &str) -> bool {
    matches!(
        name,
        "host" | "content-length" | "transfer-encoding" | "connection"
            | "keep-alive" | "te" | "trailer" | "upgrade" | "proxy-connection"
    )
}

pub type UnixSocketClient = hyper_util::client::legacy::Client<hyperlocal::UnixConnector, http_body_util::Full<bytes::Bytes>>;

#[derive(Debug, Clone)]
pub struct ProxyState {
    pub backend_url: Url,
    pub client: Client,
    pub auth_socket: Option<String>,
    pub cable_socket: Option<String>,
    pub git_backend_url: Option<String>,
    pub circuit_breaker: Option<CircuitBreaker>,
    pub connection_pool: ConnectionPool,
}

#[derive(Debug, Clone)]
pub struct ConnectionPool {
    pub max_connections: usize,
    pub max_idle_per_host: usize,
    pub idle_timeout: Duration,
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
}

impl Default for ConnectionPool {
    fn default() -> Self {
        Self {
            max_connections: 100,
            max_idle_per_host: 10,
            idle_timeout: Duration::from_secs(90),
            connect_timeout: Duration::from_secs(10),
            request_timeout: Duration::from_secs(30),
        }
    }
}

impl ConnectionPool {
    pub fn build_client(&self) -> Result<Client, reqwest::Error> {
        Client::builder()
            .pool_max_idle_per_host(self.max_idle_per_host)
            .pool_idle_timeout(self.idle_timeout)
            .connect_timeout(self.connect_timeout)
            .timeout(self.request_timeout)
            .no_proxy()
            .build()
    }
}

#[derive(Debug, Clone)]
pub struct CircuitBreaker {
    pub failures: Arc<RwLock<u32>>,
    pub max_failures: u32,
    pub timeout: Duration,
    pub last_failure: Arc<RwLock<Option<std::time::Instant>>>,
}

impl CircuitBreaker {
    pub fn new(max_failures: u32, timeout: Duration) -> Self {
        Self {
            failures: Arc::new(RwLock::new(0)),
            max_failures,
            timeout,
            last_failure: Arc::new(RwLock::new(None)),
        }
    }

    pub async fn is_open(&self) -> bool {
        let failures = self.failures.read().await;
        let last_failure = self.last_failure.read().await;

        if *failures >= self.max_failures {
            if let Some(last) = *last_failure {
                if last.elapsed() < self.timeout {
                    return true;
                }
            }
        }
        false
    }

    pub async fn record_failure(&self) {
        let mut failures = self.failures.write().await;
        let mut last_failure = self.last_failure.write().await;
        *failures += 1;
        *last_failure = Some(std::time::Instant::now());
    }

    pub async fn record_success(&self) {
        let mut failures = self.failures.write().await;
        *failures = 0;
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ProxyQuery {
    pub path: String,
}

/// GraphQL entry: allow POST and websocket GET; block GET mutations (CVE-2026-19650).
pub async fn graphql_handler(
    State(state): State<AppState>,
    req: axum::http::Request<Body>,
) -> Result<Response, StatusCode> {
    if is_blocked_graphql_get_mutation(req.method(), req.uri(), req.headers()) {
        tracing::warn!("Blocked GraphQL mutation via GET");
        return Err(StatusCode::METHOD_NOT_ALLOWED);
    }
    proxy_handler(State(state), req).await
}

fn is_blocked_graphql_get_mutation(method: &Method, uri: &Uri, headers: &HeaderMap) -> bool {
    if method != Method::GET {
        return false;
    }
    let is_ws = headers
        .get("upgrade")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false);
    if is_ws {
        return false;
    }
    uri.query()
        .unwrap_or("")
        .to_ascii_lowercase()
        .contains("mutation")
}

/// Main proxy handler - streams request body to backend without buffering
pub async fn proxy_handler(
    State(state): State<AppState>,
    req: axum::http::Request<Body>,
) -> Result<Response, StatusCode> {
    let device = req
        .extensions()
        .get::<crate::device_detection::DeviceClass>()
        .copied()
        .unwrap_or(crate::device_detection::DeviceClass::Desktop);
    let is_mobile = device.is_mobile_or_tablet();

    let (parts, body) = req.into_parts();
    let method = parts.method.clone();
    let uri = parts.uri.clone();
    let method_str = method.to_string();
    let path_str = uri.path().to_string();
    let client_accepts_webp = crate::imageresizer::WebPConverter::supports_webp(&parts.headers);
    let best_format = crate::imageresizer::WebPConverter::best_supported_format(&parts.headers);
    let headers = parts.headers.clone();
    let internal_workhorse_upload = parts
        .extensions
        .get::<crate::cve_guard::InternalWorkhorseUpload>()
        .is_some();

    let (headers, body) = match crate::cve_guard::guard_repository_write(
        &method,
        &path_str,
        headers,
        body,
        internal_workhorse_upload,
    )
    .await
    {
        Ok(pair) => pair,
        Err(status) => return Err(status),
    };

    let result = proxy_request_streaming(
        State(state.clone()),
        method.clone(),
        uri,
        headers.clone(),
        body,
    )
    .await;

    let result = match result {
        Ok(mut response) => {
            let original_status = response.status();

            // Invalidate avatar cache when profile is updated via web form
            if method_str == "POST" && path_str == "/-/user_settings/profile" {
                let status = original_status.as_u16();
                if status == 200 || status == 302 {
                    if let Some(cache) = &state.cache {
                        let cache_key = "/uploads/-/system/user/avatar";
                        let removed = cache.remove_by_prefix(cache_key).await;
                        tracing::info!("Invalidated {} avatar cache entries after profile update", removed);
                    }
                }
            }

            // Prevent browser caching of avatar images to fix stale avatar display
            if path_str.starts_with("/uploads/-/system/user/avatar/") {
                response.headers_mut().insert(
                    "cache-control",
                    HeaderValue::from_static("no-cache, no-store, must-revalidate"),
                );
                response.headers_mut().insert(
                    "pragma",
                    HeaderValue::from_static("no-cache"),
                );
            }

            // Fix: post-login redirect to asset URLs → redirect to / instead
            if method_str == "POST" && path_str == "/users/sign_in" && original_status.as_u16() == 302 {
                let loc_to_fix = response.headers().get("location").and_then(|v| v.to_str().ok()).map(|s| s.to_string());
                if let Some(ref loc_str) = loc_to_fix {
                    if loc_str.contains("/-/pwa-icons") || loc_str.contains("/-/manifest.json") || loc_str.contains("/-/collect_events") {
                        response.headers_mut().insert("location", HeaderValue::from_static("/"));
                        tracing::info!("Rewrote post-login redirect from {} to /", loc_str);
                    }
                }
            }

            let content_type = response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");

            if content_type.contains("text/html") {
                let new_response =
                    crate::html_injection::inject_into_response(&path_str, device, response).await;
                tracing::info!(
                    method = %method_str,
                    path = %path_str,
                    original_status = original_status.as_u16(),
                    new_status = new_response.status().as_u16(),
                    is_mobile = is_mobile,
                    "HTML injection applied"
                );
                Ok(new_response)
            } else if is_mobile && client_accepts_webp
                && (content_type.contains("image/png") || content_type.contains("image/jpeg"))
            {
                Ok(crate::imageresizer::resize_and_convert_best_response(
                    response,
                    &state.webp_converter,
                    800,
                    best_format,
                ).await)
            } else if !is_mobile && client_accepts_webp
                && (content_type.contains("image/png") || content_type.contains("image/jpeg"))
            {
                Ok(crate::imageresizer::convert_response_to_best_format(
                    response,
                    &state.webp_converter,
                    best_format,
                ).await)
            } else if crate::webide_nls::is_nls_messages_path(&path_str) {
                Ok(crate::webide_nls::translate_nls_response(
                    response,
                    &parts.headers,
                )
                .await)
            } else {
                Ok(response)
            }
        }
        Err(status) => Err(status),
    };
    let response = result?;
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let surface = crate::version_honeypot::surface_for_path(&method, &path_str, content_type);
    crate::version_honeypot::record_probe(&state, surface, &path_str, &headers).await;
    Ok(crate::version_honeypot::mask_response(response, &path_str, surface).await)
}

/// Legacy proxy handler that accepts a string body (for backward compatibility)
pub async fn proxy_request(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: String,
) -> Result<Response, StatusCode> {
    let body = Body::from(body);
    proxy_request_streaming(State(state), method, uri, headers, body).await
}

/// Convenience wrapper that converts Bytes body to streaming
#[allow(dead_code)]
pub async fn proxy_request_with_bytes(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, StatusCode> {
    let body = Body::from(body);
    proxy_request_streaming(State(state), method, uri, headers, body).await
}

/// Core proxy function that streams body to backend
pub async fn proxy_request_streaming(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    mut headers: HeaderMap,
    body: Body,
) -> Result<Response, StatusCode> {
    let request_id = uuid::Uuid::new_v4().to_string();
    let path_display = uri.path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| uri.path().to_string());
    let ctx = super::logging::RequestContext::new(
        request_id.clone(),
        method.as_str().to_string(),
        path_display.clone(),
    );
    ctx.log_request();

    state.metrics.record_request();
    let timer = super::logging::RequestTimer::new(
        request_id,
        method.as_str().to_string(),
        path_display,
    );

    if let Some(cb) = &state.proxy.circuit_breaker {
        if cb.is_open().await {
            state.metrics.record_request_duration(timer.elapsed_ms() as f64 / 1000.0);
            timer.finish(503);
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
    }

    // SSRF protection: validate backend URL
    if let Some(host) = state.proxy.backend_url.host_str() {
        if let Err(e) = transport::validate_address(host, true, &[]) {
            tracing::warn!("SSRF protection blocked backend URL {}: {}", host, e);
            state.metrics.record_request_duration(timer.elapsed_ms() as f64 / 1000.0);
            timer.finish(403);
            return Err(StatusCode::FORBIDDEN);
        }
    }

    strip_browser_conditional_get_headers(uri.path(), &mut headers);

    // Git LFS object uploads use Workhorse's request-body uploader: buffer the
    // raw payload to a temp file, then hand Rails a signed form body. Rails'
    // `upload_finalize` reads `params[:file]`, which stays nil for a raw body,
    // so an unaccelerated upload is answered with 422.
    if (method == Method::PUT
        && crate::routes::git_lfs::is_lfs_object_put_path(uri.path())
        && is_octet_stream(&headers))
        || ((method == Method::GET || method == Method::HEAD)
            && crate::routes::git_lfs::is_lfs_object_get_path(uri.path()))
    {
        let response = crate::routes::git_lfs::handle_lfs_object(
            state.clone(),
            method,
            uri,
            headers,
            body,
        )
        .await;
        let status = response.status().as_u16();
        state.metrics.record_request_duration(timer.elapsed_ms() as f64 / 1000.0);
        timer.finish(status);
        return Ok(response);
    }

    // Only generate cache key for GET requests (memoizable)
    if is_git_smart_http(uri.path()) {
        let method_str = method.as_str().to_string();
        let path_str = uri.path().to_string();
        let result = handle_git_smart_http(&state, method, uri, headers, body).await;
        let duration = timer.elapsed_ms();
        state.metrics.record_request_duration(duration as f64 / 1000.0);
        let response_status = match &result {
            Ok(resp) => resp.status().as_u16(),
            Err(s) => s.as_u16(),
        };
        timer.finish(response_status);
        state.metrics.record_git_operation();
        let template = crate::hotpath::path_template(&path_str);
        let result_label = if response_status >= 500 { "error" } else { "hit" };
        let _ = state.metrics.record_hotpath(
            &template,
            result_label,
            duration as f64 / 1000.0,
        );
        tracing::info!(
            method = %method_str,
            path = %path_str,
            path_template = %template,
            status = response_status,
            result = result_label,
            duration_ms = duration,
            "Git smart HTTP completed"
        );
        return result;
    }

    let cache_key = if should_cache_response(&method, uri.path()) {
        Some(generate_cache_key(&method, &uri))
    } else {
        None
    };

    if let Some(ref cache) = state.cache {
        if let Some(ref cache_key) = cache_key {
            if let Some(entry) = cache.get(cache_key).await {
                state.metrics.record_request_duration(timer.elapsed_ms() as f64 / 1000.0);
                timer.finish(200);
                let mut response_headers = HeaderMap::new();
                response_headers.insert("content-type", entry.content_type.parse().unwrap());
                response_headers.insert("x-cache", "HIT".parse().unwrap());
                // Restore cached headers (cache-control, etag, last-modified, etc.)
                for (key, value) in &entry.headers {
                    if let (Ok(name), Ok(val)) = (key.parse::<HeaderName>(), value.parse::<HeaderValue>()) {
                        // Add stale-while-revalidate to cache-control headers
                        if name.as_str().eq_ignore_ascii_case("cache-control") {
                            let enhanced = format!("{}, stale-while-revalidate=86400", val.to_str().unwrap_or(""));
                            response_headers.insert(name, enhanced.parse().unwrap());
                        } else {
                            response_headers.insert(name, val);
                        }
                    }
                }
                // Generate ETag based on content hash for conditional requests
                let etag = format!("\"{:x}\"", md5::compute(&entry.data));
                response_headers.insert("etag", etag.parse().unwrap());
                // Check If-None-Match header for conditional request
                if honors_browser_conditional_get(uri.path()) {
                    if let Some(if_none_match) = headers.get("if-none-match") {
                        if let Ok(client_etag) = if_none_match.to_str() {
                            if client_etag == etag || client_etag == "*" {
                                return Ok(StatusCode::NOT_MODIFIED.into_response());
                            }
                        }
                    }
                }
                return Ok((StatusCode::OK, response_headers, entry.data).into_response());
            }
        }
    }

    let metrics = state.metrics.clone();
    let method_str = method.as_str().to_string();
    let path_str = uri.path().to_string();
    // LFS traffic (batch and object upload/download) is served by Rails, exactly
    // like Workhorse's `git_lfs_objects` route, so it must never go to Gitaly.
    let is_lfs = is_lfs_path(&path_str);
    let used_gitaly = is_git_url(&path_str)
        && !is_lfs
        && state.git.gitaly_address.is_some()
        && state.git.gitaly_token.is_some();
    let used_git_backend = is_git_url(&path_str)
        && !is_lfs
        && !used_gitaly
        && state.proxy.git_backend_url.is_some();
    let via_puma = !used_gitaly && !used_git_backend;
    let backend_started = std::time::Instant::now();
    // Check for git URLs FIRST — route to Gitaly or Go sidecar
    let result = if is_git_url(&path_str) && !is_lfs {
        if let (Some(gitaly_addr), Some(gitaly_token)) = (&state.git.gitaly_address, &state.git.gitaly_token) {
            proxy_via_gitaly(&state, method, uri, headers, body, gitaly_addr, gitaly_token).await
        } else if let Some(ref git_backend) = state.proxy.git_backend_url {
            proxy_via_git_backend(&state, method, uri, headers, body, git_backend).await
        } else if let Some(ref socket_path) = state.proxy.auth_socket {
            let socket_path = socket_path.clone();
            proxy_via_unix_socket(&state, method, uri, headers, body, &socket_path).await
        } else {
            proxy_via_tcp(&state, method, uri, headers, body).await
        }
    } else if let Some(ref socket_path) = state.proxy.auth_socket {
        let socket_path = socket_path.clone();
        tracing::debug!(method = %method_str, path = %path_str, socket = %socket_path, "Routing to unix socket");
        proxy_via_unix_socket(&state, method, uri, headers, body, &socket_path).await
    } else {
        tracing::debug!(method = %method_str, path = %path_str, "Routing to TCP");
        proxy_via_tcp(&state, method, uri, headers, body).await
    };

    let duration = timer.elapsed_ms();
    metrics.record_request_duration(duration as f64 / 1000.0);

    let response_status = match &result {
        Ok(resp) => resp.status().as_u16(),
        Err(s) => s.as_u16(),
    };
    let puma_ms = if via_puma {
        backend_started.elapsed().as_millis() as u64
    } else {
        0
    };
    let template = crate::hotpath::path_template(&path_str);
    if via_puma {
        let result_label = if response_status >= 500 {
            "error"
        } else {
            "fallback"
        };
        let snap = metrics.record_hotpath(&template, result_label, puma_ms as f64 / 1000.0);
        if snap.log_aggregate {
            tracing::info!(
                path_template = %template,
                count = snap.count,
                p50_ms = snap.p50_ms,
                p95_ms = snap.p95_ms,
                "Hot path aggregated"
            );
        }
    }

    if let Ok(resp) = result.as_ref() {
        let resp_status = resp.status().as_u16();
        if resp_status >= 500 {
            let content_type = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("");
            tracing::warn!(
                method = %method_str,
                path = %path_str,
                status = resp_status,
                content_type = content_type,
                duration_ms = duration,
                "Backend returned 5xx response"
            );
        }
    }
    timer.finish(response_status);

    if let Ok(ref _response) = result {
        tracing::info!(
            method = %method_str,
            path = %path_str,
            path_template = %template,
            status = response_status,
            duration_ms = duration,
            puma_ms = puma_ms,
            "Proxy request completed"
        );
    }

    result
}

/// Shared response body processing pipeline: handles X-Sendfile, detect-content-type,
/// send-data injection, cache storage, ETag generation, and conditional requests.
#[allow(clippy::too_many_arguments)]
async fn process_response_pipeline(
    state: &AppState,
    method: &Method,
    uri: &Uri,
    request_headers: &HeaderMap,
    status: StatusCode,
    response_headers: &HeaderMap,
    body_bytes: Bytes,
) -> Result<Response, StatusCode> {
    let mut filtered = forwardheaders::forward_response_headers(response_headers, None, &[]);

    // Send-data injection must inspect the *original* upstream headers: `filtered`
    // has `gitlab-workhorse-send-data` stripped by `forward_response_headers`.
    // Rails answers these requests with an empty body and lets workhorse serve the
    // content, so this must not depend on the body being valid UTF-8.
    if let Some(inject_response) =
        senddata::intercept_send_data(status, response_headers, "", &state.injecters).await
    {
        let surface = crate::version_honeypot::surface_for_path(
            method,
            uri.path(),
            inject_response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or(""),
        );
        crate::version_honeypot::record_probe(state, surface, uri.path(), request_headers).await;
        return Ok(
            crate::version_honeypot::mask_response(inject_response, uri.path(), surface).await,
        );
    }

    if let Some(sendfile_path) = response_headers.get(crate::headers::X_SENDFILE_HEADER) {
        if let Ok(path) = sendfile_path.to_str() {
            match crate::senddata::sendfile::stream_path(path, filtered.clone()).await {
                Ok(resp) => {
                    let surface = crate::version_honeypot::surface_for_path(
                        method,
                        uri.path(),
                        resp.headers()
                            .get("content-type")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or(""),
                    );
                    crate::version_honeypot::record_probe(
                        state,
                        surface,
                        uri.path(),
                        request_headers,
                    )
                    .await;
                    return Ok(
                        crate::version_honeypot::mask_response(resp, uri.path(), surface).await,
                    );
                }
                Err(err_status) => {
                    tracing::warn!(
                        path = %path,
                        status = err_status.as_u16(),
                        "X-Sendfile stream failed"
                    );
                }
            }
        }
    }

    let body_bytes = if body_bytes.is_empty()
        && crate::headers::is_detect_content_type_header_present(response_headers)
    {
        let file_path = format!("/var/opt/gitlab/gitlab-rails{}", uri.path());
        match tokio::fs::canonicalize(&file_path).await {
            Ok(canonical) => {
                if canonical.starts_with("/var/opt/gitlab/gitlab-rails") {
                    match tokio::fs::read(&canonical).await {
                        Ok(file_data) => {
                            tracing::info!("Served file from disk: {} ({} bytes)", canonical.display(), file_data.len());
                            Bytes::from(file_data)
                        }
                        Err(e) => {
                            tracing::error!("Failed to read file from disk {}: {}", canonical.display(), e);
                            body_bytes
                        }
                    }
                } else {
                    tracing::warn!("Detect-content-type path traversal attempt: {}", file_path);
                    body_bytes
                }
            }
            Err(_) => {
                body_bytes
            }
        }
    } else {
        body_bytes
    };

    if is_internal_workhorse_json(&filtered) {
        tracing::error!(
            "Refusing to leak workhorse JSON to client for {}",
            uri.path()
        );
        return Err(StatusCode::BAD_GATEWAY);
    }

    if let Some(ref cache) = state.cache {
        if should_cache_response(method, uri.path())
            && status.is_success()
            && response_allows_shared_cache(&filtered)
        {
            let content_type = filtered
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("application/octet-stream")
                .to_string();
            let cache_key = generate_cache_key(method, uri);
            let cache_headers: Vec<(String, String)> = filtered
                .iter()
                .filter_map(|(k, v)| {
                    let key = k.as_str().to_lowercase();
                    match key.as_str() {
                        "cache-control" | "etag" | "last-modified" | "content-type"
                        | "x-content-type-options" | "x-frame-options" | "x-xss-protection"
                        | "x-permitted-cross-domain-policies" | "referrer-policy"
                        | "permissions-policy" | "x-ua-compatible" | "x-gitlab-meta"
                        | "x-request-id" | "x-download-options" => {
                            v.to_str().ok().map(|s| (k.as_str().to_string(), s.to_string()))
                        }
                        _ => None,
                    }
                })
                .collect();
            cache.set(cache_key.clone(), body_bytes.clone(), content_type, cache_headers, None).await;
            tracing::info!(cache_key = %cache_key, size = body_bytes.len(), "Cache STORE");
        }
    }

    if honors_browser_conditional_get(uri.path())
        && *method == Method::GET
        && status.is_success()
        && !filtered.contains_key("etag")
    {
        let etag = format!("\"{:x}\"", md5::compute(&body_bytes));
        filtered.insert("etag", etag.parse().unwrap());
    }

    if honors_browser_conditional_get(uri.path())
        && *method == Method::GET
        && status.is_success()
        && !crate::webide_nls::is_nls_messages_path(uri.path())
    {
        if let Some(if_none_match) = request_headers.get("if-none-match") {
            if let Some(etag) = filtered.get("etag") {
                if let (Ok(client_etag), Ok(server_etag)) = (if_none_match.to_str(), etag.to_str()) {
                    if client_etag == server_etag || client_etag == "*" {
                        return Ok(StatusCode::NOT_MODIFIED.into_response());
                    }
                }
            }
        }
    }

    if filtered.contains_key("poll-interval") {
        filtered.insert(
            "cache-control",
            HeaderValue::from_static("no-cache, no-store, must-revalidate"),
        );
    }

    let surface = crate::version_honeypot::surface_for_path(
        method,
        uri.path(),
        filtered
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or(""),
    );
    crate::version_honeypot::record_probe(state, surface, uri.path(), request_headers).await;
    let response = (status, filtered, body_bytes).into_response();
    Ok(crate::version_honeypot::mask_response(response, uri.path(), surface).await)
}

async fn proxy_via_tcp(
    state: &AppState,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, StatusCode> {
    let (status, response_headers, resp_body) =
        upstream_tcp_raw(state, &method, &uri, &headers, body).await?;
    process_response_pipeline(state, &method, &uri, &headers, status, &response_headers, resp_body).await
}

/// Send a request to the Rails backend over TCP and return the raw response.
async fn upstream_tcp_raw(
    state: &AppState,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    body: Body,
) -> Result<(StatusCode, HeaderMap, Bytes), StatusCode> {
    // Use path_and_query to preserve query parameters
    let path_and_query = uri.path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or(uri.path());
    let backend_url = format!("{}{}", state.proxy.backend_url, path_and_query);

    // Validate the backend URL for SSRF protection
    if let Ok(parsed_url) = Url::parse(&backend_url) {
        if let Some(host) = parsed_url.host_str() {
            if let Err(e) = transport::validate_address(host, true, &[]) {
                tracing::warn!("SSRF protection blocked request to {}: {}", host, e);
                return Err(StatusCode::FORBIDDEN);
            }
        }
    }

    let mut request = state.proxy.client.request(method.clone(), &backend_url);

    // Forward headers (filter out hop-by-hop headers)
    let mut filtered_headers = forwardheaders::forward_request_headers(headers, &state.proxy.backend_url);
    filtered_headers.insert("X-Forwarded-Proto", HeaderValue::from_static("https"));
    for (key, value) in filtered_headers.iter() {
        request = request.header(key.as_str(), value.to_str().unwrap_or(""));
    }

    // Add workhorse identification headers
    let mut auth_headers = HeaderMap::new();
    if secret::add_workhorse_headers(&mut auth_headers, &state.secret).is_ok() {
        for (key, value) in auth_headers.iter() {
            request = request.header(key.as_str(), value.to_str().unwrap_or(""));
        }
    }

    // Stream body for methods that support it
    if matches!(method.as_str(), "POST" | "PUT" | "PATCH") {
        let byte_stream = body.into_data_stream()
            .map(|r| r.map_err(|e| -> std::io::Error { std::io::Error::new(std::io::ErrorKind::Other, e.to_string()) }));
        request = request.body(reqwest::Body::wrap_stream(byte_stream));
    }

    match request.send().await {
        Ok(response) => {
            if let Some(cb) = &state.proxy.circuit_breaker {
                cb.record_success().await;
            }

            let status = StatusCode::from_u16(response.status().as_u16())
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);

            // Build response headers, filtering through forwardheaders
            let mut response_headers = HeaderMap::new();
            for (key, value) in response.headers() {
                if let Ok(v) = value.to_str() {
                    if let Ok(name) = key.as_str().parse::<HeaderName>() {
                        if let Ok(val) = v.parse::<HeaderValue>() {
                            response_headers.append(name, val);
                        }
                    }
                }
            }

            // Read response body as bytes (preserves binary data)
            let resp_body = response.bytes().await.unwrap_or_default();

            Ok((status, response_headers, resp_body))
        }
        Err(e) => {
            tracing::error!("Proxy error: {}", e);

            if let Some(cb) = &state.proxy.circuit_breaker {
                cb.record_failure().await;
            }

            // Classify the error type
            if e.is_timeout() {
                Err(StatusCode::GATEWAY_TIMEOUT)
            } else if e.is_connect() {
                Err(StatusCode::BAD_GATEWAY)
            } else {
                Err(StatusCode::BAD_GATEWAY)
            }
        }
    }
}

const UNIX_PROXY_TIMEOUT: Duration = Duration::from_secs(30);

async fn unix_client_request(
    client: &UnixSocketClient,
    req: hyper::Request<http_body_util::Full<Bytes>>,
) -> Result<hyper::Response<hyper::body::Incoming>, StatusCode> {
    match tokio::time::timeout(UNIX_PROXY_TIMEOUT, client.request(req.into())).await {
        Ok(Ok(resp)) => Ok(resp),
        Ok(Err(e)) => {
            tracing::error!("Unix socket proxy error: {}", e);
            Err(StatusCode::BAD_GATEWAY)
        }
        Err(_) => {
            tracing::error!("Unix socket proxy timeout after {:?}", UNIX_PROXY_TIMEOUT);
            Err(StatusCode::GATEWAY_TIMEOUT)
        }
    }
}

async fn proxy_via_unix_socket(
    state: &AppState,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
    socket_path: &str,
) -> Result<Response, StatusCode> {
    let (status, response_headers, body_bytes) =
        upstream_unix_raw(state, &method, &uri, &headers, body, socket_path).await?;
    process_response_pipeline(state, &method, &uri, &headers, status, &response_headers, body_bytes).await
}

/// Send a request to the Rails backend over a unix socket and return the raw
/// response. Used both by the normal proxy path and by upload acceleration,
/// which has to read Rails' workhorse pre-authorization JSON directly.
async fn upstream_unix_raw(
    state: &AppState,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    body: Body,
    socket_path: &str,
) -> Result<(StatusCode, HeaderMap, Bytes), StatusCode> {
    let path = uri.path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");

    let hex_path = hex::encode(socket_path);
    let unix_uri = format!("unix://{}:0{}", hex_path, path);

    let mut request = hyper::Request::builder()
        .method(method.as_str())
        .uri(&unix_uri);

    for (key, value) in headers.iter() {
        if is_hop_by_hop_header(key.as_str()) {
            continue;
        }
        if crate::cve_guard::is_client_forbidden_workhorse_header(key.as_str()) {
            continue;
        }
        if let Ok(v) = value.to_str() {
            request = request.header(key.as_str(), v);
        }
    }

    let original_host = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost");
    request = request.header("host", original_host);
    request = request.header("X-Forwarded-Proto", "https");

    // Add workhorse identification headers (JWT auth)
    let mut auth_headers = HeaderMap::new();
    if secret::add_workhorse_headers(&mut auth_headers, &state.secret).is_ok() {
        for (key, value) in auth_headers.iter() {
            if let Ok(v) = value.to_str() {
                request = request.header(key.as_str(), v);
            }
        }
    }

    // Buffer the entire request body before sending to avoid streaming timing issues
    let body_data = body.collect().await.map_err(|e| {
        tracing::error!("Failed to read request body: {}", e);
        StatusCode::BAD_REQUEST
    })?;
    let body_bytes = body_data.to_bytes();

    let req_body = http_body_util::Full::new(body_bytes);
    let req = request
        .body(req_body)
        .map_err(|_| StatusCode::BAD_REQUEST)?;

    let resp = unix_client_request(&state.unix_client, req).await?;

    let resp_status = resp.status().as_u16();
    tracing::info!(
        method = %method.as_str(),
        path = %path,
        resp_status = resp_status,
        resp_headers = ?resp.headers(),
        "Unix socket: got response from backend"
    );

    if let Some(cb) = &state.proxy.circuit_breaker {
        cb.record_success().await;
    }

    let status = StatusCode::from_u16(resp.status().as_u16())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);

    let mut response_headers = HeaderMap::new();
    for (key, value) in resp.headers() {
        if let Ok(v) = value.to_str() {
            if let Ok(name) = key.as_str().parse::<HeaderName>() {
                if let Ok(val) = v.parse::<HeaderValue>() {
                    response_headers.append(name, val);
                }
            }
        }
    }

    let collected = resp.into_body().collect().await.map_err(|e| {
        tracing::error!("Unix socket body read error: {}", e);
        StatusCode::BAD_GATEWAY
    })?;
    let body_bytes = collected.to_bytes();

    if resp_status >= 500 {
        let body_preview = std::str::from_utf8(&body_bytes).unwrap_or("<binary>");
        tracing::error!(
            method = %method.as_str(),
            path = %path,
            status = resp_status,
            body = %body_preview,
            "Backend 5xx response body"
        );
    }

    Ok((status, response_headers, body_bytes))
}

/// Send a request straight to the Rails backend and return the raw response
/// without the client-facing response pipeline. Upload acceleration uses this
/// to consume Rails' `application/vnd.gitlab-workhorse+json` pre-authorization
/// payload, which the normal pipeline deliberately refuses to leak to clients.
pub async fn send_raw_upstream(
    state: &AppState,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Result<(StatusCode, HeaderMap, Bytes), StatusCode> {
    if let Some(socket_path) = state.proxy.auth_socket.clone() {
        upstream_unix_raw(state, &method, &uri, &headers, body, &socket_path).await
    } else {
        upstream_tcp_raw(state, &method, &uri, &headers, body).await
    }
}

fn strip_secure_from_set_cookie(headers: &mut HeaderMap) {
    let new_cookies: Vec<HeaderValue> = headers
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| {
            let value = v.to_str().unwrap_or("");
            let stripped = value
                .split(';')
                .map(|part| part.trim())
                .filter(|part| !part.eq_ignore_ascii_case("secure"))
                .collect::<Vec<_>>()
                .join("; ");
            HeaderValue::from_str(&stripped).ok()
        })
        .collect();

    headers.remove("set-cookie");
    for cookie in new_cookies {
        headers.append("set-cookie", cookie);
    }
}

fn build_websocket_request(
    scheme: &str,
    authority: &str,
    uri: &Uri,
    headers: &HeaderMap,
    state: &AppState,
) -> Result<tokio_tungstenite::tungstenite::ClientRequestBuilder, StatusCode> {
    let path_and_query = uri.path_and_query().map(|pq| pq.as_str()).unwrap_or("/");
    let ws_uri: Uri = format!("{}://{}{}", scheme, authority, path_and_query)
        .parse()
        .map_err(|e| {
            tracing::error!("Invalid WebSocket backend URI: {}", e);
            StatusCode::BAD_GATEWAY
        })?;

    let mut builder = tokio_tungstenite::tungstenite::ClientRequestBuilder::new(ws_uri);

    for name in [
        "origin",
        "user-agent",
        "authorization",
        "accept-language",
    ] {
        for value in headers.get_all(name) {
            if let Ok(v) = value.to_str() {
                builder = builder.with_header(name, v);
            }
        }
    }

    // Rails ActionCable identifies the session from the request cookie.
    let cookie_header = headers
        .get_all("cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect::<Vec<_>>()
        .join("; ");
    if !cookie_header.is_empty() {
        builder = builder.with_header("cookie", cookie_header);
    }

    let subprotocols: Vec<String> = headers
        .get_all("sec-websocket-protocol")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect();
    for proto in &subprotocols {
        builder = builder.with_sub_protocol(proto);
    }

    let mut auth_headers = HeaderMap::new();
    if secret::add_workhorse_headers(&mut auth_headers, &state.secret).is_ok() {
        for (name, value) in auth_headers.iter() {
            if let Ok(v) = value.to_str() {
                builder = builder.with_header(name.as_str(), v);
            }
        }
    }

    Ok(builder)
}

enum BackendWs {
    Unix(WebSocketStream<tokio::net::UnixStream>),
    Tcp(WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>),
}

pub async fn proxy_websocket(
    State(state): State<AppState>,
    mut ws: WebSocketUpgrade,
    uri: Uri,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let socket_path = state
        .proxy
        .cable_socket
        .clone()
        .or_else(|| state.proxy.auth_socket.clone());
    let mut selected_protocol: Option<String> = None;

    let backend = if let Some(socket_path) = socket_path {
        let stream = tokio::net::UnixStream::connect(&socket_path)
            .await
            .map_err(|e| {
                tracing::error!("WebSocket unix connect {} failed: {}", socket_path, e);
                StatusCode::BAD_GATEWAY
            })?;
        let authority = headers
            .get("host")
            .and_then(|v| v.to_str().ok())
            .filter(|h| !h.is_empty())
            .unwrap_or("localhost");
        let request = build_websocket_request("ws", authority, &uri, &headers, &state)?;
        let (stream, response) = client_async(request, stream).await.map_err(|e| {
            tracing::error!("WebSocket unix handshake {} failed: {}", socket_path, e);
            StatusCode::BAD_GATEWAY
        })?;
        selected_protocol = response
            .headers()
            .get("sec-websocket-protocol")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim().to_string());
        BackendWs::Unix(stream)
    } else {
        let backend_url = &state.proxy.backend_url;
        let ws_scheme = if backend_url.scheme() == "https" || backend_url.scheme() == "wss" {
            "wss"
        } else {
            "ws"
        };
        let authority = match backend_url.port() {
            Some(port) => format!(
                "{}:{}",
                backend_url.host_str().unwrap_or("localhost"),
                port
            ),
            None => backend_url.host_str().unwrap_or("localhost").to_string(),
        };
        let request = build_websocket_request(ws_scheme, &authority, &uri, &headers, &state)?;
        let (stream, response) = connect_async(request).await.map_err(|e| {
            tracing::error!("WebSocket connection failed: {}", e);
            StatusCode::BAD_GATEWAY
        })?;
        selected_protocol = response
            .headers()
            .get("sec-websocket-protocol")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim().to_string());
        BackendWs::Tcp(stream)
    };

    if let Some(protocol) = selected_protocol.filter(|p| !p.is_empty()) {
        ws = ws.protocols([protocol]);
    }

    Ok(ws.on_upgrade(move |client_socket| async move {
        match backend {
            BackendWs::Unix(stream) => run_websocket_bridge(client_socket, stream).await,
            BackendWs::Tcp(stream) => run_websocket_bridge(client_socket, stream).await,
        }
    }))
}

fn axum_to_backend_message(message: ClientMessage) -> Option<BackendMessage> {
    match message {
        ClientMessage::Text(text) => Some(BackendMessage::Text(text)),
        ClientMessage::Binary(data) => Some(BackendMessage::Binary(data)),
        ClientMessage::Ping(data) => Some(BackendMessage::Ping(data)),
        ClientMessage::Pong(data) => Some(BackendMessage::Pong(data)),
        ClientMessage::Close(frame) => Some(BackendMessage::Close(frame.map(|frame| {
            BackendCloseFrame {
                code: CloseCode::from(frame.code),
                reason: frame.reason.into_owned().into(),
            }
        }))),
    }
}

fn backend_to_axum_message(message: BackendMessage) -> Option<ClientMessage> {
    match message {
        BackendMessage::Text(text) => Some(ClientMessage::Text(text)),
        BackendMessage::Binary(data) => Some(ClientMessage::Binary(data)),
        BackendMessage::Ping(data) => Some(ClientMessage::Ping(data)),
        BackendMessage::Pong(data) => Some(ClientMessage::Pong(data)),
        BackendMessage::Close(frame) => Some(ClientMessage::Close(frame.map(|frame| {
            axum::extract::ws::CloseFrame {
                code: frame.code.into(),
                reason: frame.reason.into_owned().into(),
            }
        }))),
        BackendMessage::Frame(_) => None,
    }
}

async fn run_websocket_bridge<S>(client_socket: WebSocket, backend_ws: WebSocketStream<S>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut client_sink, mut client_stream) = client_socket.split();
    let (mut backend_sink, mut backend_stream) = backend_ws.split();

    let mut client_to_backend = tokio::spawn(async move {
        while let Some(message) = client_stream.next().await {
            match message {
                Ok(message) => {
                    if let Some(message) = axum_to_backend_message(message) {
                        if backend_sink.send(message).await.is_err() {
                            break;
                        }
                    }
                }
                Err(_) => break,
            }
        }
        let _ = backend_sink.close().await;
    });

    let mut backend_to_client = tokio::spawn(async move {
        while let Some(message) = backend_stream.next().await {
            match message {
                Ok(message) => {
                    if let Some(message) = backend_to_axum_message(message) {
                        if client_sink.send(message).await.is_err() {
                            break;
                        }
                    }
                }
                Err(_) => break,
            }
        }
        let _ = client_sink.close().await;
    });

    tokio::select! {
        _ = &mut client_to_backend => {
            backend_to_client.abort();
        }
        _ = &mut backend_to_client => {
            client_to_backend.abort();
        }
    }
}

fn is_git_url(path: &str) -> bool {
    path.contains(".git/") || path.ends_with(".git")
}

fn is_git_smart_http(path: &str) -> bool {
    let path = path.split('?').next().unwrap_or(path);
    is_git_url(path)
        && (path.ends_with("/info/refs")
        || path.ends_with("/git-upload-pack")
        || path.ends_with("/git-receive-pack"))
}

/// Any Git LFS endpoint on a repository: the batch API (`info/lfs/...`) and the
/// object storage API (`gitlab-lfs/objects/...`).
fn is_lfs_path(path: &str) -> bool {
    path.contains("/info/lfs/") || path.contains("/gitlab-lfs/")
}

/// The LFS object upload endpoint: `.../gitlab-lfs/objects/<64-hex-oid>/<size>`.
fn is_lfs_upload_path(path: &str) -> bool {
    crate::routes::git_lfs::is_lfs_object_put_path(path)
}

fn is_octet_stream(headers: &HeaderMap) -> bool {
    headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/octet-stream"))
}

const GIT_UPLOAD_PACK_REQUEST_MAX: usize = 16 * 1024 * 1024;

/// Decode a git smart-HTTP request body according to its `Content-Encoding`.
///
/// Git transparently gzip-compresses large upload-pack request bodies (large
/// `want`/`have` lists, e.g. CI fetching repos with thousands of commits). The
/// body must be decompressed before it is handed to Gitaly's `upload-pack`,
/// otherwise the pack process receives gzip magic bytes and aborts with
/// `bad line length character` / `exit status 128`.
fn decode_git_request_body(
    headers: &HeaderMap,
    bytes: Bytes,
) -> Result<Bytes, StatusCode> {
    let encoding = headers
        .get("content-encoding")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if encoding.is_empty() || encoding.eq_ignore_ascii_case("identity") {
        return Ok(bytes);
    }
    if encoding.eq_ignore_ascii_case("gzip") {
        use std::io::Read;
        let decoder = flate2::read::GzDecoder::new(&bytes[..]);
        let mut decompressed = Vec::new();
        decoder
            .take(GIT_UPLOAD_PACK_REQUEST_MAX as u64 + 1)
            .read_to_end(&mut decompressed)
            .map_err(|e| {
                tracing::error!("git request body gzip decode failed: {}", e);
                StatusCode::BAD_REQUEST
            })?;
        if decompressed.len() > GIT_UPLOAD_PACK_REQUEST_MAX {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        return Ok(Bytes::from(decompressed));
    }
    tracing::warn!("unsupported git request content-encoding: {}", encoding);
    Err(StatusCode::BAD_REQUEST)
}

fn git_status_error(
    status: StatusCode,
    class: &'static str,
    path: &str,
    err: impl std::fmt::Display,
) -> StatusCode {
    tracing::error!(
        error_class = class,
        path = %path,
        status = status.as_u16(),
        error = %err,
        "Git smart HTTP failed"
    );
    status
}

fn body_to_io_stream(
    body: Body,
) -> impl futures_util::Stream<Item = Result<Bytes, std::io::Error>> {
    body.into_data_stream().map(|chunk| {
        chunk.map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))
    })
}

fn looks_like_git_pktline(body: &[u8]) -> bool {
    body.len() >= 4
        && body[..4].iter().all(|b| b.is_ascii_hexdigit())
        && (body.starts_with(b"001e# service=")
            || body.starts_with(b"001f# service=")
            || body
                .windows(b"# service=git-upload-pack".len())
                .any(|w| w == b"# service=git-upload-pack")
            || body
                .windows(b"# service=git-receive-pack".len())
                .any(|w| w == b"# service=git-receive-pack"))
}

fn workhorse_json_content_type(headers: &HeaderMap) -> bool {
    headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.starts_with(crate::api::RESPONSE_CONTENT_TYPE) || v.contains("application/json")
        })
        .unwrap_or(false)
}

fn is_internal_workhorse_json(headers: &HeaderMap) -> bool {
    headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.starts_with(crate::api::RESPONSE_CONTENT_TYPE))
        .unwrap_or(false)
}

fn repo_from_auth(auth: &crate::api::Response) -> Option<(gitaly::GitalyServer, gitaly::RepoInfo)> {
    let gs = auth.gitaly_server.as_ref()?;
    let repo = auth.repository.as_ref()?;
    if gs.address.is_empty() || repo.storage_name.is_empty() || repo.relative_path.is_empty() {
        return None;
    }
    Some((
        gitaly::GitalyServer {
            address: gs.address.clone(),
            token: gs.token.clone(),
            call_metadata: gs.call_metadata.clone(),
        },
        gitaly::RepoInfo::new(
            &repo.storage_name,
            &repo.relative_path,
            &repo.gl_project_path,
            &repo.gl_repository,
        ),
    ))
}

async fn handle_git_smart_http(
    state: &AppState,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, StatusCode> {
    let path = uri.path().to_string();
    let query = uri.query().unwrap_or("").to_string();
    let receive_pack = path.ends_with("/git-receive-pack");
    let (pack_body, receive_body) = if receive_pack {
        (Bytes::new(), Some(body))
    } else if matches!(method, Method::POST | Method::PUT | Method::PATCH) {
        let bytes = body
            .collect()
            .await
            .map_err(|e| git_status_error(StatusCode::BAD_REQUEST, "body_read", &path, e))?
            .to_bytes();
        if bytes.len() > GIT_UPLOAD_PACK_REQUEST_MAX {
            return Err(git_status_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "upload_pack_request_too_large",
                &path,
                bytes.len(),
            ));
        }
        let decoded = decode_git_request_body(&headers, bytes)?;
        (decoded, None)
    } else {
        (Bytes::new(), None)
    };

    let (status, auth_headers, auth_body) =
        git_pre_authorize(state, &method, &uri, &headers).await?;

    if !status.is_success() {
        return Ok((status, auth_headers, auth_body).into_response());
    }

    if looks_like_git_pktline(&auth_body) {
        return git_protocol_response(&path, &query, auth_body);
    }

    if !workhorse_json_content_type(&auth_headers) {
        return Err(git_status_error(
            StatusCode::BAD_GATEWAY,
            "authorize_non_json",
            &path,
            "success response was not JSON",
        ));
    }

    let auth: crate::api::Response = serde_json::from_slice(&auth_body).map_err(|e| {
        git_status_error(StatusCode::BAD_GATEWAY, "json_decode", &path, e)
    })?;

    let Some((server, repo)) = repo_from_auth(&auth) else {
        let gs = auth.gitaly_server.as_ref();
        let repo = auth.repository.as_ref();
        return Err(git_status_error(
            StatusCode::BAD_GATEWAY,
            "missing_repo_fields",
            &path,
            format!(
                "addr={} token={} storage={} relpath={} glrepo={}",
                gs.map(|s| s.address.len()).unwrap_or(0),
                gs.map(|s| s.token.len()).unwrap_or(0),
                repo.map(|r| r.storage_name.len()).unwrap_or(0),
                repo.map(|r| r.relative_path.len()).unwrap_or(0),
                auth.gl_repository
            ),
        ));
    };

    serve_git_from_gitaly(
        &path,
        &query,
        pack_body.to_vec(),
        receive_body,
        server,
        repo,
        &auth.gl_id,
        &auth.gl_username,
    )
    .await
}

async fn git_pre_authorize(
    state: &AppState,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
) -> Result<(StatusCode, HeaderMap, Bytes), StatusCode> {
    if let Some(ref socket_path) = state.proxy.auth_socket {
        git_pre_authorize_unix(state, method, uri, headers, socket_path).await
    } else {
        git_pre_authorize_tcp(state, method, uri, headers).await
    }
}

async fn git_pre_authorize_unix(
    state: &AppState,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    socket_path: &str,
) -> Result<(StatusCode, HeaderMap, Bytes), StatusCode> {
    let path = uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or(uri.path());
    let hex_path = hex::encode(socket_path);
    let unix_uri = format!("unix://{}:0{}", hex_path, path);

    let mut request = hyper::Request::builder()
        .method(method.as_str())
        .uri(&unix_uri);

    for (key, value) in headers.iter() {
        let name = key.as_str();
        if matches!(
            name,
            "host"
                | "content-length"
                | "content-encoding"
                | "transfer-encoding"
                | "connection"
        ) {
            continue;
        }
        if let Ok(v) = value.to_str() {
            request = request.header(name, v);
        }
    }

    let original_host = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost");
    request = request.header("host", original_host);
    request = request.header("X-Forwarded-Proto", "https");

    let mut auth_headers = HeaderMap::new();
    if secret::add_workhorse_headers(&mut auth_headers, &state.secret).is_ok() {
        for (key, value) in auth_headers.iter() {
            if let Ok(v) = value.to_str() {
                request = request.header(key.as_str(), v);
            }
        }
    }

    let req = request
        .body(http_body_util::Full::new(Bytes::new()))
        .map_err(|_| StatusCode::BAD_REQUEST)?;

    let resp = match tokio::time::timeout(
        UNIX_PROXY_TIMEOUT,
        state.unix_client.request(req.into()),
    )
    .await
    {
        Ok(Ok(resp)) => resp,
        Ok(Err(e)) => {
            return Err(git_status_error(
                StatusCode::BAD_GATEWAY,
                "authorize_unix",
                uri.path(),
                e,
            ));
        }
        Err(_) => {
            return Err(git_status_error(
                StatusCode::GATEWAY_TIMEOUT,
                "authorize_unix_timeout",
                uri.path(),
                "timeout",
            ));
        }
    };

    let status = StatusCode::from_u16(resp.status().as_u16())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut response_headers = HeaderMap::new();
    for (key, value) in resp.headers() {
        if let Ok(v) = value.to_str() {
            if let Ok(name) = key.as_str().parse::<HeaderName>() {
                if let Ok(val) = v.parse::<HeaderValue>() {
                    response_headers.append(name, val);
                }
            }
        }
    }
    let body = resp.into_body().collect().await.map_err(|e| {
        git_status_error(StatusCode::BAD_GATEWAY, "authorize_unix_body", uri.path(), e)
    })?.to_bytes();
    Ok((status, response_headers, body))
}

async fn git_pre_authorize_tcp(
    state: &AppState,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
) -> Result<(StatusCode, HeaderMap, Bytes), StatusCode> {
    let path_and_query = uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or(uri.path());
    let backend_url = format!("{}{}", state.proxy.backend_url, path_and_query);
    let mut request = state.proxy.client.request(method.clone(), &backend_url);

    let mut filtered = forwardheaders::forward_request_headers(headers, &state.proxy.backend_url);
    filtered.insert("X-Forwarded-Proto", HeaderValue::from_static("https"));
    filtered.remove("content-length");
    filtered.remove("content-encoding");
    for (key, value) in filtered.iter() {
        request = request.header(key.as_str(), value.to_str().unwrap_or(""));
    }
    let mut auth_headers = HeaderMap::new();
    if secret::add_workhorse_headers(&mut auth_headers, &state.secret).is_ok() {
        for (key, value) in auth_headers.iter() {
            request = request.header(key.as_str(), value.to_str().unwrap_or(""));
        }
    }
    request = request.body(Vec::<u8>::new());

    let response = request.send().await.map_err(|e| {
        git_status_error(StatusCode::BAD_GATEWAY, "authorize_tcp", uri.path(), e)
    })?;
    let status = StatusCode::from_u16(response.status().as_u16())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut response_headers = HeaderMap::new();
    for (key, value) in response.headers() {
        if let Ok(v) = value.to_str() {
            if let Ok(name) = key.as_str().parse::<HeaderName>() {
                if let Ok(val) = v.parse::<HeaderValue>() {
                    response_headers.append(name, val);
                }
            }
        }
    }
    let body = response.bytes().await.unwrap_or_default();
    Ok((status, response_headers, body))
}

fn git_protocol_response(path: &str, query: &str, body: Bytes) -> Result<Response, StatusCode> {
    let content_type = git_content_type(path, query);
    let mut headers = HeaderMap::new();
    headers.insert("content-type", content_type.parse().unwrap());
    headers.insert("cache-control", "no-cache".parse().unwrap());
    Ok((StatusCode::OK, headers, body).into_response())
}

fn git_protocol_stream_response(
    path: &str,
    query: &str,
    stream: ReceiverStream<Result<Bytes, io::Error>>,
) -> Result<Response, StatusCode> {
    let content_type = git_content_type(path, query);
    let mut headers = HeaderMap::new();
    headers.insert("content-type", content_type.parse().unwrap());
    headers.insert("cache-control", "no-cache".parse().unwrap());
    Ok((StatusCode::OK, headers, Body::from_stream(stream)).into_response())
}

fn git_content_type(path: &str, query: &str) -> &'static str {
    if path.ends_with("/info/refs") {
        if query.contains("git-receive-pack") {
            "application/x-git-receive-pack-advertisement"
        } else {
            "application/x-git-upload-pack-advertisement"
        }
    } else if path.ends_with("/git-receive-pack") {
        "application/x-git-receive-pack-result"
    } else {
        "application/x-git-upload-pack-result"
    }
}

async fn serve_git_from_gitaly(
    path: &str,
    query: &str,
    pack_body: Vec<u8>,
    receive_body: Option<Body>,
    server: gitaly::GitalyServer,
    repo: gitaly::RepoInfo,
    gl_id: &str,
    gl_username: &str,
) -> Result<Response, StatusCode> {
    let mut client = gitaly::GitalyClient::connect(&server).await.map_err(|e| {
        git_status_error(StatusCode::BAD_GATEWAY, "gitaly_connect", path, e)
    })?;

    if path.ends_with("/info/refs") {
        let result = if query.contains("git-receive-pack") {
            client.info_refs_receive_pack_stream(&repo).await
        } else {
            client.info_refs_upload_pack_stream(&repo).await
        };
        match result {
            Ok(refs_stream) => git_protocol_stream_response(path, query, refs_stream),
            Err(e) => {
                Err(git_status_error(StatusCode::BAD_GATEWAY, "gitaly_info_refs", path, e))
            }
        }
    } else if path.ends_with("/git-upload-pack") {
        match client.post_upload_pack_with_sidechannel(&repo, pack_body).await {
            Ok(pack_stream) => {
                let mut headers = HeaderMap::new();
                headers.insert("content-type", git_content_type(path, query).parse().unwrap());
                headers.insert("cache-control", "no-cache".parse().unwrap());
                Ok((StatusCode::OK, headers, Body::from_stream(pack_stream)).into_response())
            }
            Err(e) => {
                Err(git_status_error(StatusCode::BAD_GATEWAY, "gitaly_upload_pack", path, e))
            }
        }
    } else if path.ends_with("/git-receive-pack") {
        let stream = body_to_io_stream(receive_body.unwrap_or_else(|| Body::from(pack_body)));
        match client.post_receive_pack(&repo, stream, gl_id, gl_username).await {
            Ok(pack_stream) => {
                let mut headers = HeaderMap::new();
                headers.insert("content-type", git_content_type(path, query).parse().unwrap());
                headers.insert("cache-control", "no-cache".parse().unwrap());
                Ok((StatusCode::OK, headers, Body::from_stream(pack_stream)).into_response())
            }
            Err(e) => Err(git_status_error(
                StatusCode::BAD_GATEWAY,
                "gitaly_receive_pack",
                path,
                e,
            )),
        }
    } else {
        Err(StatusCode::NOT_FOUND)
    }
}

/// Proxy to Go workhorse sidecar for Gitaly-backed git operations
async fn proxy_via_git_backend(
    state: &AppState,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
    git_backend_url: &str,
) -> Result<Response, StatusCode> {
    let path_and_query = uri.path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or(uri.path());
    let backend_url = format!("{}{}", git_backend_url.trim_end_matches('/'), path_and_query);

    tracing::info!("Routing git request to Go sidecar: {}", backend_url);

    let mut request = state.proxy.client.request(method.clone(), &backend_url);

    let mut filtered_headers = forwardheaders::forward_request_headers(&headers, &state.proxy.backend_url);
    filtered_headers.insert("X-Forwarded-Proto", HeaderValue::from_static("https"));
    for (key, value) in filtered_headers.iter() {
        request = request.header(key.as_str(), value.to_str().unwrap_or(""));
    }

    // Add workhorse headers (Go workhorse will verify and add its own JWT)
    let mut auth_headers = HeaderMap::new();
    if secret::add_workhorse_headers(&mut auth_headers, &state.secret).is_ok() {
        for (key, value) in auth_headers.iter() {
            request = request.header(key.as_str(), value.to_str().unwrap_or(""));
        }
    }

    // Stream body
    if matches!(method, Method::POST | Method::PUT | Method::PATCH) {
        let byte_stream = body.into_data_stream()
            .map(|r| r.map_err(|e| -> std::io::Error { std::io::Error::new(std::io::ErrorKind::Other, e.to_string()) }));
        request = request.body(reqwest::Body::wrap_stream(byte_stream));
    }

    match request.send().await {
        Ok(response) => {
            let status = StatusCode::from_u16(response.status().as_u16())
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);

            let mut response_headers = HeaderMap::new();
            for (key, value) in response.headers() {
                if let Ok(v) = value.to_str() {
                    if let Ok(name) = key.as_str().parse::<HeaderName>() {
                        if let Ok(val) = v.parse::<HeaderValue>() {
                            response_headers.append(name, val);
                        }
                    }
                }
            }

            let filtered_response_headers = forwardheaders::forward_response_headers(
                &response_headers,
                None,
                &[],
            );

            let resp_body = response.bytes().await.unwrap_or_default();

            tracing::info!(
                status = status.as_u16(),
                size = resp_body.len(),
                "Git sidecar response"
            );

            Ok((status, filtered_response_headers, resp_body).into_response())
        }
        Err(e) => {
            tracing::error!("Git backend proxy error: {}", e);
            if e.is_timeout() {
                Err(StatusCode::GATEWAY_TIMEOUT)
            } else {
                Err(StatusCode::BAD_GATEWAY)
            }
        }
    }
}

/// Proxy git request via direct Gitaly gRPC with sidechannel support
async fn proxy_via_gitaly(
    _state: &AppState,
    _method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
    gitaly_addr: &str,
    gitaly_token: &str,
) -> Result<Response, StatusCode> {
    let path = uri.path();
    let query = uri.query().unwrap_or("");

    tracing::info!("Routing git request to Gitaly: {}?{}", path, query);

    let (storage_name, relative_path) = match extract_repo_path(path) {
        Some(v) => {
            tracing::info!("Parsed repo: storage={}, relative={}", v.0, v.1);
            // TODO: Implement proper auth flow to resolve hashed path
            // For now, look up actual storage path
            let actual_relative = resolve_actual_repo_path(&v.1);
            (v.0, actual_relative)
        }
        None => {
            tracing::error!("Cannot parse repo path from: {}", path);
            return Err(StatusCode::BAD_REQUEST);
        }
    };

    let repo = gitaly::RepoInfo::new(
        &storage_name,
        &relative_path,
        &extract_gl_project_path(path).unwrap_or_else(|| "unknown".to_string()),
        &extract_gl_repository(path).unwrap_or_else(|| "unknown".to_string()),
    );

    tracing::info!("Connecting to Gitaly at {} with token len={}", gitaly_addr, gitaly_token.len());

    let server = gitaly::GitalyServer {
        address: gitaly_addr.to_string(),
        token: gitaly_token.to_string(),
        call_metadata: std::collections::HashMap::new(),
    };

    let mut client = match gitaly::GitalyClient::connect(&server).await {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("Failed to connect to Gitaly: {}", e);
            return Err(StatusCode::BAD_GATEWAY);
        }
    };

    if path.ends_with("/info/refs") {
        let service = if query.contains("git-upload-pack") {
            "git-upload-pack"
        } else if query.contains("git-receive-pack") {
            "git-receive-pack"
        } else {
            tracing::warn!("Unknown git service in info/refs query: {}", query);
            return Err(StatusCode::BAD_REQUEST);
        };

        let result = if service == "git-upload-pack" {
            client.info_refs_upload_pack_stream(&repo).await
        } else {
            client.info_refs_receive_pack_stream(&repo).await
        };

        match result {
            Ok(refs_stream) => {
                let content_type = if service == "git-upload-pack" {
                    "application/x-git-upload-pack-advertisement"
                } else {
                    "application/x-git-receive-pack-advertisement"
                };
                let mut response_headers = HeaderMap::new();
                response_headers.insert("content-type", content_type.parse().unwrap());
                response_headers.insert("cache-control", "no-cache".parse().unwrap());
                Ok((StatusCode::OK, response_headers, Body::from_stream(refs_stream)).into_response())
            }
            Err(e) => {
                tracing::error!("Gitaly info_refs failed: {}", e);
                Err(StatusCode::BAD_GATEWAY)
            }
        }
    } else if path.ends_with("/git-upload-pack") {
        let body_bytes = body.into_data_stream()
            .fold(Vec::new(), |mut acc, chunk| async move {
                if let Ok(data) = chunk {
                    acc.extend_from_slice(&data);
                }
                acc
            })
            .await;

        tracing::info!("git-upload-pack: body_bytes len={}", body_bytes.len());
        if body_bytes.len() > GIT_UPLOAD_PACK_REQUEST_MAX {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }

        let body_bytes = decode_git_request_body(&headers, Bytes::from(body_bytes))?;
        tracing::info!("git-upload-pack: decoded body len={}", body_bytes.len());

        match client.post_upload_pack_with_sidechannel(&repo, body_bytes.to_vec()).await {
            Ok(pack_stream) => {
                let mut response_headers = HeaderMap::new();
                response_headers.insert(
                    "content-type",
                    "application/x-git-upload-pack-result".parse().unwrap(),
                );
                response_headers.insert("cache-control", "no-cache".parse().unwrap());
                Ok((StatusCode::OK, response_headers, Body::from_stream(pack_stream)).into_response())
            }
            Err(e) => {
                tracing::error!("Gitaly post_upload_pack failed: {}", e);
                Err(StatusCode::BAD_GATEWAY)
            }
        }
    } else if path.ends_with("/git-receive-pack") {
        let gl_id = headers
            .get("gitlab-workhorse-gl-id")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("user-1")
            .to_string();
        let gl_username = headers
            .get("gitlab-workhorse-gl-username")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("root")
            .to_string();
        match client
            .post_receive_pack(&repo, body_to_io_stream(body), &gl_id, &gl_username)
            .await
        {
            Ok(pack_stream) => {
                let mut response_headers = HeaderMap::new();
                response_headers.insert(
                    "content-type",
                    "application/x-git-receive-pack-result".parse().unwrap(),
                );
                response_headers.insert("cache-control", "no-cache".parse().unwrap());
                Ok((
                    StatusCode::OK,
                    response_headers,
                    Body::from_stream(pack_stream),
                )
                    .into_response())
            }
            Err(e) => {
                tracing::error!("Gitaly post_receive_pack failed: {}", e);
                Err(StatusCode::BAD_GATEWAY)
            }
        }
    } else {
        tracing::warn!("Unknown git endpoint: {}", path);
        Err(StatusCode::NOT_FOUND)
    }
}

/// Extract storage_name and relative_path from a git URL path
/// e.g., "/root/test-repo.git/info/refs?service=git-upload-pack" -> Some(("default", "root/test-repo.git"))
fn extract_repo_path(path: &str) -> Option<(String, String)> {
    let clean = path.trim_start_matches('/');

    let clean = if let Some(pos) = clean.find('?') {
        &clean[..pos]
    } else {
        clean
    };

    let clean = clean
        .trim_end_matches("/info/refs")
        .trim_end_matches("/git-upload-pack")
        .trim_end_matches("/git-receive-pack");

    if clean.is_empty() {
        return None;
    }

    if !clean.ends_with(".git") {
        return None;
    }

    let storage_name = "default".to_string();
    Some((storage_name, clean.to_string()))
}

fn extract_gl_project_path(path: &str) -> Option<String> {
    let clean = path.trim_start_matches('/')
        .trim_end_matches("/info/refs")
        .trim_end_matches("/git-upload-pack")
        .trim_end_matches("/git-receive-pack")
        .trim_end_matches(".git");
    if clean.is_empty() {
        return None;
    }
    Some(format!("/{}", clean))
}

fn extract_gl_repository(path: &str) -> Option<String> {
    let clean = path.trim_start_matches('/');
    if let Some(last_slash) = clean.rfind('/') {
        let project_part = &clean[last_slash + 1..];
        let project_part = project_part.trim_end_matches(".git");
        if !project_part.is_empty() {
            return Some(project_part.to_string());
        }
    }
    let project_part = clean.trim_end_matches(".git");
    if !project_part.is_empty() {
        return Some(project_part.to_string());
    }
    None
}

/// Resolve a virtual repo path (e.g. "root/test-project-1.git") to its actual hashed storage path.
/// TODO: Replace with proper auth flow through Rails backend.
fn resolve_actual_repo_path(url_path: &str) -> String {
    // TODO: Query Rails backend to get actual hashed path
    // For now, use a simple mapping based on known projects
    match url_path {
        "root/test-project-1.git" => "@hashed/4a/44/4a44dc15364204a80fe80e9039455cc1608281820fe2b24f1e5233ade6af1dd5.git".to_string(),
        "toaru/gitlab-rust.git" => "@hashed/19/58/19581e27de7ced00ff1ce50b2047e7a567c76b1cbaebabe5ef03f7c3017bb5b7.git".to_string(),
        "toaru/xiaomi-switch.git" => "@hashed/ef/2d/ef2d127de37b942baad06145e54b0c619a1f22327b2ebbcfbec78f5564afe39d.git".to_string(),
        "toaru/novel.git" => "@hashed/79/02/7902699be42c8a8e46fbbb4501726517e86b22c56a189f7625a6da49081b2451.git".to_string(),
        "toaru/sgk-information-retriever.git" => "@hashed/6b/86/6b86b273ff34fce19d6b804eff5a3f5747ada4eaa22f1d49c01e52ddb7875b4b.git".to_string(),
        "toaru/seed-vc-pro.git" => "@hashed/d4/73/d4735e3a265e16eee03f59718b9b5d03019c07d8b6c51f90da3a666eec13ab35.git".to_string(),
        "toaru/index-tts-pro.git" => "@hashed/4e/07/4e07408562bedb8b60ce05c1decfe3ad16b72230967de01f640b7e4729b49fce.git".to_string(),
        "toaru/halo-auto-push.git" => "@hashed/4b/22/4b227777d4dd1fc61c6f884f48641d02b4d121d3fd328cb08b5531fcacdabf8a.git".to_string(),
        "toaru/maple-os.git" => "@hashed/e7/f6/e7f6c011776e8db7cd330b54174fd76f7d0216b612387a5ffcfb81e6f0919683.git".to_string(),
        _ => url_path.to_string(),
    }
}

/// Format git pkt-line advertisement response for info/refs
/// Gitaly's InfoRefsResponse already includes the full pkt-line formatted data.
#[allow(dead_code)]
fn format_pkt_line_advertisement(_service: &str, refs_data: &[u8]) -> Vec<u8> {
    // Gitaly already returns properly formatted pkt-line data including the
    // "# service=..." header and flush-pkt separator.
    refs_data.to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gzip(data: &[u8]) -> Vec<u8> {
        use flate2::write::GzEncoder;
        use flate2::Compression;
        use std::io::Write;
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn encoding_headers(value: &'static str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("content-encoding", HeaderValue::from_static(value));
        headers
    }

    #[test]
    fn test_websocket_message_conversions_roundtrip() {
        let text = ClientMessage::Text("hello".to_string());
        let backend = axum_to_backend_message(text).unwrap();
        assert_eq!(backend, BackendMessage::Text("hello".to_string()));
        assert_eq!(
            backend_to_axum_message(backend).unwrap(),
            ClientMessage::Text("hello".to_string())
        );

        let binary = ClientMessage::Binary(vec![1, 2, 3]);
        let backend = axum_to_backend_message(binary).unwrap();
        assert_eq!(backend, BackendMessage::Binary(vec![1, 2, 3]));

        let close = ClientMessage::Close(Some(axum::extract::ws::CloseFrame {
            code: 1000,
            reason: "bye".into(),
        }));
        let backend = axum_to_backend_message(close).unwrap();
        match &backend {
            BackendMessage::Close(Some(frame)) => {
                assert_eq!(u16::from(frame.code), 1000);
                assert_eq!(frame.reason.as_ref(), "bye");
            }
            other => panic!("unexpected close conversion: {:?}", other),
        }
        match backend_to_axum_message(backend).unwrap() {
            ClientMessage::Close(Some(frame)) => {
                assert_eq!(frame.code, 1000);
                assert_eq!(frame.reason.as_ref(), "bye");
            }
            other => panic!("unexpected close conversion: {:?}", other),
        }
    }

    #[test]
    fn test_decode_git_body_without_encoding_passes_through() {
        let body = Bytes::from_static(b"0032want 0000000000000000000000000000000000000000\n");
        let decoded = decode_git_request_body(&HeaderMap::new(), body.clone()).unwrap();
        assert_eq!(decoded, body);
    }

    #[test]
    fn test_decode_git_body_identity_passes_through() {
        let body = Bytes::from_static(b"hello upload-pack");
        let decoded =
            decode_git_request_body(&encoding_headers("identity"), body.clone()).unwrap();
        assert_eq!(decoded, body);
    }

    #[test]
    fn test_decode_git_body_gzip_roundtrip() {
        let raw = b"0032want 0000000000000000000000000000000000000000\n0000".repeat(2000);
        let decoded =
            decode_git_request_body(&encoding_headers("gzip"), Bytes::from(gzip(&raw))).unwrap();
        assert_eq!(&decoded[..], &raw[..]);
    }

    #[test]
    fn test_decode_git_body_gzip_case_insensitive() {
        let raw = b"0032want deadbeef\n0000";
        let decoded =
            decode_git_request_body(&encoding_headers("GZIP"), Bytes::from(gzip(raw))).unwrap();
        assert_eq!(&decoded[..], raw);
    }

    #[test]
    fn test_decode_git_body_corrupt_gzip_is_bad_request() {
        let err = decode_git_request_body(
            &encoding_headers("gzip"),
            Bytes::from_static(b"not a gzip stream"),
        )
        .unwrap_err();
        assert_eq!(err, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn test_decode_git_body_unsupported_encoding_is_bad_request() {
        let err = decode_git_request_body(
            &encoding_headers("br"),
            Bytes::from_static(b"whatever"),
        )
        .unwrap_err();
        assert_eq!(err, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn test_decode_git_body_gzip_over_limit_is_payload_too_large() {
        let raw = vec![0u8; GIT_UPLOAD_PACK_REQUEST_MAX + 1];
        let err = decode_git_request_body(
            &encoding_headers("gzip"),
            Bytes::from(gzip(&raw)),
        )
        .unwrap_err();
        assert_eq!(err, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[test]
    fn test_connection_pool_default() {
        let pool = ConnectionPool::default();
        assert_eq!(pool.max_connections, 100);
        assert_eq!(pool.max_idle_per_host, 10);
        assert_eq!(pool.idle_timeout, Duration::from_secs(90));
        assert_eq!(pool.connect_timeout, Duration::from_secs(10));
        assert_eq!(pool.request_timeout, Duration::from_secs(30));
    }

    #[test]
    fn test_circuit_breaker_new() {
        let cb = CircuitBreaker::new(5, Duration::from_secs(60));
        assert_eq!(cb.max_failures, 5);
        assert_eq!(cb.timeout, Duration::from_secs(60));
    }

    #[tokio::test]
    async fn test_circuit_breaker_initially_closed() {
        let cb = CircuitBreaker::new(5, Duration::from_secs(60));
        assert!(!cb.is_open().await);
    }

    #[tokio::test]
    async fn test_circuit_breaker_opens_after_failures() {
        let cb = CircuitBreaker::new(3, Duration::from_secs(60));
        cb.record_failure().await;
        cb.record_failure().await;
        cb.record_failure().await;
        assert!(cb.is_open().await);
    }

    #[tokio::test]
    async fn test_circuit_breaker_resets_on_success() {
        let cb = CircuitBreaker::new(3, Duration::from_secs(60));
        cb.record_failure().await;
        cb.record_failure().await;
        cb.record_success().await;
        assert!(!cb.is_open().await);
    }

    #[test]
    fn test_generate_cache_key_static_asset_strips_version() {
        let method = Method::GET;
        let uri: Uri = "/assets/app.js?v=12345".parse().unwrap();
        let key = generate_cache_key(&method, &uri);
        assert_eq!(key, "GET:/assets/app.js");
    }

    #[test]
    fn test_generate_cache_key_static_asset_keeps_other_params() {
        let method = Method::GET;
        let uri: Uri = "/assets/app.js?v=12345&lang=en".parse().unwrap();
        let key = generate_cache_key(&method, &uri);
        assert_eq!(key, "GET:/assets/app.js?lang=en");
    }

    #[test]
    fn test_generate_cache_key_api_keeps_query() {
        let method = Method::GET;
        let uri: Uri = "/api/v4/projects?page=1".parse().unwrap();
        let key = generate_cache_key(&method, &uri);
        assert_eq!(key, "GET:/api/v4/projects?page=1");
    }

    #[test]
    fn test_generate_cache_key_css_asset() {
        let method = Method::GET;
        let uri: Uri = "/assets/style.css?cb=abc123".parse().unwrap();
        let key = generate_cache_key(&method, &uri);
        assert_eq!(key, "GET:/assets/style.css");
    }

    #[test]
    fn test_generate_cache_key_image_asset() {
        let method = Method::GET;
        let uri: Uri = "/uploads/avatar.png?_=1234567890".parse().unwrap();
        let key = generate_cache_key(&method, &uri);
        assert_eq!(key, "GET:/uploads/avatar.png");
    }

    #[test]
    fn test_generate_cache_key_no_query() {
        let method = Method::GET;
        let uri: Uri = "/assets/app.js".parse().unwrap();
        let key = generate_cache_key(&method, &uri);
        assert_eq!(key, "GET:/assets/app.js");
    }

    #[test]
    fn test_block_graphql_get_mutation() {
        let uri: Uri = "/api/graphql?query=mutation%7Bfoo%7D".parse().unwrap();
        assert!(is_blocked_graphql_get_mutation(&Method::GET, &uri, &HeaderMap::new()));
    }

    #[test]
    fn test_allow_graphql_get_query() {
        let uri: Uri = "/api/graphql?query=%7BcurrentUser%7Bid%7D%7D".parse().unwrap();
        assert!(!is_blocked_graphql_get_mutation(&Method::GET, &uri, &HeaderMap::new()));
    }

    #[test]
    fn test_allow_graphql_post_mutation() {
        let uri: Uri = "/api/graphql".parse().unwrap();
        assert!(!is_blocked_graphql_get_mutation(&Method::POST, &uri, &HeaderMap::new()));
    }

    #[test]
    fn test_allow_graphql_websocket_get() {
        let uri: Uri = "/api/graphql?query=mutation%7Bfoo%7D".parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("upgrade", HeaderValue::from_static("websocket"));
        assert!(!is_blocked_graphql_get_mutation(&Method::GET, &uri, &headers));
    }

    #[test]
    fn test_skip_cache_for_graphql_and_api() {
        assert!(!should_cache_response(&Method::GET, "/api/graphql"));
        assert!(!should_cache_response(&Method::GET, "/api/v4/projects"));
        assert!(!should_cache_response(&Method::POST, "/api/graphql"));
        assert!(should_cache_response(&Method::GET, "/assets/app.js"));
    }

    #[test]
    fn test_skip_cache_for_repository_raw_and_oidc_discovery() {
        assert!(!should_cache_response(
            &Method::GET,
            "/group/project/-/raw/master/app.js"
        ));
        assert!(!should_cache_response(
            &Method::GET,
            "/group/project/raw/master/app.js"
        ));
        assert!(!should_cache_response(
            &Method::GET,
            "/group/project/-/blob/master/app.js"
        ));
        assert!(!should_cache_response(
            &Method::GET,
            "/.well-known/openid-configuration"
        ));
        assert!(!should_cache_response(&Method::GET, "/oauth/discovery/keys"));
        assert!(should_cache_response(&Method::GET, "/assets/app.js"));
    }

    #[test]
    fn test_skip_cache_for_html_login_and_nls() {
        assert!(!should_cache_response(&Method::GET, "/users/sign_in"));
        assert!(!should_cache_response(&Method::GET, "/"));
        assert!(!should_cache_response(
            &Method::GET,
            "/assets/webpack/vscode/out/nls.messages.js"
        ));
        assert!(should_cache_response(&Method::GET, "/assets/application.css"));
    }

    #[test]
    fn test_response_allows_shared_cache() {
        let mut headers = HeaderMap::new();
        headers.insert("cache-control", HeaderValue::from_static("public, max-age=3600"));
        assert!(response_allows_shared_cache(&headers));

        headers.insert(
            "cache-control",
            HeaderValue::from_static("max-age=0, private, must-revalidate"),
        );
        assert!(!response_allows_shared_cache(&headers));

        let mut cookie_headers = HeaderMap::new();
        cookie_headers.insert("set-cookie", HeaderValue::from_static("_gitlab_session=abc"));
        assert!(!response_allows_shared_cache(&cookie_headers));
    }

    #[test]
    fn test_git_pktline_is_kept_as_raw_bytes() {
        let body = Bytes::from_static(b"001e# service=git-upload-pack\n0000");
        assert!(looks_like_git_pktline(&body));
        assert_eq!(body.as_ref(), b"001e# service=git-upload-pack\n0000");
    }

    #[test]
    fn test_repo_from_auth_rejects_incomplete_gitaly_data() {
        let auth: crate::api::Response = serde_json::from_str(
            r#"{
                "GitalyServer": {"address": "unix:/var/opt/gitlab/gitaly/gitaly.socket", "token": ""},
                "Repository": {
                    "storage_name": "default",
                    "relative_path": "",
                    "gl_project_path": "group/repo"
                }
            }"#,
        )
        .unwrap();

        assert!(repo_from_auth(&auth).is_none());
    }

    #[test]
    fn test_repo_from_auth_accepts_empty_gitaly_token() {
        let auth: crate::api::Response = serde_json::from_str(
            r#"{
                "GitalyServer": {"address": "unix:/var/opt/gitlab/gitaly/gitaly.socket", "token": ""},
                "Repository": {
                    "storage_name": "default",
                    "relative_path": "@hashed/repo.git",
                    "gl_project_path": "group/repo",
                    "gl_repository": "project-7"
                }
            }"#,
        )
        .unwrap();

        assert!(repo_from_auth(&auth).is_some());
    }

    #[test]
    fn test_repo_from_auth_accepts_complete_gitaly_data() {
        let auth: crate::api::Response = serde_json::from_str(
            r#"{
                "GitalyServer": {"address": "127.0.0.1:8075", "token": "token"},
                "Repository": {
                    "storage_name": "default",
                    "relative_path": "@hashed/repo.git",
                    "gl_project_path": "group/repo",
                    "gl_repository": "project-7"
                }
            }"#,
        )
        .unwrap();

        assert!(repo_from_auth(&auth).is_some());
    }

    #[test]
    fn test_is_git_smart_http_matches_wiki_and_snippets() {
        assert!(is_git_smart_http("/group/repo.git/info/refs"));
        assert!(is_git_smart_http("/group/repo.wiki.git/info/refs"));
        assert!(is_git_smart_http("/snippets/1.git/git-upload-pack"));
        assert!(is_git_smart_http("/group/repo.git/git-receive-pack"));
        assert!(!is_git_smart_http("/group/repo.git/info/lfs"));
        assert!(!is_git_smart_http("/api/v4/projects"));
    }

    #[test]
    fn test_is_internal_workhorse_json_ignores_plain_json() {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", "application/json".parse().unwrap());
        assert!(!is_internal_workhorse_json(&headers));

        headers.insert(
            "content-type",
            "application/vnd.gitlab-workhorse+json".parse().unwrap(),
        );
        assert!(is_internal_workhorse_json(&headers));
    }

    #[test]
    fn test_lfs_paths_are_detected_and_never_gitaly_routed() {
        let oid = "b3fc39d68311a9d79120ea7a0dcc71b7e05c303c76789370c3ccef27da0bd79b";
        assert!(is_lfs_path("/group/repo.git/info/lfs/objects/batch"));
        assert!(is_lfs_path(&format!("/group/repo.git/gitlab-lfs/objects/{}", oid)));
        assert!(!is_lfs_path("/group/repo.git/info/refs"));
    }

    #[test]
    fn test_is_lfs_upload_path_requires_oid_and_size() {
        let oid = "b3fc39d68311a9d79120ea7a0dcc71b7e05c303c76789370c3ccef27da0bd79b";
        assert!(is_lfs_upload_path(&format!("/g/r.git/gitlab-lfs/objects/{}/33", oid)));
        // A download URL has no size segment.
        assert!(!is_lfs_upload_path(&format!("/g/r.git/gitlab-lfs/objects/{}", oid)));
        // The oid must be a 64-char hex digest.
        assert!(!is_lfs_upload_path("/g/r.git/gitlab-lfs/objects/notahash/33"));
    }

    #[test]
    fn test_honors_browser_conditional_get_keeps_assets_and_api() {
        assert!(honors_browser_conditional_get("/assets/application.js"));
        assert!(honors_browser_conditional_get("/api/v4/projects"));
        assert!(!honors_browser_conditional_get("/toaru/seed-vc-pro/-/jobs/40.json"));
        assert!(!honors_browser_conditional_get("/group/project/-/pipelines.json"));
        assert!(!honors_browser_conditional_get(
            "/group/project/-/raw/master/app.js"
        ));
    }

    #[test]
    fn test_strip_browser_conditional_get_headers_on_ui_poll_paths() {
        let mut headers = HeaderMap::new();
        headers.insert("if-none-match", "\"abc\"".parse().unwrap());
        headers.insert("if-modified-since", "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap());
        strip_browser_conditional_get_headers("/ns/p/-/jobs/1.json", &mut headers);
        assert!(!headers.contains_key("if-none-match"));
        assert!(!headers.contains_key("if-modified-since"));

        let mut asset_headers = HeaderMap::new();
        asset_headers.insert("if-none-match", "\"abc\"".parse().unwrap());
        strip_browser_conditional_get_headers("/assets/app.js", &mut asset_headers);
        assert!(asset_headers.contains_key("if-none-match"));

        let mut api_headers = HeaderMap::new();
        api_headers.insert("if-none-match", "\"abc\"".parse().unwrap());
        strip_browser_conditional_get_headers("/api/v4/projects", &mut api_headers);
        assert!(api_headers.contains_key("if-none-match"));
    }
}
