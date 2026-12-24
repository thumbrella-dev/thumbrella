//! Server diagnostics - configuration report and service validation.
//!
//! [`CheckReport`] is a structured snapshot of the server's configuration and
//! the reachability / health of every external dependency (cache backends,
//! handoff tiers, account service).  It is intended for operator use only.
//!
//! # Exposure
//!
//! The report is intentionally **not** exposed on any HTTP endpoint, it
//! contains configuration values, handoff URLs, and account identifiers that
//! must not leak to the public internet.  The only supported surface is the
//! `tier1 check` CLI subcommand.  A future opt-in via a secret token may be
//! added for remote ops tooling, but requires explicit design.
//!
//! # Usage
//!
//! ```bash
//! tier1 check          # pretty human-readable output
//! tier1 check --json   # machine-readable JSON (same struct)
//! ```

use serde::{Deserialize, Serialize};

//  Runtime mode

/// The execution environment this binary is running in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeMode {
    /// `tier1` binary running as a command-line tool.
    Cli,
    /// Browser WASM module (wasm-bindgen build).
    Wasm,
    /// Cloudflare Workers isolate (workers-rs build).
    Cloudflare,
    /// Embedded as a library - no HTTP server, no runtime.
    Library,
}

//  Tier status

/// Availability / configuration state of a processing tier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum TierStatus {
    /// Renderer is built into this binary - no external dependency.
    Builtin,
    /// Tier delegates to an external handoff server.
    Handoff,
    /// No renderer is configured; this tier will be skipped.
    Missing,
    /// Configured but validation failed; see the accompanying `*_validation`
    /// field on [`CheckReport`] for the error message.
    Error,
}

//  Validation outcome

/// Result of validating a configurable external dependency.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValidationStatus {
    /// Validation passed - dependency is reachable and responding correctly.
    Ok,
    /// Dependency is not configured; no check was performed.
    NotConfigured,
    /// Configuration is present but validation found a non-fatal issue.
    Warn,
    /// Configuration is present but validation failed.
    Error,
    /// Validation was not attempted (e.g. earlier required step also failed).
    Skipped,
}

/// Result of a single validation check.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Validation {
    pub status: ValidationStatus,
    /// Human-readable description; populated on error or when config is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl Validation {
    pub fn ok() -> Self {
        Self {
            status: ValidationStatus::Ok,
            message: None,
        }
    }
    pub fn not_configured() -> Self {
        Self {
            status: ValidationStatus::NotConfigured,
            message: None,
        }
    }
    pub fn error(msg: impl Into<String>) -> Self {
        Self {
            status: ValidationStatus::Error,
            message: Some(msg.into()),
        }
    }
    pub fn warn(msg: impl Into<String>) -> Self {
        Self {
            status: ValidationStatus::Warn,
            message: Some(msg.into()),
        }
    }
    pub fn skipped() -> Self {
        Self {
            status: ValidationStatus::Skipped,
            message: None,
        }
    }
}

//  File-backed backend check

/// Write-access and disk-space snapshot for a file-backed backend path.
///
/// Produced by `check_file_path` during [`collect`].  Never sent to clients.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileCheck {
    /// The expanded filesystem path (may still be relative).
    pub path: String,
    /// Whether the process can write to this path.
    ///
    /// When the file does not yet exist the parent directory is tested instead;
    /// see `note` for which path was actually checked.
    pub writable: bool,
    /// Descriptive note when a fallback was used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Free bytes available to an unprivileged user on the filesystem that
    /// hosts this path.  `None` when the query fails.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_bytes: Option<u64>,
    /// SQLite-specific schema validation.  `None` for non-SQLite paths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sqlite_validation: Option<Validation>,
}

//  CheckReport

/// A diagnostic section contributed by a higher tier.
///
/// Each tier can register sections at startup.  The `check` command collects
/// and prints all sections after the main tier1 report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckSection {
    /// Section heading (e.g. `"Tier 2 - Supported Formats"`).
    pub heading: String,
    /// One entry per line item.
    pub entries: Vec<CheckEntry>,
}

/// A single line item in a diagnostic section.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckEntry {
    /// Format / extension / name (e.g. `"glb"`, `"video/mp4"`).
    pub label: String,
    /// Short status string (e.g. `"available"`, `"missing"`, `"builtin"`).
    pub status: String,
    /// Optional detail (e.g. `"/opt/thumbrella/bin/3drender.sh"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Global registry of diagnostic sections contributed by higher tiers.
static CHECK_SECTIONS: std::sync::RwLock<Vec<CheckSection>> = std::sync::RwLock::new(Vec::new());

/// Register a diagnostic section.  Called at startup by tier2/tier3 before
/// `collect()` runs.
pub fn register_section(section: CheckSection) {
    CHECK_SECTIONS.write().unwrap().push(section);
}

/// Snapshot of all registered diagnostic sections.
pub fn collect_sections() -> Vec<CheckSection> {
    CHECK_SECTIONS.read().unwrap().clone()
}

//  Formats tools + check footer notes
//
//  Registered by higher tiers (tier3) after the environment probe.  The
//  `formats` command prints which external tools were found/missing; the
//  `check` command prints a short summary under the same conditions.

static FORMAT_TOOLS: std::sync::RwLock<Option<(Vec<String>, Vec<String>)>> =
    std::sync::RwLock::new(None);
static CHECK_NOTES: std::sync::RwLock<Vec<String>> = std::sync::RwLock::new(Vec::new());
static CHECK_ERRORS: std::sync::RwLock<Vec<String>> = std::sync::RwLock::new(Vec::new());

/// Record the external tools found and missing (for the `formats` output).
pub fn set_format_tools(found: Vec<String>, missing: Vec<String>) {
    *FORMAT_TOOLS.write().unwrap() = Some((found, missing));
}

/// The external tools found and missing, if a higher tier registered them.
pub fn format_tools() -> Option<(Vec<String>, Vec<String>)> {
    FORMAT_TOOLS.read().unwrap().clone()
}

//  Probe cache envvar
//
//  Registered by tier3 after the environment probe.  The `probe` command
//  prints it, and `check` shows it like the other TBR_* variables.

static PROBE_ENVVAR: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);

/// Record the `TBR_PROBE=...` value computed by the environment probe.
pub fn set_probe_envvar(value: String) {
    *PROBE_ENVVAR.write().unwrap() = Some(value);
}

/// The `TBR_PROBE=...` value, if a higher tier computed it.
pub fn probe_envvar() -> Option<String> {
    PROBE_ENVVAR.read().unwrap().clone()
}

/// Queue footer notes for the `check` report.
pub fn register_check_notes(notes: Vec<String>) {
    CHECK_NOTES.write().unwrap().extend(notes);
}

/// Drain footer notes queued for the `check` report.
pub fn drain_check_notes() -> Vec<String> {
    std::mem::take(&mut *CHECK_NOTES.write().unwrap())
}

/// Register a higher-tier configuration error that should fail `check`.
pub fn register_check_errors(errors: Vec<String>) {
    CHECK_ERRORS.write().unwrap().extend(errors);
}

/// Full server diagnostic report.
///
/// Collected by [`collect`] from environment variables and `AppConfig`.
/// Never sent over HTTP; printed by the `tier1 check` CLI subcommand.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckReport {
    //  Identity
    /// How this build is running.
    pub runtime: RuntimeMode,
    /// Crate version from `Cargo.toml`.
    pub version: String,
    /// Build timestamp injected by a build script, if present.
    ///
    /// Set `TBR_BUILD_TIMESTAMP` in `build.rs` via `vergen` or a similar tool
    /// to populate this field.  Absent in dev builds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_timestamp: Option<String>,

    //  Server config
    /// HTTP port the server binds on.
    pub server_port: u16,
    /// Whether the configured port is available and bindable by this process.
    pub port_available: bool,
    /// Server identifier (colo code or operator label).
    /// Developer / debug mode enabled.
    /// Whether local-URL access is enabled (`TBR_LOCAL`).
    pub allow_local: bool,
    /// Trace sink DSN if configured, or `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_url: Option<String>,
    /// Validation result for the trace sink DSN.
    pub trace_validation: Validation,
    /// Write-access and disk-space check for the trace file (when `TBR_TRACE`
    /// uses a file-backed scheme such as `ndjson:`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_file_check: Option<FileCheck>,
    /// Whether service endpoints require a handshake (`TBR_HANDSHAKE`).
    /// Pins and placeholder images remain public.
    pub handshake_set: bool,
    /// Validation result for the handshake value.
    ///
    /// Checks whether the configured `TBR_HANDSHAKE` value looks like an auth
    /// token (starts with `tbr_[a-z]_`), which would indicate a misconfiguration.
    pub handshake_validation: Validation,

    /// Value of `TBR_PROBE` if set (comma-separated available tools), else
    /// `None` when the environment is probed live at startup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_cache: Option<String>,

    //  Tier 1
    /// Tier 1 is always builtin - this field is informational only.
    pub tier1: TierStatus,
    //  Tier 2
    pub tier2: TierStatus,
    /// Handoff URL or DSN, if configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier2_handoff: Option<String>,
    /// Validation result for the tier 2 handoff target.
    pub tier2_validation: Validation,

    //  Tier 3
    pub tier3: TierStatus,
    /// Handoff URL or DSN, if configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier3_handoff: Option<String>,
    /// Validation result for the tier 3 handoff target.
    pub tier3_validation: Validation,

    //  Cache
    /// Human-readable summary of the cache configuration (backends, TTLs, …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_config: Option<String>,
    /// Validation result for cache backend(s).
    pub cache_validation: Validation,
    /// Write-access and disk-space check for the cache file (when `TBR_CACHE`
    /// uses a file-backed scheme such as `sqlite:`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_file_check: Option<FileCheck>,
    /// Effective sliding pin TTL in seconds; zero disables pin URLs.
    #[serde(default)]
    pub pin_ttl_secs: u64,
    /// Whether the pin TTL uses the configured cache maximum as its default.
    pub pin_default: bool,
    /// Whether pinning is enabled by a valid, positive TTL setting.
    /// A configured cache backend is still required to publish pins.
    pub pin_enabled: bool,
    /// Validation result for TBR_PIN.
    pub pin_validation: Validation,

    //  Overall
    /// `true` if every required component passed validation.
    /// Optional/unconfigured components do not affect this flag.
    pub healthy: bool,

    /// Higher-tier configuration errors, when present.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_errors: Vec<String>,

    //  Runtime environment
    /// Docker image or container runtime name, if the process appears to be
    /// running inside a container.  `None` when no container heuristics match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_image: Option<String>,

    //  Build info
    /// Which tier binary this is (1, 2, or 3).  `None` when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_tier: Option<u8>,
}

//  Collector

// Tier builtin flags live in the always-compiled `dispatch` module so the
// `cook` handoff chain can read them on wasm targets.  Re-export them here
// for the native `tier1 check` path and the tier2/tier3 startup hooks.
pub use crate::dispatch::{
    TIER2_BUILTIN, TIER3_BUILTIN, has_builtin_renderer, mark_tier2_builtin, mark_tier3_builtin,
};

/// Collect a diagnostic report for the current process environment.
///
/// All configuration is read from `AppConfig` - which itself was populated
/// from env vars at startup. Handoff validation here checks TCP connectivity;
/// the CLI check and serve diagnostics also validate the HTTP health response.
#[cfg(feature = "native")]
pub fn collect(cfg: &crate::config::AppConfig) -> CheckReport {
    // Tier 2 - prefer builtin when the renderer is compiled in, otherwise
    // check for a handoff URL, otherwise missing.  Bare auth tokens (no URL)
    // are treated as handoff with a default cloud endpoint.
    let (tier2, tier2_handoff, tier2_validation) =
        if TIER2_BUILTIN.load(std::sync::atomic::Ordering::Acquire) {
            (TierStatus::Builtin, None, Validation::ok())
        } else {
            match cfg.tier2.url.as_ref() {
                Some(url) => (
                    TierStatus::Handoff,
                    Some(url.clone()),
                    validate_handoff_target(url, &cfg.tier2.headers),
                ),
                None if cfg.tier2.headers.contains_key("Authorization") => {
                    (TierStatus::Handoff, None, Validation::skipped())
                }
                None if env_is_set("TBR_TIER2") => (
                    TierStatus::Error,
                    None,
                    Validation::error(
                        "invalid connect string: expected an HTTP(S) URL or Thumbrella auth token",
                    ),
                ),
                None => (TierStatus::Missing, None, Validation::not_configured()),
            }
        };

    // Tier 3 - same logic: builtin > handoff (URL or bare token) > missing.
    let (tier3, tier3_handoff, tier3_validation) =
        if TIER3_BUILTIN.load(std::sync::atomic::Ordering::Acquire) {
            (TierStatus::Builtin, None, Validation::ok())
        } else {
            match cfg.tier3.url.as_ref() {
                Some(url) => (
                    TierStatus::Handoff,
                    Some(url.clone()),
                    validate_handoff_target(url, &cfg.tier3.headers),
                ),
                None if cfg.tier3.headers.contains_key("Authorization") => {
                    (TierStatus::Handoff, None, Validation::skipped())
                }
                None if env_is_set("TBR_TIER3") => (
                    TierStatus::Error,
                    None,
                    Validation::error(
                        "invalid connect string: expected an HTTP(S) URL or Thumbrella auth token",
                    ),
                ),
                None => (TierStatus::Missing, None, Validation::not_configured()),
            }
        };

    // Cache - build a descriptive summary line.
    let (cache_config, cache_validation, cache_file_check) = match cfg.cache_url.as_ref() {
        Some(dsn) => {
            let (validation, file_check) = crate::cache::validate_dsn(dsn);
            let summary = crate::cache::describe_dsn(dsn);
            (Some(summary), validation, file_check)
        }
        None => {
            let default_line = format!("mem (default, {} MB)", 100,);
            (Some(default_line), Validation::ok(), None)
        }
    };
    let pin_validation = match &cfg.pin_ttl_error {
        Some(error) => Validation::error(error),
        None => Validation::ok(),
    };

    let build_timestamp = option_env!("TBR_BUILD_TIMESTAMP").map(str::to_owned);

    // Trace sink
    let trace_url = cfg.trace_url.clone();
    let (trace_validation, trace_file_check) = match cfg.trace_url.as_deref() {
        None => (Validation::not_configured(), None),
        Some(dsn) => crate::tracelog::validate_dsn(dsn),
    };

    // Cache file check
    // (produced by cache::validate_dsn above)

    // Port availability
    let port_available = check_port_available(cfg.port);

    // Container / Docker image detection
    let container_image = detect_container_image();

    // Handshake validation - flag values that look like auth tokens.
    let handshake_validation = match cfg.handshake.as_deref() {
        None => Validation::not_configured(),
        Some(hs) if crate::connect::looks_like_auth_token(hs) => Validation::error(
            "looks like an auth token (starts with 'tbr_'); \
                 set a simple shared secret instead",
        ),
        Some(_) => Validation::ok(),
    };

    let additional_errors = CHECK_ERRORS.read().unwrap().clone();
    let healthy = additional_errors.is_empty()
        && !matches!(tier2, TierStatus::Error)
        && !matches!(tier3, TierStatus::Error)
        && !matches!(tier2_validation.status, ValidationStatus::Error)
        && !matches!(tier3_validation.status, ValidationStatus::Error)
        && !matches!(cache_validation.status, ValidationStatus::Error)
        && !matches!(pin_validation.status, ValidationStatus::Error)
        && !matches!(trace_validation.status, ValidationStatus::Error)
        && !matches!(handshake_validation.status, ValidationStatus::Error)
        && port_available
        && cache_file_check
            .as_ref()
            .and_then(|fc| fc.sqlite_validation.as_ref())
            .map(|v| v.status != ValidationStatus::Error)
            .unwrap_or(true);

    CheckReport {
        runtime: RuntimeMode::Cli,
        version: env!("CARGO_PKG_VERSION").to_string(),
        build_timestamp,
        server_port: cfg.port,
        port_available,
        allow_local: cfg.allow_local,
        trace_url,
        trace_validation,
        trace_file_check,
        handshake_set: cfg.handshake.is_some(),
        handshake_validation,
        probe_cache: std::env::var("TBR_PROBE").ok().filter(|s| !s.trim().is_empty()),
        tier1: TierStatus::Builtin,
        tier2,
        tier2_handoff,
        tier2_validation,
        tier3,
        tier3_handoff,
        tier3_validation,
        cache_config,
        cache_validation,
        cache_file_check,
        pin_ttl_secs: cfg.pin_ttl_secs,
        pin_default: cfg.pin_ttl_default,
        pin_enabled: cfg.pin_ttl_error.is_none() && cfg.pin_ttl_secs > 0,
        pin_validation,
        healthy,
        additional_errors,
        container_image,
        build_tier: None,
    }
}

/// Check write access and free disk space for a file-backed backend path.
///
/// Uses `access(2)` to test write permission without opening or creating
/// anything.  When the target file does not yet exist the parent directory
/// is tested instead, that is where the file will ultimately be created.
/// Free space is queried via `statvfs(2)` on the deepest existing ancestor.
///
/// Called by backend `check()` implementations in [`crate::cache`] and
/// [`crate::tracelog`].
#[cfg(all(feature = "native", unix))]
pub(crate) fn check_file_path(path: &str) -> FileCheck {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    let target = Path::new(path);

    let (check_path, note) = if target.exists() {
        (target.to_path_buf(), None)
    } else {
        let parent = target.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        (parent.to_path_buf(), Some("file does not exist; parent directory checked".to_string()))
    };

    // access(2): tests with real UID/GID, never modifies the filesystem.
    let writable = CString::new(check_path.as_os_str().as_bytes())
        .map(|c| unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 })
        .unwrap_or(false);

    let free_bytes = free_bytes_at(&check_path);

    FileCheck {
        path: path.to_string(),
        writable,
        note,
        free_bytes,
        sqlite_validation: None,
    }
}

/// On Windows, the file-backed path check is simplified, no `access(2)`
/// or `statvfs(2)` available.  We just verify the parent directory exists.
#[cfg(all(feature = "native", not(unix)))]
pub(crate) fn check_file_path(path: &str) -> FileCheck {
    use std::path::Path;

    let target = Path::new(path);

    let (writable, note) = if target.exists() {
        (target.metadata().map(|m| !m.permissions().readonly()).unwrap_or(false), None)
    } else {
        let parent = target.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        (parent.exists(), Some("file does not exist; parent directory checked".to_string()))
    };

    FileCheck {
        path: path.to_string(),
        writable,
        note,
        free_bytes: None,
        sqlite_validation: None,
    }
}

/// Query free bytes on the filesystem hosting `path` via `statvfs(2)`.
///
/// Walks up to the nearest existing ancestor when the path itself does not
/// exist yet, so a configured-but-not-yet-created file path still works.
#[cfg(all(feature = "native", unix))]
pub(crate) fn free_bytes_at(path: &std::path::Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let mut p = path.to_path_buf();
    loop {
        if p.exists() {
            break;
        }
        let parent = p.parent().map(|q| q.to_path_buf());
        match parent {
            Some(q) if !q.as_os_str().is_empty() => p = q,
            _ => p = std::path::PathBuf::from("."),
        }
        if p.exists() {
            break;
        }
    }

    let c = CString::new(p.as_os_str().as_bytes()).ok()?;
    let mut buf: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut buf) } != 0 {
        return None;
    }
    // f_bavail: blocks available to unprivileged users; f_bsize: block size.
    Some(buf.f_bavail as u64 * buf.f_bsize as u64)
}

/// Check whether the process can bind the given TCP port on `0.0.0.0`.
///
/// Uses `SO_REUSEADDR` so a brief probe bind succeeds even when the port was
/// recently held; the socket is dropped immediately after.  Returns `false`
/// when the bind fails for any reason (permission denied for ports <1024,
/// already in use, etc.).
#[cfg(feature = "native")]
fn check_port_available(port: u16) -> bool {
    use std::net::TcpListener;
    TcpListener::bind(("0.0.0.0", port)).is_ok()
}

/// Detect whether the current process is running inside a container and
/// attempt to identify the image name.
///
/// Returns `None` when no container indicators are found.
#[cfg(feature = "native")]
fn detect_container_image() -> Option<String> {
    // 1. Operator-supplied label via environment variable.
    if let Ok(v) = std::env::var("TBR_CONTAINER_IMAGE") {
        let v = v.trim().to_string();
        if !v.is_empty() {
            return Some(v);
        }
    }

    // 2. Thumbrella-specific release file (written into the image at build time).
    if let Ok(content) = std::fs::read_to_string("/etc/thumbrella-release") {
        let name = content.trim().to_string();
        if !name.is_empty() {
            return Some(name);
        }
    }

    // 3. Check container presence heuristics.
    //    Docker creates `/.dockerenv`; Podman creates `/run/.containerenv`.
    //    On cgroup v2 `/proc/1/cgroup` is just `0::/`, so the marker files are
    //    the only reliable signal.
    let dockerenv = std::path::Path::new("/.dockerenv").exists();
    let containerenv = std::path::Path::new("/.containerenv").exists()
        || std::path::Path::new("/run/.containerenv").exists();
    let in_cgroup = std::fs::read_to_string("/proc/1/cgroup")
        .map(|s| {
            s.contains("docker")
                || s.contains("containerd")
                || s.contains("kubepods")
                || s.contains("lxc")
        })
        .unwrap_or(false);

    if !dockerenv && !containerenv && !in_cgroup {
        return None;
    }

    // 4. Read /etc/os-release for a descriptive name.
    //    On standard images this just gives the OS, but custom Thumbrella
    //    images can set IMAGE_ID or override PRETTY_NAME.
    if let Ok(content) = std::fs::read_to_string("/etc/os-release") {
        // Prefer a custom IMAGE_ID if present, then fall back to PRETTY_NAME.
        let mut pretty_name = None;
        for line in content.lines() {
            if let Some(val) = line.strip_prefix("IMAGE_ID=") {
                let v = val.trim_matches('"').trim();
                if !v.is_empty() {
                    return Some(v.to_string());
                }
            }
            if let Some(val) = line.strip_prefix("PRETTY_NAME=") {
                pretty_name = Some(val.trim_matches('"').trim().to_string());
            }
        }
        if let Some(name) = pretty_name
            && !name.is_empty()
        {
            let runtime = if dockerenv {
                "docker"
            } else if containerenv {
                "podman"
            } else {
                "container"
            };
            return Some(format!("{runtime} ({name})"));
        }
    }

    // 5. Generic fallback: we know it's a container but not which image.
    let runtime = if dockerenv {
        "docker container"
    } else if containerenv {
        "podman container"
    } else {
        "container (unknown image)"
    };
    Some(runtime.to_string())
}

//  Pretty printer

impl CheckReport {
    /// Print a human-readable diagnostic report to stdout.
    pub fn print_pretty(&self) {
        let ux = crate::ux::get();

        // Title line.  Hide tier when it's 3 (the common case).
        let mut title = format!("Thumbrella  {}", self.version);
        if let Some(t) = self.build_tier
            && t != 3
        {
            title.push_str(&format!("  (tier {t})"));
        }
        if let Some(ref ci) = self.container_image {
            title.push_str(&format!("  container: {ci}"));
        }
        if let Some(ref ts) = self.build_timestamp {
            title.push_str(&format!("  built {ts}"));
        }
        println!("{title}");

        // TBR_PORT
        print_env_line("TBR_PORT", &self.server_port.to_string(), &self.port_ok_label());

        // TBR_HANDSHAKE
        if self.handshake_set {
            let raw = std::env::var("TBR_HANDSHAKE").unwrap_or_default();
            let masked = crate::ux::Ux::mask_handshake(&raw);
            print_env_line("TBR_HANDSHAKE", &masked, "");
            if matches!(self.handshake_validation.status, ValidationStatus::Error) {
                let msg = self.handshake_validation.message.as_deref().unwrap_or("invalid");
                println!("  {}: {msg}", ux.red("error"));
            }
        } else {
            print_env_default("TBR_HANDSHAKE", "none");
        }

        // TBR_LOCAL
        let local_val = if self.allow_local { "allowed" } else { "denied" };
        print_env_line("TBR_LOCAL", local_val, "");

        // TBR_PROBE
        match self.probe_cache.as_deref() {
            Some(list) => print_env_line("TBR_PROBE", list, ""),
            None => print_env_default("TBR_PROBE", "unset (live probe)"),
        }

        // TBR_TRACE
        print_dsn_var("TBR_TRACE", &self.trace_url, &self.trace_validation, &self.trace_file_check);

        // TBR_CACHE
        print_dsn_var("TBR_CACHE", &self.cache_config, &self.cache_validation, &self.cache_file_check);
        if matches!(self.pin_validation.status, ValidationStatus::Error) {
            print_env_line("TBR_PIN", "invalid", "");
            println!(
                "  {}: {}",
                ux.red("error"),
                self.pin_validation.message.as_deref().unwrap_or("invalid pin TTL")
            );
        } else {
            let value = format!("{} seconds", self.pin_ttl_secs);
            let state = if self.pin_enabled { "enabled" } else { "pinning disabled" };
            if self.pin_default {
                print_env_default("TBR_PIN", &format!("{value} ({state})"));
            } else {
                print_env_line("TBR_PIN", &value, state);
            }
        }

        // TBR_TIER2
        print_tier_var("TBR_TIER2", &self.tier2, &self.tier2_validation);

        // TBR_TIER3
        print_tier_var("TBR_TIER3", &self.tier3, &self.tier3_validation);

        //  Tier-specific footer notes (e.g. tier3 external-tools summary)
        let notes = drain_check_notes();
        if !notes.is_empty() {
            println!();
            for note in notes {
                println!("{note}");
            }
        }

        //  Status
        println!();
        let status = if self.healthy { ux.green("ready") } else { ux.red("error") };
        println!("status: {status}");
    }

    fn port_ok_label(&self) -> String {
        let ux = crate::ux::get();
        if self.server_port == 0 {
            String::new() // OS-picked ephemeral port, can't check
        } else if self.port_available {
            ux.green("available")
        } else {
            ux.red("in use")
        }
    }
}

/// Check whether an env var was explicitly set.
fn env_is_set(name: &str) -> bool {
    std::env::var(name).is_ok()
}

/// Print a config line.  Bold name if explicitly set, normal if default.
/// No leading indent.
fn print_env_line(name: &str, value: &str, suffix: &str) {
    let ux = crate::ux::get();
    let display_name = if env_is_set(name) { ux.bold(name) } else { name.to_string() };
    let default_note = if env_is_set(name) { String::new() } else { " (default)".to_string() };
    if suffix.is_empty() {
        println!("{display_name}: {value}{default_note}");
    } else {
        println!("{display_name}: {value}{default_note} ({suffix})");
    }
}

/// Print a config line for an env var using its default.  No leading indent.
fn print_env_default(name: &str, value: &str) {
    println!("{name}: {value} (default)");
}

/// Print a DSN-backed env var (TBR_TRACE, TBR_CACHE).
fn print_dsn_var(
    name: &str,
    dsn: &Option<String>,
    validation: &Validation,
    file_check: &Option<FileCheck>,
) {
    let ux = crate::ux::get();

    let Some(raw) = dsn else {
        println!("{name}: not set");
        return;
    };

    let bold_name = if env_is_set(name) { ux.bold(name) } else { name.to_string() };
    let ok = !matches!(validation.status, ValidationStatus::Error | ValidationStatus::Warn);
    let label = if ok { ux.green("ok") } else { ux.red("failed") };
    println!("{bold_name}: {raw} ({label})");

    if !ok {
        let msg = validation.message.as_deref().unwrap_or("validation failed");
        println!("  {}: {msg}", ux.red("error"));
    }

    // File-backed backend details.
    if let Some(fc) = file_check {
        if !fc.writable {
            println!("  {} file {}: not writable", ux.red("error"), fc.path);
        }
        if let Some(ref sv) = fc.sqlite_validation
            && matches!(sv.status, ValidationStatus::Error)
        {
            let msg = sv.message.as_deref().unwrap_or("schema check failed");
            println!("  {}: {msg}", ux.red("error"));
        }
    }
}

/// Print a tier env var line (TBR_TIER2, TBR_TIER3).
fn print_tier_var(name: &str, status: &TierStatus, validation: &Validation) {
    let ux = crate::ux::get();

    match status {
        TierStatus::Builtin => {
            let display_name = if env_is_set(name) { ux.bold(name) } else { name.to_string() };
            if env_is_set(name) {
                println!("{display_name}: (ignored, builtin)");
            } else {
                println!("{display_name}: (builtin)");
            }
        }
        TierStatus::Missing => {
            if env_is_set(name) {
                let raw = std::env::var(name).unwrap_or_default();
                let masked = crate::ux::Ux::mask_connect_string(&raw);
                let bold_name = ux.bold(name);
                println!("{bold_name}: {masked}");
            } else {
                println!("{name}: not set");
            }
        }
        TierStatus::Error => {
            println!("{name}: {}", ux.red("error"));
            if let Some(message) = validation.message.as_deref() {
                println!("  {}: {message}", ux.red("error"));
            }
        }
        TierStatus::Handoff => {
            let raw = std::env::var(name).unwrap_or_default();
            let masked = crate::ux::Ux::mask_connect_string(&raw);
            let bold_name = if env_is_set(name) { ux.bold(name) } else { name.to_string() };
            let ok = !matches!(validation.status, ValidationStatus::Error | ValidationStatus::Warn);
            let label = if ok { ux.green("ok") } else { ux.red("failed") };
            println!("{bold_name}: {masked} ({label})");
            if !ok {
                let msg = validation.message.as_deref().unwrap_or("validation failed");
                println!("  {}: {msg}", ux.red("error"));
            }
        }
    }
}

/// Validate an external handoff target URL, connectivity check only.
///
/// Auth headers are optional for handoff; the tier may be open or use a
/// shared secret.  We only check that the URL resolves and the port accepts
/// a TCP connection.
#[cfg(feature = "native")]
fn validate_handoff_target(
    url: &str,
    _headers: &std::collections::HashMap<String, String>,
) -> Validation {
    use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
    use std::time::Duration;

    let parsed = match reqwest::Url::parse(url) {
        Ok(u) => u,
        Err(e) => return Validation::error(format!("invalid URL: {e}")),
    };

    // Reject schemes that reqwest can't actually fetch.
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Validation::error(format!(
            "unsupported scheme ({}://), must be http or https",
            parsed.scheme()
        ));
    }

    let host = match parsed.host_str() {
        Some(h) => h,
        None => return Validation::error("URL has no host"),
    };
    let port = match parsed.port_or_known_default() {
        Some(p) => p,
        None => return Validation::error("URL has no usable port"),
    };

    let addrs: Vec<SocketAddr> = match (host, port).to_socket_addrs() {
        Ok(addrs) => addrs.collect(),
        Err(e) => return Validation::error(format!("DNS resolve failed: {e}")),
    };

    if addrs.is_empty() {
        return Validation::error("host resolved to no addresses");
    }

    // Try each resolved address in order (may include both IPv6 and IPv4).
    // Some servers (e.g. wrangler dev) only bind IPv4, so `localhost` which
    // resolves to `::1` first would fail if we only tried the first address.
    for addr in &addrs {
        if TcpStream::connect_timeout(addr, Duration::from_secs(2)).is_ok() {
            return Validation::ok();
        }
    }

    Validation::error(format!("unreachable ({host}:{port}): connection refused on all addresses"))
}
