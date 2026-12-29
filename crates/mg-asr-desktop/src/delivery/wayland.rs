//! Wayland auto-paste via keyboard-only RemoteDesktop portal (`ashpd` 0.12.3) with
//! `persist_mode=2` and atomically rotated `0600` restore token.
//!
//! Pipeline per paste (runs on a lazy dedicated worker thread + Tokio runtime so
//! sync `PasteBackend::paste` never nests runtimes and never touches portals until
//! actually invoked):
//! 1. `portal.register_host_app` (coalesced/bounded `identity::ensure_host_app_registered`
//!    in the production adapter) before any portal proxy/session call.
//! 2. If a healthy cached session exists and the token file was not changed
//!    externally, reuse it and send Ctrl+V once (no re-prompt per dictation).
//! 3. Otherwise establish a keyboard-only session:
//!    - Load token from `RestoreTokenStore` (`state_dir()/remote-desktop.token`,
//!      mode `0600`). Missing/corrupt/oversize/symlink tokens are ignored (cleared)
//!      and do exactly ONE fresh consent request.
//!    - `create_session` -> `select_keyboard_devices` (`Keyboard` only,
//!      `restore_token` = stored token or `None`, `persist_mode = 2`) -> `start_session`
//!      (user consent on first use or failed restore).
//!    - If a stored token is rejected (non-interactive `select_devices` failure, or
//!      non-denial `InvalidToken` failure at `start`), perform AT MOST ONE fresh
//!      consent retry with `restore_token = None`. Never retry user `Denied`
//!      consent and never loop (hard cap: 2 attempts, 1 fresh consent).
//!    - Save the returned rotated restore token atomically (`0600`) IMMEDIATELY after
//!      `start` succeeds (tokens are single-use and invalidated on use).
//!    - Verify keyboard access granted, then send Ctrl+V via `NotifyKeyboardKeysym`
//!      (falling back once to `NotifyKeyboardKeycode` on keysym rejection).
//!
//! Safety and privacy invariants:
//! - Clipboard is always written by `DeliveryManager` BEFORE `paste()` is called;
//!   any failure here leaves the clipboard intact and yields `CopiedPasteFailed`.
//! - Ctrl+V is never blindly re-injected after an injection error (avoids double
//!   paste). On partial failure Ctrl is released best effort.
//! - Every portal call is bounded by `tokio::time::timeout` and interruptible by
//!   worker cancellation (so `Drop` / daemon shutdown never hangs on a dialog).
//!   Sessions are closed best effort on failure and on drop.
//! - Tokens and transcript text never appear in `Debug`, logs, or error strings.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use ashpd::desktop::remote_desktop::{DeviceType, KeyState, RemoteDesktop};
use ashpd::desktop::{PersistMode, Session};
use tokio::runtime::{Builder, Runtime};
use tokio::sync::watch;

use super::tokens::{RestoreToken, RestoreTokenStore, TokenLoadOutcome};
use super::{PasteBackend, PasteError};
use crate::probe::{
    PERSIST_MODE, classify_ashpd_error, ctrl_v_keycode_sequence, ctrl_v_keysym_sequence,
    keyboard_only_devices, session_object_path,
};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Backend name reported to `Doctor` and delivery status.
pub const WAYLAND_BACKEND_NAME: &str = "remotedesktop-portal";

/// Boxed future returned by `WaylandPortal` methods (object-safe without macros).
pub type PortalFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Classification of a RemoteDesktop portal adapter error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaylandPortalErrorKind {
    /// User explicitly denied/cancelled consent or portal returned `NotAllowed`.
    Denied,
    /// Portal D-Bus service/proxy unavailable.
    Unavailable,
    /// RemoteDesktop v2 / persist_mode=2 / interface unsupported.
    Unsupported,
    /// Call exceeded its deadline.
    Timeout,
    /// Stored restore token rejected as invalid/expired.
    InvalidToken,
    /// Other portal/protocol failure.
    Other,
}

/// Non-secret error from a [`WaylandPortal`] adapter. Sanitized and bounded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaylandPortalError {
    kind: WaylandPortalErrorKind,
    message: String,
}

impl WaylandPortalError {
    pub fn new(kind: WaylandPortalErrorKind, message: impl Into<String>) -> Self {
        let prefix = match kind {
            WaylandPortalErrorKind::Denied => "remote-desktop consent denied",
            WaylandPortalErrorKind::Unavailable => "remote-desktop portal unavailable",
            WaylandPortalErrorKind::Unsupported => "remote-desktop unsupported",
            WaylandPortalErrorKind::Timeout => "remote-desktop timeout",
            WaylandPortalErrorKind::InvalidToken => "remote-desktop restore token rejected",
            WaylandPortalErrorKind::Other => "remote-desktop error",
        };
        Self {
            kind,
            message: format!("{prefix}: {}", sanitize_detail(&message.into())),
        }
    }

    pub fn denied(detail: impl Into<String>) -> Self {
        Self::new(WaylandPortalErrorKind::Denied, detail)
    }

    pub fn unavailable(detail: impl Into<String>) -> Self {
        Self::new(WaylandPortalErrorKind::Unavailable, detail)
    }

    pub fn unsupported(detail: impl Into<String>) -> Self {
        Self::new(WaylandPortalErrorKind::Unsupported, detail)
    }

    pub fn timeout(detail: impl Into<String>) -> Self {
        Self::new(WaylandPortalErrorKind::Timeout, detail)
    }

    pub fn invalid_token(detail: impl Into<String>) -> Self {
        Self::new(WaylandPortalErrorKind::InvalidToken, detail)
    }

    pub fn other(detail: impl Into<String>) -> Self {
        Self::new(WaylandPortalErrorKind::Other, detail)
    }

    pub fn kind(&self) -> WaylandPortalErrorKind {
        self.kind
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn is_denied(&self) -> bool {
        self.kind == WaylandPortalErrorKind::Denied
    }

    pub fn is_timeout(&self) -> bool {
        self.kind == WaylandPortalErrorKind::Timeout
    }

    fn from_ashpd(err: &ashpd::Error, redact_secret: Option<&str>) -> Self {
        let label = classify_ashpd_error(err);
        let kind = match err {
            ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled) => {
                WaylandPortalErrorKind::Denied
            }
            ashpd::Error::Response(ashpd::desktop::ResponseError::Other) => {
                WaylandPortalErrorKind::Other
            }
            _ => match label {
                "denied_or_cancelled" => WaylandPortalErrorKind::Denied,
                "unsupported" => WaylandPortalErrorKind::Unsupported,
                "portal_unavailable" => WaylandPortalErrorKind::Unavailable,
                "timeout" => WaylandPortalErrorKind::Timeout,
                _ => WaylandPortalErrorKind::Other,
            },
        };
        let raw = err.to_string();
        let mut clean = sanitize_detail(&raw);
        if let Some(secret) = redact_secret.filter(|s| !s.is_empty())
            && clean.contains(secret)
        {
            clean = clean.replace(secret, "<redacted>");
        }
        Self::new(kind, format!("{label} ({clean})"))
    }
}

impl fmt::Display for WaylandPortalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for WaylandPortalError {}

impl From<WaylandPortalError> for PasteError {
    fn from(err: WaylandPortalError) -> Self {
        match err.kind {
            WaylandPortalErrorKind::Denied => PasteError::denied(err.message),
            WaylandPortalErrorKind::Unavailable | WaylandPortalErrorKind::Unsupported => {
                PasteError::unavailable(err.message)
            }
            WaylandPortalErrorKind::Timeout => PasteError::timeout(err.message),
            WaylandPortalErrorKind::InvalidToken => PasteError::invalid_token(err.message),
            WaylandPortalErrorKind::Other => PasteError::failed(err.message),
        }
    }
}

fn sanitize_detail(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let joined = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let capped: String = joined.chars().take(200).collect();
    if capped.is_empty() {
        "no detail".to_owned()
    } else {
        capped
    }
}

fn redact_token_in_error(mut err: WaylandPortalError, token: Option<&str>) -> WaylandPortalError {
    if let Some(tok) = token.filter(|t| !t.is_empty())
        && err.message.contains(tok)
    {
        err.message = err.message.replace(tok, "<redacted>");
    }
    err
}

/// Handle to a RemoteDesktop session owned by a [`WaylandPortal`] adapter.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WaylandSession {
    pub path: String,
}

/// Result of `Start` for a RemoteDesktop session.
pub struct StartedSession {
    pub keyboard_granted: bool,
    pub restore_token: Option<String>,
}

impl StartedSession {
    pub fn new(keyboard_granted: bool, restore_token: Option<String>) -> Self {
        Self {
            keyboard_granted,
            restore_token,
        }
    }
}

impl fmt::Debug for StartedSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StartedSession")
            .field("keyboard_granted", &self.keyboard_granted)
            .field(
                "restore_token",
                &self.restore_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// Injectable RemoteDesktop portal abstraction. Production uses [`AshpdWaylandPortal`];
/// tests supply in-memory fakes (no compositor or portal needed).
pub trait WaylandPortal: Send + Sync {
    /// Register host app `org.mgasr.MgAsr` on the portal connection (bounded by `timeout`).
    /// Must complete before `create_session`.
    fn register_host_app<'a>(
        &'a self,
        timeout: Duration,
    ) -> PortalFuture<'a, Result<(), WaylandPortalError>>;

    /// Create a new RemoteDesktop session.
    fn create_session<'a>(&'a self)
    -> PortalFuture<'a, Result<WaylandSession, WaylandPortalError>>;

    /// Call `SelectDevices` with keyboard-only `types` (`restore_token` optional) and
    /// `persist_mode` (`2` = until explicitly revoked).
    fn select_keyboard_devices<'a>(
        &'a self,
        session: &'a WaylandSession,
        restore_token: Option<&'a str>,
        persist_mode: u32,
    ) -> PortalFuture<'a, Result<(), WaylandPortalError>>;

    /// Call `Start` (interactive consent dialog on first use / failed restore).
    fn start_session<'a>(
        &'a self,
        session: &'a WaylandSession,
    ) -> PortalFuture<'a, Result<StartedSession, WaylandPortalError>>;

    /// Call `NotifyKeyboardKeysym` once for `(keysym, state)`.
    fn notify_keysym<'a>(
        &'a self,
        session: &'a WaylandSession,
        keysym: i32,
        state: KeyState,
    ) -> PortalFuture<'a, Result<(), WaylandPortalError>>;

    /// Call `NotifyKeyboardKeycode` once for `(keycode, state)`.
    fn notify_keycode<'a>(
        &'a self,
        session: &'a WaylandSession,
        keycode: i32,
        state: KeyState,
    ) -> PortalFuture<'a, Result<(), WaylandPortalError>>;

    /// Close a session best effort (caller bounds the future with a timeout).
    fn close_session<'a>(&'a self, session: WaylandSession) -> PortalFuture<'a, ()>;
}

/// Alias emphasizing the XDG RemoteDesktop interface.
pub use WaylandPortal as RemoteDesktopPortal;

struct AshpdRemoteSession {
    rd: RemoteDesktop<'static>,
    session: Session<'static, RemoteDesktop<'static>>,
}

/// Production `ashpd` RemoteDesktop adapter.
pub struct AshpdWaylandPortal {
    sessions: Mutex<HashMap<String, Arc<AshpdRemoteSession>>>,
    runtime_handle: Option<tokio::runtime::Handle>,
}

impl AshpdWaylandPortal {
    pub fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            runtime_handle: None,
        }
    }

    /// Construct an adapter running `ensure_host_app_registered` on `runtime_handle`
    /// so ashpd's shared portal connection lives on the daemon's runtime.
    pub fn on_runtime(runtime_handle: tokio::runtime::Handle) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            runtime_handle: Some(runtime_handle),
        }
    }

    fn lookup(&self, path: &str) -> Result<Arc<AshpdRemoteSession>, WaylandPortalError> {
        lock(&self.sessions).get(path).cloned().ok_or_else(|| {
            WaylandPortalError::unavailable("RemoteDesktop session is no longer open")
        })
    }
}

impl Default for AshpdWaylandPortal {
    fn default() -> Self {
        Self::new()
    }
}

impl WaylandPortal for AshpdWaylandPortal {
    fn register_host_app<'a>(
        &'a self,
        timeout: Duration,
    ) -> PortalFuture<'a, Result<(), WaylandPortalError>> {
        let handle = self.runtime_handle.clone();
        Box::pin(async move {
            let result = match handle {
                Some(h) => {
                    let join = h.spawn(crate::identity::ensure_host_app_registered(timeout));
                    match tokio::time::timeout(timeout, join).await {
                        Ok(Ok(r)) => r,
                        Ok(Err(e)) => Err(format!("host-app registration task failed: {e}")),
                        Err(_) => Err(format!(
                            "host-app registration timed out after {:.1}s",
                            timeout.as_secs_f64()
                        )),
                    }
                }
                None => crate::identity::ensure_host_app_registered(timeout).await,
            };
            result.map_err(|msg| {
                if msg.contains("timed out") {
                    WaylandPortalError::timeout(msg)
                } else {
                    WaylandPortalError::unavailable(msg)
                }
            })
        })
    }

    fn create_session<'a>(
        &'a self,
    ) -> PortalFuture<'a, Result<WaylandSession, WaylandPortalError>> {
        Box::pin(async move {
            let rd: RemoteDesktop<'static> = RemoteDesktop::new()
                .await
                .map_err(|e| WaylandPortalError::from_ashpd(&e, None))?;
            match rd.get_property::<u32>("version").await {
                Ok(v) if v >= 2 => {}
                Ok(v) => {
                    return Err(WaylandPortalError::unsupported(format!(
                        "RemoteDesktop portal version {v} < 2 (persist_mode=2 requires v2)"
                    )));
                }
                Err(e) => {
                    return Err(WaylandPortalError::from_ashpd(&ashpd::Error::Zbus(e), None));
                }
            }
            let session: Session<'static, RemoteDesktop<'static>> = rd
                .create_session()
                .await
                .map_err(|e| WaylandPortalError::from_ashpd(&e, None))?;
            let path = session_object_path(&session).ok_or_else(|| {
                WaylandPortalError::other("could not determine RemoteDesktop session object path")
            })?;
            lock(&self.sessions).insert(path.clone(), Arc::new(AshpdRemoteSession { rd, session }));
            Ok(WaylandSession { path })
        })
    }

    fn select_keyboard_devices<'a>(
        &'a self,
        session: &'a WaylandSession,
        restore_token: Option<&'a str>,
        persist_mode: u32,
    ) -> PortalFuture<'a, Result<(), WaylandPortalError>> {
        Box::pin(async move {
            let state = self.lookup(&session.path)?;
            let mode = match persist_mode {
                0 => PersistMode::DoNot,
                1 => PersistMode::Application,
                2 => PersistMode::ExplicitlyRevoked,
                _ => {
                    return Err(WaylandPortalError::unsupported(
                        "unsupported persist_mode value requested",
                    ));
                }
            };
            let req = state
                .rd
                .select_devices(&state.session, keyboard_only_devices(), restore_token, mode)
                .await
                .map_err(|e| WaylandPortalError::from_ashpd(&e, restore_token))?;
            req.response()
                .map_err(|e| WaylandPortalError::from_ashpd(&e, restore_token))?;
            Ok(())
        })
    }

    fn start_session<'a>(
        &'a self,
        session: &'a WaylandSession,
    ) -> PortalFuture<'a, Result<StartedSession, WaylandPortalError>> {
        Box::pin(async move {
            let state = self.lookup(&session.path)?;
            let req = state
                .rd
                .start(&state.session, None)
                .await
                .map_err(|e| WaylandPortalError::from_ashpd(&e, None))?;
            let selected = req
                .response()
                .map_err(|e| WaylandPortalError::from_ashpd(&e, None))?;
            Ok(StartedSession {
                keyboard_granted: selected.devices().contains(DeviceType::Keyboard),
                restore_token: selected.restore_token().map(str::to_owned),
            })
        })
    }

    fn notify_keysym<'a>(
        &'a self,
        session: &'a WaylandSession,
        keysym: i32,
        state: KeyState,
    ) -> PortalFuture<'a, Result<(), WaylandPortalError>> {
        Box::pin(async move {
            let s = self.lookup(&session.path)?;
            s.rd.notify_keyboard_keysym(&s.session, keysym, state)
                .await
                .map_err(|e| WaylandPortalError::from_ashpd(&e, None))
        })
    }

    fn notify_keycode<'a>(
        &'a self,
        session: &'a WaylandSession,
        keycode: i32,
        state: KeyState,
    ) -> PortalFuture<'a, Result<(), WaylandPortalError>> {
        Box::pin(async move {
            let s = self.lookup(&session.path)?;
            s.rd.notify_keyboard_keycode(&s.session, keycode, state)
                .await
                .map_err(|e| WaylandPortalError::from_ashpd(&e, None))
        })
    }

    fn close_session<'a>(&'a self, session: WaylandSession) -> PortalFuture<'a, ()> {
        Box::pin(async move {
            let removed = lock(&self.sessions).remove(&session.path);
            if let Some(state) = removed {
                let _ = state.session.close().await;
            }
        })
    }
}

/// Timeouts bounding every RemoteDesktop portal call and consent prompt.
#[derive(Debug, Clone, Copy)]
pub struct WaylandTimeouts {
    /// `register_host_app` budget (default 3 s).
    pub register: Duration,
    /// Non-interactive calls (`create_session`, `select_devices`, `notify*`) (default 5 s).
    pub call: Duration,
    /// Interactive `Start` consent budget (default 30 s). Clipboard is already copied
    /// while this runs, and `DeliveryHooks` runs off the event bridge.
    pub prompt: Duration,
    /// Best-effort `CloseSession` cleanup budget (default 2 s).
    pub close: Duration,
}

impl WaylandTimeouts {
    /// Hard outer bound for a complete `paste()` call including worst-case retry and
    /// keycode fallback. Inner per-step timeouts normally fire first with specific errors.
    pub fn overall_paste_timeout(&self) -> Duration {
        let attempt = self
            .call
            .saturating_add(self.call)
            .saturating_add(self.prompt)
            .saturating_add(self.close);
        let keys = self
            .call
            .saturating_mul(10)
            .saturating_add(Duration::from_secs(2));
        self.register
            .saturating_add(attempt.saturating_mul(2))
            .saturating_add(keys)
            .saturating_add(self.close)
            .saturating_add(Duration::from_secs(2))
    }
}

impl Default for WaylandTimeouts {
    fn default() -> Self {
        Self {
            register: Duration::from_secs(3),
            call: Duration::from_secs(5),
            prompt: Duration::from_secs(30),
            close: Duration::from_secs(2),
        }
    }
}

const PERSIST_MODE_U32: u32 = PERSIST_MODE as u32;

struct CachedSession {
    session: WaylandSession,
    token_fingerprint: u64,
}

enum WorkerCommand {
    Paste {
        reply: SyncSender<Result<(), PasteError>>,
    },
    Close {
        reply: SyncSender<()>,
    },
    Shutdown,
}

struct WorkerHandle {
    tx: Sender<WorkerCommand>,
    cancel_tx: watch::Sender<bool>,
    join: Option<JoinHandle<()>>,
}

/// Wayland keyboard auto-paste backend using RemoteDesktop portal + restore tokens.
///
/// Construction has no side effects (no threads, no portal calls, no prompts).
/// Worker thread and Tokio runtime start lazily on first `paste()` and are shut
/// down cleanly (closing any cached session best effort) on `Drop`.
pub struct WaylandPasteBackend {
    portal: Arc<dyn WaylandPortal>,
    store: RestoreTokenStore,
    timeouts: WaylandTimeouts,
    overall_timeout: Duration,
    worker: Option<WorkerHandle>,
    has_active_session: Arc<AtomicBool>,
}

impl fmt::Debug for WaylandPasteBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WaylandPasteBackend")
            .field("token_path", &self.store.path())
            .field("timeouts", &self.timeouts)
            .field("worker_started", &self.worker.is_some())
            .field("has_active_session", &self.has_active_session())
            .finish()
    }
}

impl WaylandPasteBackend {
    /// Default Wayland backend (`AshpdWaylandPortal` + `RestoreTokenStore::new()`).
    pub fn new() -> Self {
        Self::with_portal_and_timeouts(
            Arc::new(AshpdWaylandPortal::new()),
            RestoreTokenStore::new(),
            WaylandTimeouts::default(),
        )
    }

    /// Default Wayland backend running host-app registration on `runtime_handle`.
    pub fn on_runtime(runtime_handle: tokio::runtime::Handle) -> Self {
        Self::with_portal_and_timeouts(
            Arc::new(AshpdWaylandPortal::on_runtime(runtime_handle)),
            RestoreTokenStore::new(),
            WaylandTimeouts::default(),
        )
    }

    /// Inject a portal adapter and restore-token store (default timeouts).
    pub fn with_portal(portal: Arc<dyn WaylandPortal>, store: RestoreTokenStore) -> Self {
        Self::with_portal_and_timeouts(portal, store, WaylandTimeouts::default())
    }

    /// Inject a portal adapter, restore-token store, and explicit timeouts.
    pub fn with_portal_and_timeouts(
        portal: Arc<dyn WaylandPortal>,
        store: RestoreTokenStore,
        timeouts: WaylandTimeouts,
    ) -> Self {
        let overall_timeout = timeouts.overall_paste_timeout();
        Self {
            portal,
            store,
            timeouts,
            overall_timeout,
            worker: None,
            has_active_session: Arc::new(AtomicBool::new(false)),
        }
    }

    #[must_use]
    pub fn with_timeouts(mut self, timeouts: WaylandTimeouts) -> Self {
        self.timeouts = timeouts;
        self.overall_timeout = timeouts.overall_paste_timeout();
        self
    }

    pub fn token_store(&self) -> &RestoreTokenStore {
        &self.store
    }

    /// Whether a live keyboard session is currently cached for reuse.
    pub fn has_active_session(&self) -> bool {
        self.has_active_session.load(Ordering::SeqCst)
    }

    /// Cancel any in-flight paste promptly (non-blocking; worker cleans up session).
    pub fn cancel_pending(&mut self) {
        if let Some(worker) = self.worker.as_ref() {
            let _ = worker.cancel_tx.send(true);
        }
    }

    /// Close the cached RemoteDesktop session best effort (bounded).
    pub fn close_session(&mut self) {
        let Some(worker) = self.worker.as_ref() else {
            return;
        };
        let (tx, rx) = mpsc::sync_channel(1);
        if worker.tx.send(WorkerCommand::Close { reply: tx }).is_ok() {
            let _ = rx.recv_timeout(Duration::from_secs(2));
        }
    }

    fn ensure_worker(&mut self) -> Result<&WorkerHandle, PasteError> {
        if self.worker.is_none() {
            let (tx, rx) = mpsc::channel::<WorkerCommand>();
            let (cancel_tx, cancel_rx) = watch::channel(false);
            let portal = Arc::clone(&self.portal);
            let store = self.store.clone();
            let timeouts = self.timeouts;
            let active_flag = Arc::clone(&self.has_active_session);
            let join = thread::Builder::new()
                .name("mg-asr-wayland-paste".to_owned())
                .spawn(move || worker_main(portal, store, timeouts, rx, cancel_rx, active_flag))
                .map_err(|_| {
                    PasteError::failed("failed to spawn Wayland auto-paste worker thread")
                })?;
            self.worker = Some(WorkerHandle {
                tx,
                cancel_tx,
                join: Some(join),
            });
        }
        self.worker
            .as_ref()
            .ok_or_else(|| PasteError::failed("Wayland auto-paste worker unavailable"))
    }
}

impl Default for WaylandPasteBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl PasteBackend for WaylandPasteBackend {
    fn paste(&mut self) -> Result<(), PasteError> {
        let worker = self.ensure_worker()?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        worker
            .tx
            .send(WorkerCommand::Paste { reply: reply_tx })
            .map_err(|_| PasteError::unavailable("Wayland paste worker is not running"))?;
        match reply_rx.recv_timeout(self.overall_timeout) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => Err(PasteError::timeout(
                "Wayland auto-paste timed out; clipboard copy remains for manual Ctrl+V",
            )),
            Err(RecvTimeoutError::Disconnected) => Err(PasteError::failed(
                "Wayland auto-paste worker exited unexpectedly",
            )),
        }
    }

    fn name(&self) -> &str {
        WAYLAND_BACKEND_NAME
    }

    fn cancel_pending(&mut self) {
        WaylandPasteBackend::cancel_pending(self);
    }
}

impl Drop for WaylandPasteBackend {
    fn drop(&mut self) {
        if let Some(mut worker) = self.worker.take() {
            let _ = worker.cancel_tx.send(true);
            let _ = worker.tx.send(WorkerCommand::Shutdown);
            drop(worker.tx);
            if let Some(join) = worker.join.take() {
                let _ = join.join();
            }
        }
        self.has_active_session.store(false, Ordering::SeqCst);
    }
}

fn worker_main(
    portal: Arc<dyn WaylandPortal>,
    store: RestoreTokenStore,
    timeouts: WaylandTimeouts,
    cmd_rx: Receiver<WorkerCommand>,
    mut cancel_rx: watch::Receiver<bool>,
    active_flag: Arc<AtomicBool>,
) {
    let runtime: Runtime = match Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(_) => return,
    };
    let mut cached: Option<CachedSession> = None;

    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            WorkerCommand::Paste { reply } => {
                let result = if *cancel_rx.borrow() {
                    Err(PasteError::failed("Wayland auto-paste cancelled"))
                } else {
                    runtime.block_on(run_paste(
                        &portal,
                        &store,
                        &timeouts,
                        &mut cached,
                        &mut cancel_rx,
                    ))
                };
                active_flag.store(cached.is_some(), Ordering::SeqCst);
                let _ = reply.send(result);
            }
            WorkerCommand::Close { reply } => {
                if let Some(entry) = cached.take() {
                    let close_dur = timeouts.close.min(Duration::from_secs(2));
                    runtime.block_on(close_session_bounded(&portal, entry.session, close_dur));
                }
                active_flag.store(false, Ordering::SeqCst);
                let _ = reply.send(());
            }
            WorkerCommand::Shutdown => break,
        }
    }

    if let Some(entry) = cached.take() {
        let close_dur = timeouts.close.min(Duration::from_secs(1));
        runtime.block_on(close_session_bounded(&portal, entry.session, close_dur));
    }
    active_flag.store(false, Ordering::SeqCst);
}

async fn cancelled_wait(cancel_rx: &mut watch::Receiver<bool>) {
    loop {
        if *cancel_rx.borrow_and_update() {
            return;
        }
        if cancel_rx.changed().await.is_err() {
            return;
        }
    }
}

async fn call_bounded<T, F>(
    fut: F,
    dur: Duration,
    cancel_rx: &mut watch::Receiver<bool>,
    what: &'static str,
) -> Result<T, WaylandPortalError>
where
    F: Future<Output = Result<T, WaylandPortalError>>,
{
    tokio::select! {
        _ = cancelled_wait(cancel_rx) => Err(WaylandPortalError::other(
            format!("{what} cancelled"),
        )),
        res = tokio::time::timeout(dur, fut) => match res {
            Ok(r) => r,
            Err(_) => Err(WaylandPortalError::timeout(format!(
                "{what} timed out after {:.2}s",
                dur.as_secs_f64()
            ))),
        },
    }
}

async fn close_session_bounded(
    portal: &Arc<dyn WaylandPortal>,
    session: WaylandSession,
    dur: Duration,
) {
    let budget = dur.max(Duration::from_millis(20));
    let _ = tokio::time::timeout(budget, portal.close_session(session)).await;
}

async fn run_paste(
    portal: &Arc<dyn WaylandPortal>,
    store: &RestoreTokenStore,
    timeouts: &WaylandTimeouts,
    cached: &mut Option<CachedSession>,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Result<(), PasteError> {
    if let Some(existing) = cached.take() {
        if existing.token_fingerprint == store.fingerprint() {
            match send_ctrl_v_portal(portal, &existing.session, timeouts.call, cancel_rx).await {
                Ok(()) => {
                    *cached = Some(existing);
                    return Ok(());
                }
                Err(err) => {
                    // Session closed/invalid -> never blind-retry Ctrl+V on a new session.
                    close_session_bounded(portal, existing.session, timeouts.close).await;
                    return Err(err);
                }
            }
        } else {
            // Token file changed externally: close cached session and establish fresh.
            close_session_bounded(portal, existing.session, timeouts.close).await;
        }
    }

    let session = establish_session(portal, store, timeouts, cancel_rx).await?;
    match send_ctrl_v_portal(portal, &session, timeouts.call, cancel_rx).await {
        Ok(()) => {
            *cached = Some(CachedSession {
                session,
                token_fingerprint: store.fingerprint(),
            });
            Ok(())
        }
        Err(err) => {
            close_session_bounded(portal, session, timeouts.close).await;
            Err(err)
        }
    }
}

#[derive(Clone, Copy)]
enum SessionStage {
    Create,
    Select,
    Start,
}

struct AttemptFailure {
    stage: SessionStage,
    error: WaylandPortalError,
}

async fn attempt_start(
    portal: &Arc<dyn WaylandPortal>,
    restore_token: Option<&str>,
    timeouts: &WaylandTimeouts,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Result<(WaylandSession, StartedSession), AttemptFailure> {
    let session = call_bounded(
        portal.create_session(),
        timeouts.call,
        cancel_rx,
        "create_session",
    )
    .await
    .map_err(|error| AttemptFailure {
        stage: SessionStage::Create,
        error,
    })?;

    if let Err(error) = call_bounded(
        portal.select_keyboard_devices(&session, restore_token, PERSIST_MODE_U32),
        timeouts.call,
        cancel_rx,
        "select_keyboard_devices",
    )
    .await
    {
        close_session_bounded(portal, session, timeouts.close).await;
        return Err(AttemptFailure {
            stage: SessionStage::Select,
            error: redact_token_in_error(error, restore_token),
        });
    }

    match call_bounded(
        portal.start_session(&session),
        timeouts.prompt,
        cancel_rx,
        "start_session",
    )
    .await
    {
        Ok(info) => Ok((session, info)),
        Err(error) => {
            close_session_bounded(portal, session, timeouts.close).await;
            Err(AttemptFailure {
                stage: SessionStage::Start,
                error: redact_token_in_error(error, restore_token),
            })
        }
    }
}

fn should_retry_fresh(stage: SessionStage, kind: WaylandPortalErrorKind) -> bool {
    if matches!(
        kind,
        WaylandPortalErrorKind::Timeout | WaylandPortalErrorKind::Unsupported
    ) {
        return false;
    }
    if kind == WaylandPortalErrorKind::InvalidToken {
        return true;
    }
    match stage {
        SessionStage::Create => false,
        // `SelectDevices` is non-interactive: failure with a restore token means
        // the token parameter was rejected, not a user prompt denial.
        SessionStage::Select => true,
        // At `Start`, `Denied` means the user explicitly denied consent -> never re-prompt.
        SessionStage::Start => kind != WaylandPortalErrorKind::Denied,
    }
}

async fn establish_session(
    portal: &Arc<dyn WaylandPortal>,
    store: &RestoreTokenStore,
    timeouts: &WaylandTimeouts,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Result<WaylandSession, PasteError> {
    call_bounded(
        portal.register_host_app(timeouts.register),
        timeouts.register,
        cancel_rx,
        "register_host_app",
    )
    .await
    .map_err(PasteError::from)?;

    let stored: Option<RestoreToken> = match store.load() {
        Ok(TokenLoadOutcome::Loaded(token)) => Some(token),
        Ok(TokenLoadOutcome::InvalidIgnored(_)) => {
            let _ = store.clear();
            None
        }
        Ok(TokenLoadOutcome::Missing) | Err(_) => None,
    };
    let stored_str = stored.as_ref().map(|t| t.as_str());

    let first = attempt_start(portal, stored_str, timeouts, cancel_rx).await;
    let (session, info) = match first {
        Ok(ok) => Ok(ok),
        Err(failure) => {
            let retry = stored_str.is_some()
                && !*cancel_rx.borrow()
                && should_retry_fresh(failure.stage, failure.error.kind());
            if retry {
                let _ = store.clear();
                attempt_start(portal, None, timeouts, cancel_rx)
                    .await
                    .map_err(|f| PasteError::from(f.error))
            } else {
                Err(PasteError::from(failure.error))
            }
        }
    }?;

    // Persist rotated single-use token immediately after Start succeeds.
    if let Some(raw_tok) = info.restore_token.as_deref()
        && let Some(tok) = RestoreToken::new(raw_tok)
    {
        // Persistence failure does not block this paste; next use simply re-consents.
        let _ = store.rotate(tok.as_str());
    }

    if !info.keyboard_granted {
        close_session_bounded(portal, session, timeouts.close).await;
        return Err(PasteError::unavailable(
            "RemoteDesktop session started without keyboard access; paste manually with Ctrl+V",
        ));
    }

    Ok(session)
}

async fn send_ctrl_v_portal(
    portal: &Arc<dyn WaylandPortal>,
    session: &WaylandSession,
    call_timeout: Duration,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Result<(), PasteError> {
    let keysym_seq = ctrl_v_keysym_sequence();
    let ctrl_keysym = keysym_seq[0].0;
    let keycode_seq = ctrl_v_keycode_sequence();
    let ctrl_keycode = keycode_seq[0].0;

    let mut keysym_ok = true;
    for (keysym, state) in keysym_seq {
        if call_bounded(
            portal.notify_keysym(session, keysym, state),
            call_timeout,
            cancel_rx,
            "NotifyKeyboardKeysym",
        )
        .await
        .is_err()
        {
            keysym_ok = false;
            break;
        }
    }
    if keysym_ok {
        return Ok(());
    }

    let release_budget = call_timeout.min(Duration::from_secs(1));
    let _ = call_bounded(
        portal.notify_keysym(session, ctrl_keysym, KeyState::Released),
        release_budget,
        cancel_rx,
        "release Ctrl after keysym failure",
    )
    .await;

    // Fallback once to Linux evdev keycodes if keysym injection was rejected.
    let mut keycode_ok = true;
    for (keycode, state) in keycode_seq {
        if call_bounded(
            portal.notify_keycode(session, keycode, state),
            call_timeout,
            cancel_rx,
            "NotifyKeyboardKeycode",
        )
        .await
        .is_err()
        {
            keycode_ok = false;
            break;
        }
    }
    if keycode_ok {
        return Ok(());
    }

    let _ = call_bounded(
        portal.notify_keycode(session, ctrl_keycode, KeyState::Released),
        release_budget,
        cancel_rx,
        "release Ctrl keycode after keycode failure",
    )
    .await;

    Err(PasteError::failed(
        "Ctrl+V keyboard injection failed via both keysym and keycode",
    ))
}
