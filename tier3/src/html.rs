//! HTML web page snapshots via `playwright-cli`.
//!
//! This renderer is deliberately different from the other tier-3 backends:
//! it never stages the source bytes.  Tier 1 has already proved the URL
//! returns a successful HTML response, and the browser loads the page itself
//! (so relative CSS, fonts, and images resolve exactly as they would in a
//! browser).  The original URL is handed to `playwright-cli`, the viewport is
//! sized, and the screenshot is read back from the scratch arena.
//!
//! The same path serves MHTML web archives: they are self-contained pages, so
//! the browser renders them without any unpacking on our side.  Local inputs
//! (`file://`) are enabled in the session configuration.
//!
//! # Environment contract
//!
//! Thumbrella does not install, configure, or select a browser.  It expects a
//! working `playwright-cli` on `$PATH` with a browser already downloaded, and
//! leaves the engine choice to Playwright's own configuration (for example a
//! `~/.playwright/cli.config.json` with `{"browser":{"browserName":"chromium"}}`
//! when using a Playwright-managed browser instead of the default `chrome`
//! channel):
//!
//! ```text
//! npm install -g @playwright/cli
//! playwright-cli install-browser chromium
//! ```
//!
//! Availability is detected by the shared environment probe, which simply runs
//! `playwright-cli --version`; if the CLI cannot be invoked the backend is
//! reported unavailable and HTML falls back to the normal document placeholder.
//!
//! Only the viewport is fixed, because it is part of the output contract.

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use image::DynamicImage;
use tier1::RenderCook;
use tier1::renderer::RenderOutput;

use crate::scratch::ScratchArena;

/// Name under which the handler is registered in the environment check.
pub const HANDLER_NAME: &str = "playwright_cli";

/// `mhtml` is a self-contained web archive: the browser loads it through the
/// same `file://` or `http(s)://` URL path as a live page, so it needs no
/// special handling beyond being recognised as a document.

/// Command invoked for a snapshot.
const CLI_BINARY: &str = "playwright-cli";

const START_NETWORK_ACCOUNTING: &str = r#"async page => {
    page.__thumbrellaSizes = [];
    page.on("requestfinished", request => {
        page.__thumbrellaSizes.push(request.sizes().then(
            sizes => ({ bytes: sizes.responseBodySize }),
            error => ({ error: String(error) })
        ));
    });
}"#;

const READ_NETWORK_ACCOUNTING: &str = r#"async page => {
    const sizes = await Promise.all(page.__thumbrellaSizes);
    const failed = sizes.find(size => size.error);
    if (failed) throw new Error(failed.error);
    return sizes.reduce((total, size) => total + size.bytes, 0);
}"#;

/// Bytes reserved in the scratch arena for a screenshot.
const MAX_SNAPSHOT_BYTES: u64 = 128 * 1024 * 1024;

/// Browser viewport used for snapshots.  5:4 matches the Thumbrella output
/// canvas, so the screenshot fills the canvas without letterboxing, and
/// 1000x800 is an exact 4x reduction to the 250x200 default thumbnail -
/// integer decimation stays sharper than an arbitrary ratio.
const VIEWPORT: (u32, u32) = (1000, 800);

/// Browser switches applied to every snapshot session.
///
/// These do not change the rendered pixels - a render with and without them
/// is byte-identical - and they do not measurably change timing, because
/// rasterization is only a few dozen milliseconds of the render.  They are
/// here to shrink what the runtime depends on: no GPU stack, no shared-memory
/// backing, no first-run or background-update work, no text subpixel/LCD
/// rendering paths.
const LAUNCH_ARGS: &[&str] = &[
    "--disable-gpu",
    "--disable-dev-shm-usage",
    "--disable-accelerated-2d-canvas",
    "--disable-gpu-compositing",
    "--font-render-hinting=none",
    "--disable-lcd-text",
    "--hide-scrollbars",
    "--no-first-run",
    "--no-default-browser-check",
    "--disable-background-networking",
    "--disable-component-update",
    "--disable-default-apps",
    "--disable-sync",
    "--disable-extensions",
];

/// Monotonic suffix so concurrent renders never share a browser session.
static SESSION_COUNTER: AtomicU64 = AtomicU64::new(0);

/// True when `ext` is rendered by this module.
pub fn is_html_extension(ext: &str) -> bool {
    tier1::dispatch::handles(ext, 3, tier1::dispatch::Handler::Playwright)
}

/// True when the backend passed the startup probe.
pub fn is_available() -> bool {
    crate::env_check::cached_report()
        .and_then(|r| r.backends.get(HANDLER_NAME).map(|b| b.available))
        .unwrap_or(false)
}

//  Render

/// Render an HTML page to an image.
///
/// Returns `false` when the format is not ours or Playwright is unavailable,
/// letting the pipeline fall through to the placeholder / handoff path.
pub async fn render(cook: &mut dyn RenderCook, ext: &str) -> bool {
    if !is_html_extension(ext) {
        return false;
    }
    if !is_available() {
        cook.note(&format!("HTML snapshot requires {HANDLER_NAME} (playwright-cli)"));
        return false;
    }

    // The body is never consumed: Chromium fetches the page itself so that
    // relative resources and scripts run against the real origin.
    let url = cook.input_url().to_string();
    let result = tokio::task::spawn_blocking(move || snapshot(&url)).await;

    match result {
        Ok(Ok((image, browser_bytes))) => {
            match browser_bytes {
                Ok(bytes) => cook.add_external_download_bytes(bytes),
                Err(error) => {
                    tier1::ux::get()
                        .warn_message(&format!("browser download size unavailable: {error}"));
                    cook.add_external_download_bytes(0);
                }
            }
            // No source properties: the screenshot dimensions describe our
            // own canvas, not the page, so reporting them as width/height
            // would be misleading metadata.
            tier1::renderer::apply_render_output(
                cook,
                RenderOutput {
                    image,
                    renderer: Some("playwright-cli".into()),
                    codec: None,
                    video_seek_secs: None,
                    properties: None,
                },
            );
            true
        }
        Ok(Err(error)) => {
            debug(&error);
            cook.fail_cook(&format!("playwright-cli: {error}"));
            true
        }
        Err(_) => {
            cook.fail_cook("playwright-cli: snapshot task panicked");
            true
        }
    }
}

/// Load `url` in a headless browser and return the viewport screenshot.
///
/// A unique browser session is created per call and closed on the way out,
/// including on the error paths. Download bytes include response bodies for
/// browser requests completed by the accounting read after the screenshot;
/// local pages report zero (see the accounting comment in the body).
fn snapshot(url: &str) -> Result<(DynamicImage, Result<u64, String>), String> {
    let local = url.starts_with("file://");
    let mut lease = crate::pool::acquire(crate::pool::Tool::Browser);
    if let Some(worker) = lease.as_mut().and_then(|lease| lease.take()) {
        let browser = worker.into_browser();
        let result = browser.snapshot(url, local);
        drop(browser);
        return result;
    }
    let browser = BrowserSession::start(local)?;
    browser.snapshot(url, local)
}

pub(crate) struct BrowserSession {
    // Close the detached browser before the scratch directory is removed.
    guard: SessionGuard,
    arena: ScratchArena,
    #[cfg(unix)]
    pid: Option<i32>,
}

impl BrowserSession {
    fn start(local: bool) -> Result<Self, String> {
        Self::launch(local, false)
    }

    pub(crate) fn start_pooled() -> Result<Self, String> {
        // The pool cannot know which URL will arrive.  The CLI's file guard
        // only gates explicit navigation; tier 1 authorizes local URLs.
        Self::launch(true, true)
    }

    pub(crate) fn is_alive(&mut self) -> bool {
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            return unsafe { libc::kill(pid, 0) } == 0;
        }
        true
    }

    fn launch(local: bool, pooled: bool) -> Result<Self, String> {
        let arena = ScratchArena::new(MAX_SNAPSHOT_BYTES).map_err(|e| format!("scratch arena: {e}"))?;
        let work_dir = arena.root();

        let session = format!(
            "thumbrella-{}-{}",
            std::process::id(),
            SESSION_COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let guard = SessionGuard {
            session: session.clone(),
            dir: work_dir.to_path_buf(),
        };

        // Configure the viewport at launch so page scripts see the final size.
        // Local pages need an explicit file access allowance.
        let launch = launch_config(local);
        let viewport_config = arena
            .stage_bytes(launch.as_bytes(), "cli.config.json")
            .map_err(|e| format!("stage launch config: {e}"))?;
        let config = viewport_config.to_str().ok_or("non-UTF-8 config path")?;

        // The daemon is detached, so bound its lifetime if cleanup fails.
        let idle = if pooled { "0".to_string() } else { idle_timeout_arg() };
        let args = open_args("about:blank", &idle, Some(config));
        let opened = run_cli(work_dir, &session, "open", &args)?;
        #[cfg(unix)]
        let pid = opened.get("pid").and_then(serde_json::Value::as_i64)
            .and_then(|pid| i32::try_from(pid).ok()).filter(|pid| *pid > 0);
        #[cfg(not(unix))]
        let _ = opened;
        Ok(Self {
            guard,
            arena,
            #[cfg(unix)]
            pid,
        })
    }

    fn snapshot(&self, url: &str, local: bool) -> Result<(DynamicImage, Result<u64, String>), String> {
        let work_dir = self.arena.root();
        let session = &self.guard.session;
        let out_path = self.arena.output_path("png");
        let out_str = out_path.to_str().ok_or("non-UTF-8 scratch path")?;

        // Network accounting starts before the navigation so every request is
        // observed.  It is skipped for local URLs: Chromium's MHTML loader never
        // answers `page.evaluate` for an archive opened from `file:`, so a read
        // afterwards blocks until the session deadline expires and a five second
        // render turns into a thirty-five second one.  A local page is also served
        // from a file whose bytes tier 1 measures directly, so the browser rarely
        // has network bytes worth reporting - skipping the read there trades that
        // number for a predictable render time.
        let accounting_started = if local {
            None
        } else {
            Some(run_cli(work_dir, session, "run-code", &[START_NETWORK_ACCOUNTING]))
        };

        run_cli(work_dir, session, "goto", &[url])?;
        run_cli(work_dir, session, "screenshot", &["--filename", out_str, "--type", "png"])?;
        let browser_bytes = match accounting_started {
            None => Ok(0),
            Some(Err(error)) => Err(error),
            Some(Ok(_)) => read_network_accounting(work_dir, session),
        };

        let bytes = self.arena.read_output(&out_path).map_err(|e| format!("read screenshot: {e}"))?;
        let image = image::load_from_memory(&bytes).map_err(|e| format!("decode screenshot: {e}"))?;
        Ok((image, browser_bytes))
    }
}

/// Browser session guard - closes the session even when a step fails.
struct SessionGuard {
    session: String,
    dir: std::path::PathBuf,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        let mut cmd = cli_command();
        cmd.arg(format!("-s={}", self.session))
            .arg("close")
            .current_dir(&self.dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Best effort: a wedged daemon must not hold up the render.
        let _ = crate::sandbox::output(&mut cmd, &crate::sandbox::browser_close());
    }
}

/// Run one `playwright-cli` command against `session` and return its JSON.
fn run_cli(
    dir: &Path,
    session: &str,
    command: &str,
    args: &[&str],
) -> Result<serde_json::Value, String> {
    run_cli_with_deadline(dir, session, command, args, &crate::sandbox::browser())
}

/// [`run_cli`] with an explicit subprocess deadline.
///
/// Only the accounting read passes its own config; every command that is part
/// of producing the screenshot uses the full browser deadline.
fn run_cli_with_deadline(
    dir: &Path,
    session: &str,
    command: &str,
    args: &[&str],
    sandbox: &crate::sandbox::SandboxConfig,
) -> Result<serde_json::Value, String> {
    let mut cmd = cli_command();
    cmd.arg(format!("-s={session}"))
        .arg("--json")
        .arg(command)
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let output = crate::sandbox::output(&mut cmd, sandbox)
        .map_err(|e| format!("{command}: {e}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: Option<serde_json::Value> = serde_json::from_str(stdout.trim()).ok();
    let is_error =
        parsed.as_ref().and_then(|v| v.get("isError")).and_then(|v| v.as_bool()).unwrap_or(false);

    if output.status.success() && !is_error {
        return Ok(parsed.unwrap_or(serde_json::Value::Null));
    }

    // Prefer the CLI's own error string, then the last meaningful stderr line.
    if let Some(message) = parsed.as_ref().and_then(|v| v.get("error")).and_then(|v| v.as_str()) {
        return Err(format!("{command}: {message}"));
    }
    Err(format!("{command}: {}", describe_failure(&output.stderr, output.status.code())))
}

/// Read and total the sizes recorded by [`START_NETWORK_ACCOUNTING`].
///
/// Bounded by [`crate::sandbox::browser_accounting`]: the screenshot is already
/// in hand, so this step is reporting only and gets a short deadline.
fn read_network_accounting(dir: &Path, session: &str) -> Result<u64, String> {
    let accounting = run_cli_with_deadline(
        dir,
        session,
        "run-code",
        &[READ_NETWORK_ACCOUNTING],
        &crate::sandbox::browser_accounting(),
    )?;
    accounting
        .get("result")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "browser download size missing from Playwright response".to_string())?
        .parse::<u64>()
        .map_err(|e| format!("invalid browser download size: {e}"))
}

fn describe_failure(stderr: &[u8], code: Option<i32>) -> String {
    let text = String::from_utf8_lossy(stderr);
    let lines: Vec<_> = text.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    let line = lines.iter().find(|line| line.starts_with("Error:"))
        .or_else(|| lines.first()).copied().unwrap_or("exited without output");
    // The CLI wraps daemon failures in a generic first line. Its nested
    // Playwright error and installation hint are the actionable part.
    let detail = lines.iter().find(|candidate| {
        candidate.starts_with("[PlaywrightError:")
            || candidate.starts_with("PlaywrightError:")
            || (candidate.starts_with("Error:") && **candidate != line)
    });
    let hint = lines.iter().find(|line| line.starts_with("Run ") && line.contains("playwright"));
    let mut message = line.to_string();
    if let Some(detail) = detail {
        message.push_str(": ");
        message.push_str(detail.trim_start_matches('[').trim_end_matches(':'));
    }
    if let Some(hint) = hint {
        message.push_str(" (");
        message.push_str(hint.split("] ").next().unwrap_or(hint).trim_end_matches(']'));
        message.push(')');
    }
    match code {
        Some(code) => format!("exit {code}: {message}"),
        None => message,
    }
}

/// Arguments for `open`.  The engine is left to the CLI's own default.
fn open_args<'a>(url: &'a str, idle: &'a str, config: Option<&'a str>) -> Vec<&'a str> {
    let mut args = vec![url, "--idle-timeout", idle];
    if let Some(config) = config {
        args.push("--config");
        args.push(config);
    }
    args
}

/// Launch configuration written for every snapshot session.
///
/// Carries only the fixed viewport and the browser switches in [`LAUNCH_ARGS`].
/// The browser engine, executable path, and all other Playwright settings stay
/// the host's responsibility: `playwright-cli` deep-merges this file over its
/// global config (`~/.playwright/cli.config.json`) and built-in defaults, so an
/// operator's chosen engine is preserved.  Naming an engine here would override
/// that configuration and couple this renderer to one particular Playwright
/// install.
///
/// `allow_local_files` lifts the CLI's `file:` navigation guard, which local
/// pages and MHTML archives need.  Pooled sessions enable it at launch because
/// their eventual URL is unknown; the same browser configuration is used for
/// pooled and on-demand sessions.
fn launch_config(allow_local_files: bool) -> String {
    let mut config = serde_json::json!({
        "browser": browser_config()
    });
    if allow_local_files {
        config["allowUnrestrictedFileAccess"] = serde_json::Value::Bool(true);
    }
    config.to_string()
}

/// The browser engine, channel and executable are deliberately absent: the
/// Playwright CLI resolves those from its environment and global configuration.
fn browser_config() -> serde_json::Value {
    serde_json::json!({
        "contextOptions": {
            "viewport": { "width": VIEWPORT.0, "height": VIEWPORT.1 }
        },
        "launchOptions": { "args": LAUNCH_ARGS }
    })
}

//  Command construction

fn cli_command() -> Command {
    Command::new(CLI_BINARY)
}

/// Session idle timeout, in milliseconds.
///
/// Derived from the render deadline rather than invented separately: a session
/// must not outlive the render that created it by more than one deadline.
fn idle_timeout_arg() -> String {
    crate::sandbox::browser().timeout.as_millis().to_string()
}

fn debug(message: &str) {
    if tier1::ux::show_raw_logs() {
        eprintln!("[tier3] playwright-cli: {message}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires playwright-cli and an installed browser"]
    async fn snapshot_counts_document_and_subresource_bytes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        const HTML: &str =
            "<html><head><script src=\"/asset.js\"></script></head><body>test</body></html>";
        const SCRIPT: &str = "window.thumbrellaTest = true;";
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut request = [0; 4096];
                    let count = stream.read(&mut request).await.unwrap();
                    let request = String::from_utf8_lossy(&request[..count]);
                    let (status, content_type, body) = if request.starts_with("GET / ") {
                        ("200 OK", "text/html", HTML)
                    } else if request.starts_with("GET /asset.js ") {
                        ("200 OK", "application/javascript", SCRIPT)
                    } else {
                        ("404 Not Found", "text/plain", "")
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(response.as_bytes()).await.unwrap();
                });
            }
        });
        let result = tokio::task::spawn_blocking(move || snapshot(&format!("http://{address}/")))
            .await
            .unwrap();
        server.abort();
        let (_, browser_bytes) = result.unwrap();
        assert_eq!(browser_bytes.unwrap(), (HTML.len() + SCRIPT.len()) as u64);
    }

    #[test]
    #[ignore = "requires playwright-cli and an installed browser"]
    fn pooled_browser_can_snapshot_a_local_page() {
        tier1::ux::init();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("test.html");
        std::fs::write(&file, "<html><body>hot pool</body></html>").unwrap();
        let url = format!("file://{}", file.display());
        let mut browser = BrowserSession::start_pooled().unwrap();
        assert!(browser.is_alive());
        let (image, bytes) = browser.snapshot(&url, true).unwrap();
        assert_eq!((image.width(), image.height()), VIEWPORT);
        assert_eq!(bytes.unwrap(), 0);
        drop(browser);
    }

    #[test]
    fn launch_config_allows_local_files_only_when_asked() {
        let remote: serde_json::Value = serde_json::from_str(&launch_config(false)).unwrap();
        assert!(remote.get("allowUnrestrictedFileAccess").is_none(), "remote pages keep the guard");

        let local: serde_json::Value = serde_json::from_str(&launch_config(true)).unwrap();
        assert_eq!(local["allowUnrestrictedFileAccess"], serde_json::Value::Bool(true));
    }

    #[test]
    fn pooled_and_on_demand_launches_leave_browser_selection_to_playwright() {
        let pooled: serde_json::Value = serde_json::from_str(&launch_config(true)).unwrap();
        let on_demand: serde_json::Value = serde_json::from_str(&launch_config(false)).unwrap();
        assert_eq!(pooled["browser"], on_demand["browser"]);
        assert_eq!(pooled["browser"], browser_config());
        for key in ["browserName", "channel", "executablePath"] {
            assert!(pooled["browser"].get(key).is_none(), "{key}");
            assert!(pooled["browser"]["launchOptions"].get(key).is_none(), "{key}");
        }
        assert!(!open_args("about:blank", "0", None).iter().any(|arg| *arg == "--browser"));
        assert!(!open_args("about:blank", "30000", None).iter().any(|arg| *arg == "--browser"));
    }

    #[test]
    #[ignore = "requires playwright-cli and its configured default browser"]
    fn pooled_and_on_demand_use_the_same_default_browser() {
        tier1::ux::init();
        let standalone = BrowserSession::start(false).unwrap();
        let pooled = BrowserSession::start_pooled().unwrap();
        let user_agent = |browser: &BrowserSession| {
            run_cli(browser.arena.root(), &browser.guard.session, "run-code",
                &["async page => page.evaluate(() => navigator.userAgent)"]).unwrap()["result"].as_str().unwrap().to_string()
        };
        assert_eq!(user_agent(&pooled), user_agent(&standalone));
    }

    #[test]
    fn html_extensions_are_recognised() {
        assert!(is_html_extension("html"));
        assert!(is_html_extension("xhtml"));
        assert!(!is_html_extension("htm"));
        assert!(!is_html_extension("pdf"));
    }

    #[test]
    fn failure_description_prefers_the_error_line() {
        let stderr =
            b"node:internal/foo\nError: Browser \"chrome-for-testing\" is not installed\n    at x\n";
        assert_eq!(
            describe_failure(stderr, Some(1)),
            "exit 1: Error: Browser \"chrome-for-testing\" is not installed"
        );
        assert_eq!(describe_failure(b"", None), "exited without output");
    }

    #[test]
    fn failure_description_retains_the_nested_browser_install_hint() {
        let stderr = b"Error: Daemon pid=17478: Daemon process exited with code 1\n[PlaywrightError: Chromium distribution 'chrome' is not found at /opt/google/chrome/chrome\nRun \"npx playwright install chrome\"] {\n  log: []\n}\n    at x\n";
        assert_eq!(
            describe_failure(stderr, Some(1)),
            "exit 1: Error: Daemon pid=17478: Daemon process exited with code 1: PlaywrightError: Chromium distribution 'chrome' is not found at /opt/google/chrome/chrome (Run \"npx playwright install chrome\")"
        );
    }

    #[test]
    fn viewport_is_an_exact_fourth_of_the_output_canvas() {
        // The default thumbnail is 250x200 (5:4).  The viewport must stay a
        // whole multiple of it so the deliver step decimates by an integer.
        const OUTPUT: (u32, u32) = (250, 200);
        assert_eq!(VIEWPORT.0 % OUTPUT.0, 0);
        assert_eq!(VIEWPORT.1 % OUTPUT.1, 0);
        assert_eq!(VIEWPORT.0 / OUTPUT.0, VIEWPORT.1 / OUTPUT.1);
        assert_eq!(VIEWPORT.0 / OUTPUT.0, 4);
    }

    #[test]
    fn open_args_adds_only_the_config_when_present() {
        assert_eq!(
            open_args("https://x/", "30000", None),
            vec!["https://x/", "--idle-timeout", "30000"]
        );
        assert_eq!(
            open_args("https://x/", "30000", Some("/tmp/c.json")),
            vec!["https://x/", "--idle-timeout", "30000", "--config", "/tmp/c.json"]
        );
    }

    #[test]
    fn launch_config_carries_the_viewport_and_switches() {
        let config: serde_json::Value = serde_json::from_str(&launch_config(false)).unwrap();
        assert_eq!(config["browser"]["contextOptions"]["viewport"]["width"], VIEWPORT.0);
        assert_eq!(config["browser"]["contextOptions"]["viewport"]["height"], VIEWPORT.1);
        assert_eq!(config["browser"]["launchOptions"]["args"], serde_json::json!(LAUNCH_ARGS));
        assert!(
            config["browser"].get("browserName").is_none(),
            "engine selection belongs to the host's Playwright config"
        );
    }
}
