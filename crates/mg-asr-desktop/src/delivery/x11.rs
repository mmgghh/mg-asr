//! X11 auto-paste backend: confirm `xclip` ownership/read-back, then `xdotool` Ctrl+V.
//!
//! Sequence after `DeliveryManager` has successfully copied text to the clipboard:
//! 1. Poll `xclip -selection clipboard -o` (no text in argv) until stdout equals the
//!    copied text (bounded by `confirm_timeout`, default 2 s). Hung `-o` queries are
//!    killed in their own process group; mismatching or failing reads retry briefly.
//!    If `paste()` is called without `prepare`/expected text, only a successful
//!    bounded `xclip -o` read is required before proceeding.
//! 2. Run `xdotool key --clearmodifiers ctrl+v` with fixed argv (text never in argv,
//!    stdin/stdout/stderr closed/null). Bounded by `paste_timeout` (default 2 s);
//!    a hung `xdotool` has its process group killed and reaped.
//!
//! Privacy: transcript text is never placed in argv, stderr/stdout logs, `Debug`, or
//! `PasteError` messages. Expected text taken for confirmation is dropped when
//! `paste()` returns.

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use super::{PasteBackend, PasteError};
use crate::clipboard::{
    DEFAULT_CLIPBOARD_TIMEOUT, find_on_path, kill_and_reap, kill_process_group,
    x11_selection_matches, xdg_session_type,
};

/// Backend name reported to `Doctor` / delivery status.
pub const X11_PASTE_BACKEND_NAME: &str = "xdotool";

/// Default clipboard read-back confirmation budget (2 s, matching `clipboard.rs`).
pub const DEFAULT_X11_CONFIRM_TIMEOUT: Duration = DEFAULT_CLIPBOARD_TIMEOUT;

/// Default `xdotool` execution timeout (2 s).
pub const DEFAULT_X11_PASTE_TIMEOUT: Duration = Duration::from_secs(2);

const CONFIRM_POLL_INTERVAL: Duration = Duration::from_millis(15);
const CONFIRM_PROBE_MAX_BUDGET: Duration = Duration::from_millis(200);
const XDOTOOL_POLL_INTERVAL: Duration = Duration::from_millis(5);

/// X11 paste backend (`xclip -selection clipboard -o` confirmation + `xdotool`).
pub struct X11PasteBackend {
    xclip: Option<PathBuf>,
    xdotool: Option<PathBuf>,
    confirm_timeout: Duration,
    paste_timeout: Duration,
    expected_text: Option<String>,
}

impl fmt::Debug for X11PasteBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("X11PasteBackend")
            .field("xclip", &self.xclip)
            .field("xdotool", &self.xdotool)
            .field("confirm_timeout", &self.confirm_timeout)
            .field("paste_timeout", &self.paste_timeout)
            .field(
                "expected_text",
                &self.expected_text.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl X11PasteBackend {
    /// Construct an X11 paste backend resolving `xclip` and `xdotool` on `PATH`
    /// at paste time (with 2 s confirmation and paste timeouts).
    pub fn new() -> Self {
        Self {
            xclip: None,
            xdotool: None,
            confirm_timeout: DEFAULT_X11_CONFIRM_TIMEOUT,
            paste_timeout: DEFAULT_X11_PASTE_TIMEOUT,
            expected_text: None,
        }
    }

    /// Detect X11 backend from current `XDG_SESSION_TYPE` and `PATH`.
    pub fn detect() -> Result<Self, PasteError> {
        Self::for_session(xdg_session_type().as_deref())
    }

    /// Detect X11 backend for an explicit `XDG_SESSION_TYPE` value on current `PATH`.
    pub fn for_session(session_type: Option<&str>) -> Result<Self, PasteError> {
        let is_x11 = session_type
            .map(str::trim)
            .is_some_and(|s| s.eq_ignore_ascii_case("x11"));
        if !is_x11 {
            return Err(PasteError::unavailable(
                "X11 auto-paste requires XDG_SESSION_TYPE=x11",
            ));
        }
        Self::require_tools_on_path()?;
        Ok(Self::new())
    }

    fn require_tools_on_path() -> Result<(), PasteError> {
        if find_on_path("xclip").is_none() {
            return Err(PasteError::unavailable(
                "xclip was not found on PATH (install xclip)",
            ));
        }
        if find_on_path("xdotool").is_none() {
            return Err(PasteError::unavailable(
                "xdotool was not found on PATH (install xdotool for X11 auto-paste)",
            ));
        }
        Ok(())
    }

    /// Construct with explicit helper executable paths (deterministic tests / custom tools).
    pub fn with_paths(xclip: impl Into<PathBuf>, xdotool: impl Into<PathBuf>) -> Self {
        Self {
            xclip: Some(xclip.into()),
            xdotool: Some(xdotool.into()),
            ..Self::new()
        }
    }

    #[must_use]
    pub fn with_confirm_timeout(mut self, timeout: Duration) -> Self {
        self.confirm_timeout = timeout;
        self
    }

    #[must_use]
    pub fn with_paste_timeout(mut self, timeout: Duration) -> Self {
        self.paste_timeout = timeout;
        self
    }

    #[must_use]
    pub fn with_timeouts(self, confirm: Duration, paste: Duration) -> Self {
        self.with_confirm_timeout(confirm).with_paste_timeout(paste)
    }

    /// Set expected clipboard contents for the next `paste()` confirmation.
    pub fn set_expected_text(&mut self, text: &str) {
        self.expected_text = Some(text.to_owned());
    }

    #[must_use]
    pub fn with_expected_text(mut self, text: impl Into<String>) -> Self {
        self.expected_text = Some(text.into());
        self
    }

    pub fn clear_expected_text(&mut self) {
        self.expected_text = None;
    }

    pub fn confirm_timeout(&self) -> Duration {
        self.confirm_timeout
    }

    pub fn paste_timeout(&self) -> Duration {
        self.paste_timeout
    }

    /// Whether both `xclip` and `xdotool` are resolvable (pure `PATH` lookup).
    pub fn tools_available(&self) -> bool {
        self.resolve_xclip().is_some() && self.resolve_xdotool().is_some()
    }

    fn resolve_xclip(&self) -> Option<PathBuf> {
        self.xclip.clone().or_else(|| find_on_path("xclip"))
    }

    fn resolve_xdotool(&self) -> Option<PathBuf> {
        self.xdotool.clone().or_else(|| find_on_path("xdotool"))
    }

    fn confirm_clipboard(&self, expected: Option<&[u8]>) -> Result<(), PasteError> {
        let Some(xclip) = self.resolve_xclip() else {
            return Err(PasteError::unavailable(
                "xclip not found on PATH; cannot confirm clipboard before auto-paste",
            ));
        };

        let deadline = Instant::now() + self.confirm_timeout;
        loop {
            let now = Instant::now();
            let remaining = deadline.saturating_duration_since(now);
            let budget = remaining
                .min(CONFIRM_PROBE_MAX_BUDGET)
                .max(Duration::from_millis(10));
            if x11_selection_matches(&xclip, budget, expected) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(PasteError::timeout(
                    "clipboard contents were not confirmed via xclip -selection clipboard -o before auto-paste timeout; Ctrl+V was not sent",
                ));
            }
            let sleep_for = deadline
                .saturating_duration_since(Instant::now())
                .min(CONFIRM_POLL_INTERVAL);
            if !sleep_for.is_zero() {
                thread::sleep(sleep_for);
            }
        }
    }

    fn run_xdotool(&self) -> Result<(), PasteError> {
        let Some(xdotool) = self.resolve_xdotool() else {
            return Err(PasteError::unavailable(
                "xdotool not found on PATH (install xdotool for auto-paste)",
            ));
        };

        let mut command = Command::new(&xdotool);
        command
            .args(["key", "--clearmodifiers", "ctrl+v"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = command.spawn().map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                PasteError::unavailable("xdotool could not be executed (not found)")
            } else {
                PasteError::failed(format!("failed to start xdotool: {err}"))
            }
        })?;
        let pgid = child.id();
        let deadline = Instant::now() + self.paste_timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if status.success() {
                        return Ok(());
                    }
                    // Clean up any stray children of the failed xdotool group.
                    kill_process_group(pgid);
                    return Err(PasteError::failed(format!(
                        "xdotool key ctrl+v exited with {status}"
                    )));
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        kill_and_reap(&mut child, pgid);
                        return Err(PasteError::timeout(format!(
                            "xdotool key ctrl+v timed out after {:.1}s; hung helper was killed",
                            self.paste_timeout.as_secs_f64()
                        )));
                    }
                    thread::sleep(XDOTOOL_POLL_INTERVAL);
                }
                Err(err) => {
                    kill_and_reap(&mut child, pgid);
                    return Err(PasteError::failed(format!(
                        "failed to wait for xdotool: {err}"
                    )));
                }
            }
        }
    }
}

impl Default for X11PasteBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl PasteBackend for X11PasteBackend {
    fn paste(&mut self) -> Result<(), PasteError> {
        // Take expected text so it is never retained in memory after this paste.
        let expected_text = self.expected_text.take();
        let expected_bytes = expected_text.as_deref().map(str::as_bytes);

        // Fail fast on missing tools before spending time polling the selection.
        if self.resolve_xdotool().is_none() {
            return Err(PasteError::unavailable(
                "xdotool not found on PATH (install xdotool for auto-paste)",
            ));
        }
        self.confirm_clipboard(expected_bytes)?;
        self.run_xdotool()
    }

    fn prepare(&mut self, expected_text: &str) {
        self.expected_text = Some(expected_text.to_owned());
    }

    fn name(&self) -> &str {
        X11_PASTE_BACKEND_NAME
    }
}
