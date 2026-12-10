//! Subprocess sandbox - rlimit and capability restrictions.
//!
//! Every subprocess renderer gets `pre_exec` restrictions:
//!
//! | Platform | Mechanism |
//! |----------|-----------|
//! | Linux | prctl (NO_NEW_PRIVS + drop_capabilities) + setrlimit |
//! | macOS | setrlimit only |
//! | Other | no-op |

use std::io::Read;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::unix::process::CommandExt;

//  SandboxConfig

/// Limits applied to a subprocess before `exec`.
///
/// All limits are best-effort - unsupported platforms silently ignore them.
/// Zero means "no limit".
#[derive(Debug, Clone)]
pub struct SandboxConfig {
    /// Maximum wall-clock runtime for the subprocess. Zero disables the limit.
    pub timeout: Duration,
    /// Maximum address space in bytes (RLIMIT_AS).  0 = no limit.
    pub max_memory: u64,
    /// Maximum number of open file descriptors (RLIMIT_NOFILE).  0 = no limit.
    pub max_fds: u64,
    /// Allow the subprocess to produce core dumps.
    pub allow_core_dumps: bool,
    /// Drop all ambient capabilities (Linux only).
    pub drop_capabilities: bool,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(20),
            // 0 = no address space limit - needed for Python-based renderers
            // (usd-core) and FFmpeg that load large native libraries.
            max_memory: 0,
            max_fds: 64,
            allow_core_dumps: false,
            drop_capabilities: true,
        }
    }
}

pub fn default_strict() -> SandboxConfig {
    SandboxConfig::default()
}

/// Hard deadline for startup capability probes.
///
/// A probe only runs a trivial command (`--version`, an import check), so the
/// window is a ceiling, not a target: a warm tool answers in milliseconds.
///
/// Measured cold in the tier3 image, the slowest probe (`playwright-cli
/// --version`) takes ~0.5 s and the whole parallel set finishes in under 1 s
/// even when pinned to a single CPU. The explicit `probe` command uses a
/// longer deadline via `env_check::probe_config`.
pub fn probe() -> SandboxConfig {
    SandboxConfig {
        timeout: Duration::from_secs(3),
        max_fds: 1024,
        ..SandboxConfig::default()
    }
}

/// Limits tailored to Blender renders.
///
/// Blender needs a longer startup/render budget than the generic 20 s
/// subprocess default (cold llvmpipe shader compilation is slow), and it
/// keeps more descriptors open than a simple CLI tool (X11 client, GL,
/// staging files).  Every privilege restriction from [`default_strict`]
/// still applies: `NO_NEW_PRIVS`, capability drop, core dumps disabled, and
/// a hard file-descriptor cap.
///
/// The 30 s ceiling matches the tier-1 handoff client's read timeout.  A
/// thumbnail taking longer is already too slow to deliver, so the cap stays
/// a ceiling rather than something worth waiting past.
///
/// Address-space limiting is intentionally left off (`max_memory: 0`) because
/// llvmpipe and imported scenes can spike unpredictably.  Operators who want
/// a cap should set one explicitly via a container memory limit.
pub fn blender() -> SandboxConfig {
    SandboxConfig {
        timeout: Duration::from_secs(30),
        max_fds: 256,
        ..SandboxConfig::default()
    }
}

/// Limits tailored to LibreOffice (`soffice`) conversions.
///
/// A fresh user profile is created for every run, so startup is far slower
/// than a typical CLI tool, and soffice keeps many descriptors open (shared
/// libraries, UNO pipes, fonts).  Same 30 s ceiling as Blender, matching the
/// tier-1 handoff read timeout.  Address-space limiting stays off because the
/// JVM-free office core still maps large font and resource caches.
pub fn office() -> SandboxConfig {
    SandboxConfig {
        timeout: Duration::from_secs(30),
        max_fds: 1024,
        ..SandboxConfig::default()
    }
}

/// Limits tailored to the headless browser driven by `playwright-cli`.
///
/// Chromium keeps a descriptor per renderer process, socket, and shared
/// memory segment, and a cold page load needs a longer budget than a simple
/// CLI tool.  The 30 s ceiling matches Blender and soffice, and matches the
/// tier-1 handoff read timeout.  Address-space limiting stays off because
/// Chromium's multi-process layout reserves large per-renderer mappings.
pub fn browser() -> SandboxConfig {
    SandboxConfig {
        timeout: Duration::from_secs(30),
        max_fds: 1024,
        ..SandboxConfig::default()
    }
}

/// Short deadline for best-effort browser session teardown.
///
/// Closing a session must never hold up a render, so cleanup gets a small
/// fraction of the render budget.
pub fn browser_close() -> SandboxConfig {
    SandboxConfig {
        timeout: Duration::from_secs(5),
        max_fds: 1024,
        ..SandboxConfig::default()
    }
}

/// Deadline for the post-render network-accounting read.
///
/// The read executes page JavaScript *after* the screenshot has been captured,
/// purely to report how many bytes the browser downloaded.  It must never hold
/// a finished render open, so it gets a couple of seconds rather than the full
/// browser budget: a page whose main thread is wedged (or a session that
/// stopped answering) otherwise burns the whole deadline for a reporting
/// number.  A healthy read settles in well under a millisecond of page time
/// because every request has already finished.
pub fn browser_accounting() -> SandboxConfig {
    SandboxConfig {
        timeout: Duration::from_secs(2),
        max_fds: 1024,
        ..SandboxConfig::default()
    }
}

/// How often [`output`] re-checks a running child before its deadline.
///
/// `wait_timeout` blocks until SIGCHLD arrives, which relies on a notification
/// this process does not fully control: the crate registers the waiter after a
/// `try_wait`, so a child that exits in that window is never woken, and any
/// other SIGCHLD user in the process (an embedder's handler, tokio's signal
/// driver) can consume the signal too.  When that happens a subprocess that
/// finished in milliseconds is reported as "timed out after 20 seconds" - the
/// same message a genuine hang produces.  Polling `try_wait` cannot miss an
/// exit; the cost is a few hundred wake-ups per render.
const POLL_INTERVAL: Duration = Duration::from_millis(5);

/// A sandboxed subprocess whose startup and request dispatch are separate.
///
/// The caller configures its standard streams before spawning. Dropping this
/// guard stops the process group and reaps the direct child.
pub(crate) struct RunningChild {
    child: std::process::Child,
}

impl RunningChild {
    pub(crate) fn spawn(cmd: &mut Command, config: &SandboxConfig) -> std::io::Result<Self> {
        #[cfg(unix)]
        cmd.process_group(0);
        apply(cmd, config);
        Ok(Self { child: cmd.spawn()? })
    }

    pub(crate) fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }

    pub(crate) fn take_stdin(&mut self) -> Option<std::process::ChildStdin> {
        self.child.stdin.take()
    }

    pub(crate) fn wait(&mut self, timeout: Duration) -> std::io::Result<std::process::ExitStatus> {
        if timeout.is_zero() {
            return self.child.wait();
        }
        match wait_with_deadline(&mut self.child, timeout)? {
            Some(status) => Ok(status),
            None => {
                self.stop();
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("subprocess timed out after {} seconds", timeout.as_secs_f64()),
                ))
            }
        }
    }

    pub(crate) fn stop(&mut self) {
        if matches!(self.child.try_wait(), Ok(Some(_))) {
            return;
        }
        // A graceful group termination lets launchers reap their children.
        #[cfg(unix)]
        unsafe {
            libc::kill(-(self.child.id() as i32), libc::SIGTERM);
        }
        #[cfg(not(unix))]
        let _ = self.child.kill();
        if !matches!(wait_with_deadline(&mut self.child, Duration::from_millis(500)), Ok(Some(_))) {
            #[cfg(unix)]
            unsafe {
                libc::kill(-(self.child.id() as i32), libc::SIGKILL);
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

impl Drop for RunningChild {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Run a configured command and enforce its wall-clock deadline.
///
/// Captured stdout and stderr are drained concurrently so a noisy renderer
/// cannot block on a full pipe before its deadline is reached.
pub fn output(cmd: &mut Command, config: &SandboxConfig) -> std::io::Result<Output> {
    // Sandboxed tools are batch tools, never interactive ones: they must not
    // see the caller's stdin.  Two reasons.  They run in their own process
    // group (below) so the deadline can kill the whole tree, which means they
    // are not the terminal's foreground group - and a tool that changes
    // terminal attributes from there is stopped by SIGTTOU.  ffmpeg does
    // exactly that: it switches stdin to raw mode for its "press q to stop"
    // handler, so running it with a terminal on stdin hangs until the deadline
    // (verified: the child sits in state T with stdin on the pty).  /dev/null
    // also turns any prompt ("Overwrite? [y/N]") into an immediate EOF instead
    // of a wait.
    cmd.stdin(std::process::Stdio::null());
    #[cfg(unix)]
    cmd.process_group(0);
    apply(cmd, config);
    let mut child = cmd.spawn()?;
    let stdout = child.stdout.take().map(drain_pipe);
    let stderr = child.stderr.take().map(drain_pipe);

    let status = if config.timeout.is_zero() {
        child.wait()?
    } else {
        match wait_with_deadline(&mut child, config.timeout)? {
            Some(status) => status,
            None => {
                #[cfg(unix)]
                unsafe {
                    libc::kill(-(child.id() as i32), libc::SIGKILL);
                }
                let _ = child.kill();
                let _ = child.wait();
                join_pipe(stdout)?;
                join_pipe(stderr)?;
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("subprocess timed out after {} seconds", config.timeout.as_secs_f64()),
                ));
            }
        }
    };

    Ok(Output {
        status,
        stdout: join_pipe(stdout)?,
        stderr: join_pipe(stderr)?,
    })
}

/// Wait for `child` to exit, returning `None` when `limit` elapses first.
fn wait_with_deadline(
    child: &mut std::process::Child,
    limit: Duration,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(None);
        }
        std::thread::sleep(POLL_INTERVAL.min(deadline - now));
    }
}

fn drain_pipe<R: Read + Send + 'static>(
    mut pipe: R,
) -> std::thread::JoinHandle<std::io::Result<Vec<u8>>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        pipe.read_to_end(&mut bytes)?;
        Ok(bytes)
    })
}

fn join_pipe(
    handle: Option<std::thread::JoinHandle<std::io::Result<Vec<u8>>>>,
) -> std::io::Result<Vec<u8>> {
    match handle {
        Some(handle) => {
            handle.join().map_err(|_| std::io::Error::other("subprocess output reader panicked"))?
        }
        None => Ok(Vec::new()),
    }
}

//  pre_exec sandbox

/// Apply sandbox restrictions via `pre_exec` (rlimits, capabilities).
///
/// Only meaningful on Unix; no-op on Windows.
#[cfg(unix)]
pub fn apply(cmd: &mut Command, config: &SandboxConfig) {
    let config = config.clone();
    #[cfg(target_os = "linux")]
    unsafe {
        cmd.pre_exec(move || sandbox_linux(&config));
    }
    #[cfg(target_os = "macos")]
    unsafe {
        cmd.pre_exec(move || sandbox_macos(&config));
    }
}

#[cfg(not(unix))]
pub fn apply(_cmd: &mut Command, _config: &SandboxConfig) {
    // Windows: pre_exec and rlimits are not available.  No-op.
}

//  Linux implementation

#[cfg(target_os = "linux")]
fn sandbox_linux(config: &SandboxConfig) -> std::io::Result<()> {
    // 1. Prevent privilege escalation.
    prctl_no_new_privs()?;

    // 2. Drop all capabilities.
    if config.drop_capabilities {
        drop_all_caps()?;
    }

    // 3. Resource limits.
    set_rlimit(libc::RLIMIT_NOFILE, config.max_fds, config.max_fds)?;
    set_rlimit(libc::RLIMIT_CORE, 0, 0)?; // never allow core dumps
    if config.allow_core_dumps {
        set_rlimit(libc::RLIMIT_CORE, libc::RLIM_INFINITY, libc::RLIM_INFINITY)?;
    }
    if config.max_memory > 0 {
        set_rlimit(libc::RLIMIT_AS, config.max_memory, config.max_memory)?;
    }

    Ok(())
}

#[cfg(target_os = "linux")]
fn prctl_no_new_privs() -> std::io::Result<()> {
    // PR_SET_NO_NEW_PRIVS = 36, prevents setuid and capability gain.
    let rc = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn drop_all_caps() -> std::io::Result<()> {
    // Drop all capabilities from the bounding set.
    // We iterate CAP_LAST_CAP down to 0; on kernels that don't support
    // PR_CAPBSET_DROP we silently ignore errors (older kernels).
    let last_cap = cap_last_cap();
    for cap in 0..=last_cap {
        // PR_CAPBSET_DROP = 24
        let rc = unsafe { libc::prctl(24, cap as u64, 0, 0, 0) };
        // EINVAL: cap not in bounding set.  EPERM: already non-root.
        // Both are expected and harmless.
        let _ = rc;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn cap_last_cap() -> u32 {
    // Read /proc/sys/kernel/cap_last_cap to get the highest valid cap.
    // Fall back to 40 (CAP_CHECKPOINT_RESTORE) if unreadable.
    std::fs::read_to_string("/proc/sys/kernel/cap_last_cap")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(40)
}

//  macOS implementation

#[cfg(target_os = "macos")]
fn sandbox_macos(config: &SandboxConfig) -> std::io::Result<()> {
    // macOS has no prctl or capabilities, but we can set rlimits.
    set_rlimit(libc::RLIMIT_NOFILE, config.max_fds, config.max_fds)?;
    set_rlimit(libc::RLIMIT_CORE, 0, 0)?;
    if config.allow_core_dumps {
        set_rlimit(libc::RLIMIT_CORE, libc::RLIM_INFINITY, libc::RLIM_INFINITY)?;
    }
    if config.max_memory > 0 {
        set_rlimit(libc::RLIMIT_AS, config.max_memory, config.max_memory)?;
    }
    Ok(())
}

//  rlimit helper

#[cfg(unix)]
fn set_rlimit(resource: u32, soft: u64, hard: u64) -> std::io::Result<()> {
    let rlim = libc::rlimit {
        rlim_cur: soft,
        rlim_max: hard,
    };
    let rc = unsafe { libc::setrlimit(resource, &rlim) };
    // Silently ignore rlimit errors - the limits are best-effort and
    // may fail when the process already has tighter constraints.
    let _ = rc;
    Ok(())
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;

    #[test]
    fn running_child_timeout_and_drop_reap_process() {
        let mut command = Command::new("sh");
        command.args(["-c", "exec sleep 10"]).stdin(std::process::Stdio::null());
        let mut child = RunningChild::spawn(&mut command, &SandboxConfig::default()).unwrap();
        assert_eq!(
            child.wait(Duration::from_millis(50)).unwrap_err().kind(),
            std::io::ErrorKind::TimedOut
        );
        assert!(child.try_wait().unwrap().is_some());

        let mut child = RunningChild::spawn(&mut command, &SandboxConfig::default()).unwrap();
        let pid = child.child.id();
        assert!(child.try_wait().unwrap().is_none());
        drop(child);
        assert_eq!(unsafe { libc::kill(pid as i32, 0) }, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
    }

    #[test]
    fn output_terminates_timed_out_child() {
        let config = SandboxConfig {
            timeout: Duration::from_millis(50),
            ..SandboxConfig::default()
        };
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("sleep 1");

        let err = output(&mut cmd, &config).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    }

    #[test]
    fn timeout_also_terminates_descendants_holding_output_pipes() {
        let config = SandboxConfig {
            timeout: Duration::from_millis(50),
            ..SandboxConfig::default()
        };
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("sleep 10 & wait").stdout(std::process::Stdio::piped());
        let start = std::time::Instant::now();
        assert_eq!(output(&mut cmd, &config).unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}
