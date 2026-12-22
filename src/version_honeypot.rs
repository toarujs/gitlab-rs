//! Public version masking and admin-only real version access.
//!
//! Every public surface must present the same decoy version. The real version is
//! intentionally unavailable through identity-dependent behavior on public
//! endpoints; administrators retrieve it from a dedicated authenticated route.

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use http_body_util::BodyExt;
use serde::Serialize;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::hotpath::auth::{resolve_identity, AuthError, Identity};
use crate::state::{AppState, HealthResponse, VersionResponse};

pub const DECOY_VERSION: &str = "9.5.0";
pub const DECOY_REVISION: &str = "6f7d3b2a1c9e8f4d0b6a5c3e2f1d9a8b7c6d5e4f";
pub const DECOY_BUILD_TIME: &str = "2026-09-01T00:00:00Z";
pub const ADMIN_VERSION_PATH: &str = "/api/v4/admin/gitlab_rs/version";
pub const CLIENT_ADDR_HEADER: &str = "x-gitlab-rs-remote-addr";

const WINDOW: Duration = Duration::from_secs(15 * 60);
const MAX_KEYS: usize = 4096;
const IMMEDIATE_WINDOW: Duration = Duration::from_secs(60);
const MAX_IMMEDIATE_KEYS: usize = 4096;
const MAX_TRACKED_FINGERPRINTS: usize = 16;
const VERSION_IDENTIFIERS: &[&str] = &[
    "VERSION",
    "REVISION",
    "GITLAB_KAS_VERSION",
    "GITLAB_WORKHORSE_VERSION",
    "GITLAB_PAGES_VERSION",
    "GITLAB_SHELL_VERSION",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionSurface {
    WorkhorseVersion,
    WorkhorseHealth,
    ApiVersion,
    ApiMetadata,
    GraphqlMetadata,
    HelpVersion,
    Html,
    Javascript,
    Other,
}

impl VersionSurface {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WorkhorseVersion => "workhorse_version",
            Self::WorkhorseHealth => "workhorse_health",
            Self::ApiVersion => "api_version",
            Self::ApiMetadata => "api_metadata",
            Self::GraphqlMetadata => "graphql_metadata",
            Self::HelpVersion => "help_version",
            Self::Html => "html",
            Self::Javascript => "javascript",
            Self::Other => "other",
        }
    }
}

#[derive(Debug, Clone)]
pub struct RealVersion {
    pub gitlab_version: String,
    pub gitlab_revision: String,
    pub kas_version: Option<String>,
    pub workhorse_version: String,
    pub workhorse_git_sha: String,
    pub build_time: String,
}

impl RealVersion {
    pub fn load() -> Self {
        let files = read_version_files();
        Self {
            gitlab_version: files
                .get("VERSION")
                .cloned()
                .unwrap_or_else(|| "unknown".to_string()),
            gitlab_revision: files
                .get("REVISION")
                .cloned()
                .unwrap_or_else(|| "unknown".to_string()),
            kas_version: files.get("GITLAB_KAS_VERSION").cloned(),
            workhorse_version: env!("CARGO_PKG_VERSION").to_string(),
            workhorse_git_sha: env!("GITLAB_RS_GIT_SHA").to_string(),
            build_time: option_env!("GITLAB_RS_BUILD_TIME")
                .unwrap_or("unknown")
                .to_string(),
        }
    }

    fn sensitive_values(&self) -> Vec<String> {
        let mut values = vec![
            self.gitlab_version.clone(),
            self.gitlab_revision.clone(),
            self.workhorse_git_sha.clone(),
        ];
        if let Some(v) = &self.kas_version {
            values.push(v.clone());
        }
        values.sort_by_key(|v| std::cmp::Reverse(v.len()));
        values.retain(|v| !v.is_empty() && v != "unknown");
        values
    }
}

#[derive(Debug, Clone)]
pub struct VersionHoneypot {
    real: Arc<RealVersion>,
    telemetry: Arc<Mutex<Telemetry>>,
    observation_only: bool,
}

#[derive(Debug, Clone)]
struct FingerprintWindow {
    observations: VecDeque<(Instant, String)>,
}

impl VersionHoneypot {
    pub fn new() -> Self {
        Self {
            real: Arc::new(RealVersion::load()),
            telemetry: Arc::new(Mutex::new(Telemetry::default())),
            observation_only: std::env::var("GITLAB_RS_ALERT_MODE")
                .map(|v| !v.eq_ignore_ascii_case("enforce"))
                .unwrap_or(true),
        }
    }

    pub fn real_version(&self) -> &RealVersion {
        &self.real
    }

    pub fn record_admin_view(
        &self,
        state: &AppState,
        headers: &HeaderMap,
        identity: Option<&Identity>,
        allowed: bool,
    ) {
        let remote_addr = headers
            .get(CLIENT_ADDR_HEADER)
            .and_then(|v| v.to_str().ok());
        let user_id = identity.and_then(|value| value.user_id);
        let admin = identity.map(|value| value.admin).unwrap_or(false);
        let client_key = client_key(headers, remote_addr);
        let fingerprint = client_fingerprint(headers);
        if allowed {
            tracing::info!(
                event = "admin_version_view",
                path = ADMIN_VERSION_PATH,
                user_id = user_id,
                admin = admin,
                client_key = %client_key,
                client_fingerprint = %fingerprint,
                "Administrator viewed real instance version"
            );
        } else {
            tracing::warn!(
                event = "admin_version_denied",
                path = ADMIN_VERSION_PATH,
                user_id = user_id,
                admin = admin,
                client_key = %client_key,
                client_fingerprint = %fingerprint,
                "Administrator version endpoint denied"
            );
        }
        state.metrics.record_version_probe("admin_version");
    }

    pub async fn record_request(
        &self,
        state: &AppState,
        surface: VersionSurface,
        path: &str,
        headers: &HeaderMap,
    ) {
        if !should_monitor(surface, path) {
            return;
        }
        let remote_addr = headers
            .get(CLIENT_ADDR_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let (identity, invalid_credential) = match resolve_identity(
            headers,
            None,
            state.hotpath.redis_url.as_deref(),
            state.hotpath.database_url.as_deref().unwrap_or(""),
        )
        .await
        {
            Ok(identity) => (identity, false),
            Err(AuthError::Unauthorized) => (Identity::anonymous(), true),
            Err(AuthError::Fallback { .. }) => (Identity::anonymous(), false),
        };
        self.record_probe_with_credential(
            surface,
            path,
            headers,
            remote_addr.as_deref(),
            &identity,
            invalid_credential,
        );
        state.metrics.record_version_probe(surface.as_str());
    }

    fn record_probe_with_credential(
        &self,
        surface: VersionSurface,
        path: &str,
        headers: &HeaderMap,
        remote_addr: Option<&str>,
        identity: &Identity,
        invalid_credential: bool,
    ) {
        if !should_monitor(surface, path) {
            return;
        }
        let client_key = client_key(headers, remote_addr);
        let fingerprint = client_fingerprint(headers);
        let whitelisted = is_trusted_client(headers, remote_addr, identity);
        let now = Instant::now();

        let mut telemetry = match self.telemetry.lock() {
            Ok(guard) => guard,
            Err(_) => return,
        };
        let immediate = telemetry.immediate_reasons(
            now,
            surface,
            path,
            &client_key,
            &fingerprint,
            headers,
            remote_addr,
            invalid_credential,
        );
        telemetry.record(
            now,
            surface,
            path,
            &client_key,
            &fingerprint,
            identity,
            whitelisted,
        );

        if !whitelisted && !immediate.is_empty() {
            let mode = self.alert_mode();
            tracing::warn!(
                event = "version_probe_anomaly",
                mode = mode,
                surface = surface.as_str(),
                path = path,
                client_key = %client_key,
                client_fingerprint = %fingerprint,
                user_id = identity.user_id,
                external = identity.external,
                anomaly_count = immediate.len(),
                "Version probe anomaly detected"
            );
        }

        if whitelisted {
            tracing::info!(
                event = "version_probe_whitelisted",
                surface = surface.as_str(),
                path = path,
                client_key = %client_key,
                user_id = identity.user_id,
                admin = identity.admin,
                "Whitelisted version probe observed"
            );
        }
    }

    pub fn enforce_mode(&self) -> bool {
        !self.observation_only
    }

    fn alert_mode(&self) -> &'static str {
        if self.observation_only {
            "observe"
        } else {
            "enforce"
        }
    }
}

pub async fn record_probe(
    state: &AppState,
    surface: VersionSurface,
    path: &str,
    headers: &HeaderMap,
) {
    state
        .version_honeypot
        .record_request(state, surface, path, headers)
        .await;
}

pub fn effective_alert_mode(state: &AppState) -> &'static str {
    if state.version_honeypot.enforce_mode() {
        "enforce"
    } else {
        "observe"
    }
}

pub async fn public_health(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Json<HealthResponse> {
    record_probe(&state, VersionSurface::WorkhorseHealth, "/health", &headers).await;
    Json(health_response())
}

pub async fn public_version(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Json<VersionResponse> {
    record_probe(
        &state,
        VersionSurface::WorkhorseVersion,
        "/version",
        &headers,
    )
    .await;
    Json(version_response())
}

pub fn health_response() -> HealthResponse {
    HealthResponse {
        status: "ok".to_string(),
        version: DECOY_VERSION.to_string(),
        git_sha: DECOY_REVISION.to_string(),
        build_time: DECOY_BUILD_TIME.to_string(),
    }
}

pub fn version_response() -> VersionResponse {
    VersionResponse {
        version: DECOY_VERSION.to_string(),
        git_sha: DECOY_REVISION.to_string(),
        build_time: DECOY_BUILD_TIME.to_string(),
    }
}

impl Default for VersionHoneypot {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Default)]
struct Telemetry {
    aggregate: HashMap<String, VecDeque<Instant>>,
    immediate: HashMap<String, VecDeque<Instant>>,
    fingerprints: HashMap<String, FingerprintWindow>,
    last_aggregate_log: HashMap<String, Instant>,
}

impl Telemetry {
    fn record(
        &mut self,
        now: Instant,
        surface: VersionSurface,
        path: &str,
        client_key: &str,
        fingerprint: &str,
        identity: &Identity,
        whitelisted: bool,
    ) {
        let identity_key = identity
            .user_id
            .map(|id| format!("user:{id}"))
            .unwrap_or_else(|| "anonymous".to_string());
        // Keep the aggregation key low-cardinality while retaining every
        // requested dimension. Hash the free-form fingerprint and path so a
        // hostile client cannot inflate the in-memory map with random values.
        let fingerprint_key = sha256_hex(fingerprint);
        let path_key = sha256_hex(path);
        let key = format!(
            "{client_key}|{identity_key}|{}|{}",
            &fingerprint_key[..16],
            &path_key[..16]
        );
        if !self.aggregate.contains_key(&key) && self.aggregate.len() >= MAX_KEYS {
            return;
        }
        let entries = self.aggregate.entry(key.clone()).or_default();
        entries.push_back(now);
        prune(entries, now, WINDOW);
        let should_log = entries.len() >= 10
            && self
                .last_aggregate_log
                .get(&key)
                .map(|last| now.duration_since(*last) >= Duration::from_secs(300))
                .unwrap_or(true);
        if should_log {
            self.last_aggregate_log.insert(key, now);
            tracing::info!(
                event = "version_probe_aggregate",
                mode = if whitelisted { "whitelisted" } else { "observed" },
                whitelisted = whitelisted,
                surface = surface.as_str(),
                path = path,
                client_key = client_key,
                user_id = identity.user_id,
                authenticated = identity.logged_in(),
                client_fingerprint = %fingerprint_key[..16],
                window_seconds = WINDOW.as_secs(),
                count = entries.len(),
                "Version probe aggregate"
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn immediate_reasons(
        &mut self,
        now: Instant,
        surface: VersionSurface,
        path: &str,
        client_key: &str,
        fingerprint: &str,
        headers: &HeaderMap,
        remote_addr: Option<&str>,
        invalid_credential: bool,
    ) -> Vec<&'static str> {
        let mut reasons = Vec::new();
        let ip = remote_addr.unwrap_or("unknown");
        let user_agent = header_text(headers, "user-agent");
        let browser_like = user_agent.to_ascii_lowercase();
        if is_probe_path(path)
            && (browser_like.contains("mozilla/")
                || browser_like.contains("chrome/")
                || browser_like.contains("safari/"))
        {
            reasons.push("browser_version_probe");
        }

        // Repeated version and metadata probes in a short window.
        if matches!(
            surface,
            VersionSurface::WorkhorseVersion
                | VersionSurface::WorkhorseHealth
                | VersionSurface::ApiVersion
                | VersionSurface::ApiMetadata
                | VersionSurface::GraphqlMetadata
                | VersionSurface::HelpVersion
        ) {
            let key = format!("surface|{client_key}");
            if self.bump_immediate(&key, now) >= 6 {
                reasons.push("short_window_enumeration");
            }
        }

        // A burst of distinct client fingerprints from one network address is
        // anomalous; repeated requests from a single client are expected.
        let key = format!("ip-fingerprints|{ip}");
        if !is_healthcheck_user_agent(&user_agent)
            && (self.fingerprints.contains_key(&key)
                || self.fingerprints.len() < MAX_IMMEDIATE_KEYS)
        {
            let window = self
                .fingerprints
                .entry(key)
                .or_insert_with(|| FingerprintWindow {
                    observations: VecDeque::new(),
                });
            window
                .observations
                .push_back((now, fingerprint.to_string()));
            prune_fingerprints(window, now);
            let distinct: HashSet<&str> = window
                .observations
                .iter()
                .map(|(_, fingerprint)| fingerprint.as_str())
                .collect();
            if distinct.len() >= 3 {
                reasons.push("fingerprint_rotation");
            }
        }

        // Invalid or revoked credentials are especially interesting when they
        // are followed by version probes.
        if invalid_credential {
            reasons.push("invalid_or_revoked_credential");
        }

        reasons
    }

    fn bump_immediate(&mut self, key: &str, now: Instant) -> usize {
        if !self.immediate.contains_key(key) && self.immediate.len() >= MAX_IMMEDIATE_KEYS {
            return 0;
        }
        let entries = self.immediate.entry(key.to_string()).or_default();
        entries.push_back(now);
        prune(entries, now, IMMEDIATE_WINDOW);
        entries.len()
    }
}

fn prune(entries: &mut VecDeque<Instant>, now: Instant, window: Duration) {
    let cutoff = now.checked_sub(window).unwrap_or(now);
    while entries.front().is_some_and(|seen| *seen < cutoff) {
        entries.pop_front();
    }
}

fn prune_fingerprints(window: &mut FingerprintWindow, now: Instant) {
    let cutoff = now.checked_sub(IMMEDIATE_WINDOW).unwrap_or(now);
    while window
        .observations
        .front()
        .is_some_and(|(seen, _)| *seen < cutoff)
    {
        window.observations.pop_front();
    }
    while window.observations.len() > MAX_TRACKED_FINGERPRINTS {
        window.observations.pop_front();
    }
}

fn header_text<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

fn client_key(headers: &HeaderMap, remote_addr: Option<&str>) -> String {
    // Prefer the socket peer address stored by middleware. Forwarded headers
    // are client-controlled and are only a fallback for deployments that do
    // not provide a direct peer address.
    let raw = remote_addr
        .filter(|v| !v.is_empty())
        .or_else(|| headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()))
        .or_else(|| headers.get("x-real-ip").and_then(|v| v.to_str().ok()))
        .unwrap_or("unknown");
    let first = raw.split(',').next().unwrap_or(raw).trim();
    if first.is_empty() {
        "unknown".to_string()
    } else {
        first.to_string()
    }
}

fn client_fingerprint(headers: &HeaderMap) -> String {
    let ua = header_text(headers, "user-agent");
    let lang = header_text(headers, "accept-language");
    format!("{ua}|{lang}")
}

fn is_healthcheck_user_agent(user_agent: &str) -> bool {
    let ua = user_agent.to_ascii_lowercase();
    ua.contains("gitlab-healthcheck") || ua.contains("kube-probe") || ua.contains("blackbox")
}

fn is_trusted_client(headers: &HeaderMap, remote_addr: Option<&str>, identity: &Identity) -> bool {
    if identity.admin {
        return true;
    }
    let ua = header_text(headers, "user-agent").to_ascii_lowercase();
    if ua.contains("gitlab-healthcheck") || ua.contains("monitor") || ua.contains("prometheus") {
        return true;
    }
    let ip = remote_addr.unwrap_or("");
    ip.starts_with("127.") || ip == "::1"
}

fn should_monitor(surface: VersionSurface, path: &str) -> bool {
    matches!(
        surface,
        VersionSurface::WorkhorseVersion
            | VersionSurface::WorkhorseHealth
            | VersionSurface::ApiVersion
            | VersionSurface::ApiMetadata
            | VersionSurface::GraphqlMetadata
            | VersionSurface::HelpVersion
    ) || is_probe_path(path)
}

fn should_inspect_response(surface: VersionSurface, path: &str, content_type: &str) -> bool {
    match surface {
        VersionSurface::WorkhorseVersion
        | VersionSurface::WorkhorseHealth
        | VersionSurface::ApiVersion
        | VersionSurface::ApiMetadata
        | VersionSurface::GraphqlMetadata
        | VersionSurface::HelpVersion => true,
        VersionSurface::Html | VersionSurface::Javascript => is_probe_path(path),
        VersionSurface::Other => is_probe_path(path) && content_type.contains("application/json"),
    }
}

fn sha256_hex(value: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(value.as_bytes()))
}

fn is_probe_path(path: &str) -> bool {
    matches!(
        path,
        "/version" | "/health" | "/api/v4/version" | "/api/v4/metadata" | "/-/health"
    ) || path.contains("metadata")
        || path.ends_with("/version")
        || path.contains("graphql")
}

fn read_version_files() -> HashMap<String, String> {
    let mut result = HashMap::new();
    for name in VERSION_IDENTIFIERS {
        for root in [
            "/opt/gitlab/embedded/service/gitlab-rails",
            "/var/opt/gitlab/gitlab-rails",
        ] {
            let path = format!("{root}/{name}");
            if let Ok(value) = std::fs::read_to_string(&path) {
                let value = value.trim().to_string();
                if !value.is_empty() {
                    result.insert((*name).to_string(), value);
                    break;
                }
            }
        }
    }
    result
}

pub fn surface_for_path(method: &Method, path: &str, content_type: &str) -> VersionSurface {
    if path == "/version" {
        return VersionSurface::WorkhorseVersion;
    }
    if path.starts_with("/api/") && path.ends_with("/version") {
        return VersionSurface::ApiVersion;
    }
    if path == ADMIN_VERSION_PATH {
        return VersionSurface::Other;
    }
    if path == "/health" {
        return VersionSurface::WorkhorseHealth;
    }
    if path.ends_with("/api/v4/metadata") || path.ends_with("/api/v4/version") {
        return if path.ends_with("/metadata") {
            VersionSurface::ApiMetadata
        } else {
            VersionSurface::ApiVersion
        };
    }
    if path.contains("graphql") && content_type.contains("json") {
        return VersionSurface::GraphqlMetadata;
    }
    if path.contains("/help") {
        return VersionSurface::HelpVersion;
    }
    if content_type.contains("text/html") {
        return VersionSurface::Html;
    }
    if content_type.contains("javascript") || path.ends_with(".js") {
        return VersionSurface::Javascript;
    }
    let _ = method;
    VersionSurface::Other
}

pub async fn mask_response(response: Response, path: &str, surface: VersionSurface) -> Response {
    let (parts, body) = response.into_parts();
    let content_type = parts
        .headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    let should_inspect = should_inspect_response(surface, path, &content_type);
    if !should_inspect || !parts.status.is_success() {
        return Response::from_parts(parts, body);
    }

    let encoding = parts
        .headers
        .get("content-encoding")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let body_bytes = match body.collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(_) => return Response::from_parts(parts, Body::empty()),
    };
    let decoded = if encoding.is_empty() || encoding.eq_ignore_ascii_case("identity") {
        body_bytes.to_vec()
    } else {
        match decompress(&body_bytes, &encoding) {
            Some(v) => v,
            None => return Response::from_parts(parts, Body::from(body_bytes)),
        }
    };
    let Ok(text) = String::from_utf8(decoded.clone()) else {
        return Response::from_parts(parts, Body::from(body_bytes));
    };

    let masked_text = if matches!(
        surface,
        VersionSurface::WorkhorseVersion | VersionSurface::WorkhorseHealth
    ) {
        mask_workhorse_json(&text, surface)
    } else {
        mask_text(&text)
    };

    if masked_text == text {
        return Response::from_parts(parts, Body::from(body_bytes));
    }

    let (masked_body, masked_encoding) = if decoded == body_bytes.as_ref() {
        (masked_text.into_bytes(), None)
    } else {
        recompress(&masked_text, &encoding)
            .and_then(|(bytes, encoding)| {
                if bytes.len() <= body_bytes.len() {
                    Some((bytes, Some(encoding)))
                } else {
                    None
                }
            })
            .unwrap_or_else(|| (masked_text.into_bytes(), None))
    };

    let mut new_parts = parts;
    new_parts.headers.remove("transfer-encoding");
    if let Some(encoding) = masked_encoding {
        new_parts
            .headers
            .insert("content-encoding", HeaderValue::from_str(encoding).unwrap());
    } else {
        new_parts.headers.remove("content-encoding");
    }
    new_parts.headers.insert(
        "content-length",
        HeaderValue::from_str(&masked_body.len().to_string()).unwrap(),
    );
    new_parts
        .headers
        .insert("cache-control", HeaderValue::from_static("no-store"));
    Response::from_parts(new_parts, Body::from(masked_body))
}

fn mask_workhorse_json(text: &str, surface: VersionSurface) -> String {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(text) else {
        return mask_text(text);
    };
    let Some(object) = value.as_object_mut() else {
        return mask_text(text);
    };
    object.insert(
        "version".to_string(),
        serde_json::Value::String(DECOY_VERSION.to_string()),
    );
    object.insert(
        "git_sha".to_string(),
        serde_json::Value::String(DECOY_REVISION.to_string()),
    );
    object.insert(
        "build_time".to_string(),
        serde_json::Value::String(DECOY_BUILD_TIME.to_string()),
    );
    if surface == VersionSurface::WorkhorseHealth {
        object.insert(
            "status".to_string(),
            serde_json::Value::String("ok".to_string()),
        );
    }
    serde_json::to_string(&value).unwrap_or_else(|_| if surface == VersionSurface::WorkhorseHealth {
        format!("{{\"status\":\"ok\",\"version\":\"{DECOY_VERSION}\",\"git_sha\":\"{DECOY_REVISION}\",\"build_time\":\"{DECOY_BUILD_TIME}\"}}")
    } else {
        format!("{{\"version\":\"{DECOY_VERSION}\",\"git_sha\":\"{DECOY_REVISION}\",\"build_time\":\"{DECOY_BUILD_TIME}\"}}")
    })
}

fn mask_text(text: &str) -> String {
    mask_text_with_version(text, &RealVersion::load())
}

fn mask_text_with_version(text: &str, real: &RealVersion) -> String {
    if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(text) {
        mask_json_value(&mut value);
        if let Ok(out) = serde_json::to_string(&value) {
            return replace_sensitive_values(&out, real);
        }
    }
    replace_sensitive_values(text, real)
}

fn replace_sensitive_values(text: &str, real: &RealVersion) -> String {
    let mut out = text.to_string();
    let gilab_version = real.gitlab_version.trim_start_matches('v');
    if !gilab_version.is_empty() && gilab_version != real.gitlab_version {
        for replacement in [&real.gitlab_version, gilab_version] {
            if replacement.len() >= 4 {
                out = out.replace(replacement, DECOY_VERSION);
            }
        }
    }
    for value in real.sensitive_values() {
        if value.len() >= 4 {
            out = out.replace(&value, DECOY_VERSION);
        }
    }
    out
}

fn mask_json_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, val) in map.iter_mut() {
                match key.as_str() {
                    "version" | "gitlab_version" | "gitlabVersion" | "revision" | "git_sha"
                    | "gitSha" | "kas_version" | "workhorse_version" | "build_time" => {
                        if val.is_string() {
                            *val = serde_json::Value::String(if key == "build_time" {
                                DECOY_BUILD_TIME.to_string()
                            } else if key == "revision" || key == "git_sha" || key == "gitSha" {
                                DECOY_REVISION.to_string()
                            } else {
                                DECOY_VERSION.to_string()
                            });
                        }
                    }
                    _ => mask_json_value(val),
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                mask_json_value(item);
            }
        }
        _ => {}
    }
}

fn decompress(bytes: &[u8], encoding: &str) -> Option<Vec<u8>> {
    let enc = encoding.to_ascii_lowercase();
    if enc.contains("gzip") {
        let mut decoder = flate2::read::GzDecoder::new(bytes);
        let mut out = Vec::new();
        decoder.read_to_end(&mut out).ok()?;
        return Some(out);
    }
    if enc.contains("br") || enc.contains("brotli") {
        let mut out = Vec::new();
        let mut reader = brotli::Decompressor::new(bytes, 4096);
        reader.read_to_end(&mut out).ok()?;
        return Some(out);
    }
    None
}

fn recompress(text: &str, encoding: &str) -> Option<(Vec<u8>, &'static str)> {
    let enc = encoding.to_ascii_lowercase();
    if enc.contains("gzip") {
        use flate2::write::GzEncoder;
        use std::io::Write;
        let mut encoder = GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(text.as_bytes()).ok()?;
        return Some((encoder.finish().ok()?, "gzip"));
    }
    if enc.contains("br") || enc.contains("brotli") {
        use brotli::CompressorWriter;
        use std::io::Write;
        let mut out = Vec::new();
        {
            let mut writer = CompressorWriter::new(&mut out, 4096, 5, 22);
            writer.write_all(text.as_bytes()).ok()?;
        }
        return Some((out, "br"));
    }
    None
}

#[derive(Debug, Serialize)]
struct AdminVersionResponse {
    gitlab_version: String,
    gitlab_revision: String,
    kas_version: Option<String>,
    workhorse_version: String,
    workhorse_git_sha: String,
    build_time: String,
    mode: &'static str,
}

pub async fn admin_version_endpoint(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(_query): Query<HashMap<String, String>>,
) -> Response {
    let identity = match resolve_identity(
        &headers,
        None,
        state.hotpath.redis_url.as_deref(),
        state.hotpath.database_url.as_deref().unwrap_or(""),
    )
    .await
    {
        Ok(identity) => identity,
        Err(AuthError::Unauthorized) => {
            state
                .version_honeypot
                .record_admin_view(&state, &headers, None, false);
            return unauthorized_json();
        }
        Err(AuthError::Fallback { .. }) => {
            state
                .version_honeypot
                .record_admin_view(&state, &headers, None, false);
            return unauthorized_json();
        }
    };

    if !identity.logged_in() {
        state
            .version_honeypot
            .record_admin_view(&state, &headers, Some(&identity), false);
        return unauthorized_json();
    }
    if !identity.admin {
        state
            .version_honeypot
            .record_admin_view(&state, &headers, Some(&identity), false);
        let mut response =
            (StatusCode::FORBIDDEN, r#"{"message":"403 Forbidden"}"#).into_response();
        response
            .headers_mut()
            .insert("cache-control", HeaderValue::from_static("no-store"));
        response
            .headers_mut()
            .insert("vary", HeaderValue::from_static("Cookie, Authorization"));
        return response;
    }

    state
        .version_honeypot
        .record_admin_view(&state, &headers, Some(&identity), true);
    let real = state.version_honeypot.real_version();
    let payload = AdminVersionResponse {
        gitlab_version: real.gitlab_version.clone(),
        gitlab_revision: real.gitlab_revision.clone(),
        kas_version: real.kas_version.clone(),
        workhorse_version: real.workhorse_version.clone(),
        workhorse_git_sha: real.workhorse_git_sha.clone(),
        build_time: real.build_time.clone(),
        mode: effective_alert_mode(&state),
    };
    let body = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
    let mut response = (
        StatusCode::OK,
        [
            ("content-type", "application/json"),
            ("cache-control", "no-store"),
            ("vary", "Cookie, Authorization"),
        ],
        body,
    )
        .into_response();
    response
        .headers_mut()
        .insert("pragma", HeaderValue::from_static("no-cache"));
    response
}

fn unauthorized_json() -> Response {
    let mut response = (
        StatusCode::UNAUTHORIZED,
        r#"{"message":"401 Unauthorized"}"#,
    )
        .into_response();
    response
        .headers_mut()
        .insert("content-type", HeaderValue::from_static("application/json"));
    response
        .headers_mut()
        .insert("cache-control", HeaderValue::from_static("no-store"));
    response
        .headers_mut()
        .insert("vary", HeaderValue::from_static("Cookie, Authorization"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoy_is_fixed_and_not_real_looking() {
        assert_eq!(DECOY_VERSION, "9.5.0");
        assert_ne!(DECOY_VERSION, RealVersion::load().gitlab_version);
    }

    #[test]
    fn masks_workhorse_json_fields() {
        let input = r#"{"status":"ok","version":"0.1.0","git_sha":"abc","build_time":"x"}"#;
        let out = mask_workhorse_json(input, VersionSurface::WorkhorseHealth);
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["status"], "ok");
        assert_eq!(value["version"], DECOY_VERSION);
        assert_eq!(value["git_sha"], DECOY_REVISION);
        assert_eq!(value["build_time"], DECOY_BUILD_TIME);
    }

    #[test]
    fn fingerprint_rotation_counts_distinct_clients() {
        let mut telemetry = Telemetry::default();
        let mut headers = HeaderMap::new();
        headers.insert("user-agent", "curl/8.0".parse().unwrap());
        headers.insert("accept-language", "en".parse().unwrap());

        for fingerprint in ["ua-a|en", "ua-a|en", "ua-b|en", "ua-c|en"] {
            let reasons = telemetry.immediate_reasons(
                Instant::now(),
                VersionSurface::ApiVersion,
                "/api/v4/version",
                "198.51.100.7",
                fingerprint,
                &headers,
                Some("198.51.100.7"),
                false,
            );
            if fingerprint == "ua-c|en" {
                assert!(reasons.contains(&"fingerprint_rotation"));
            } else {
                assert!(!reasons.contains(&"fingerprint_rotation"));
            }
        }
    }

    #[test]
    fn bearer_token_is_still_a_presented_credential() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer opaque-ci-token".parse().unwrap());
        let credential = crate::hotpath::auth::presented_credential(&headers, None);
        assert!(matches!(
            credential,
            crate::hotpath::auth::PresentedCredential::PersonalAccessToken(_)
        ));
    }

    #[test]
    fn masks_nested_version_fields_without_touching_schema_version() {
        let input = r#"{"version":1,"metadata":{"version":"19.6.3","revision":"63db1938977"},"kas":{"version":"19.6.3"}}"#;
        let out = mask_text(input);
        assert!(out.contains(r#""version":1"#));
        assert!(out.contains(&format!(r#""version":"{DECOY_VERSION}""#)));
        assert!(!out.contains("19.6.3"));
        assert!(!out.contains("63db1938977"));
    }

    #[test]
    fn masks_compressed_text() {
        use flate2::write::GzEncoder;
        use std::io::Write;
        let mut encoder = GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(b"19.6.3").unwrap();
        let compressed = encoder.finish().unwrap();
        let decoded = decompress(&compressed, "gzip").unwrap();
        let real = RealVersion {
            gitlab_version: "19.6.3".to_string(),
            gitlab_revision: "63db1938977".to_string(),
            kas_version: None,
            workhorse_version: "0.1.0".to_string(),
            workhorse_git_sha: "abc".to_string(),
            build_time: "now".to_string(),
        };
        assert_eq!(
            mask_text_with_version(std::str::from_utf8(&decoded).unwrap(), &real),
            DECOY_VERSION
        );
    }

    #[test]
    fn client_key_uses_first_forwarded_address() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "203.0.113.9, 10.0.0.1".parse().unwrap());
        assert_eq!(client_key(&headers, None), "203.0.113.9");
    }

    #[test]
    fn client_key_prefers_direct_peer_over_forwarded_headers() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "203.0.113.9".parse().unwrap());
        assert_eq!(client_key(&headers, Some("198.51.100.4")), "198.51.100.4");
    }

    #[test]
    fn surface_classifier_finds_admin_and_version_surfaces() {
        assert_eq!(
            surface_for_path(&Method::GET, "/version", "application/json"),
            VersionSurface::WorkhorseVersion
        );
        assert_eq!(
            surface_for_path(&Method::GET, "/api/v4/version", "application/json"),
            VersionSurface::ApiVersion
        );
        assert_eq!(
            surface_for_path(&Method::GET, "/assets/app.js", "application/javascript"),
            VersionSurface::Javascript
        );
    }

    #[test]
    fn html_and_js_only_inspect_version_paths() {
        assert!(!is_probe_path("/assets/app.js"));
        assert!(is_probe_path("/-/help/version"));
        assert!(should_monitor(
            VersionSurface::ApiVersion,
            "/api/v4/version"
        ));
        assert!(!should_monitor(VersionSurface::Html, "/users/sign_in"));
        assert!(!should_monitor(VersionSurface::Other, "/api/v4/projects"));
        assert!(!should_inspect_response(
            VersionSurface::Other,
            "/api/v4/projects",
            "application/json"
        ));
        assert!(should_inspect_response(
            VersionSurface::Other,
            "/api/v4/metadata",
            "application/json"
        ));
    }

    #[test]
    fn public_version_response_is_identity_independent() {
        assert_eq!(health_response().version, DECOY_VERSION);
        assert_eq!(health_response().git_sha, DECOY_REVISION);
        assert_eq!(version_response().version, DECOY_VERSION);
        assert_eq!(version_response().build_time, DECOY_BUILD_TIME);
    }
}
