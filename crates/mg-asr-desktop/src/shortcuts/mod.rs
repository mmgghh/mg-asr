//! Global shortcut backends (XDG GlobalShortcuts portal and X11 passive grabs),
//! pure command dispatch, binding reports, and daemon integration.
//!
//! Never launches a TUI or any external process. Wayland sessions use only the
//! GlobalShortcuts portal (never XWayland grabs); headless sessions return
//! [`ShortcutError::Unavailable`] immediately with manual CLI instructions.

pub mod dispatch;
pub mod portal;
pub mod report;
pub mod x11;

use std::env;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};

use crossbeam_channel::{Receiver, Sender, bounded, select};
use mg_asr_core::ShortcutConfig;
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::sync::watch;

use crate::service::{DaemonService, ShortcutHooks};

use self::portal::PortalTimeouts;
use self::report::{
    BACKEND_PORTAL, BACKEND_UNAVAILABLE, BACKEND_X11, MANUAL_SHORTCUT_INSTRUCTIONS,
};

pub use self::dispatch::ShortcutCommand;
pub use self::dispatch::{
    EventDispatcher, ServiceAction, ShortcutEdge, command_for_action, dispatch_for_phase,
    map_shortcut_event,
};
pub use self::report::{
    BindingReport, SharedShortcutStatus, binding_display_strings, format_binding_label,
    initial_reports, manual_shortcut_instructions, reports_to_json,
};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Errors from starting or operating global shortcut backends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShortcutError {
    /// Backend is missing, denied, empty-bound, headless, or otherwise unavailable.
    /// Constructed via [`ShortcutError::unavailable_with_instructions`], the
    /// message (and `Display`) includes manual CLI binding instructions.
    Unavailable(String),
    /// Backend runtime/grab/connection failure.
    Backend(String),
    /// Invalid or unsupported `ShortcutConfig` trigger strings.
    Config(String),
}

impl ShortcutError {
    /// Canonical manual instructions for binding `mg-asr` CLI controls in desktop settings.
    pub fn manual_instructions() -> &'static str {
        MANUAL_SHORTCUT_INSTRUCTIONS
    }

    /// Build an `Unavailable` error whose message (and `Display`) includes
    /// actionable manual shortcut instructions.
    pub fn unavailable_with_instructions(reason: impl Into<String>) -> Self {
        let reason = reason.into();
        let trimmed = reason.trim_end_matches('.').trim();
        let msg = if reason.contains("mg-asr toggle") {
            reason
        } else if trimmed.is_empty() {
            MANUAL_SHORTCUT_INSTRUCTIONS.to_owned()
        } else {
            format!("{trimmed}. {MANUAL_SHORTCUT_INSTRUCTIONS}")
        };
        Self::Unavailable(msg)
    }
}

impl fmt::Display for ShortcutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(msg) => write!(f, "global shortcuts unavailable: {msg}"),
            Self::Backend(msg) => write!(f, "shortcut backend error: {msg}"),
            Self::Config(msg) => write!(f, "invalid shortcut configuration: {msg}"),
        }
    }
}

impl std::error::Error for ShortcutError {}

/// Selected shortcut backend kind for a session environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutBackendKind {
    /// XDG GlobalShortcuts portal (Wayland sessions; never XWayland grabs).
    Portal,
    /// X11 root-window passive grabs (X11 sessions only).
    X11,
    /// No graphical backend (headless).
    Unavailable,
}

/// Display/session variables used to select a shortcut backend without touching
/// global process environment (deterministic for tests).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShortcutSessionEnv {
    pub wayland_display: Option<String>,
    pub display: Option<String>,
    pub xdg_session_type: Option<String>,
}

impl ShortcutSessionEnv {
    /// Capture `WAYLAND_DISPLAY`, `DISPLAY`, and `XDG_SESSION_TYPE` from the environment.
    pub fn from_env() -> Self {
        Self {
            wayland_display: env::var("WAYLAND_DISPLAY").ok(),
            display: env::var("DISPLAY").ok(),
            xdg_session_type: env::var("XDG_SESSION_TYPE").ok(),
        }
    }

    /// Headless environment with no display variables.
    pub fn headless() -> Self {
        Self::default()
    }
}

fn non_blank(s: &Option<String>) -> bool {
    s.as_deref().is_some_and(|v| !v.trim().is_empty())
}

/// Pure backend selection:
/// - Explicit `XDG_SESSION_TYPE=wayland` (or Wayland display var without explicit
///   `x11` session type) selects `Portal` — never X11/XWayland grabs.
/// - Explicit `XDG_SESSION_TYPE=x11` (or `DISPLAY` present when not Wayland)
///   selects `X11`.
/// - Otherwise headless -> `Unavailable`.
pub fn select_backend(env: &ShortcutSessionEnv) -> ShortcutBackendKind {
    let session_type = env
        .xdg_session_type
        .as_deref()
        .map(str::trim)
        .map(str::to_ascii_lowercase);
    match session_type.as_deref() {
        Some("wayland") => return ShortcutBackendKind::Portal,
        Some("x11") => return ShortcutBackendKind::X11,
        _ => {}
    }
    if non_blank(&env.wayland_display) {
        ShortcutBackendKind::Portal
    } else if non_blank(&env.display) {
        ShortcutBackendKind::X11
    } else {
        ShortcutBackendKind::Unavailable
    }
}

/// Handle to a running background shortcut source.
///
/// Dropping or calling [`Self::shutdown`] signals the source to stop, closes any
/// portal session best effort (bounded), ungrabs X11 keys, and joins worker threads.
pub struct ShortcutRuntime {
    shared: Arc<SharedShortcutStatus>,
    stop_tx: watch::Sender<bool>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl ShortcutRuntime {
    pub(crate) fn new(
        shared: Arc<SharedShortcutStatus>,
        stop_tx: watch::Sender<bool>,
        join: JoinHandle<()>,
    ) -> Self {
        Self {
            shared,
            stop_tx,
            join: Mutex::new(Some(join)),
        }
    }

    /// Cleanly stop the background shortcut source. Idempotent and safe to call
    /// from any thread (never blocks on D-Bus indefinitely).
    pub fn shutdown(&self) {
        self.stop_tx.send_replace(true);
        if let Some(handle) = lock(&self.join).take() {
            handle.thread().unpark();
            let _ = handle.join();
        }
    }

    /// Alias for [`Self::shutdown`].
    pub fn stop(&self) {
        self.shutdown();
    }

    /// Snapshot of all binding reports (preserving portal `actual` strings).
    pub fn reports(&self) -> Vec<BindingReport> {
        self.shared.reports()
    }

    /// Alias for [`Self::reports`].
    pub fn bindings(&self) -> Vec<BindingReport> {
        self.reports()
    }

    /// Backend name (`portal`, `x11`, or `unavailable`).
    pub fn backend_name(&self) -> String {
        self.shared.backend_name()
    }

    /// Whether at least one shortcut is currently bound and active.
    pub fn available(&self) -> bool {
        self.shared.available()
    }

    /// Non-transcript status warnings (includes manual instructions when unavailable).
    pub fn warnings(&self) -> Vec<String> {
        self.shared.warnings()
    }

    /// Whether push-to-talk press/release is active on this runtime.
    pub fn push_to_talk_available(&self) -> bool {
        self.shared.push_to_talk_available()
    }

    /// Canonical manual shortcut fallback instructions.
    pub fn manual_instructions(&self) -> &'static str {
        MANUAL_SHORTCUT_INSTRUCTIONS
    }

    /// Shared status handle backing this runtime (also implements `ShortcutHooks`).
    pub fn shared_status(&self) -> Arc<SharedShortcutStatus> {
        Arc::clone(&self.shared)
    }
}

impl fmt::Debug for ShortcutRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShortcutRuntime")
            .field("backend", &self.shared.backend_name())
            .field("available", &self.shared.available())
            .finish_non_exhaustive()
    }
}

impl Drop for ShortcutRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl ShortcutHooks for ShortcutRuntime {
    fn backend_name(&self) -> String {
        ShortcutRuntime::backend_name(self)
    }

    fn bindings(&self) -> Vec<Value> {
        reports_to_json(&self.reports())
    }

    fn available(&self) -> bool {
        ShortcutRuntime::available(self)
    }

    fn warnings(&self) -> Vec<String> {
        ShortcutRuntime::warnings(self)
    }

    fn shutdown(&self) {
        ShortcutRuntime::shutdown(self);
    }
}

/// Spawn global shortcuts from process environment.
///
/// - Headless: returns `ShortcutError::Unavailable` immediately with manual instructions.
/// - Wayland: uses only the GlobalShortcuts portal (`register_host_app` first,
///   `ListShortcuts`, one `BindShortcuts` for all actions, actual returned triggers).
/// - X11: grabs configured triggers on root window on a dedicated thread.
///
/// Never launches a TUI and never uses XWayland grabs on Wayland.
pub fn spawn_shortcuts(
    config: &ShortcutConfig,
    push_to_talk: bool,
) -> Result<(ShortcutRuntime, Receiver<ShortcutCommand>), ShortcutError> {
    let env = ShortcutSessionEnv::from_env();
    let shared = initial_shared_for_env(config, push_to_talk, &env);
    spawn_with_runtime_hint(
        config,
        push_to_talk,
        env,
        shared,
        None,
        Arc::new(AtomicBool::new(false)),
        None,
    )
}

/// Explicit-environment variant of [`spawn_shortcuts`] for deterministic tests
/// and callers with captured environment values.
pub fn spawn_shortcuts_for_session(
    config: &ShortcutConfig,
    push_to_talk: bool,
    env: ShortcutSessionEnv,
) -> Result<(ShortcutRuntime, Receiver<ShortcutCommand>), ShortcutError> {
    let shared = initial_shared_for_env(config, push_to_talk, &env);
    spawn_with_runtime_hint(
        config,
        push_to_talk,
        env,
        shared,
        None,
        Arc::new(AtomicBool::new(false)),
        None,
    )
}

fn initial_shared_for_env(
    config: &ShortcutConfig,
    push_to_talk: bool,
    env: &ShortcutSessionEnv,
) -> Arc<SharedShortcutStatus> {
    let (label, ptt_supported) = match select_backend(env) {
        ShortcutBackendKind::Portal => (BACKEND_PORTAL, true),
        ShortcutBackendKind::X11 => (BACKEND_X11, true),
        ShortcutBackendKind::Unavailable => (BACKEND_UNAVAILABLE, false),
    };
    Arc::new(SharedShortcutStatus::new(
        config,
        label,
        push_to_talk,
        ptt_supported,
    ))
}

/// Spawn a backend writing its live status into `shared` (the exact `Arc` also
/// read by `Doctor` hooks). Never allocates a separate `SharedShortcutStatus`.
fn spawn_with_runtime_hint(
    config: &ShortcutConfig,
    push_to_talk: bool,
    env: ShortcutSessionEnv,
    shared: Arc<SharedShortcutStatus>,
    runtime_handle: Option<Handle>,
    external_stopping: Arc<AtomicBool>,
    portal_adapter: Option<Arc<dyn portal::PortalAdapter>>,
) -> Result<(ShortcutRuntime, Receiver<ShortcutCommand>), ShortcutError> {
    match select_backend(&env) {
        ShortcutBackendKind::Unavailable => Err(ShortcutError::unavailable_with_instructions(
            "no graphical display (WAYLAND_DISPLAY and DISPLAY are unset and session type is not graphical); global shortcuts are unavailable",
        )),
        ShortcutBackendKind::Portal => {
            let adapter: Arc<dyn portal::PortalAdapter> = match portal_adapter {
                Some(a) => a,
                None => {
                    let handle = runtime_handle.or_else(|| Handle::try_current().ok());
                    match handle {
                        Some(h) => Arc::new(portal::AshpdPortal::on_runtime(h)),
                        None => Arc::new(portal::AshpdPortal::new()),
                    }
                }
            };
            shared.set_backend(BACKEND_PORTAL);
            shared.set_push_to_talk_capability(push_to_talk, adapter.supports_release_events());
            portal::spawn_portal_shortcuts_with_shared(
                adapter,
                config,
                push_to_talk,
                shared,
                PortalTimeouts::default(),
                external_stopping,
            )
        }
        ShortcutBackendKind::X11 => {
            let display = env
                .display
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .ok_or_else(|| {
                    ShortcutError::unavailable_with_instructions(
                        "X11 session selected but DISPLAY is unset or empty",
                    )
                })?;
            shared.set_backend(BACKEND_X11);
            shared.set_push_to_talk_capability(push_to_talk, true);
            x11::spawn_x11_backend(config, push_to_talk, display, shared, external_stopping)
        }
    }
}

/// Daemon-owned shortcut hooks that start shortcuts in the background after
/// name acquisition, bridge `ShortcutCommand`s into `DaemonService`, and report
/// status/bindings/warnings to `Doctor` without blocking daemon startup.
pub struct DaemonShortcutHooks {
    shared: Arc<SharedShortcutStatus>,
    stopping: Arc<AtomicBool>,
    bridge_stop_tx: Sender<()>,
    bridge_stop_rx: Mutex<Option<Receiver<()>>>,
    join: Mutex<Option<JoinHandle<()>>>,
    config: ShortcutConfig,
    push_to_talk: bool,
    env: ShortcutSessionEnv,
    runtime_handle: Option<Handle>,
    portal_adapter: Option<Arc<dyn portal::PortalAdapter>>,
}

impl DaemonShortcutHooks {
    /// Construct hooks with initial unbound reports for `env`.
    pub fn new(config: &ShortcutConfig, push_to_talk: bool, env: ShortcutSessionEnv) -> Self {
        Self::with_runtime_handle(config, push_to_talk, env, None)
    }

    /// Construct hooks that run portal host-app registration on `runtime_handle`
    /// (the daemon's zbus Tokio runtime).
    pub fn with_runtime_handle(
        config: &ShortcutConfig,
        push_to_talk: bool,
        env: ShortcutSessionEnv,
        runtime_handle: Option<Handle>,
    ) -> Self {
        let (tx, rx) = bounded::<()>(1);
        let shared = initial_shared_for_env(config, push_to_talk, &env);
        Self {
            shared,
            stopping: Arc::new(AtomicBool::new(false)),
            bridge_stop_tx: tx,
            bridge_stop_rx: Mutex::new(Some(rx)),
            join: Mutex::new(None),
            config: config.clone(),
            push_to_talk,
            env,
            runtime_handle,
            portal_adapter: None,
        }
    }

    /// Inject a custom `PortalAdapter` (for tests) instead of constructing
    /// `AshpdPortal` on the portal path.
    pub fn with_portal_adapter(mut self, adapter: Arc<dyn portal::PortalAdapter>) -> Self {
        self.portal_adapter = Some(adapter);
        self
    }

    /// Start background shortcut startup and command bridge on one dedicated thread.
    /// Non-blocking and never touches portals/X11 on headless sessions. Idempotent.
    pub fn start(&self, service: DaemonService) {
        if self.stopping.load(Ordering::SeqCst) || lock(&self.join).is_some() {
            return;
        }
        let Some(bridge_stop_rx) = lock(&self.bridge_stop_rx).take() else {
            return;
        };
        let config = self.config.clone();
        let push_to_talk = self.push_to_talk;
        let env = self.env.clone();
        let shared = Arc::clone(&self.shared);
        let stopping = Arc::clone(&self.stopping);
        let runtime_handle = self.runtime_handle.clone();
        let portal_adapter = self.portal_adapter.clone();

        let job = ShortcutBridgeJob {
            config,
            push_to_talk,
            env,
            runtime_handle,
            shared,
            stopping,
            bridge_stop_rx,
            service,
            portal_adapter,
        };
        let spawned = thread::Builder::new()
            .name("mg-asr-shortcut-bridge".to_owned())
            .spawn(move || run_daemon_shortcut_bridge(job));
        match spawned {
            Ok(handle) => {
                *lock(&self.join) = Some(handle);
            }
            Err(err) => {
                self.shared
                    .mark_unavailable(format!("failed to spawn shortcut bridge thread: {err}"));
            }
        }
    }

    /// Cleanly stop bridge and underlying shortcut backend. Idempotent.
    pub fn shutdown(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        let _ = self.bridge_stop_tx.try_send(());
        if let Some(handle) = lock(&self.join).take() {
            let _ = handle.join();
        }
    }

    /// Shared status handle for this runtime.
    pub fn shared_status(&self) -> Arc<SharedShortcutStatus> {
        Arc::clone(&self.shared)
    }
}

impl ShortcutHooks for DaemonShortcutHooks {
    fn backend_name(&self) -> String {
        self.shared.backend_name()
    }

    fn bindings(&self) -> Vec<Value> {
        reports_to_json(&self.shared.reports())
    }

    fn available(&self) -> bool {
        self.shared.available()
    }

    fn warnings(&self) -> Vec<String> {
        self.shared.warnings()
    }

    fn shutdown(&self) {
        self.shutdown();
    }
}

impl Drop for DaemonShortcutHooks {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct ShortcutBridgeJob {
    config: ShortcutConfig,
    push_to_talk: bool,
    env: ShortcutSessionEnv,
    runtime_handle: Option<Handle>,
    shared: Arc<SharedShortcutStatus>,
    stopping: Arc<AtomicBool>,
    bridge_stop_rx: Receiver<()>,
    service: DaemonService,
    portal_adapter: Option<Arc<dyn portal::PortalAdapter>>,
}

fn run_daemon_shortcut_bridge(job: ShortcutBridgeJob) {
    let ShortcutBridgeJob {
        config,
        push_to_talk,
        env,
        runtime_handle,
        shared,
        stopping,
        bridge_stop_rx,
        service,
        portal_adapter,
    } = job;
    if select_backend(&env) == ShortcutBackendKind::Unavailable {
        shared.set_backend(BACKEND_UNAVAILABLE);
        shared.mark_unavailable("no graphical display (WAYLAND_DISPLAY and DISPLAY are unset)");
        return;
    }

    let spawned = spawn_with_runtime_hint(
        &config,
        push_to_talk,
        env,
        Arc::clone(&shared),
        runtime_handle,
        Arc::clone(&stopping),
        portal_adapter,
    );

    let (runtime, cmd_rx) = match spawned {
        Ok(pair) => pair,
        Err(err) => {
            shared.set_backend(BACKEND_UNAVAILABLE);
            shared.mark_unavailable(err.to_string());
            return;
        }
    };

    if !stopping.load(Ordering::SeqCst) {
        loop {
            select! {
                recv(bridge_stop_rx) -> _ => break,
                recv(cmd_rx) -> msg => {
                    match msg {
                        Ok(cmd) => {
                            if stopping.load(Ordering::SeqCst) {
                                break;
                            }
                            let _ = service.handle_shortcut_command(cmd);
                        }
                        Err(_) => break,
                    }
                }
            }
        }
    }

    // Drop ShortcutRuntime -> signals stop and joins backend worker cleanly.
    drop(runtime);
}
