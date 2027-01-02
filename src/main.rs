use axum::{
    Router,
    middleware,
    routing::{any, get, post, put},
};
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use clap::Parser;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tower::ServiceBuilder;
use tower_http::{compression::CompressionLayer, cors::CorsLayer, trace::TraceLayer};

mod api;
mod artifacts;
mod badgateway;
mod bodylimit;
mod builds;
mod cache;
mod channel;
mod compression;
mod config;
mod correlation;
mod cve_guard;
mod dependencyproxy;
mod device_detection;
mod download;
mod error;
mod forwardheaders;
mod git;
mod gitaly;
mod gob;
mod headers;
mod health;
mod html_injection;
mod webide_nls;
mod hotpath;
mod imageresizer;
mod loadshedding;
mod logging;
mod lsif_transformer;
mod memory;
mod metrics;
mod oauthproxy;
mod orbit;
mod proxy;
mod queueing;
mod ratelimit;
mod redis;
mod rejectmethods;
mod routes;
mod secret;
mod security_headers;
mod senddata;
mod state;
mod staticpages;
mod transport;
mod upstream;
mod upload;
mod version_honeypot;
mod zipartifacts;

use state::AppState;

#[derive(Parser, Debug)]
#[command(
    name = "gitlab-workhorse",
    version,
    disable_version_flag = true,
    about = "GitLab Workhorse - smart HTTP proxy"
)]
struct Cli {
    /// Path to secret file for auth backend
    #[arg(long, default_value = "./.gitlab_workhorse_secret")]
    secret_path: String,

    /// Listen address
    #[arg(long, default_value = "localhost:8181")]
    listen_addr: String,

    /// Listen network type: tcp, tcp4, tcp6, unix
    #[arg(long, default_value = "tcp")]
    listen_network: String,

    /// Umask for unix socket
    #[arg(long, default_value = "0")]
    listen_umask: Option<i32>,

    /// Pprof listen address
    #[arg(long, default_value = "")]
    pprof_listen_addr: Option<String>,

    /// Prometheus listen address
    #[arg(long, default_value = "")]
    prometheus_listen_addr: Option<String>,

    /// Log file path
    #[arg(long, default_value = "")]
    log_file: Option<String>,

    /// Log format: text, json, structured, none
    #[arg(long, default_value = "text")]
    log_format: String,

    /// Auth backend URL
    #[arg(long, default_value = "http://localhost:8080")]
    auth_backend: String,

    /// Auth backend unix socket
    #[arg(long, default_value = "")]
    auth_socket: Option<String>,

    /// ActionCable backend URL
    #[arg(long, default_value = "")]
    cable_backend: Option<String>,

    /// ActionCable backend unix socket
    #[arg(long, default_value = "")]
    cable_socket: Option<String>,

    /// Document root for static files
    #[arg(long, default_value = "public")]
    document_root: String,

    /// Proxy headers timeout
    #[arg(long, default_value = "300s")]
    proxy_headers_timeout: String,

    /// Development mode
    #[arg(long, default_value_t = false)]
    development_mode: bool,

    /// API request limit
    #[arg(long, default_value = "0")]
    api_limit: u32,

    /// API queue limit
    #[arg(long, default_value = "0")]
    api_queue_limit: u32,

    /// API queue timeout
    #[arg(long, default_value = "30s")]
    api_queue_timeout: String,

    /// CI long polling duration
    #[arg(long, default_value = "50s")]
    api_ci_long_polling_duration: String,

    /// TOML config file path
    #[arg(long, default_value = "")]
    config: Option<String>,

    /// Git backend URL (e.g., http://localhost:8080) for gitaly operations via Go sidecar
    #[arg(long, default_value = "")]
    git_backend: Option<String>,

    /// Gitaly address for direct gRPC (e.g., unix:/var/opt/gitlab/gitaly/gitaly.socket or localhost:8075)
    #[arg(long, default_value = "")]
    gitaly_addr: Option<String>,

    /// Gitaly auth token
    #[arg(long, default_value = "")]
    gitaly_token: Option<String>,

    /// Gitaly callback socket path (for hook validation requests from Gitaly)
    #[arg(long, default_value = "")]
    gitaly_callback_socket: Option<String>,

    /// Print version and exit
    #[arg(long, default_value_t = false)]
    version: bool,

    /// Shutdown timeout
    #[arg(long, default_value = "60s")]
    shutdown_timeout: String,
}

#[allow(dead_code)]
fn parse_duration(s: &str) -> anyhow::Result<std::time::Duration> {
    let s = s.trim();
    if s.ends_with("ms") {
        let ms: f64 = s[..s.len() - 2].parse()?;
        Ok(std::time::Duration::from_secs_f64(ms / 1000.0))
    } else if s.ends_with('s') {
        let secs: f64 = s[..s.len() - 1].parse()?;
        Ok(std::time::Duration::from_secs_f64(secs))
    } else if s.ends_with('m') {
        let mins: f64 = s[..s.len() - 1].parse()?;
        Ok(std::time::Duration::from_secs_f64(mins * 60.0))
    } else if s.ends_with('h') {
        let hours: f64 = s[..s.len() - 1].parse()?;
        Ok(std::time::Duration::from_secs_f64(hours * 3600.0))
    } else {
        let secs: f64 = s.parse()?;
        Ok(std::time::Duration::from_secs_f64(secs))
    }
}

fn resolve_auth_backend(auth_backend: &str, auth_socket: &Option<String>) -> String {
    if let Some(socket) = auth_socket {
        if !socket.is_empty() {
            return format!("http+unix://{}", socket);
        }
    }
    auth_backend.to_string()
}

async fn register_injecters(registry: &senddata::InjecterRegistry) {
    registry.register(senddata::Injecter {
        name: "send-file".to_string(),
        prefix: "send-data:send-file:".to_string(),
        inject: Arc::new(|json_data: String, _headers: HeaderMap| {
            Box::pin(senddata::sendfile::send_file_inject(json_data, _headers))
        }),
    }).await;

    registry.register(senddata::Injecter {
        name: "send-url".to_string(),
        prefix: "send-data:send-url:".to_string(),
        inject: Arc::new(|json_data: String, _headers: HeaderMap| {
            Box::pin(senddata::sendurl::send_url_inject(json_data, _headers))
        }),
    }).await;

    registry.register(senddata::Injecter {
        name: "git-archive".to_string(),
        prefix: "send-data:git-archive:".to_string(),
        inject: Arc::new(|json_data: String, _headers: HeaderMap| {
            Box::pin(senddata::git_injectors::git_archive_inject(json_data, _headers))
        }),
    }).await;

    registry.register(senddata::Injecter {
        name: "git-blob".to_string(),
        prefix: "send-data:git-blob:".to_string(),
        inject: Arc::new(|json_data: String, _headers: HeaderMap| {
            Box::pin(senddata::git_injectors::git_blob_inject(json_data, _headers))
        }),
    }).await;

    registry.register(senddata::Injecter {
        name: "git-diff".to_string(),
        prefix: "send-data:git-diff:".to_string(),
        inject: Arc::new(|json_data: String, _headers: HeaderMap| {
            Box::pin(senddata::git_injectors::git_diff_inject(json_data, _headers))
        }),
    }).await;

    registry.register(senddata::Injecter {
        name: "git-snapshot".to_string(),
        prefix: "send-data:git-snapshot:".to_string(),
        inject: Arc::new(|json_data: String, _headers: HeaderMap| {
            Box::pin(senddata::git_injectors::git_snapshot_inject(json_data, _headers))
        }),
    }).await;

    registry.register(senddata::Injecter {
        name: "image-resizer".to_string(),
        prefix: "send-data:image-resizer:".to_string(),
        inject: Arc::new(|json_data: String, _headers: HeaderMap| {
            Box::pin(senddata::imageresizer_injecter::image_resizer_inject(json_data, _headers))
        }),
    }).await;

    registry.register(senddata::Injecter {
        name: "git-format-patch".to_string(),
        prefix: "send-data:git-format-patch:".to_string(),
        inject: Arc::new(|json_data: String, _headers: HeaderMap| {
            Box::pin(senddata::git_injectors::git_patch_inject(json_data, _headers))
        }),
    }).await;

    registry.register(senddata::Injecter {
        name: "artifacts-entry".to_string(),
        prefix: "send-data:artifacts-entry:".to_string(),
        inject: Arc::new(|json_data: String, _headers: HeaderMap| {
            Box::pin(senddata::artifacts_entry::artifacts_entry_inject(json_data, _headers))
        }),
    }).await;

    for (name, prefix) in &[
        ("git-changed-paths", "send-data:git-changed-paths:"),
        ("git-list-blobs", "send-data:git-list-blobs:"),
        ("dependency-proxy", "send-data:dependency-proxy:"),
        ("orbit-query", "send-data:orbit-query:"),
    ] {
        let name = name.to_string();
        let prefix = prefix.to_string();
        registry.register(senddata::Injecter {
            name: name.clone(),
            prefix: prefix.clone(),
            inject: Arc::new(move |_json_data: String, _headers: HeaderMap| {
                let name = name.clone();
                Box::pin(async move {
                    tracing::warn!("Stub injecter '{}' called — Gitaly integration needed", name);
                    Err(StatusCode::NOT_IMPLEMENTED)
                })
            }),
        }).await;
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(unix)]
    {
        tokio::select! {
            _ = ctrl_c => {},
            _ = terminate => {},
        }
    }

    #[cfg(not(unix))]
    {
        ctrl_c.await;
    }

    tracing::info!("Shutdown signal received, starting graceful shutdown");
}

/// Reap orphaned child processes.
///
/// In the container this binary is the final `exec` target of
/// `docker/entrypoint-server.sh`, so it becomes PID 1 while `runsvdir` supervises
/// the GitLab services (including sshd). sshd re-execs a fresh process for each
/// session and exits the intermediate child immediately, which leaves the session
/// process orphaned and reparented to PID 1. PID 1 is responsible for reaping
/// such processes; if it does not, the zombies accumulate until the container's
/// PID limit is exhausted and every `fork()` fails with `Cannot fork` / `Resource
/// temporarily unavailable`. The Rust workhorse spawns no children of its own, so
/// a single global `waitpid` loop is safe.
#[cfg(unix)]
fn spawn_child_reaper() {
    use std::time::Duration;

    // Adopt orphaned descendants even when not running as PID 1 (e.g. behind an
    // init such as tini), so the behaviour is the same across deployments.
    unsafe {
        libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1 as libc::c_ulong);
    }

    std::thread::Builder::new()
        .name("child-reaper".into())
        .spawn(|| loop {
            let mut status: libc::c_int = 0;
            let reaped = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
            match reaped {
                // Reaped a terminated descendant (typically an sshd session).
                pid if pid > 0 => tracing::debug!("Reaped child process {}", pid),
                // 0 means children exist but none have exited yet; -1 means there
                // are no children or the call was interrupted. Either way, back off
                // instead of busy-looping.
                _ => std::thread::sleep(Duration::from_secs(1)),
            }
        })
        .expect("failed to spawn child reaper thread");
}

#[cfg(not(unix))]
fn spawn_child_reaper() {}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Go workhorse uses the stdlib flag package, so GitLab Rails calls `-version`.
    if std::env::args().skip(1).any(|a| a == "-version" || a == "--version") {
        println!("gitlab-workhorse {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    let cli = Cli::parse();

    if cli.version {
        println!("gitlab-workhorse {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    let log_level = std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into());
    let json_format = cli.log_format == "json";
    logging::init_logging(&log_level, json_format);

    spawn_child_reaper();

    let resolved_backend = resolve_auth_backend(&cli.auth_backend, &cli.auth_socket);
    let _resolved_cable = cli
        .cable_backend
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| resolved_backend.clone());
    let document_root =
        if cli.document_root == "public" {
            std::env::var("GITLAB_DOCUMENT_ROOT").unwrap_or_else(|_| cli.document_root.clone())
        } else {
            cli.document_root.clone()
        };

    // Load TOML config if available
    let toml_config = if let Some(ref config_path) = cli.config {
        if !config_path.is_empty() && std::path::Path::new(config_path).exists() {
            tracing::info!("Loading config from {}", config_path);
            match config::Config::load_from_file(&std::path::PathBuf::from(config_path)) {
                Ok(cfg) => Some(cfg),
                Err(e) => {
                    tracing::warn!("Failed to load config file: {}", e);
                    None
                }
            }
        } else {
            None
        }
    } else {
        let config_path =
            std::env::var("CONFIG_FILE").unwrap_or_else(|_| "config.toml".to_string());
        if std::path::Path::new(&config_path).exists() {
            tracing::info!("Loading config from {}", config_path);
            match config::Config::load_from_file(&std::path::PathBuf::from(&config_path)) {
                Ok(cfg) => Some(cfg),
                Err(e) => {
                    tracing::warn!("Failed to load config file: {}", e);
                    None
                }
            }
        } else {
            None
        }
    };

    tracing::info!(
        "Starting GitLab Workhorse RS v{}",
        env!("CARGO_PKG_VERSION")
    );
    // Deployment fingerprint: lets `docker logs` / `/version` be matched to a
    // commit without inferring deployment state from response behaviour.
    tracing::info!("Build git SHA: {}", env!("GITLAB_RS_GIT_SHA"));
    tracing::info!("Listen address: {}/{}", cli.listen_network, cli.listen_addr);
    tracing::info!("Auth backend: {}", resolved_backend);
    tracing::info!("Document root: {}", document_root);

    let backend_url = url::Url::parse(&resolved_backend)
        .unwrap_or_else(|_| url::Url::parse("http://localhost:8080").unwrap());

    let connection_pool = proxy::ConnectionPool::default();
    let proxy_client = connection_pool
        .build_client()
        .map_err(|e| anyhow::anyhow!("Failed to create HTTP client: {}", e))?;

    let injecters = Arc::new(senddata::InjecterRegistry::new());
    register_injecters(&injecters).await;

    let secret = secret::Secret::from_path(&cli.secret_path)
        .unwrap_or_else(|e| {
            tracing::error!("Failed to load workhorse secret from {}: {}. Refusing to start.", cli.secret_path, e);
            std::process::exit(1);
        });

    let api_limit = cli.api_limit;
    let _queue_limit = if cli.api_queue_limit > 0 {
        cli.api_queue_limit
    } else {
        api_limit * 10
    };

    let ci_long_polling = match parse_duration(&cli.api_ci_long_polling_duration) {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!(
                "invalid --api-ci-long-polling-duration {}: {e}, using 50s",
                cli.api_ci_long_polling_duration
            );
            Duration::from_secs(50)
        }
    };

    let mut app_state = AppState {
        proxy: proxy::ProxyState {
            backend_url,
            client: proxy_client,
            auth_socket: cli.auth_socket.filter(|s| !s.is_empty()),
            cable_socket: cli.cable_socket.filter(|s| !s.is_empty()),
            git_backend_url: cli.git_backend.filter(|s| !s.is_empty()),
            circuit_breaker: toml_config.as_ref().and_then(|c| c.circuit_breaker.as_ref()).map(|_| {
                proxy::CircuitBreaker::new(5, std::time::Duration::from_secs(60))
            }),
            connection_pool,
        },
        upload: upload::UploadState {
            upload_dir: std::path::PathBuf::from("/tmp/uploads"),
            max_file_size: 100 * 1024 * 1024,
        },
        download: download::DownloadState {
            document_root: std::path::PathBuf::from(&document_root),
            max_file_size: 100 * 1024 * 1024,
        },
        git: git::GitState {
            repository_root: std::path::PathBuf::from("/var/opt/gitlab/git-data/repositories"),
            gitaly_address: cli.gitaly_addr.filter(|s| !s.is_empty()),
            gitaly_token: cli.gitaly_token.filter(|s| !s.is_empty()),
        },
        health: health::HealthState::new(
            toml_config
                .as_ref()
                .and_then(|c| c.health_check.as_ref())
                .and_then(|h| h.readiness_probe_url.clone()),
        ),
        metrics: metrics::MetricsState::new(),
        rate_limit: if api_limit > 0 {
            Some(ratelimit::RateLimitState::new(
                api_limit,
                std::time::Duration::from_secs(60),
            ))
        } else {
            None
        },
        cache: Some(cache::CacheState::new(
            5000,
            10 * 1024 * 1024, // max 10MB per cached entry
            std::time::Duration::from_secs(600),
        )),
        memory_pool: memory::MemoryPool::default(),
        injecters,
        secret,
        webp_converter: Arc::new(imageresizer::WebPConverter::new(
            500 * 1024 * 1024,
            75.0,
        )),
        unix_client: Arc::new(
            hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
                .pool_idle_timeout(Duration::from_secs(5))
                .pool_max_idle_per_host(0)
                .build(hyperlocal::UnixConnector)
        ),
        hotpath: hotpath::HotPathState::from_env(),
        version_honeypot: version_honeypot::VersionHoneypot::new(),
        redis: None,
        ci_long_polling,
    };

    if let Some(url) = app_state.hotpath.redis_url.clone() {
        let client = redis::RedisClient::new(url.clone());
        match client.connect().await {
            Ok(()) => {
                tracing::info!(
                    redis = %url,
                    duration = ?ci_long_polling,
                    "CI long polling enabled"
                );
                app_state.redis = Some(client);
            }
            Err(e) => {
                tracing::warn!(
                    redis = %url,
                    error = %e,
                    "CI long polling redis unavailable, jobs/request will proxy"
                );
            }
        }
    }

    let app = Router::new()
        // Health & version endpoints
        // Root
        .route("/", get(proxy::proxy_handler))
        .route("/health", get(version_honeypot::public_health))
        .route("/version", get(version_honeypot::public_version))
        .route(
            version_honeypot::ADMIN_VERSION_PATH,
            get(version_honeypot::admin_version_endpoint),
        )
        .route("/-/readiness", get(health::readiness_probe))
        .route("/-/liveness", get(health::liveness_probe))
        .route("/-/metrics", get(metrics::metrics_endpoint))
        .route("/-/metrics/json", get(metrics::metrics_json))
        .route("/metrics", get(metrics::metrics_endpoint))
        .route("/metrics/json", get(metrics::metrics_json))
        // Mobile CSS
        .route("/-/mobile.css", get(mobile_css))
        // OAuth routes (must be before catch-all /api/)
        .route("/oauth/authorize", get(routes::oauth::handle_oauth_authorize).post(routes::oauth::handle_oauth_authorize))
        .route("/oauth/authorize_device", get(routes::oauth::handle_oauth_authorize_device).post(routes::oauth::handle_oauth_authorize_device))
        .route("/oauth/token", get(routes::oauth::handle_oauth_token).post(routes::oauth::handle_oauth_token))
        .route("/oauth/revoke", get(routes::oauth::handle_oauth_revoke).post(routes::oauth::handle_oauth_revoke))
        .route("/oauth/introspect", get(routes::oauth::handle_oauth_introspect).post(routes::oauth::handle_oauth_introspect))
        // CI artifacts
        .route(
            "/api/v4/jobs/:job_id/artifacts",
            post(routes::artifacts::handle_artifacts_upload).layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/api/v4/jobs/:job_id/artifacts",
            get(routes::artifacts::handle_artifacts_download),
        )
        // API trace endpoint (accelerated). Note the web equivalent
        // `/-/jobs/:id/raw` is proxied straight to Rails and does NOT support
        // `byte_offset`/`byte_limit` nor ignore `Range` the same way; see the
        // module docs in `hotpath::trace` before changing either path.
        .route(
            "/api/v4/projects/:project_id/jobs/:job_id/trace",
            get(routes::artifacts::handle_job_trace)
                .head(routes::artifacts::handle_job_trace)
                .post(routes::artifacts::handle_job_trace)
                .put(routes::artifacts::handle_job_trace)
                .patch(routes::artifacts::handle_job_trace)
                .delete(routes::artifacts::handle_job_trace),
        )
        // Git LFS
        .route(
            "/api/v4/projects/:project_id/lfs/objects/*path",
            put(routes::git_lfs::handle_lfs_upload).fallback(proxy::proxy_handler),
        )
        // CI long polling
        .route(
            "/api/v4/jobs/request",
            get(routes::ci_long_polling::handle_ci_long_polling).post(routes::ci_long_polling::handle_ci_long_polling),
        )
        // CI SBOM
        .route(
            "/api/v4/jobs/:job_id/sbom_scans",
            post(routes::uploads::handle_sbom_scan),
        )
        // Terraform state
        .route(
            "/api/v4/projects/:project_id/terraform/state/:state_name/lock",
            post(routes::terraform::handle_terraform_state_lock).delete(routes::terraform::handle_terraform_state_unlock),
        )
        // Package repositories.
        //
        // These routes only exist to enforce the upload size limit, so every
        // method must reach the handler: GitLab serves package downloads as
        // GET requests on the very same paths. Registering just the upload
        // verb makes Axum answer 405 for the rest, shadowing the catch-all
        // proxy below and breaking downloads.
        .route(
            "/api/v4/projects/:project_id/packages/maven/*path",
            any(routes::packages::handle_maven_upload),
        )
        .route(
            "/api/v4/projects/:project_id/packages/npm/-/package/:package/dist-tags/:tag",
            any(routes::packages::handle_npm_dist_tags),
        )
        .route(
            "/api/v4/projects/:project_id/packages/npm/*path",
            any(routes::packages::handle_npm_upload),
        )
        .route(
            "/api/v4/packages/conan/*path",
            any(routes::packages::handle_conan_upload),
        )
        .route(
            "/api/v4/projects/:project_id/packages/conan/*path",
            any(routes::packages::handle_conan_upload),
        )
        .route(
            "/api/v4/projects/:project_id/packages/generic/*path",
            any(routes::packages::handle_generic_upload),
        )
        .route(
            "/api/v4/projects/:project_id/packages/ml_models/*path",
            any(routes::packages::handle_ml_models_upload),
        )
        .route(
            "/api/v4/projects/:project_id/packages/nuget/*path",
            any(routes::packages::handle_nuget_upload).layer(DefaultBodyLimit::disable()),
        )
        // NuGet publishes to the bare collection URL `/packages/nuget/`, which
        // the `*path` wildcard above cannot match because matchit requires at
        // least one character for a catch-all segment.
        .route(
            "/api/v4/projects/:project_id/packages/nuget/",
            any(routes::packages::handle_nuget_upload).layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/api/v4/projects/:project_id/packages/pypi",
            any(routes::packages::handle_pypi_upload).layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/api/v4/projects/:project_id/packages/debian/*path",
            any(routes::packages::handle_debian_upload),
        )
        .route(
            "/api/v4/projects/:project_id/packages/rpm/*path",
            any(routes::packages::handle_rpm_upload),
        )
        .route(
            "/api/v4/projects/:project_id/packages/rubygems/*path",
            any(routes::packages::handle_rubygems_upload),
        )
        .route(
            "/api/v4/projects/:project_id/packages/terraform/modules/*path",
            any(routes::packages::handle_terraform_upload),
        )
        .route(
            "/api/v4/projects/:project_id/packages/helm/api/:channel/charts",
            any(routes::packages::handle_helm_upload).layer(DefaultBodyLimit::disable()),
        )
        // Observability Backend
        .route(
            "/api/v4/projects/:project_id/observability/v1/traces",
            get(routes::observability::handle_observability_traces).post(routes::observability::handle_observability_traces),
        )
        .route(
            "/api/v4/projects/:project_id/observability/v1/logs",
            get(routes::observability::handle_observability_logs).post(routes::observability::handle_observability_logs),
        )
        .route(
            "/api/v4/projects/:project_id/observability/v1/metrics",
            get(routes::observability::handle_observability_metrics).post(routes::observability::handle_observability_metrics),
        )
        .route(
            "/api/v4/projects/:project_id/observability/v1/analytics",
            get(routes::observability::handle_observability_analytics),
        )
        .route(
            "/api/v4/projects/:project_id/observability/v1/services",
            get(routes::observability::handle_observability_services),
        )
        // Repository API
        .route(
            "/api/v4/projects/:project_id/repository/tree",
            get(routes::uploads::handle_repository_tree).fallback(proxy::proxy_handler),
        )
        .route(
            "/api/v4/projects/:project_id/repository/branches",
            get(routes::uploads::handle_repository_branches).fallback(proxy::proxy_handler),
        )
        .route(
            "/api/v4/projects/:project_id/repository/tags",
            get(routes::uploads::handle_repository_tags).fallback(proxy::proxy_handler),
        )
        .route(
            "/api/v4/projects/:project_id/repository/commits",
            get(routes::uploads::handle_repository_commits)
                .post(routes::uploads::handle_repository_commits),
        )
        .route(
            "/api/v4/projects/:project_id/repository/commits/:sha",
            get(routes::uploads::handle_repository_commits)
                .post(routes::uploads::handle_repository_commits),
        )
        .route(
            "/api/v4/projects/:project_id/repository/archive",
            get(routes::uploads::handle_repository_archive).fallback(proxy::proxy_handler),
        )
        .route(
            "/api/v4/projects/:project_id/repository/archive.zip",
            get(routes::uploads::handle_repository_archive).fallback(proxy::proxy_handler),
        )
        .route(
            "/api/v4/projects/:project_id/repository/archive.tar",
            get(routes::uploads::handle_repository_archive).fallback(proxy::proxy_handler),
        )
        .route(
            "/api/v4/projects/:project_id/repository/archive.tar.gz",
            get(routes::uploads::handle_repository_archive).fallback(proxy::proxy_handler),
        )
        .route(
            "/api/v4/projects/:project_id/repository/archive.tgz",
            get(routes::uploads::handle_repository_archive).fallback(proxy::proxy_handler),
        )
        .route(
            "/api/v4/projects/:project_id/repository/archive.tar.bz2",
            get(routes::uploads::handle_repository_archive).fallback(proxy::proxy_handler),
        )
        .route(
            "/api/v4/projects/:project_id/repository/archive.tbz",
            get(routes::uploads::handle_repository_archive).fallback(proxy::proxy_handler),
        )
        .route(
            "/api/v4/projects/:project_id/repository/archive.tbz2",
            get(routes::uploads::handle_repository_archive).fallback(proxy::proxy_handler),
        )
        .route(
            "/api/v4/projects/:project_id/repository/archive.tb2",
            get(routes::uploads::handle_repository_archive).fallback(proxy::proxy_handler),
        )
        .route(
            "/api/v4/projects/:project_id/repository/files/*path",
            get(routes::uploads::handle_repository_files)
                .head(routes::uploads::handle_repository_files)
                .post(routes::uploads::handle_repository_files)
                .put(routes::uploads::handle_repository_files)
                .patch(routes::uploads::handle_repository_files)
                .delete(routes::uploads::handle_repository_files),
        )
        // Wiki attachments
        .route(
            "/api/v4/projects/:project_id/wikis/attachments",
            post(routes::wiki::handle_wiki_attachment),
        )
        .route(
            "/api/v4/groups/:group_id/wikis/attachments",
            post(routes::wiki::handle_wiki_attachment),
        )
        // GraphQL
        .route(
            "/api/graphql",
            get(proxy::graphql_handler).post(proxy::graphql_handler),
        )
        // Project/Group/User avatars and uploads
        .route(
            "/api/v4/projects/:project_id/uploads",
            post(routes::uploads::handle_project_upload),
        )
        .route(
            "/api/v4/projects",
            get(routes::projects::handle_projects_index)
                .post(proxy::proxy_handler)
                .put(proxy::proxy_handler)
                .delete(proxy::proxy_handler),
        )
        .route(
            "/api/v4/projects/:project_id",
            get(routes::projects::handle_project_show)
                .put(proxy::proxy_handler)
                .delete(proxy::proxy_handler),
        )
        .route(
            "/api/v4/groups",
            get(proxy::proxy_handler)
                .post(proxy::proxy_handler)
                .put(proxy::proxy_handler)
                .delete(proxy::proxy_handler),
        )
        .route(
            "/api/v4/groups/:group_id",
            get(proxy::proxy_handler)
                .put(proxy::proxy_handler)
                .delete(proxy::proxy_handler),
        )
        .route(
            "/api/v4/organizations",
            get(proxy::proxy_handler)
                .post(proxy::proxy_handler)
                .put(proxy::proxy_handler)
                .delete(proxy::proxy_handler),
        )
        .route(
            "/api/v4/organizations/:org_id",
            get(proxy::proxy_handler)
                .put(proxy::proxy_handler)
                .delete(proxy::proxy_handler),
        )
        .route(
            "/api/v4/user/avatar",
            put(routes::uploads::handle_avatar_upload),
        )
        .route(
            "/api/v4/user",
            get(routes::user::handle_current_user)
                .put(proxy::proxy_handler)
                .delete(proxy::proxy_handler),
        )
        .route(
            "/api/v4/users",
            get(proxy::proxy_handler)
                .post(proxy::proxy_handler)
                .put(proxy::proxy_handler)
                .delete(proxy::proxy_handler),
        )
        .route(
            "/api/v4/users/:user_id",
            get(proxy::proxy_handler)
                .put(proxy::proxy_handler)
                .delete(proxy::proxy_handler),
        )
        // Remote mirrors
        .route(
            "/api/v4/projects/:project_id/remote_mirrors",
            get(proxy::proxy_handler).post(proxy::proxy_handler),
        )
        // Topics
        .route(
            "/api/v4/topics",
            get(proxy::proxy_handler)
                .post(proxy::proxy_handler)
                .put(proxy::proxy_handler)
                .delete(proxy::proxy_handler),
        )
        // Import
        .route(
            "/api/v4/groups/import",
            post(routes::import::handle_import_gitlab_group),
        )
        .route(
            "/api/v4/projects/import",
            post(routes::import::handle_import_gitlab_project),
        )
        .route(
            "/api/v4/projects/import-relation",
            post(routes::import::handle_import_relation),
        )
        .route(
            "/import/gitlab_project",
            post(routes::import::handle_import_gitlab_project),
        )
        .route(
            "/import/gitlab_group",
            post(routes::import::handle_import_gitlab_group),
        )
        // Metric images
        .route(
            "/api/v4/projects/:project_id/issues/:issue_id/metric_images",
            post(routes::uploads::handle_project_upload),
        )
        .route(
            "/api/v4/projects/:project_id/alert_management_alerts/:alert_id/metric_images",
            post(routes::uploads::handle_project_upload),
        )
        // Internal API (allowed endpoint for git SSH)
        .route(
            "/api/v4/internal/allowed",
            post(proxy::proxy_handler),
        )
        // WebSocket routes
        .route("/-/cable", get(proxy::proxy_websocket))
        .route("/-/cable/*path", get(proxy::proxy_websocket))
        // GET: static files under public/-/ (emojis, pwa-icons), else Rails.
        // POST/PUT/PATCH/DELETE must also match this path or Axum returns 405
        // (e.g. /-/user_settings/profile updates).
        .route(
            "/-/*path",
            get(serve_public_or_proxy)
                .post(proxy::proxy_handler)
                .put(proxy::proxy_handler)
                .patch(proxy::proxy_handler)
                .delete(proxy::proxy_handler),
        )
        // Assets (static files with long cache)
        .route("/assets/*path", get(staticpages::serve_static_file))
        // Generic uploads (file upload endpoints)
        .route("/uploads/*path", post(upload::handle_upload).get(proxy::proxy_handler))
        // Upload status/progress (specific patterns)
        .route("/uploads/progress/*path", get(upload::handle_upload_progress))
        // Download and stream
        .route("/download/*path", get(download::handle_download))
        .route("/stream/*path", get(download::handle_download_stream))
        // Git operations (generic)
        .route(
            "/git/*path",
            get(git::handle_git_request).post(git::handle_git_request),
        )
        .route("/git/clone/*path", get(git::handle_git_clone))
        // Catch-all API proxy (must be after all specific API routes)
        .route(
            "/api/*path",
            get(proxy::proxy_handler)
                .post(proxy::proxy_handler)
                .put(proxy::proxy_handler)
                .patch(proxy::proxy_handler)
                .delete(proxy::proxy_handler),
        )
        // Catch-all: proxy all other requests to backend
        .route(
            "/*path",
            get(proxy::proxy_handler)
                .post(proxy::proxy_handler)
                .put(proxy::proxy_handler)
                .patch(proxy::proxy_handler)
                .delete(proxy::proxy_handler),
        )
        .fallback(staticpages::error_page_fallback)
        .layer(
            ServiceBuilder::new()
                .layer(TraceLayer::new_for_http())
                .layer(CorsLayer::permissive())
                .layer(
                    CompressionLayer::new()
                        .br(true)
                        .zstd(true)
                        .compress_when(compression::GitPackSkipPredicate::new()),
                )
                .layer(middleware::from_fn(compression::mark_git_pack_skip_compress)),
        )
        .layer(middleware::from_fn(correlation::correlation_id_middleware))
        .layer(middleware::from_fn(rejectmethods::reject_methods_middleware))
        .layer(middleware::from_fn(bodylimit::body_limit_middleware))
        .layer(middleware::from_fn(loadshedding::load_shedding_middleware))
        .layer(middleware::from_fn_with_state(app_state.clone(), ratelimit::rate_limit_middleware))
        .layer(middleware::from_fn(device_detection::device_detection_middleware))
        .layer(middleware::from_fn(security_headers::security_headers_middleware))
        .with_state(app_state.clone());

    let addr: SocketAddr = cli
        .listen_addr
        .parse()
        .unwrap_or_else(|_| "127.0.0.1:8181".parse().unwrap());

    let tls_config = toml_config
        .as_ref()
        .and_then(|c| c.listeners.first())
        .and_then(|l| l.tls.clone());

    let health_state = app_state.health.clone();
    let backend_health_url = app_state.proxy.backend_url.join("/health").ok();
    let _health_handle: JoinHandle<()> = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        if let Some(url) = backend_health_url {
            if health::check_backend_health(url.as_ref()).await {
                health_state.set_ready(true).await;
                tracing::info!("Backend health check passed, ready to serve");
            } else {
                tracing::warn!("Backend health check failed, but proceeding anyway");
                health_state.set_ready(true).await;
            }
        } else {
            health_state.set_ready(true).await;
        }
    });

    let rate_limit_state = app_state.rate_limit.clone();
    let _rate_limit_handle: JoinHandle<()> = tokio::spawn(async move {
        let duration = std::time::Duration::from_secs(300);
        loop {
            tokio::time::sleep(duration).await;
            if let Some(ref rl) = rate_limit_state {
                rl.cleanup_expired().await;
            }
        }
    });

    if let Some(tls) = tls_config {
        tracing::info!("TLS enabled, starting HTTP/2 server on {}", addr);
        serve_with_tls(addr, app, &tls).await?;
    } else {
        if cli.listen_network == "unix" {
            let _ = std::fs::remove_file(&cli.listen_addr);
            let uds = tokio::net::UnixListener::bind(&cli.listen_addr)?;
            tracing::info!("Listening on unix socket {}", cli.listen_addr);
            serve_unix(uds, app).await?;
            return Ok(());
        } else {
            // Start Gitaly callback socket listener if configured
            if let Some(ref callback_socket) = cli.gitaly_callback_socket {
                if !callback_socket.is_empty() {
                    let callback_socket = callback_socket.clone();
                    let callback_app = app.clone();
                    
                    // Create directory for socket if needed
                    if let Some(parent) = std::path::Path::new(&callback_socket).parent() {
                        std::fs::create_dir_all(parent).ok();
                    }
                    
                    // Remove existing socket file
                    let _ = std::fs::remove_file(&callback_socket);
                    
                    let _gitaly_handle: JoinHandle<()> = tokio::spawn(async move {
                        match tokio::net::UnixListener::bind(&callback_socket) {
                            Ok(uds) => {
                                // Restrict the Gitaly callback socket to the `git`
                                // user/group instead of exposing the full workhorse
                                // router to every local process (was 0777).
                                #[cfg(unix)]
                                {
                                    use std::os::unix::fs::PermissionsExt;

                                    fn git_owner() -> Option<(u32, u32)> {
                                        let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
                                        for line in passwd.lines() {
                                            let mut parts = line.split(':');
                                            if parts.next()? != "git" {
                                                continue;
                                            }
                                            let _password = parts.next()?;
                                            let uid = parts.next()?.parse().ok()?;
                                            let gid = parts.next()?.parse().ok()?;
                                            return Some((uid, gid));
                                        }
                                        None
                                    }

                                    let owned = git_owner()
                                        .map(|(uid, gid)| {
                                            std::os::unix::fs::chown(
                                                &callback_socket,
                                                Some(uid),
                                                Some(gid),
                                            )
                                            .is_ok()
                                        })
                                        .unwrap_or(false);
                                    if let Ok(metadata) = std::fs::metadata(&callback_socket) {
                                        let mut perms = metadata.permissions();
                                        // Owner+group only when owned by git; fall back
                                        // to 0666 if the git user is unavailable so
                                        // Gitaly can still connect.
                                        perms.set_mode(if owned { 0o660 } else { 0o666 });
                                        let _ = std::fs::set_permissions(&callback_socket, perms);
                                    }
                                    if owned {
                                        tracing::info!(
                                            "Gitaly callback socket restricted to git (0660)"
                                        );
                                    } else {
                                        tracing::warn!(
                                            "git user not found; Gitaly callback socket left 0666"
                                        );
                                    }
                                }
                                tracing::info!("Gitaly callback socket listening on {}", callback_socket);
                                if let Err(e) = serve_unix(uds, callback_app).await {
                                    tracing::error!("Gitaly callback socket error: {}", e);
                                }
                            }
                            Err(e) => {
                                tracing::error!("Failed to bind Gitaly callback socket {}: {}", callback_socket, e);
                            }
                        }
                    });
                }
            }
            
            let listener = TcpListener::bind(addr).await?;
            tracing::info!("Listening on {}", addr);
            axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
                .with_graceful_shutdown(shutdown_signal())
                .await?;
        }
    }

    Ok(())
}

async fn serve_with_tls(
    addr: SocketAddr,
    app: Router,
    tls_config: &config::TlsConfig,
) -> anyhow::Result<()> {
    use rustls::ServerConfig;
    use rustls::pki_types::pem::PemObject;
    use std::sync::Arc;
    use tokio_rustls::TlsAcceptor;

    let cert_file = std::fs::File::open(&tls_config.certificate)
        .map_err(|e| anyhow::anyhow!("Failed to open certificate file: {}", e))?;
    let cert_reader = std::io::BufReader::new(cert_file);
    let certs: Vec<rustls::pki_types::CertificateDer<'static>> =
        rustls::pki_types::CertificateDer::pem_reader_iter(cert_reader)
            .collect::<Result<Vec<_>, _>>()?;

    let key_file = std::fs::File::open(&tls_config.key)
        .map_err(|e| anyhow::anyhow!("Failed to open key file: {}", e))?;
    let key_reader = std::io::BufReader::new(key_file);
    let key = rustls::pki_types::PrivateKeyDer::from_pem_reader(key_reader)
        .map_err(|e| anyhow::anyhow!("No private key found in key file: {}", e))?;

    let mut server_config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)?;

    server_config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];

    let tls_acceptor = TlsAcceptor::from(Arc::new(server_config));
    let listener = TcpListener::bind(addr).await?;
    tracing::info!("TLS server listening on {}", addr);

    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            result = listener.accept() => {
                let (tcp_stream, remote_addr) = result?;
                let tls_acceptor = tls_acceptor.clone();
                let app = app.clone();

                tokio::spawn(async move {
                    let tls_stream = match tls_acceptor.accept(tcp_stream).await {
                        Ok(stream) => stream,
                        Err(e) => {
                            tracing::error!("TLS handshake failed from {}: {}", remote_addr, e);
                            return;
                        }
                    };

                    let protocol = tls_stream.get_ref().1.alpn_protocol();
                    if protocol == Some(b"h2") {
                        tracing::debug!("HTTP/2 connection from {}", remote_addr);
                    } else {
                        tracing::debug!("HTTP/1.1 connection from {}", remote_addr);
                    }

                    let service = tower::ServiceBuilder::new().service(app);
                    let peer_ip = remote_addr.ip().to_string();
                    let inner = service.clone();
                    let service = tower::service_fn(
                        move |req: hyper::Request<hyper::body::Incoming>| {
                            let mut req = req.map(Body::new);
                            req.extensions_mut()
                                .insert(axum::extract::ConnectInfo(remote_addr));
                            ratelimit::attach_peer_addr(&mut req, peer_ip.clone());
                            let mut inner = inner.clone();
                            async move { tower::Service::call(&mut inner, req).await }
                        },
                    );

                    if let Err(e) =
                        hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new())
                            .serve_connection_with_upgrades(
                                hyper_util::rt::TokioIo::new(tls_stream),
                                hyper_util::service::TowerToHyperService::new(service),
                            )
                            .await
                    {
                        tracing::error!("Error serving connection from {}: {}", remote_addr, e);
                    }
                });
            }
            _ = &mut shutdown => {
                tracing::info!("TLS server shutting down gracefully");
                break;
            }
        }
    }

    Ok(())
}

async fn serve_unix(listener: tokio::net::UnixListener, app: Router) -> anyhow::Result<()> {
    loop {
        let (stream, _addr) = listener.accept().await?;
        let app = app.clone();

        tokio::spawn(async move {
            let service = tower::ServiceBuilder::new().service(app);

            if let Err(e) =
                hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new())
                    .serve_connection_with_upgrades(
                        hyper_util::rt::TokioIo::new(stream),
                        hyper_util::service::TowerToHyperService::new(service),
                    )
                    .await
            {
                tracing::error!("Error serving unix connection: {}", e);
            }
        });
    }
}

/// Try to serve a static file from public/-/ directory, otherwise proxy to Rails
async fn serve_public_or_proxy(
    State(app_state): State<AppState>,
    Path(subpath): Path<String>,
    req: Request<Body>,
) -> Result<Response, StatusCode> {
    let doc_root = &app_state.download.document_root;
    let rel_path = format!("-/{}", subpath);
    let file_path = doc_root.join(&rel_path);

    match tokio::fs::metadata(&file_path).await {
        Ok(meta) if meta.is_file() => {
            let file = tokio::fs::File::open(&file_path).await.map_err(|e| {
                tracing::error!("Failed to open public file {}: {}", rel_path, e);
                StatusCode::INTERNAL_SERVER_ERROR
            })?;

            use tokio_util::io::ReaderStream;
            let stream = ReaderStream::new(file);
            let body = Body::from_stream(stream);

            let mime = mime_guess::from_path(&file_path).first_or_octet_stream();
            let content_type = mime.to_string();
            let request_path = format!("/{}", rel_path);
            let mut headers = HeaderMap::new();
            headers.insert("content-type", content_type.parse().unwrap());
            headers.insert("content-length", meta.len().to_string().parse().unwrap());
            headers.insert("cache-control", "public, max-age=31536000, immutable".parse().unwrap());

            let response = (StatusCode::OK, headers, body).into_response();
            let surface = version_honeypot::surface_for_path(
                req.method(),
                &request_path,
                &content_type,
            );
            version_honeypot::record_probe(&app_state, surface, &request_path, req.headers())
                .await;
            Ok(version_honeypot::mask_response(response, &request_path, surface).await)
        }
        Ok(_) => Err(StatusCode::NOT_FOUND),
        Err(_) => {
            proxy::proxy_handler(State(app_state), req).await
        }
    }
}

async fn mobile_css() -> impl axum::response::IntoResponse {
    let css = include_str!("../assets/mobile-full.css");
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("content-type", "text/css; charset=utf-8".parse().unwrap());
    headers.insert("cache-control", "public, max-age=86400".parse().unwrap());
    (axum::http::StatusCode::OK, headers, css)
}
