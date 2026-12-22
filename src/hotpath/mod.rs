//! Path templates and 5-minute hot-window stats for Puma proxy timing.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use axum::{
    body::Body,
    http::{HeaderMap, Method, Request},
    response::Response,
};

pub mod acl;
pub mod auth;
pub mod files;
pub mod pg;
pub mod session;
pub mod trace;
pub mod projects;
pub mod repo;
pub mod user;

pub const FILES_PATH_TEMPLATE: &str = "/api/v4/projects/:id/repository/files/*";
pub const TRACE_PATH_TEMPLATE: &str = "/api/v4/projects/:id/jobs/:id/trace";
pub const CURRENT_USER_PATH_TEMPLATE: &str = "/api/v4/user";
pub const PROJECTS_PATH_TEMPLATE: &str = "/api/v4/projects";
pub const PROJECT_SHOW_PATH_TEMPLATE: &str = "/api/v4/projects/:id";
pub const TREE_PATH_TEMPLATE: &str = "/api/v4/projects/:id/repository/tree";
pub const COMMITS_PATH_TEMPLATE: &str = "/api/v4/projects/:id/repository/commits";
pub const ARCHIVE_PATH_TEMPLATE: &str = "/api/v4/projects/:id/repository/archive";
pub const COMMIT_SHOW_PATH_TEMPLATE: &str = "/api/v4/projects/:id/repository/commits/:sha";
pub const BRANCHES_PATH_TEMPLATE: &str = "/api/v4/projects/:id/repository/branches";
pub const TAGS_PATH_TEMPLATE: &str = "/api/v4/projects/:id/repository/tags";
pub const LFS_OBJECT_PATH_TEMPLATE: &str = "/:namespace/:project.git/gitlab-lfs/objects/:oid";

/// Send-safe copy of the HTTP bits hotpath accelerate needs.
/// `Request<Body>` is not Sync (`Body` is `dyn HttpBody + Send`), so `&Request<Body>`
/// cannot be captured across `.await` in an axum Handler.
#[derive(Debug, Clone)]
pub struct CapturedRequest {
    pub method: Method,
    pub path: String,
    pub query: Option<String>,
    pub headers: HeaderMap,
}

impl CapturedRequest {
    pub fn from_http(req: &Request<Body>) -> Self {
        Self {
            method: req.method().clone(),
            path: req.uri().path().to_string(),
            query: req.uri().query().map(str::to_string),
            headers: req.headers().clone(),
        }
    }
}

/// Apply the version boundary to every accelerated response, not only to
/// responses that fall back to the generic proxy.
pub async fn finalize_response(
    state: &crate::state::AppState,
    req: Request<Body>,
    response: Response,
) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let headers = req.headers().clone();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let surface = crate::version_honeypot::surface_for_path(&method, &path, content_type);
    crate::version_honeypot::record_probe(state, surface, &path, &headers).await;
    crate::version_honeypot::mask_response(response, &path, surface).await
}

#[derive(Debug, Clone)]
pub struct HotPathState {
    pub timeout: Duration,
    pub max_file_bytes: u64,
    pub database_url: Option<String>,
    pub redis_url: Option<String>,
}

pub const HOT_WINDOW: Duration = Duration::from_secs(300);
pub const HOT_THRESHOLD: usize = 50;

/// Collapse a request path into a low-cardinality template.
pub fn path_template(path: &str) -> String {
    let path = path.split('?').next().unwrap_or(path);
    if path.is_empty() {
        return "/".to_string();
    }

    if let Some(template) = git_smart_http_template(path) {
        return template;
    }

    let mut parts: Vec<String> = path.split('/').map(|s| s.to_string()).collect();
    let mut i = 0;
    while i < parts.len() {
        if parts[i].is_empty() {
            i += 1;
            continue;
        }

        if parts[i] == "files" && i + 1 < parts.len() {
            parts.truncate(i + 1);
            parts.push("*".to_string());
            break;
        }

        if matches!(parts[i].as_str(), "blob" | "raw" | "tree" | "commits") && i + 1 < parts.len()
        {
            parts[i + 1] = ":ref".to_string();
            if i + 2 < parts.len() {
                parts.truncate(i + 2);
                parts.push("*".to_string());
            }
            break;
        }

        if is_numeric(&parts[i]) {
            parts[i] = ":id".to_string();
        } else if is_git_sha(&parts[i]) {
            parts[i] = ":sha".to_string();
        } else if is_uuid(&parts[i]) {
            parts[i] = ":uuid".to_string();
        }
        i += 1;
    }

    let out = parts.join("/");
    if out.is_empty() {
        "/".to_string()
    } else {
        out
    }
}

/// `/group/sub/repo.git/info/refs` -> `/:namespace/:project.git/info/refs`
fn git_smart_http_template(path: &str) -> Option<String> {
    let git_at = path.find(".git/")?;
    let suffix = &path[git_at + 4..];
    if matches!(
        suffix,
        "/info/refs" | "/git-upload-pack" | "/git-receive-pack"
    ) {
        Some(format!("/:namespace/:project.git{suffix}"))
    } else if suffix.starts_with("/gitlab-lfs/objects/") {
        Some(LFS_OBJECT_PATH_TEMPLATE.to_string())
    } else {
        None
    }
}

fn is_numeric(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_git_sha(s: &str) -> bool {
    let len = s.len();
    (len == 40 || len == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b[8] == b'-'
        && b[13] == b'-'
        && b[18] == b'-'
        && b[23] == b'-'
        && s.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-')
}

#[derive(Debug, Default)]
pub struct SampleWindow {
    entries: VecDeque<(Instant, u64)>,
    last_aggregate: Option<Instant>,
}

impl SampleWindow {
    pub fn push(&mut self, now: Instant, duration_ms: u64) {
        self.entries.push_back((now, duration_ms));
        let cutoff = now.checked_sub(HOT_WINDOW).unwrap_or(now);
        while self.entries.front().map(|(t, _)| *t < cutoff).unwrap_or(false) {
            self.entries.pop_front();
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_hot(&self) -> bool {
        self.len() >= HOT_THRESHOLD
    }

    pub fn percentile(&self, p: f64) -> Option<u64> {
        if self.entries.is_empty() {
            return None;
        }
        let mut values: Vec<u64> = self.entries.iter().map(|(_, d)| *d).collect();
        values.sort_unstable();
        let max_idx = values.len() - 1;
        let idx = ((p / 100.0) * max_idx as f64).round() as usize;
        values.get(idx.min(max_idx)).copied()
    }

    /// True when the caller should emit an aggregate log (at most every 30s).
    pub fn should_log_aggregate(&mut self, now: Instant) -> bool {
        if !self.is_hot() {
            return false;
        }
        match self.last_aggregate {
            Some(prev) if now.duration_since(prev) < Duration::from_secs(30) => false,
            _ => {
                self.last_aggregate = Some(now);
                true
            }
        }
    }
}

#[derive(Debug, Default)]
pub struct HotPathWindows {
    by_template: HashMap<String, SampleWindow>,
}

impl HotPathWindows {
    pub fn record(&mut self, template: &str, duration_ms: u64) -> HotWindowSnapshot {
        if self.by_template.len() >= 512 && !self.by_template.contains_key(template) {
            return HotWindowSnapshot {
                count: 0,
                is_hot: false,
                p50_ms: None,
                p95_ms: None,
                log_aggregate: false,
            };
        }
        let now = Instant::now();
        let window = self.by_template.entry(template.to_string()).or_default();
        window.push(now, duration_ms);
        let log_aggregate = window.should_log_aggregate(now);
        HotWindowSnapshot {
            count: window.len(),
            is_hot: window.is_hot(),
            p50_ms: window.percentile(50.0),
            p95_ms: window.percentile(95.0),
            log_aggregate,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct HotWindowSnapshot {
    pub count: usize,
    pub is_hot: bool,
    pub p50_ms: Option<u64>,
    pub p95_ms: Option<u64>,
    pub log_aggregate: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_path_template_projects_files() {
        assert_eq!(
            path_template("/api/v4/projects/14/repository/files/.gitlab-ci.yml"),
            "/api/v4/projects/:id/repository/files/*"
        );
    }

    #[test]
    fn test_path_template_job_trace() {
        assert_eq!(
            path_template("/api/v4/projects/14/jobs/19/trace"),
            "/api/v4/projects/:id/jobs/:id/trace"
        );
    }

    #[test]
    fn test_path_template_blob_and_sha() {
        let sha = "baa20295c0d38c26ae5ae43331719da212ac9dc0";
        assert_eq!(
            path_template(&format!("/root/hello-cicd/-/blob/{}/README.md", sha)),
            "/root/hello-cicd/-/blob/:ref/*"
        );
        assert_eq!(
            path_template(&format!("/api/v4/projects/14/repository/commits/{}", sha)),
            "/api/v4/projects/:id/repository/commits/:ref"
        );
    }

    #[test]
    fn test_path_template_strips_query() {
        assert_eq!(
            path_template("/api/v4/projects?membership=true"),
            "/api/v4/projects"
        );
    }

    #[test]
    fn test_path_template_git_smart_http() {
        assert_eq!(
            path_template("/toaru/virus-sample.git/info/refs?service=git-upload-pack"),
            "/:namespace/:project.git/info/refs"
        );
        assert_eq!(
            path_template("/group/sub/repo.git/git-upload-pack"),
            "/:namespace/:project.git/git-upload-pack"
        );
        assert_eq!(
            path_template("/group/repo.wiki.git/git-receive-pack"),
            "/:namespace/:project.git/git-receive-pack"
        );
        assert_eq!(
            path_template("/snippets/1.git/git-upload-pack"),
            "/:namespace/:project.git/git-upload-pack"
        );
        assert_eq!(
            path_template("/group/repo.git/info/lfs"),
            "/group/repo.git/info/lfs"
        );
        let oid = "b3fc39d68311a9d79120ea7a0dcc71b7e05c303c76789370c3ccef27da0bd79b";
        assert_eq!(
            path_template(&format!("/group/repo.git/gitlab-lfs/objects/{oid}/33")),
            LFS_OBJECT_PATH_TEMPLATE
        );
    }

    #[test]
    fn test_window_percentiles() {
        let mut w = SampleWindow::default();
        let start = Instant::now();
        for i in 1..=100 {
            w.push(start, i);
        }
        assert!(w.is_hot());
        let p50 = w.percentile(50.0).unwrap();
        let p95 = w.percentile(95.0).unwrap();
        assert!(p50 >= 49 && p50 <= 51, "p50={p50}");
        assert!(p95 >= 94 && p95 <= 96, "p95={p95}");
    }

    #[test]
    fn test_window_prunes_old_samples() {
        let mut w = SampleWindow::default();
        let old = Instant::now()
            .checked_sub(Duration::from_secs(400))
            .unwrap();
        w.push(old, 10);
        w.push(Instant::now(), 20);
        assert_eq!(w.len(), 1);
        assert_eq!(w.percentile(50.0), Some(20));
    }

    #[test]
    fn captured_request_copies_path_and_query() {
        let req = Request::builder()
            .uri("/api/v4/projects?page=2")
            .body(Body::empty())
            .unwrap();
        let captured = CapturedRequest::from_http(&req);
        assert_eq!(captured.path, "/api/v4/projects");
        assert_eq!(captured.query.as_deref(), Some("page=2"));
        assert_eq!(captured.method, Method::GET);
    }
}
