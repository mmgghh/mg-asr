//! Safe system clipboard backend using `wl-copy` (Wayland) and `xclip` (X11).
//!
//! Security and process invariants:
//! - Transcript text is passed **only** on helper stdin, never in argv.
//! - Selection follows `XDG_SESSION_TYPE`: `wayland` -> `wl-copy`, `x11` -> `xclip`;
//!   anything else (or missing helper on PATH) yields [`ClipboardError::Unavailable`].
//! - `xclip -selection clipboard -i` is confirmed by reading back
//!   `xclip -selection clipboard -o` within the 2 s default startup/ownership budget.
//! - A helper (or hung `-o` query) exceeding the deadline has its process group
//!   killed and reaped, and its stdin writer thread unblocks via EPIPE.
//! - A helper that already succeeded is **never** killed: neither its process group
//!   nor any background owner it spawned. Successful background clipboard holders
//!   may keep running to serve the selection; still-running direct children are
//!   reaped by a detached background waiter only (never killed).
//! - Helper stderr/stdout contents are never formatted into errors or `Debug`, so
//!   transcript text can never leak into error strings, status lines, or logs.

use std::env;
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use mg_asr_core::ClipboardSink;

/// Default startup/ownership wait for clipboard helpers (plan: 2 s).
pub const DEFAULT_CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(2);

/// Alias kept descriptive for callers checking the plan's 2 s budget.
pub const CLIPBOARD_TIMEOUT: Duration = DEFAULT_CLIPBOARD_TIMEOUT;

const POLL_INTERVAL: Duration = Duration::from_millis(10);
const X11_PROBE_POLL: Duration = Duration::from_millis(5);
const X11_RETRY_INTERVAL: Duration = Duration::from_millis(15);
const X11_PROBE_MAX_BUDGET: Duration = Duration::from_millis(250);
const POST_EXIT_DRAIN_GRACE: Duration = Duration::from_millis(200);
const WRITER_EXIT_GRACE: Duration = Duration::from_secs(1);

/// Clipboard command-line backend selected for the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardBackendKind {
    Wayland,
    X11,
}

impl ClipboardBackendKind {
    pub fn tool_name(self) -> &'static str {
        match self {
            Self::Wayland => "wl-copy",
            Self::X11 => "xclip",
        }
    }
}

/// Non-transcript clipboard failure category.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardError {
    /// Session type unsupported/unset or required helper executable missing.
    Unavailable(String),
    /// Helper did not establish ownership / exited cleanly within timeout and was killed.
    Timeout(String),
    /// Helper failed to start, exited non-zero, or stdin write failed.
    Failed(String),
}

impl ClipboardError {
    pub fn unavailable(detail: impl Into<String>) -> Self {
        Self::Unavailable(format!("clipboard unavailable: {}", detail.into()))
    }

    pub fn timeout(detail: impl Into<String>) -> Self {
        Self::Timeout(format!("clipboard timeout: {}", detail.into()))
    }

    pub fn failed(detail: impl Into<String>) -> Self {
        Self::Failed(format!("clipboard error: {}", detail.into()))
    }

    pub fn is_unavailable(&self) -> bool {
        matches!(self, Self::Unavailable(_))
    }

    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout(_))
    }
}

impl fmt::Display for ClipboardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(msg) | Self::Timeout(msg) | Self::Failed(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ClipboardError {}

/// Current `XDG_SESSION_TYPE` trimmed, or `None` if unset/empty/non-UTF-8.
pub fn xdg_session_type() -> Option<String> {
    env::var("XDG_SESSION_TYPE")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// Find an executable regular file named `program` on `PATH`.
pub fn find_on_path(program: &str) -> Option<PathBuf> {
    let paths = env::var_os("PATH")?;
    for dir in env::split_paths(&paths) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(program);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

/// System clipboard backend configured with a specific helper and timeout.
///
/// Holds no transcript state; `Debug` prints only backend kind, helper path, and timeout.
#[derive(Debug, Clone)]
pub struct SystemClipboard {
    backend: ClipboardBackendKind,
    helper: PathBuf,
    timeout: Duration,
}

impl SystemClipboard {
    /// Detect backend from current `XDG_SESSION_TYPE` and `PATH` using the 2 s default timeout.
    pub fn detect() -> Result<Self, ClipboardError> {
        Self::for_session(xdg_session_type().as_deref(), DEFAULT_CLIPBOARD_TIMEOUT)
    }

    /// Detect backend for an explicit `XDG_SESSION_TYPE` value on current `PATH`.
    pub fn for_session(
        session_type: Option<&str>,
        timeout: Duration,
    ) -> Result<Self, ClipboardError> {
        let normalized = session_type
            .map(str::trim)
            .unwrap_or("")
            .to_ascii_lowercase();
        match normalized.as_str() {
            "wayland" => {
                let helper = find_on_path("wl-copy").ok_or_else(|| {
                    ClipboardError::unavailable(
                        "XDG_SESSION_TYPE=wayland but wl-copy was not found as an executable on PATH (install wl-clipboard)",
                    )
                })?;
                Ok(Self::from_backend(
                    ClipboardBackendKind::Wayland,
                    helper,
                    timeout,
                ))
            }
            "x11" => {
                let helper = find_on_path("xclip").ok_or_else(|| {
                    ClipboardError::unavailable(
                        "XDG_SESSION_TYPE=x11 but xclip was not found as an executable on PATH (install xclip)",
                    )
                })?;
                Ok(Self::from_backend(
                    ClipboardBackendKind::X11,
                    helper,
                    timeout,
                ))
            }
            _ => Err(ClipboardError::unavailable(format!(
                "unsupported or unset XDG_SESSION_TYPE (expected 'wayland' or 'x11', got {session_type:?})"
            ))),
        }
    }

    /// Construct from an explicit backend and helper executable path.
    pub fn from_backend(backend: ClipboardBackendKind, helper: PathBuf, timeout: Duration) -> Self {
        Self {
            backend,
            helper,
            timeout,
        }
    }

    /// Override startup/ownership timeout (primarily for tests).
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn backend(&self) -> ClipboardBackendKind {
        self.backend
    }

    pub fn helper_path(&self) -> &Path {
        &self.helper
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Copy `text` to the system clipboard, returning a structured non-transcript error.
    pub fn copy_text(&self, text: &str) -> Result<(), ClipboardError> {
        match self.backend {
            ClipboardBackendKind::Wayland => self.copy_wayland(text),
            ClipboardBackendKind::X11 => self.copy_x11(text),
        }
    }

    fn tool_name(&self) -> &'static str {
        self.backend.tool_name()
    }

    fn spawn_input_helper(&self, args: &[&str]) -> Result<Child, ClipboardError> {
        let mut command = Command::new(&self.helper);
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        command.spawn().map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                ClipboardError::unavailable(format!(
                    "{} could not be executed (missing helper): {err}",
                    self.tool_name()
                ))
            } else {
                ClipboardError::failed(format!("failed to start {}: {err}", self.tool_name()))
            }
        })
    }

    fn copy_wayland(&self, text: &str) -> Result<(), ClipboardError> {
        let tool = self.tool_name();
        // Plain `wl-copy` with no argv: reads stdin to EOF and forks to serve selection.
        let mut child = self.spawn_input_helper(&[])?;
        let pgid = child.id();
        let Some(stdin) = child.stdin.take() else {
            kill_and_reap(&mut child, pgid);
            return Err(ClipboardError::failed(format!(
                "{tool} stdin pipe was not available"
            )));
        };
        let Some(writer_rx) = spawn_stdin_writer(stdin, text.as_bytes().to_vec()) else {
            kill_and_reap(&mut child, pgid);
            return Err(ClipboardError::failed(
                "failed to spawn clipboard stdin writer thread",
            ));
        };

        let deadline = Instant::now() + self.timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        // Failed helper may have spawned children before failing; clean group.
                        kill_process_group(pgid);
                        let _ = writer_rx.recv_timeout(POST_EXIT_DRAIN_GRACE);
                        return Err(ClipboardError::failed(format!(
                            "{tool} exited with {status}"
                        )));
                    }
                    // Direct `wl-copy` exited 0: ownership handed to background server.
                    // Never kill process group here — background server owns the selection.
                    return match writer_rx.recv_timeout(POST_EXIT_DRAIN_GRACE) {
                        Ok(Ok(())) | Err(_) => Ok(()),
                        Ok(Err(err)) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
                        Ok(Err(err)) => Err(ClipboardError::failed(format!(
                            "failed writing to {tool} stdin: {err}"
                        ))),
                    };
                }
                Ok(None) => {}
                Err(err) => {
                    kill_and_reap(&mut child, pgid);
                    let _ = writer_rx.recv_timeout(WRITER_EXIT_GRACE);
                    return Err(ClipboardError::failed(format!(
                        "failed to wait for {tool}: {err}"
                    )));
                }
            }

            if Instant::now() >= deadline {
                kill_and_reap(&mut child, pgid);
                // Read end is gone with the killed group; writer gets EPIPE and finishes.
                let _ = writer_rx.recv_timeout(WRITER_EXIT_GRACE);
                return Err(ClipboardError::timeout(format!(
                    "{tool} timed out after {:.1}s; hung helper was killed",
                    self.timeout.as_secs_f64()
                )));
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    fn copy_x11(&self, text: &str) -> Result<(), ClipboardError> {
        let tool = self.tool_name();
        let mut child = self.spawn_input_helper(&["-selection", "clipboard", "-i"])?;
        let pgid = child.id();
        let Some(stdin) = child.stdin.take() else {
            kill_and_reap(&mut child, pgid);
            return Err(ClipboardError::failed(format!(
                "{tool} stdin pipe was not available"
            )));
        };
        let Some(writer_rx) = spawn_stdin_writer(stdin, text.as_bytes().to_vec()) else {
            kill_and_reap(&mut child, pgid);
            return Err(ClipboardError::failed(
                "failed to spawn clipboard stdin writer thread",
            ));
        };

        let deadline = Instant::now() + self.timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) if !status.success() => {
                    kill_process_group(pgid);
                    let _ = writer_rx.recv_timeout(POST_EXIT_DRAIN_GRACE);
                    return Err(ClipboardError::failed(format!(
                        "{tool} exited with {status}"
                    )));
                }
                Ok(Some(_)) | Ok(None) => {}
                Err(err) => {
                    kill_and_reap(&mut child, pgid);
                    let _ = writer_rx.recv_timeout(WRITER_EXIT_GRACE);
                    return Err(ClipboardError::failed(format!(
                        "failed to wait for {tool}: {err}"
                    )));
                }
            }

            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(now);
            let budget = remaining.min(X11_PROBE_MAX_BUDGET);
            if x11_selection_matches(&self.helper, budget, Some(text.as_bytes())) {
                // Ownership confirmed via `xclip -selection clipboard -o`.
                // NEVER kill child or its process group — it may be the active selection owner.
                match child.try_wait() {
                    Ok(Some(_)) => {} // already reaped
                    _ => reap_in_background(child),
                }
                // Give writer thread a brief moment to finish cleanly; clipboard already holds text.
                let _ = writer_rx.recv_timeout(POST_EXIT_DRAIN_GRACE);
                return Ok(());
            }

            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(X11_RETRY_INTERVAL);
        }

        kill_and_reap(&mut child, pgid);
        let _ = writer_rx.recv_timeout(WRITER_EXIT_GRACE);
        Err(ClipboardError::timeout(format!(
            "{tool} timed out after {:.1}s waiting for clipboard ownership confirmation via xclip -o; helper was killed",
            self.timeout.as_secs_f64()
        )))
    }
}

impl ClipboardSink for SystemClipboard {
    fn copy(&self, text: &str) -> Result<(), String> {
        self.copy_text(text).map_err(|err| err.to_string())
    }
}

/// Detect the system clipboard for this session as a shared `ClipboardSink`.
pub fn system_clipboard() -> Result<Arc<dyn ClipboardSink>, ClipboardError> {
    SystemClipboard::detect().map(|clip| Arc::new(clip) as Arc<dyn ClipboardSink>)
}

fn spawn_stdin_writer(
    mut stdin: ChildStdin,
    bytes: Vec<u8>,
) -> Option<mpsc::Receiver<io::Result<()>>> {
    let (tx, rx) = mpsc::channel();
    let spawned = thread::Builder::new()
        .name("mg-asr-clipboard-stdin".to_owned())
        .spawn(move || {
            let result = stdin.write_all(&bytes).and_then(|()| stdin.flush());
            // Close stdin write end so helper sees EOF promptly.
            drop(stdin);
            let _ = tx.send(result);
        });
    match spawned {
        Ok(handle) => {
            drop(handle); // detach; completion is signalled through channel
            Some(rx)
        }
        Err(_) => None,
    }
}

/// Spawn a detached thread that ONLY waits for `child` to exit naturally (never kills).
fn reap_in_background(mut child: Child) {
    let spawned = thread::Builder::new()
        .name("mg-asr-clipboard-reap".to_owned())
        .spawn(move || {
            let _ = child.wait();
        });
    if let Ok(handle) = spawned {
        drop(handle);
    }
}

/// Run `xclip -selection clipboard -o` bounded by `budget` and compare stdout bytes
/// to `expected` (never printing either). When `expected` is `None`, succeeds on any
/// clean `xclip -o` read within `budget`. Kills the query's own process group if hung.
/// `pub(crate)` so `delivery::x11` shares the exact same bounded read-back logic.
pub(crate) fn x11_selection_matches(
    helper: &Path,
    budget: Duration,
    expected: Option<&[u8]>,
) -> bool {
    let mut command = Command::new(helper);
    command
        .args(["-selection", "clipboard", "-o"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    let pgid = child.id();
    let Some(stdout) = child.stdout.take() else {
        kill_and_reap(&mut child, pgid);
        return false;
    };

    // Cap read size so hostile `-o` output can neither fill pipe buffers nor exhaust RAM.
    let cap = expected
        .map(|e| e.len().saturating_add(256))
        .unwrap_or(16 * 1024 * 1024);
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let spawned = thread::Builder::new()
        .name("mg-asr-xclip-out".to_owned())
        .spawn(move || {
            let mut reader = stdout.take(cap as u64);
            let mut buf = Vec::new();
            let _ = reader.read_to_end(&mut buf);
            let _ = tx.send(buf);
        });
    let Ok(reader_handle) = spawned else {
        kill_and_reap(&mut child, pgid);
        return false;
    };

    let deadline = Instant::now() + budget;
    let mut exited_status = None;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                exited_status = Some(status);
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    break;
                }
                thread::sleep(X11_PROBE_POLL);
            }
            Err(_) => break,
        }
    }

    let Some(status) = exited_status else {
        kill_and_reap(&mut child, pgid);
        let _ = rx.recv_timeout(POST_EXIT_DRAIN_GRACE);
        drop(reader_handle);
        return false;
    };

    let mut out = rx.recv_timeout(POST_EXIT_DRAIN_GRACE);
    if out.is_err() {
        // Process exited but a stray child holds stdout open; kill query group only.
        kill_and_reap(&mut child, pgid);
        out = rx.recv_timeout(POST_EXIT_DRAIN_GRACE);
    }
    // Reap any stray members of the finished query's group (never touches `-i` group).
    kill_process_group(pgid);
    drop(reader_handle);

    status.success()
        && out
            .map(|bytes| expected.map(|exp| bytes == exp).unwrap_or(true))
            .unwrap_or(false)
}

pub(crate) fn kill_and_reap(child: &mut Child, pgid: u32) {
    kill_process_group(pgid);
    let _ = child.kill();
    let _ = child.wait();
}

pub(crate) fn kill_process_group(pgid: u32) {
    #[cfg(unix)]
    {
        if pgid == 0 || pgid > i32::MAX as u32 {
            return;
        }
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        // SAFETY: `kill` is a POSIX syscall; negative pid signals only the process
        // group created for this child via `process_group(0)` (SIGKILL = 9).
        unsafe {
            let _ = kill(-(pgid as i32), 9);
        }
    }
    #[cfg(not(unix))]
    let _ = pgid;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_error_display_is_clean_and_classified() {
        let err = ClipboardError::unavailable("wl-copy missing");
        assert!(err.is_unavailable());
        assert!(!err.is_timeout());
        assert!(err.to_string().contains("clipboard unavailable"));
        assert!(err.to_string().contains("wl-copy missing"));

        let t = ClipboardError::timeout("xclip timed out");
        assert!(t.is_timeout());
        assert!(t.to_string().contains("timed out"));
    }
}
