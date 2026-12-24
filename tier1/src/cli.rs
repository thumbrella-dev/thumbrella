//! Native CLI / server entry point.
//!
//! Shared between the `tier1` and `tier2` binaries.  Each binary's `main.rs`
//! is a minimal stub that calls [`run`].
//!
//! ```text
//! <binary> serve                    # start the HTTP server
//! <binary> thumb <input> <output>   # thumbnail one source, write a JPEG
//! <binary> result <url>...          # thumbnail URLs, print result metadata
//! <binary> check                    # validate runtime config and dependencies
//! <binary> formats            # list all supported formats by kind
//! <binary> probe              # print TBR_PROBE=... for available external tools (tier3)
//! <binary> service            # print deployment config files
//! <binary> license            # print third-party license notices
//! <binary> version            # print build version
//! ```

use clap::{Parser, Subcommand};
use std::sync::Arc;
use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};

use crate::cook::Runtime;

//  CLI schema

#[derive(Parser)]
#[command(about = "Thumbrella - thumbnail and describe service")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Start the HTTP server.
    ///
    /// Port and other options come from environment variables (defaults).
    /// TBR_PORT (3114) serve port
    /// TBR_HANDSHAKE shared secret for service endpoints (pins and placeholders are public)
    /// TBR_TIER2 downstream tier2 connect string (URL + optional comma-separated headers)
    /// TBR_TIER3 downstream tier3 connect string (URL + optional comma-separated headers)
    /// TBR_PIN pin TTL in seconds (0 disables; defaults to the maximum cache TTL)
    Serve,

    /// Thumbnail a single source and write the JPEG to a file.
    ///
    /// `input` is a URL or a local filesystem path (promoted to a `file://`
    /// URL).  The rendered JPEG is written to `output`.  Exits non-zero when
    /// no thumbnail can be produced (placeholders included).
    Thumb {
        /// Source URL or local file path.
        #[arg(value_name = "INPUT")]
        input: String,

        /// Output file path for the JPEG thumbnail.
        #[arg(value_name = "OUTPUT")]
        output: String,

        /// Override the cache identity for this request.
        ///
        /// When omitted, the canonical form of the source URL is used.
        #[arg(long, value_name = "KEY")]
        key: Option<String>,

        /// Optionally provide an encoded cache string from a previous request.
        /// Send `uncached` to bypass the cache for this request.
        #[arg(long, value_name = "CACHE")]
        cache: Option<String>,
    },

    /// Thumbnail one or more URLs and print result metadata as JSON.
    ///
    /// All URLs are processed concurrently.  Default output is pretty-printed
    /// JSON with the base64 thumbnail abbreviated.  Pass `--raw` for compact,
    /// unabridged JSON (full base64 thumbnail).
    Result {
        /// Source URLs to thumbnail.
        #[arg(required = true)]
        urls: Vec<String>,

        /// Optionally provide an encoded cache string from a previous request.
        /// Send `uncached` to bypass the cache for this request.
        #[arg(long)]
        cache: Option<String>,

        /// Emit compact, unabridged JSON (full base64 thumbnail) instead of
        /// the default pretty output.
        #[arg(long)]
        raw: bool,

        /// Override the cache identity for these requests.
        ///
        /// When omitted, the canonical form of each source URL is used.  A
        /// single key applies to every URL in the invocation.
        #[arg(long, value_name = "KEY")]
        key: Option<String>,
    },

    /// Print server configuration and validate connected services.
    ///
    /// Reports tier status, cache config, account credentials, and concurrency
    /// limits.  Validates external dependencies (handoff servers, caches) where
    /// possible.  Output is private, not exposed on any HTTP endpoint.
    Check {
        /// Emit machine-readable JSON instead of the default pretty text.
        #[arg(long)]
        json: bool,
    },

    /// List all supported and known formats grouped by media kind.
    ///
    /// Shows every format extension the server can process, organised by
    /// FileKind category (image, video, audio, vector, document, geometry,
    /// archive, text, binary).  For tier 3 formats, shows which are
    /// available (subcommand found at startup) and which are disabled
    /// (subcommand missing).
    Formats {
        /// Emit machine-readable JSON instead of the default pretty text.
        #[arg(long)]
        json: bool,
    },

    /// Print the TBR_PROBE value listing available external tools (tier 3 only).
    ///
    /// Runs every environment probe (ignoring any existing `TBR_PROBE`) and
    /// prints the `TBR_PROBE=...` line that reproduces the result.  Set that
    /// variable in a container to skip startup probing entirely. Tier 3 allows
    /// up to 10 seconds per probe subprocess here, versus 3 seconds during
    /// normal startup.
    Probe,

    /// Print or write a deployment config file.
    ///
    /// Without an alias, lists the available files. Each file is embedded
    /// in this binary and adjusted for the running server: the compose
    /// image tag is pinned to this exact version, and the systemd unit
    /// points ExecStart at this executable.
    Service {
        /// Config file alias (omit to list the available files).
        alias: Option<String>,

        /// Write to a file instead of printing. Optional path argument;
        /// defaults to the file's usual name in the current directory.
        #[arg(long, value_name = "PATH", num_args = 0..=1, default_missing_value = "")]
        write: Option<String>,
    },

    /// Print the build version.
    Version,

    /// Print third-party license notices for all embedded dependencies.
    License,
}

//  Entry point

/// Initialise logging, parse arguments, and run the selected command.
///
/// Intended to be called directly from `#[tokio::main] async fn main()`.
pub async fn run() {
    run_with_hook(1, |rt| async { rt }).await;
}

/// Like [`run`], but allows the caller to inspect or modify the [`Runtime`]
/// immediately after startup, before any command is dispatched.
///
/// The `hook` receives the freshly constructed `Arc<Runtime>` and must return
/// an `Arc<Runtime>` (possibly the same one, possibly a new one built with
/// [`crate::renderer::with_renderer`]).
///
/// # Example tier 2 binary
/// ```ignore
/// tier1::cli::run_with_hook(|rt| async move {
///     tier1::with_renderer(rt, std::sync::Arc::new(tier2::Tier2Renderer::new()))
/// }).await;
/// ```
pub async fn run_with_hook<F, Fut>(tier: u8, hook: F)
where
    F: FnOnce(Arc<Runtime>) -> Fut,
    Fut: std::future::Future<Output = Arc<Runtime>>,
{
    run_with_server_ready_hook(tier, hook, || {}).await;
}

/// Like [`run_with_hook`], with a callback when `serve` has bound its listener.
pub async fn run_with_server_ready_hook<F, Fut, R>(tier: u8, hook: F, ready: R)
where
    F: FnOnce(Arc<Runtime>) -> Fut,
    Fut: std::future::Future<Output = Arc<Runtime>>,
    R: FnOnce() + Send + 'static,
{
    // Initialise the UX subsystem first, it controls all output.
    let ux = crate::ux::init();

    // Only enable tracing-driven logging in full mode.
    // In standard/minimal mode, all user-facing output goes through ux.
    if ux.style.show_raw_logs() {
        tracing_subscriber::registry()
            .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
            .with(tracing_subscriber::fmt::layer())
            .init();
    }

    let cli = Cli::parse();

    let runtime = if !matches!(
        cli.command,
        Command::Check { .. } | Command::Formats { .. } | Command::Service { .. } | Command::Probe
    ) {
        let cfg = crate::config::AppConfig::from_env();

        // Fail fast on handshake values that look like auth tokens.
        if let Some(ref hs) = cfg.handshake
            && crate::connect::looks_like_auth_token(hs)
        {
            ux.fatal(
                "TBR_HANDSHAKE looks like an auth token, this is almost certainly a mistake",
                "Auth tokens start with 'tbr_' and belong in the connect string or \
                     Authorization header, not in TBR_HANDSHAKE.  Set TBR_HANDSHAKE to a \
                     simple shared secret instead.",
            );
        }

        let rt = crate::startup::startup(&cfg).await;
        Some(hook(rt).await)
    } else {
        None
    };

    match cli.command {
        Command::Serve => run_server(runtime.unwrap(), ready).await,
        Command::Thumb { input, output, key, cache } => {
            run_thumb(input, output, key, cache, runtime.unwrap()).await;
        }
        Command::Result { urls, cache, raw, key } => {
            run_result(urls, cache, raw, key, runtime.unwrap()).await;
        }
        Command::Check { json } => run_check(json, tier).await,
        Command::Formats { json } => run_formats(json),
        Command::Probe => run_probe(tier),
        Command::Service { alias, write } => run_service(alias, write),
        Command::Version => run_version(tier),
        Command::License => run_license(),
    }
}

//  serve

const HTTP_CONCURRENCY_LIMIT: usize = 30;
const HTTP_BUFFER_CAPACITY: usize = 300;

fn buffered_requests(
    app: axum::Router,
) -> impl tower::Service<
    axum::extract::Request,
    Response = axum::response::Response,
    Error = axum::BoxError,
    Future: Send,
> + Clone
+ Send
+ 'static {
    // Wrap the complete router once; clones share one buffer and concurrency
    // limiter rather than creating independent limits per route or connection.
    tower::ServiceBuilder::new()
        .buffer(HTTP_BUFFER_CAPACITY)
        .concurrency_limit(HTTP_CONCURRENCY_LIMIT)
        .service(app)
}

async fn request_buffer_error(error: axum::BoxError) -> axum::response::Response {
    use axum::{
        Json,
        http::{StatusCode, header},
        response::IntoResponse,
    };
    tracing::error!("HTTP request buffer failed: {error}");
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
        ],
        Json(serde_json::json!({ "error": "server request queue unavailable" })),
    )
        .into_response()
}

async fn run_server(runtime: Arc<Runtime>, ready: impl FnOnce()) {
    use crate::{config::AppConfig, routes};
    use axum::{
        Router, ServiceExt,
        extract::DefaultBodyLimit,
        routing::{get, post},
    };
    use std::net::SocketAddr;

    let cfg = AppConfig::from_env();
    let ux = crate::ux::get();

    let app = Router::new()
        .route("/", get(routes::landing))
        .route("/favicon.ico", get(routes::favicon))
        .merge(routes::public_thumbnail_routes())
        .merge(
            Router::new()
                .route("/health", get(routes::health))
                // Aliases for the speculative handoff wakeup ping.  Same
                // handler and middleware as /health; a separate path keeps the
                // purpose visible in logs.  See tier1::prewarm.
                .route("/wake", get(routes::health))
                .route("/check", get(routes::health))
                .route("/thumb.jpeg", get(routes::thumb))
                .route("/thumb", get(routes::thumb))
                .route("/handoff", post(routes::handoff))
                .route(
                    "/batch",
                    post(routes::batch).layer(DefaultBodyLimit::max(routes::BATCH_MAX_BODY_BYTES)),
                )
                .fallback(routes::not_found)
                .layer(axum::middleware::from_fn_with_state(runtime.clone(), routes::require_handshake))
                .layer(axum::middleware::from_fn(routes::trace_batch_request)),
        )
        .layer(tower_http::cors::CorsLayer::permissive())
        .with_state(runtime);

    let addr = SocketAddr::from(([0, 0, 0, 0], cfg.port));

    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            ux.fatal(
                &format!("could not bind port {} - address already in use", cfg.port),
                &format!(
                    "Set TBR_PORT to a different port, or stop any existing \
                     server and try again.  (details: {e})"
                ),
            );
        }
    };
    ready();

    // Report the actual port (port 0 means the OS assigned an ephemeral port).
    let actual_port = listener.local_addr().map(|a| a.port()).unwrap_or(cfg.port);

    // Startup block - banner, hints, and connection info.
    ux.print_startup(
        actual_port,
        crate::TBR_VERSION,
        cfg.handshake.as_deref(),
        cfg.tier2.url.is_some(),
        cfg.tier3.url.is_some(),
    );

    // Run a lightweight diagnostic check and print a one-liner for each issue.
    //
    // We skip the port_available check here - the TcpListener::bind above
    // already either succeeded (we got a socket) or called fatal() and exited.
    // A second bind probe inside collect() would see the port as in-use by
    // this very server and produce a misleading false positive.
    {
        let mut report = crate::check::collect(&cfg);

        validate_handoff_health(&cfg, &mut report).await;

        let mut issues: Vec<String> = Vec::new();

        for (tier, validation) in [(2, &report.tier2_validation), (3, &report.tier3_validation)] {
            if matches!(validation.status, crate::check::ValidationStatus::Error) {
                issues.push(format!(
                    "tier {tier} validation failed: {}",
                    validation.message.as_deref().unwrap_or("validation failed")
                ));
            }
        }
        if matches!(report.cache_validation.status, crate::check::ValidationStatus::Error) {
            issues.push("cache backend is unreachable or misconfigured".into());
        }
        if matches!(report.trace_validation.status, crate::check::ValidationStatus::Error) {
            issues.push("trace log sink is misconfigured".into());
        }
        if matches!(report.handshake_validation.status, crate::check::ValidationStatus::Error) {
            issues.push("handshake value looks like an auth token".into());
        }
        if let Some(ref fc) = report.cache_file_check
            && !fc.writable
        {
            issues.push(format!("cache file path is not writable: {}", fc.path));
        }

        for issue in &issues {
            ux.print_startup_issue(issue);
        }
        if !issues.is_empty() {
            let _ = std::io::Write::write_all(&mut std::io::stdout(), b"\n");
        }
    }

    if ux.style.show_raw_logs() {
        tracing::info!(%addr, "listening");
    }

    let app = axum::error_handling::HandleError::new(buffered_requests(app), request_buffer_error);
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(shutdown_signal())
        .await
        .unwrap();
}

#[cfg(test)]
mod http_limit_tests {
    use super::*;
    use axum::{
        Router,
        body::Body,
        extract::State,
        http::{Request, StatusCode},
        routing::get,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::{Semaphore, mpsc};
    use tower::{Service, ServiceExt};

    #[derive(Clone)]
    struct TestState {
        active: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
        started: mpsc::UnboundedSender<()>,
        finish: Arc<Semaphore>,
    }

    struct ActiveGuard(Arc<AtomicUsize>);

    impl Drop for ActiveGuard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    async fn blocked(State(state): State<TestState>) -> StatusCode {
        let active = state.active.fetch_add(1, Ordering::SeqCst) + 1;
        let _active = ActiveGuard(state.active.clone());
        state.peak.fetch_max(active, Ordering::SeqCst);
        state.started.send(()).unwrap();
        state.finish.acquire().await.unwrap().forget();
        StatusCode::OK
    }

    #[tokio::test]
    async fn global_limit_is_shared_across_routes_and_clones_and_buffer_applies_backpressure() {
        let (started, mut observed) = mpsc::unbounded_channel();
        let state = TestState {
            active: Arc::new(AtomicUsize::new(0)),
            peak: Arc::new(AtomicUsize::new(0)),
            started,
            finish: Arc::new(Semaphore::new(0)),
        };
        let app = Router::new()
            .route("/first", get(blocked))
            .route("/second", get(blocked))
            .with_state(state.clone());
        let mut service = buffered_requests(app);
        let mut requests = Vec::new();
        for index in 0..HTTP_CONCURRENCY_LIMIT {
            let uri = if index % 2 == 0 { "/first" } else { "/second" };
            requests.push(tokio::spawn(
                service.clone().oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap()),
            ));
            tokio::time::timeout(std::time::Duration::from_secs(2), observed.recv())
                .await
                .unwrap()
                .unwrap();
        }
        assert_eq!(state.active.load(Ordering::SeqCst), 30);

        // Tower's worker can hold one waiting request outside its channel.
        let request = || Request::builder().uri("/second").body(Body::empty()).unwrap();
        requests.push(tokio::spawn(service.ready().await.unwrap().call(request())));
        tokio::task::yield_now().await;
        for _ in 0..HTTP_BUFFER_CAPACITY {
            let ready = tokio::time::timeout(std::time::Duration::from_secs(2), service.ready())
                .await
                .unwrap()
                .unwrap();
            requests.push(tokio::spawn(ready.call(request())));
        }
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(30), service.ready()).await.is_err()
        );
        assert!(observed.try_recv().is_err());
        assert_eq!(state.active.load(Ordering::SeqCst), 30);

        state.finish.add_permits(requests.len());
        for request in requests {
            let response = tokio::time::timeout(std::time::Duration::from_secs(5), request)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }
        assert_eq!(state.peak.load(Ordering::SeqCst), 30);
        assert_eq!(state.active.load(Ordering::SeqCst), 0);
        assert!(service.ready().await.is_ok());
    }

    #[tokio::test]
    async fn cancelling_active_and_queued_requests_does_not_leak_capacity() {
        let (started, mut observed) = mpsc::unbounded_channel();
        let state = TestState {
            active: Arc::new(AtomicUsize::new(0)),
            peak: Arc::new(AtomicUsize::new(0)),
            started,
            finish: Arc::new(Semaphore::new(0)),
        };
        let service =
            buffered_requests(Router::new().route("/", get(blocked)).with_state(state.clone()));
        let request = || Request::new(Body::empty());
        let mut active = Vec::new();
        for _ in 0..HTTP_CONCURRENCY_LIMIT {
            active.push(tokio::spawn(service.clone().oneshot(request())));
            tokio::time::timeout(std::time::Duration::from_secs(2), observed.recv())
                .await
                .unwrap()
                .unwrap();
        }
        let queued = tokio::spawn(service.clone().oneshot(request()));
        tokio::task::yield_now().await;
        assert!(observed.try_recv().is_err());
        queued.abort();
        assert!(queued.await.unwrap_err().is_cancelled());
        let cancelled = active.pop().unwrap();
        cancelled.abort();
        assert!(cancelled.await.unwrap_err().is_cancelled());

        active.push(tokio::spawn(service.clone().oneshot(request())));
        tokio::time::timeout(std::time::Duration::from_secs(2), observed.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.active.load(Ordering::SeqCst), HTTP_CONCURRENCY_LIMIT);
        state.finish.add_permits(HTTP_CONCURRENCY_LIMIT);
        for request in active {
            let response = tokio::time::timeout(std::time::Duration::from_secs(2), request)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }
        assert_eq!(state.active.load(Ordering::SeqCst), 0);
        assert_eq!(state.peak.load(Ordering::SeqCst), HTTP_CONCURRENCY_LIMIT);
    }
}

/// Wait for a shutdown signal (SIGTERM or SIGINT).
///
/// On Unix, SIGTERM is sent by `docker stop` and container orchestrators.
/// SIGINT is sent by Ctrl+C in a local terminal.  This future resolves
/// when either is received, allowing the server to drain in-flight requests
/// and shut down cleanly instead of being force-killed after the Docker
/// stop timeout.
async fn shutdown_signal() {
    let ux = crate::ux::get();
    let show = ux.style.show_raw_logs();

    let ctrl_c = async {
        tokio::signal::ctrl_c().await.expect("failed to install Ctrl+C handler");
        if show {
            tracing::info!("received SIGINT, shutting down");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
        if show {
            tracing::info!("received SIGTERM, shutting down");
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    if show {
        tracing::info!("shutdown signal received, draining connections");
    }
}

//  thumb (CLI)

/// Promote a bare filesystem path to a `file://` URL.
///
/// Paths that already have a scheme (`http://`, `https://`, `file://`) are
/// returned unchanged.  A relative path is resolved against the current working
/// directory; `C:data` is drive-relative on Windows and so counts as relative.
/// A path that cannot be made absolute is returned as given, with no URL
/// invented for it, and the fetch reports it.
pub fn promote_url(raw: &str) -> String {
    if raw.starts_with("http://") || raw.starts_with("https://") || raw.starts_with("file://") {
        return raw.to_string();
    }
    // `join` discards the base when the path is already absolute, so an absolute
    // path passes through and a relative one resolves against the working
    // directory.
    let path = std::path::Path::new(raw);
    let abs = std::env::current_dir().map_or_else(|_| path.to_path_buf(), |cwd| cwd.join(path));
    match crate::local_path::path_for_file_url(&abs.to_string_lossy()) {
        Some(url_path) => format!("file://{url_path}"),
        None => raw.to_string(),
    }
}

/// Normalise a `--key` value: trim whitespace and treat an empty result as
/// absent, matching the server's handling of request-level keys.
fn normalize_cli_key(key: Option<String>) -> Option<String> {
    key.map(|k| k.trim().to_owned()).filter(|k| !k.is_empty())
}

/// Log the cook's per-phase timing breakdown under `TBR_LOG=full`.
fn log_cook_timing(result: &crate::ThumbResult, trace: &crate::ThumbTrace) {
    if !crate::ux::show_raw_logs() {
        return;
    }
    eprintln!(
        "[cook] total={:.1}ms io={:.1}ms inspect={:.1}ms render={:.1}ms deliver={:.1}ms download={}B",
        result.duration * 1000.0,
        trace.io_secs * 1000.0,
        trace.inspect_secs * 1000.0,
        trace.render_secs * 1000.0,
        trace.deliver_secs * 1000.0,
        trace.download_bytes
    );
}

async fn run_result(
    urls: Vec<String>,
    cache_str: Option<String>,
    raw: bool,
    key: Option<String>,
    runtime: Arc<Runtime>,
) {
    use crate::{ThumbCook, cook::InputSpec};
    use futures::stream::{FuturesUnordered, StreamExt};

    let (cache, cache_disabled) = crate::request::decode_cache_field(cache_str.as_deref());
    let key = normalize_cli_key(key);

    let mut pool = FuturesUnordered::new();
    for url_arg in urls {
        let is_local = !url_arg.contains("://") || url_arg.starts_with("file://");
        let url = promote_url(&url_arg);
        let input = InputSpec {
            url,
            cache: cache.clone(),
            allow_local: is_local,
            key: key.clone(),
            cache_disabled,
        };
        pool.push(ThumbCook::from_input(input, Arc::clone(&runtime)).run());
    }

    let mut results: Vec<crate::ThumbResult> = Vec::with_capacity(pool.len());
    while let Some((result, trace, mut after)) = pool.next().await {
        after.drain_spawn();
        log_cook_timing(&result, &trace);
        results.push(result);
    }

    for result in &results {
        if raw {
            // --raw: compact, unabridged JSON (full base64 thumbnail).
            println!("{}", serde_json::to_string(result).unwrap());
        } else {
            // Default: pretty-printed JSON with the base64 thumbnail
            // abbreviated.  Serialise to Value so we can swap the thumbnail
            // for a short placeholder string (replacing the Vec<u8> would
            // re-encode as base64, so we do it post-serialise).
            let mut value = serde_json::to_value(result).unwrap();
            if let Some(media) = value.get_mut("media")
                && let Some(thumb) = media.get("thumbnail").and_then(|v| v.as_str())
                && thumb.len() > 200
            {
                media["thumbnail"] =
                    serde_json::Value::String(format!("<base64 jpeg data: {} bytes>", thumb.len()));
            }
            let pretty = serde_json::to_string_pretty(&value).unwrap();
            let ux = crate::ux::get();
            println!("{}", ux.colorize_json(&pretty));
        }
    }
}

/// Thumbnail a single source and write the JPEG to `output`.
///
/// `input` is a URL or a local filesystem path (promoted to a `file://` URL).
/// Exits non-zero when no thumbnail can be produced or the output cannot be
/// written.  Placeholder results (no real thumbnail) are treated as failures.
async fn run_thumb(
    input: String,
    output: String,
    key: Option<String>,
    cache_str: Option<String>,
    runtime: Arc<Runtime>,
) {
    use crate::{ThumbCook, cook::InputSpec};

    let (cache, cache_disabled) = crate::request::decode_cache_field(cache_str.as_deref());
    let is_local = !input.contains("://") || input.starts_with("file://");
    let input_spec = InputSpec {
        url: promote_url(&input),
        cache,
        allow_local: is_local,
        key: normalize_cli_key(key),
        cache_disabled,
    };

    let cook = ThumbCook::from_input(input_spec, Arc::clone(&runtime));
    let (result, trace, mut after) = cook.run().await;
    after.drain_spawn();
    log_cook_timing(&result, &trace);

    let ux = crate::ux::get();

    let Some(media) = result.media.as_ref() else {
        ux.fatal(
            &format!("no result for {} (key: {})", result.url, result.key),
            "the source could not be fetched or recognised",
        );
    };

    if media.thumbnail.is_empty() {
        let reason = if !media.placeholder.is_empty() {
            format!(" (placeholder: {})", media.placeholder)
        } else if let Some(msg) = result.message.as_deref().filter(|m| !m.is_empty()) {
            format!(" ({msg})")
        } else {
            String::new()
        };
        ux.fatal(
            &format!("no thumbnail for {}{} (key: {})", result.url, reason, result.key),
            "the source may be unsupported, or the server could not render it",
        );
    }

    if let Err(e) = std::fs::write(&output, &media.thumbnail) {
        let msg = e.to_string();
        ux.fatal(&format!("could not write {output}"), &msg);
    }

    println!("wrote {output}  ({} bytes)  key: {}", media.thumbnail.len(), result.key);
}

//  check

async fn run_check(json: bool, tier: u8) {
    use crate::{check, config::AppConfig};

    let cfg = AppConfig::from_env();
    let mut report = check::collect(&cfg);
    report.build_tier = Some(tier);

    // For cloud: cache backends, perform the async health check that
    // validate_dsn skipped.  This sends a dummy /cache/lookup to verify
    // the auth token and cloud endpoint.
    if let Some(ref dsn) = cfg.cache_url
        && dsn.starts_with("cloud:")
    {
        let rest = dsn.strip_prefix("cloud:").unwrap_or("");
        let target = crate::connect::parse_connect_target(Some(rest.to_string()));
        match crate::cache::cloud::ping_cloud_backend(&target).await {
            Ok(()) => {
                report.cache_validation = check::Validation::ok();
            }
            Err(e) => {
                report.cache_validation = check::Validation::error(e);
                report.healthy = false;
            }
        }
    }

    validate_handoff_health(&cfg, &mut report).await;

    // Recalculate healthy after async checks may have corrected the
    // TCP-only validation from collect().
    if !report.healthy {
        report.healthy = report.additional_errors.is_empty()
            && !matches!(report.tier2, check::TierStatus::Error)
            && !matches!(report.tier3, check::TierStatus::Error)
            && !matches!(report.tier2_validation.status, check::ValidationStatus::Error)
            && !matches!(report.tier3_validation.status, check::ValidationStatus::Error)
            && !matches!(report.cache_validation.status, check::ValidationStatus::Error)
            && !matches!(report.pin_validation.status, check::ValidationStatus::Error)
            && !matches!(report.trace_validation.status, check::ValidationStatus::Error)
            && !matches!(report.handshake_validation.status, check::ValidationStatus::Error)
            && report.port_available
            && report
                .cache_file_check
                .as_ref()
                .and_then(|fc| fc.sqlite_validation.as_ref())
                .is_none_or(|validation| validation.status != check::ValidationStatus::Error);
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&report).unwrap());
    } else {
        report.print_pretty();
    }

    if !report.healthy {
        std::process::exit(1);
    }
}

async fn validate_handoff_health(
    cfg: &crate::config::AppConfig,
    report: &mut crate::check::CheckReport,
) {
    use crate::check::Validation;

    for (target, validation) in [
        (&cfg.tier2, &mut report.tier2_validation),
        (&cfg.tier3, &mut report.tier3_validation),
    ] {
        if let Some(url) = target.url.as_deref() {
            *validation = match check_handoff_health(url, &target.headers).await {
                Ok(()) => Validation::ok(),
                Err(e) => {
                    report.healthy = false;
                    Validation::error(e)
                }
            };
        }
    }
}

/// Verify a handoff target's `/health` response, including cloud token validity.
async fn check_handoff_health(
    url: &str,
    headers: &std::collections::HashMap<String, String>,
) -> Result<(), String> {
    let health_url = format!("{}/health", url.trim_end_matches('/'));

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .map_err(|e| format!("failed to create HTTP client: {e}"))?;

    let mut request = client.get(&health_url);
    for (name, value) in headers {
        request = request.header(name, value);
    }
    let resp = request.send().await.map_err(|e| format!("health check failed: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("health returned HTTP {}", resp.status().as_u16()));
    }

    let body: serde_json::Value =
        resp.json().await.map_err(|e| format!("health response parse error: {e}"))?;

    if body.get("status").and_then(|v| v.as_str()) != Some("ok")
        || body.get("thumbrella").and_then(|v| v.as_u64()).is_none()
    {
        return Err(
            "invalid Thumbrella health response: expected status: ok and a numeric thumbrella version"
                .to_string(),
        );
    }

    match body.get("token") {
        None | Some(serde_json::Value::Bool(true)) => Ok(()),
        Some(serde_json::Value::Bool(false)) => {
            Err("token rejected by cloud server (token: false)".to_string())
        }
        Some(_) => Err("health response has an invalid token field: expected a boolean".to_string()),
    }
}

//  formats

/// Run the `formats` CLI command: print every known format grouped by media kind.
fn run_formats(json: bool) {
    use crate::config::AppConfig;
    use crate::dispatch::format_manifest;
    use crate::media::FileKind;
    use std::collections::BTreeMap;

    let cfg = AppConfig::from_env();
    let manifest = format_manifest();
    let ux = crate::ux::get();

    // Determine tier availability for the availability column.
    let tier2_available = cfg.tier2.url.is_some()
        || crate::check::TIER2_BUILTIN.load(std::sync::atomic::Ordering::Acquire);
    let tier3_available = cfg.tier3.url.is_some()
        || crate::check::TIER3_BUILTIN.load(std::sync::atomic::Ordering::Acquire);

    // Group entries by FileKind, picking the lowest tier for each extension
    // (some extensions appear under multiple tiers).
    let mut by_kind: BTreeMap<FileKind, BTreeMap<&str, &crate::dispatch::FormatEntry>> =
        BTreeMap::new();
    for entry in manifest {
        let exts = by_kind.entry(entry.kind).or_default();
        // Keep the lowest-tier entry for each extension.
        exts.entry(entry.extension)
            .and_modify(|existing| {
                if entry.tier < existing.tier {
                    *existing = entry;
                }
            })
            .or_insert(entry);
    }

    if json {
        #[derive(serde::Serialize)]
        struct FormatsOutput {
            tier2_available: bool,
            tier3_available: bool,
            groups: Vec<KindGroup>,
        }
        #[derive(serde::Serialize)]
        struct KindGroup {
            kind: String,
            extensions: Vec<ExtEntry>,
        }
        #[derive(serde::Serialize)]
        struct ExtEntry {
            extension: String,
            label: String,
            tier: u8,
            renderer: String,
            shortcut: bool,
            available: bool,
        }

        let groups: Vec<KindGroup> = by_kind
            .iter()
            .map(|(kind, exts)| {
                let mut entries: Vec<ExtEntry> = exts
                    .values()
                    .map(|e| {
                        let available = match e.tier {
                            1 => true,
                            2 => tier2_available,
                            3 => tier3_available && crate::dispatch::tier3_can_handle(e.extension),
                            _ => false,
                        };
                        ExtEntry {
                            extension: e.extension.to_string(),
                            label: e.label.to_string(),
                            tier: e.tier,
                            renderer: e.handlers_label(),
                            shortcut: e.shortcut,
                            available,
                        }
                    })
                    .collect();
                entries.sort_by(|a, b| a.extension.cmp(&b.extension));
                KindGroup {
                    kind: format!("{:?}", kind).to_lowercase(),
                    extensions: entries,
                }
            })
            .collect();

        println!(
            "{}",
            serde_json::to_string_pretty(&FormatsOutput {
                tier2_available,
                tier3_available,
                groups,
            })
            .unwrap()
        );
        return;
    }

    // Pretty-print.
    // Kind ordering: Image, Video, Audio, Vector, Document, Geometry,
    //                Archive, Text, Binary, Unknown
    let kind_order: &[FileKind] = &[
        FileKind::Image,
        FileKind::Video,
        FileKind::Audio,
        FileKind::Vector,
        FileKind::Document,
        FileKind::Geometry,
        FileKind::Archive,
        FileKind::Text,
        FileKind::Binary,
        FileKind::Unknown,
    ];

    println!("Thumbrella - Supported Formats\n");

    let mut total_defined: usize = 0;
    let mut total_enabled: usize = 0;

    for &kind in kind_order {
        let Some(exts) = by_kind.get(&kind) else {
            continue;
        };
        let kind_name = format!("{:?}", kind);
        let count = exts.len();
        println!(
            "  {} {}",
            ux.bold(&kind_name),
            ux.dim(&format!("({count} {})", if count == 1 { "format" } else { "formats" })),
        );

        let mut sorted: Vec<_> = exts.values().collect();
        sorted.sort_by_key(|e| e.extension);

        for e in &sorted {
            let tier_str = format!("tier {}", e.tier);
            let (tier_col, enabled) = match e.tier {
                1 => (ux.green(&tier_str), true),
                2 if tier2_available => (ux.green(&tier_str), true),
                2 => (ux.yellow(&format!("{tier_str} (unavailable)")), false),
                3 if tier3_available && crate::dispatch::tier3_can_handle(e.extension) => {
                    (ux.green(&tier_str), true)
                }
                3 => (ux.yellow(&format!("{tier_str} (unavailable)")), false),
                _ => (tier_str.to_string(), false),
            };
            if enabled {
                total_enabled += 1;
            }
            total_defined += 1;
            let shortcut_mark = if e.shortcut { ux.dim(" [shortcut]") } else { String::new() };
            println!("    {:<8}  {:<24}  {}{}", e.extension, e.label, tier_col, shortcut_mark,);
        }
        println!();
    }

    // External tools found/missing (registered by tier3).
    if let Some((found, missing)) = crate::check::format_tools() {
        println!("  {}", ux.bold("External Tools"));
        if !found.is_empty() {
            println!("    found:   {}", found.join(", "));
        }
        if !missing.is_empty() {
            println!("    missing: {}", missing.join(", "));
        }
        println!();
    }

    // Summary
    println!(
        "  {}  {} defined, {} enabled",
        ux.bold("Summary:"),
        total_defined,
        ux.green(&total_enabled.to_string()),
    );
    println!();

    // Legend
    println!("  Legend:");
    println!("    {}  tier available and configured", ux.green("tier N"));
    println!(
        "    {}  tier not configured (format will use placeholder)",
        ux.yellow("tier N (unavailable)")
    );
    println!(
        "    {}  shortcut: tier 1 can extract embedded thumbnail without full decode",
        ux.dim("[shortcut]")
    );
    println!();
    println!("  Tier 1 formats are always available.");
    if !tier2_available {
        println!("  Tier 2 is NOT configured - set TBR_TIER2 to enable.");
    }
    if !tier3_available {
        println!("  Tier 3 is NOT configured - set TBR_TIER3 to enable.");
    }
}

//  probe

/// Print the `TBR_PROBE=...` value computed by the environment probe.
///
/// Only tier 3 runs environment probes; earlier tiers reject this command
/// rather than printing an empty value.
fn run_probe(tier: u8) {
    if tier < 3 {
        crate::ux::get().warn_message("Probe only available in tier3 builds.");
        std::process::exit(1);
    }

    match crate::check::probe_envvar() {
        Some(value) => println!("{value}"),
        None => println!("TBR_PROBE="),
    }
}

//  version

fn run_version(tier: u8) {
    println!("thumbrella {}  (tier {tier})", crate::TBR_VERSION);
}

//  license

fn run_license() {
    print!("{}", include_str!("license.txt"));
}

//  service

/// One embedded deployment config file, keyed by alias.
struct ServiceFile {
    alias: &'static str,
    /// One-line description shown by the listing.
    desc: &'static str,
    /// Default file name for `--write` without a path.
    file: &'static str,
    body: &'static str,
}

/// Deployment config files from the repo `service/` directory, embedded
/// at compile time.  Each file is valid as-is; [`service_body`] adjusts
/// it for the running binary before printing.
const SERVICE_FILES: &[ServiceFile] = &[
    ServiceFile {
        alias: "compose",
        desc: "Docker Compose with persistent sqlite cache",
        file: "compose.yml",
        body: include_str!("../../service/compose.yml"),
    },
    ServiceFile {
        alias: "systemd",
        desc: "systemd unit for bare-metal Linux",
        file: "thumbrella.service",
        body: include_str!("../../service/thumbrella.service"),
    },
    ServiceFile {
        alias: "windows",
        desc: "Windows service setup instructions for NSSM",
        file: "windows.md",
        body: include_str!("../../service/windows.md"),
    },
];

/// Return a file body adjusted for the running binary.
///
/// - compose: pin the image tag to this exact version.
/// - systemd: point ExecStart at this executable, when discoverable.
fn service_body(sf: &ServiceFile) -> String {
    let body = sf.body.to_string();
    match sf.alias {
        "compose" => body
            .replace("thumbrella/server:latest", &format!("thumbrella/server:{}", crate::TBR_VERSION)),
        "systemd" => match std::env::current_exe() {
            Ok(exe) if exe.is_absolute() => {
                body.replace("/usr/local/bin/thumbrella", &exe.to_string_lossy())
            }
            _ => body,
        },
        _ => body,
    }
}

fn run_service(alias: Option<String>, write: Option<String>) {
    let ux = crate::ux::get();

    let Some(alias) = alias else {
        println!("{}", ux.bold("Thumbrella service config files"));
        println!(
            "Print one of the service files to show or write a service configuration with instructions."
        );
        println!();
        for sf in SERVICE_FILES {
            // Pad manually - format specs count ANSI escape bytes, which
            // would break the column alignment.
            let pad = " ".repeat(10usize.saturating_sub(sf.alias.len()));
            println!("  {}{} {}", ux.bold(sf.alias), pad, ux.dim(sf.desc));
        }
        println!();
        println!("  {} thumbrella service {}", ux.dim("Print one:"), ux.bold("<alias>"));
        println!(
            "  {} thumbrella service {} {}",
            ux.dim("Write a file:"),
            ux.bold("<alias>"),
            ux.bold("--write [path]")
        );
        println!("  {} https://thumbrella.dev/docs/server/", ux.dim("Server Docs:"));
        return;
    };

    let Some(sf) = SERVICE_FILES.iter().find(|sf| sf.alias == alias.as_str()) else {
        ux.fatal(
            &format!("no service config file named \"{alias}\""),
            "run \"thumbrella service\" with no arguments to list them",
        );
    };

    let body = service_body(sf);

    match write {
        None => print!("{body}"),
        Some(path) => {
            let path = if path.is_empty() {
                std::path::PathBuf::from(sf.file)
            } else {
                std::path::PathBuf::from(&path)
            };
            // Refuse to clobber - the whole point of printing to stdout
            // by default is that users can edit these files afterwards.
            if path.exists() {
                ux.fatal(
                    &format!("{} already exists", path.display()),
                    "delete it first, or pass a different path with --write <path>",
                );
            }
            if let Err(e) = std::fs::write(&path, &body) {
                ux.fatal(
                    &format!("could not write {}: {e}", path.display()),
                    "check that the directory exists and is writable",
                );
            }
            println!("wrote {}", path.display());
        }
    }
}
