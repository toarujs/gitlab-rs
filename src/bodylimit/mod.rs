#![allow(dead_code)]
use axum::{
    body::Body,
    extract::Request,
    http::StatusCode,
    middleware::Next,
    response::Response,
};
use std::sync::Arc;

#[derive(Debug, Clone)]
pub enum BodyLimitMode {
    Disabled,
    Logging,
    Enforced,
}

#[derive(Debug, Clone)]
pub struct BodyLimitConfig {
    pub max_bytes: usize,
    pub mode: BodyLimitMode,
}

impl BodyLimitConfig {
    pub fn new(max_bytes: usize, mode: BodyLimitMode) -> Self {
        Self { max_bytes, mode }
    }
}

#[derive(Debug, Clone)]
pub struct BodyLimitState {
    pub limits: Arc<tokio::sync::RwLock<std::collections::HashMap<String, BodyLimitConfig>>>,
    pub default_config: BodyLimitConfig,
}

impl BodyLimitState {
    pub fn new(default_max_bytes: usize) -> Self {
        Self {
            limits: Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
            default_config: BodyLimitConfig::new(default_max_bytes, BodyLimitMode::Enforced),
        }
    }

    pub async fn set_route_limit(&self, route: &str, max_bytes: usize, mode: BodyLimitMode) {
        let mut limits = self.limits.write().await;
        limits.insert(route.to_string(), BodyLimitConfig::new(max_bytes, mode));
    }

    pub async fn get_limit(&self, route: &str) -> BodyLimitConfig {
        let limits = self.limits.read().await;
        limits.get(route).cloned().unwrap_or_else(|| self.default_config.clone())
    }
}

pub async fn body_limit_middleware(
    request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let headers = request.headers();

    let has_transfer_encoding = headers
        .get("transfer-encoding")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("chunked"))
        .unwrap_or(false);

    let content_length = headers
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());

    // Per RFC 7230: if Transfer-Encoding is present, Content-Length must be ignored
    if has_transfer_encoding && content_length.is_some() {
        tracing::warn!(
            "Request has both Transfer-Encoding and Content-Length headers, rejecting. Path: {}",
            request.uri().path()
        );
        return Err(StatusCode::BAD_REQUEST);
    }

    let path = request.uri().path().to_string();
    let max_bytes = max_body_bytes(&path);

    // Reject known-too-large bodies up front when the client declared a length.
    if let Some(size) = content_length {
        if size > max_bytes {
            tracing::warn!("Request body too large: {} bytes, path: {}", size, path);
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
    }

    // For a streaming body (chunked transfer or an undeclared length on a
    // body-carrying method) enforce the cap on the actual bytes read, otherwise
    // a client could bypass the Content-Length check by using
    // `Transfer-Encoding: chunked`. Read-only methods are left untouched so the
    // common GET path pays no wrapper cost.
    let method = request.method().clone();
    let carries_body = matches!(
        method,
        axum::http::Method::POST | axum::http::Method::PUT | axum::http::Method::PATCH
    );
    if has_transfer_encoding || (content_length.is_none() && carries_body) {
        let (parts, body) = request.into_parts();
        let limited = http_body_util::Limited::new(body, max_bytes as usize);
        let request = Request::from_parts(parts, Body::new(limited));
        return Ok(next.run(request).await);
    }

    Ok(next.run(request).await)
}

/// Per-path request body ceiling. Large streaming uploads (git push, LFS,
/// generic uploads, imports, CI artifacts/packages, terraform state, telemetry)
/// keep a high ceiling; everything else is capped lower so a streamed body on a
/// normal endpoint cannot grow without bound.
fn max_body_bytes(path: &str) -> u64 {
    const LARGE: u64 = 5 * 1024 * 1024 * 1024;
    const DEFAULT: u64 = 512 * 1024 * 1024;
    if path.contains("/gitlab-lfs/objects/")
        || path.contains("/lfs/objects/")
        || path.starts_with("/git/")
        || path.ends_with("/git-receive-pack")
        || path.starts_with("/uploads/")
        || path.starts_with("/import/")
        || path.contains("/artifacts")
        || path.contains("/packages/")
        || path.contains("/terraform/state/")
        || path.contains("/observability/")
    {
        LARGE
    } else {
        DEFAULT
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_upload_routes_get_high_ceiling() {
        let large = 5 * 1024 * 1024 * 1024;
        for path in [
            "/api/v4/projects/1/lfs/objects/abc123",
            "/group/repo.git/git-receive-pack",
            "/git/clone/repo",
            "/uploads/foo",
            "/import/gitlab_project",
            "/api/v4/jobs/7/artifacts",
            "/api/v4/projects/1/packages/maven/com/x/1.0/x.jar",
            "/api/v4/projects/1/terraform/state/prod",
            "/api/v4/projects/1/observability/v1/traces",
        ] {
            assert_eq!(max_body_bytes(path), large, "path {path}");
        }
    }

    #[test]
    fn ordinary_routes_get_default_ceiling() {
        let default = 512 * 1024 * 1024;
        for path in [
            "/api/v4/projects/1/issues",
            "/api/graphql",
            "/users/sign_in",
            "/api/v4/projects/1/repository/commits",
        ] {
            assert_eq!(max_body_bytes(path), default, "path {path}");
        }
    }
}
