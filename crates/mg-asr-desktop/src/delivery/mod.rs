//! Clipboard delivery, opt-in auto-paste, and RemoteDesktop restore-token store.
//!
//! Invariants:
//! - Delivery only happens when [`DeliveryIntent`] requests it:
//!   - `DeliveryIntent::Clipboard` copies only and never invokes paste.
//!   - `DeliveryIntent::ClipboardAndPaste` copies first; paste runs only after a
//!     successful copy and at most once. Any paste failure/timeout keeps the
//!     clipboard copy and returns `DeliveryOutcome::CopiedPasteFailed`.
//!   - `DeliveryIntent::None` performs no clipboard or paste side effects.
//! - `CopyLast` (in `service.rs`) always uses the clipboard sink only.
//! - Auto-paste sends Ctrl+V to the currently focused window; there is no
//!   focused-app detection. No `ydotool`, `uinput`, or `wtype` paths exist.
//! - Transcript text never enters argv, logs, notifications, `Doctor` JSON, or
//!   error strings. Clipboard errors are redacted against `text` before being
//!   stored in `DeliveryOutcome`.

pub mod tokens;
pub mod wayland;
pub mod x11;

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use mg_asr_core::{ClipboardSink, DeliveryIntent};
use serde::Serialize;

use crate::clipboard::{find_on_path, xdg_session_type};
use crate::probe::unix_timestamp_ms;
use crate::service::DeliveryHooks;

pub use crate::probe::RestoreToken;
pub use tokens::RestoreTokenStore;
pub use wayland::{WaylandPasteBackend, WaylandPortal, WaylandTimeouts};
pub use x11::X11PasteBackend;

/// Alias so callers can refer to `tokens::TokenLoadOutcome` via `delivery` too.
pub use crate::probe::TokenLoadOutcome;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Category of a [`PasteError`] (never contains transcript text).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteErrorKind {
    Unavailable,
    Timeout,
    Failed,
    Denied,
    InvalidToken,
}

/// Error returned by [`PasteBackend::paste`]. Guaranteed free of transcript text
/// because paste backends never receive transcript text in `paste()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasteError {
    kind: PasteErrorKind,
    message: String,
}

impl PasteError {
    pub fn new(kind: PasteErrorKind, detail: impl Into<String>) -> Self {
        let label = match kind {
            PasteErrorKind::Unavailable => "auto-paste unavailable",
            PasteErrorKind::Timeout => "auto-paste timeout",
            PasteErrorKind::Failed => "auto-paste failed",
            PasteErrorKind::Denied => "auto-paste denied",
            PasteErrorKind::InvalidToken => "auto-paste restore token invalid",
        };
        Self {
            kind,
            message: format!("{label}: {}", sanitize_error_detail(&detail.into(), None)),
        }
    }

    pub fn unavailable(detail: impl Into<String>) -> Self {
        Self::new(PasteErrorKind::Unavailable, detail)
    }

    pub fn timeout(detail: impl Into<String>) -> Self {
        Self::new(PasteErrorKind::Timeout, detail)
    }

    pub fn failed(detail: impl Into<String>) -> Self {
        Self::new(PasteErrorKind::Failed, detail)
    }

    pub fn denied(detail: impl Into<String>) -> Self {
        Self::new(PasteErrorKind::Denied, detail)
    }

    pub fn invalid_token(detail: impl Into<String>) -> Self {
        Self::new(PasteErrorKind::InvalidToken, detail)
    }

    pub fn kind(&self) -> PasteErrorKind {
        self.kind
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn is_timeout(&self) -> bool {
        self.kind == PasteErrorKind::Timeout
    }

    pub fn is_unavailable(&self) -> bool {
        self.kind == PasteErrorKind::Unavailable
    }

    pub fn is_denied(&self) -> bool {
        self.kind == PasteErrorKind::Denied
    }
}

impl fmt::Display for PasteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PasteError {}

/// Opt-in auto-paste backend (sends Ctrl+V to the focused window).
///
/// Implementations must never emit transcript text in errors. `paste()` takes
/// `&mut self` and sends no transcript text itself; X11 uses `prepare` to learn
/// the expected clipboard contents for read-back confirmation before Ctrl+V.
pub trait PasteBackend: Send {
    fn paste(&mut self) -> Result<(), PasteError>;

    /// Called by `DeliveryManager` after a successful clipboard copy and before
    /// `paste()`. Default is a no-op (Wayland sends keystrokes, not text).
    fn prepare(&mut self, _expected_text: &str) {}

    /// Human-readable backend name (non-secret) for status/Doctor reporting.
    fn name(&self) -> &str {
        "paste"
    }

    /// Cancel any in-flight paste promptly (e.g. on daemon shutdown). Default no-op.
    fn cancel_pending(&mut self) {}
}

/// Outcome of [`DeliveryManager::deliver`]. Contains only non-transcript strings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryOutcome {
    Copied,
    CopiedAndPasted,
    CopiedPasteFailed(String),
    CopyFailed(String),
}

impl DeliveryOutcome {
    /// Whether the clipboard now holds the delivered text (always true on
    /// `CopiedPasteFailed`, false on `CopyFailed`).
    pub fn clipboard_copied(&self) -> bool {
        !matches!(self, Self::CopyFailed(_))
    }

    pub fn pasted(&self) -> bool {
        matches!(self, Self::CopiedAndPasted)
    }

    pub fn is_failure(&self) -> bool {
        matches!(self, Self::CopiedPasteFailed(_) | Self::CopyFailed(_))
    }

    pub fn status_slug(&self) -> &'static str {
        match self {
            Self::Copied => "copied",
            Self::CopiedAndPasted => "copied_and_pasted",
            Self::CopiedPasteFailed(_) => "copied_paste_failed",
            Self::CopyFailed(_) => "copy_failed",
        }
    }

    pub fn detail(&self) -> Option<&str> {
        match self {
            Self::CopiedPasteFailed(msg) | Self::CopyFailed(msg) => Some(msg.as_str()),
            _ => None,
        }
    }
}

impl fmt::Display for DeliveryOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Copied => f.write_str("copied to clipboard"),
            Self::CopiedAndPasted => f.write_str("copied to clipboard and sent Ctrl+V"),
            Self::CopiedPasteFailed(msg) => write!(f, "copied to clipboard; paste failed: {msg}"),
            Self::CopyFailed(msg) => write!(f, "clipboard copy failed: {msg}"),
        }
    }
}

/// Coordinates clipboard copy and optional auto-paste for one delivery.
pub struct DeliveryManager {
    clipboard: Arc<dyn ClipboardSink>,
    paste: Option<Box<dyn PasteBackend>>,
}

impl fmt::Debug for DeliveryManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeliveryManager")
            .field("clipboard_configured", &true)
            .field("paste_backend", &self.paste.as_ref().map(|p| p.name()))
            .finish()
    }
}

impl DeliveryManager {
    pub fn new(clipboard: Arc<dyn ClipboardSink>, paste: Option<Box<dyn PasteBackend>>) -> Self {
        Self { clipboard, paste }
    }

    pub fn clipboard_only(clipboard: Arc<dyn ClipboardSink>) -> Self {
        Self::new(clipboard, None)
    }

    #[must_use]
    pub fn with_paste_backend(mut self, paste: Box<dyn PasteBackend>) -> Self {
        self.paste = Some(paste);
        self
    }

    pub fn set_paste_backend(&mut self, paste: Option<Box<dyn PasteBackend>>) {
        self.paste = paste;
    }

    pub fn has_paste_backend(&self) -> bool {
        self.paste.is_some()
    }

    pub fn paste_backend_name(&self) -> String {
        self.paste
            .as_ref()
            .map(|p| p.name().to_owned())
            .unwrap_or_else(|| "unavailable".to_owned())
    }

    /// Deliver `text` according to `intent`.
    ///
    /// Note on `DeliveryIntent::None`: performs **no** clipboard or paste side
    /// effects. The plan's fixed four-variant [`DeliveryOutcome`] enum has no
    /// `NotRequested` variant, so `Copied` is returned as the non-error no-op
    /// status; `DeliveryManagerHooks` records `not_requested` in delivery status
    /// rather than reporting a copy that never happened.
    pub fn deliver(&mut self, text: &str, intent: DeliveryIntent) -> DeliveryOutcome {
        match intent {
            DeliveryIntent::None => {
                // Only deliver when intent requests it (plan constraint).
                DeliveryOutcome::Copied
            }
            DeliveryIntent::Clipboard => match self.clipboard.copy(text) {
                Ok(()) => DeliveryOutcome::Copied,
                Err(err) => DeliveryOutcome::CopyFailed(sanitize_error_detail(&err, Some(text))),
            },
            DeliveryIntent::ClipboardAndPaste => {
                if let Err(err) = self.clipboard.copy(text) {
                    // Never paste when the clipboard copy failed or timed out.
                    return DeliveryOutcome::CopyFailed(sanitize_error_detail(&err, Some(text)));
                }
                let Some(paste) = self.paste.as_mut() else {
                    return DeliveryOutcome::CopiedPasteFailed(
                        "text is on the clipboard, but auto-paste is unavailable in this session; paste manually with Ctrl+V"
                            .to_owned(),
                    );
                };
                paste.prepare(text);
                match paste.paste() {
                    Ok(()) => DeliveryOutcome::CopiedAndPasted,
                    Err(err) => DeliveryOutcome::CopiedPasteFailed(format!(
                        "text is on the clipboard, but auto-paste failed ({}); paste manually with Ctrl+V",
                        sanitize_error_detail(&err.to_string(), None)
                    )),
                }
            }
        }
    }
}

/// Text-free record of the last delivery attempt for in-memory status and `Doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeliveryStatusInfo {
    pub outcome: &'static str,
    pub copied_to_clipboard: bool,
    pub pasted: bool,
    pub detail: Option<String>,
    pub unix_timestamp_ms: u64,
}

impl DeliveryStatusInfo {
    pub fn from_outcome(outcome: &DeliveryOutcome) -> Self {
        Self {
            outcome: outcome.status_slug(),
            copied_to_clipboard: outcome.clipboard_copied(),
            pasted: outcome.pasted(),
            detail: outcome.detail().map(str::to_owned),
            unix_timestamp_ms: unix_timestamp_ms(),
        }
    }

    pub fn clipboard_only_copy(result: &Result<(), String>) -> Self {
        match result {
            Ok(()) => Self {
                outcome: "copied",
                copied_to_clipboard: true,
                pasted: false,
                detail: None,
                unix_timestamp_ms: unix_timestamp_ms(),
            },
            Err(err) => Self {
                outcome: "copy_failed",
                copied_to_clipboard: false,
                pasted: false,
                detail: Some(sanitize_error_detail(err, None)),
                unix_timestamp_ms: unix_timestamp_ms(),
            },
        }
    }

    pub fn not_requested() -> Self {
        Self {
            outcome: "not_requested",
            copied_to_clipboard: false,
            pasted: false,
            detail: None,
            unix_timestamp_ms: unix_timestamp_ms(),
        }
    }
}

/// Text-free notification payload (Task 3.5 notification backend hook seam).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryNotice {
    pub title: String,
    pub body: String,
    pub is_error: bool,
}

/// Sink for text-free delivery notifications (never receives transcript text).
pub trait DeliveryNotifier: Send + Sync {
    fn notify_delivery(&self, notice: &DeliveryNotice);
}

fn notice_for_outcome(outcome: &DeliveryOutcome) -> DeliveryNotice {
    match outcome {
        DeliveryOutcome::Copied => DeliveryNotice {
            title: "mg-asr".to_owned(),
            body: "Transcript copied to clipboard.".to_owned(),
            is_error: false,
        },
        DeliveryOutcome::CopiedAndPasted => DeliveryNotice {
            title: "mg-asr".to_owned(),
            body: "Copied to clipboard and sent Ctrl+V to the focused window.".to_owned(),
            is_error: false,
        },
        DeliveryOutcome::CopiedPasteFailed(_) => DeliveryNotice {
            title: "mg-asr — paste manually".to_owned(),
            body: "Copied to clipboard, but auto-paste failed. Press Ctrl+V to paste manually."
                .to_owned(),
            is_error: true,
        },
        DeliveryOutcome::CopyFailed(_) => DeliveryNotice {
            title: "mg-asr — clipboard error".to_owned(),
            body: "Clipboard copy failed. Open mg-asr TUI to copy or export the transcript explicitly."
                .to_owned(),
            is_error: true,
        },
    }
}

/// Production [`DeliveryHooks`] backed by a shared [`DeliveryManager`].
///
/// Tracks last delivery outcome/status in memory (no transcript), reports paste
/// capability to `Doctor`, and optionally invokes a [`DeliveryNotifier`] with
/// text-free notices.
pub struct DeliveryManagerHooks {
    manager: Mutex<DeliveryManager>,
    backend_name: String,
    paste_available: bool,
    last_status: Mutex<Option<DeliveryStatusInfo>>,
    last_outcome: Mutex<Option<DeliveryOutcome>>,
    notifier: Mutex<Option<Arc<dyn DeliveryNotifier>>>,
}

impl fmt::Debug for DeliveryManagerHooks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeliveryManagerHooks")
            .field("backend_name", &self.backend_name)
            .field("paste_available", &self.paste_available)
            .finish_non_exhaustive()
    }
}

impl DeliveryManagerHooks {
    pub fn new(manager: DeliveryManager) -> Self {
        let paste_available = manager.has_paste_backend();
        let backend_name = if paste_available {
            manager.paste_backend_name()
        } else {
            "unavailable".to_owned()
        };
        Self::with_backend_info(manager, backend_name, paste_available)
    }

    pub fn with_backend_info(
        manager: DeliveryManager,
        backend_name: impl Into<String>,
        paste_available: bool,
    ) -> Self {
        Self {
            manager: Mutex::new(manager),
            backend_name: backend_name.into(),
            paste_available,
            last_status: Mutex::new(None),
            last_outcome: Mutex::new(None),
            notifier: Mutex::new(None),
        }
    }

    #[must_use]
    pub fn with_notifier(self, notifier: Arc<dyn DeliveryNotifier>) -> Self {
        *lock(&self.notifier) = Some(notifier);
        self
    }

    pub fn last_outcome(&self) -> Option<DeliveryOutcome> {
        lock(&self.last_outcome).clone()
    }

    pub fn last_status(&self) -> Option<DeliveryStatusInfo> {
        lock(&self.last_status).clone()
    }

    pub fn record_copy_last(&self, result: &Result<(), String>) {
        *lock(&self.last_status) = Some(DeliveryStatusInfo::clipboard_only_copy(result));
    }
}

impl DeliveryHooks for DeliveryManagerHooks {
    fn on_finished(&self, text: &str, intent: DeliveryIntent) {
        if intent == DeliveryIntent::None {
            // TUI sessions own explicit Copy: deliver() is a no-op for None, and we
            // record status as not_requested rather than claiming a copy occurred.
            let _ = lock(&self.manager).deliver(text, DeliveryIntent::None);
            *lock(&self.last_status) = Some(DeliveryStatusInfo::not_requested());
            return;
        }
        let outcome = lock(&self.manager).deliver(text, intent);
        *lock(&self.last_status) = Some(DeliveryStatusInfo::from_outcome(&outcome));
        *lock(&self.last_outcome) = Some(outcome.clone());
        let notifier = lock(&self.notifier).clone();
        if let Some(notifier) = notifier {
            notifier.notify_delivery(&notice_for_outcome(&outcome));
        }
    }

    fn paste_backend_name(&self) -> String {
        self.backend_name.clone()
    }

    fn paste_available(&self) -> bool {
        self.paste_available
    }

    fn last_delivery_status(&self) -> Option<DeliveryStatusInfo> {
        self.last_status()
    }

    fn set_delivery_notifier(&self, notifier: Arc<dyn DeliveryNotifier>) {
        *lock(&self.notifier) = Some(notifier);
    }

    fn shutdown(&self) {
        let mut manager = lock(&self.manager);
        if let Some(paste) = manager.paste.as_mut() {
            paste.cancel_pending();
        }
    }
}

/// Text-free paste capability summary from pure environment and `PATH` inspection
/// (never touches portals, D-Bus, or spawns processes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasteCapability {
    pub backend_name: String,
    pub available: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PasteSessionKind {
    X11,
    Wayland,
    Unavailable,
}

fn non_blank_env(key: &str) -> bool {
    std::env::var_os(key).is_some_and(|v| !v.is_empty())
}

fn paste_session_kind() -> PasteSessionKind {
    match xdg_session_type()
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("wayland") => PasteSessionKind::Wayland,
        Some("x11") => PasteSessionKind::X11,
        _ => {
            if non_blank_env("WAYLAND_DISPLAY") {
                PasteSessionKind::Wayland
            } else if non_blank_env("DISPLAY") {
                PasteSessionKind::X11
            } else {
                PasteSessionKind::Unavailable
            }
        }
    }
}

/// Probe paste backend name/availability without touching portals or spawning threads.
pub fn probe_paste_capability() -> PasteCapability {
    match paste_session_kind() {
        PasteSessionKind::X11 => {
            let tools_ok = find_on_path("xclip").is_some() && find_on_path("xdotool").is_some();
            if tools_ok {
                PasteCapability {
                    backend_name: x11::X11_PASTE_BACKEND_NAME.to_owned(),
                    available: true,
                }
            } else {
                PasteCapability {
                    backend_name: "unavailable".to_owned(),
                    available: false,
                }
            }
        }
        PasteSessionKind::Wayland => {
            if non_blank_env("WAYLAND_DISPLAY") {
                PasteCapability {
                    backend_name: wayland::WAYLAND_BACKEND_NAME.to_owned(),
                    available: true,
                }
            } else {
                PasteCapability {
                    backend_name: "unavailable".to_owned(),
                    available: false,
                }
            }
        }
        PasteSessionKind::Unavailable => PasteCapability {
            backend_name: "unavailable".to_owned(),
            available: false,
        },
    }
}

/// Build the daemon's default delivery hooks for the current session environment.
///
/// Uses the already-resolved `clipboard` sink (so `Finished` delivery and `CopyLast`
/// share the same clipboard backend), selects X11 or Wayland paste backend by
/// session environment, and degrades cleanly to clipboard-only / `CopiedPasteFailed`
/// when auto-paste is unavailable. Never opens a TUI and never touches portals at
/// construction time.
pub fn system_delivery_hooks(clipboard: Arc<dyn ClipboardSink>) -> Arc<DeliveryManagerHooks> {
    let cap = probe_paste_capability();
    let paste: Option<Box<dyn PasteBackend>> = match paste_session_kind() {
        PasteSessionKind::X11 => Some(Box::new(X11PasteBackend::new())),
        PasteSessionKind::Wayland => Some(Box::new(WaylandPasteBackend::new())),
        PasteSessionKind::Unavailable => None,
    };
    let manager = DeliveryManager::new(clipboard, paste);
    Arc::new(DeliveryManagerHooks::with_backend_info(
        manager,
        cap.backend_name,
        cap.available,
    ))
}

/// Sanitize an error string into a bounded single-line non-transcript message.
/// Any verbatim occurrence of `secret_text` (transcript) is replaced before output.
pub(crate) fn sanitize_error_detail(raw: &str, secret_text: Option<&str>) -> String {
    let mut s = raw.to_owned();
    if let Some(secret) = secret_text.filter(|t| !t.is_empty())
        && s.contains(secret)
    {
        s = s.replace(secret, "<redacted>");
    }
    let cleaned: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let joined = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let capped: String = joined.chars().take(240).collect();
    if capped.is_empty() {
        "delivery operation failed".to_owned()
    } else {
        capped
    }
}
