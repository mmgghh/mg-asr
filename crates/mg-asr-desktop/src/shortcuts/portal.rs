//! GlobalShortcuts XDG portal backend (`ashpd` 0.12.3).
//!
//! Order and invariants:
//! 1. `register_host_app("org.mgasr.MgAsr")` runs (bounded, coalesced via
//!    `identity::ensure_host_app_registered`) before any GlobalShortcuts portal
//!    proxy/session/method call.
//! 2. Signal streams (`Activated`, `Deactivated`, `ShortcutsChanged`, and session
//!    `Closed`) are subscribed before `ListShortcuts`/`BindShortcuts` so no event
//!    is missed. `ConfigureShortcuts` (v2) is never required or called.
//! 3. `ListShortcuts` is checked first, then ALL actions (`toggle`, `toggle-en`,
//!    `toggle-fa`) are bound together in exactly ONE `BindShortcuts` call.
//! 4. Portal-returned `trigger_description` strings are authoritative and
//!    preserved verbatim in `BindingReport.actual`.
//! 5. `Activated`/`Deactivated` filtered to this session's object path drive
//!    `ShortcutCommand`s (never any TUI). `ShortcutsChanged` updates reports;
//!    session loss triggers bounded rebind attempts then reports unavailable
//!    with manual instructions (never a prompt loop).

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use ashpd::desktop::Session;
use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut, Shortcut};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};
use futures_util::future::ready;
use futures_util::stream::select_all;
use futures_util::{Stream, StreamExt};
use mg_asr_core::ShortcutConfig;
use tokio::runtime::Handle;
use tokio::sync::watch;

use crate::identity;
use crate::probe::{
    APP_ID, SHORTCUT_ACTION_IDS, SHORTCUT_DESCRIPTIONS, classify_ashpd_error,
    close_session_best_effort, session_object_path,
};

use super::dispatch::{EventDispatcher, ShortcutCommand, ShortcutEdge};
use super::report::{BACKEND_PORTAL, SharedShortcutStatus};
use super::{ShortcutError, ShortcutRuntime};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn kind_for_label(label: &str) -> PortalFailureKind {
    match label {
        "unsupported" => PortalFailureKind::Unsupported,
        "portal_unavailable" => PortalFailureKind::Unavailable,
        "denied_or_cancelled" => PortalFailureKind::Denied,
        "timeout" => PortalFailureKind::Timeout,
        _ => PortalFailureKind::Other,
    }
}

/// Boxed future returned by `PortalAdapter` methods (object-safe without macros).
pub type PortalFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Boxed stream of merged GlobalShortcuts/session events.
pub type PortalEventStream = Pin<Box<dyn Stream<Item = PortalEvent> + Send>>;

/// Session identifier returned by a portal adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortalSession {
    pub path: String,
}

/// One shortcut entry returned by the portal (`ListShortcuts`, `BindShortcuts`, or
/// `ShortcutsChanged`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortalShortcutInfo {
    pub id: String,
    pub trigger_description: String,
}

impl PortalShortcutInfo {
    fn from_shortcut(s: &Shortcut) -> Self {
        Self {
            id: s.id().to_owned(),
            trigger_description: s.trigger_description().to_owned(),
        }
    }
}

/// One action descriptor passed together in `BindShortcuts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortalBindAction {
    pub id: &'static str,
    pub description: &'static str,
    pub preferred_trigger: String,
}

/// Merged portal signals for a GlobalShortcuts session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortalEvent {
    Activated {
        session_path: String,
        action: String,
    },
    Deactivated {
        session_path: String,
        action: String,
    },
    ShortcutsChanged {
        session_path: String,
        shortcuts: Vec<PortalShortcutInfo>,
    },
    SessionClosed {
        session_path: String,
    },
}

/// Broad classification of a portal failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortalFailureKind {
    Unsupported,
    Unavailable,
    Denied,
    Timeout,
    Other,
}

/// Non-fatal error description from a portal adapter (never transcript text).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortalFailure {
    pub kind: PortalFailureKind,
    pub message: String,
}

impl PortalFailure {
    pub fn new(kind: PortalFailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    fn from_ashpd(err: &ashpd::Error) -> Self {
        let label = classify_ashpd_error(err);
        let kind = kind_for_label(label);
        let text: String = err.to_string().chars().take(200).collect();
        Self::new(kind, format!("{text} ({label})"))
    }

    fn from_zbus(err: &zbus::Error) -> Self {
        let label = match err {
            zbus::Error::InterfaceNotFound => "unsupported",
            zbus::Error::InputOutput(_) | zbus::Error::Handshake(_) | zbus::Error::Address(_) => {
                "portal_unavailable"
            }
            zbus::Error::MethodError(name, _, _) => match name.as_str() {
                "org.freedesktop.DBus.Error.UnknownInterface"
                | "org.freedesktop.DBus.Error.UnknownMethod"
                | "org.freedesktop.DBus.Error.UnknownObject"
                | "org.freedesktop.DBus.Error.NotSupported" => "unsupported",
                "org.freedesktop.DBus.Error.ServiceUnknown"
                | "org.freedesktop.DBus.Error.NameHasNoOwner"
                | "org.freedesktop.DBus.Error.NoReply"
                | "org.freedesktop.DBus.Error.NoServer" => "portal_unavailable",
                "org.freedesktop.DBus.Error.AccessDenied"
                | "org.freedesktop.portal.Error.NotAllowed"
                | "org.freedesktop.portal.Error.Cancelled" => "denied_or_cancelled",
                "org.freedesktop.DBus.Error.TimedOut" | "org.freedesktop.DBus.Error.Timeout" => {
                    "timeout"
                }
                _ => "portal_error",
            },
            zbus::Error::FDO(fdo) => match fdo.as_ref() {
                zbus::fdo::Error::UnknownInterface(_)
                | zbus::fdo::Error::UnknownMethod(_)
                | zbus::fdo::Error::UnknownObject(_)
                | zbus::fdo::Error::NotSupported(_) => "unsupported",
                zbus::fdo::Error::ServiceUnknown(_)
                | zbus::fdo::Error::NameHasNoOwner(_)
                | zbus::fdo::Error::NoServer(_) => "portal_unavailable",
                zbus::fdo::Error::AccessDenied(_) | zbus::fdo::Error::AuthFailed(_) => {
                    "denied_or_cancelled"
                }
                zbus::fdo::Error::TimedOut(_)
                | zbus::fdo::Error::Timeout(_)
                | zbus::fdo::Error::NoReply(_) => "timeout",
                _ => "portal_error",
            },
            _ => "portal_error",
        };
        let text: String = err.to_string().chars().take(200).collect();
        Self::new(kind_for_label(label), format!("{text} ({label})"))
    }
}

/// Injectable GlobalShortcuts portal abstraction.
///
/// Production uses [`AshpdPortal`]; tests supply in-memory fakes.
/// Implementations must never call `ConfigureShortcuts` from these methods.
pub trait PortalAdapter: Send + Sync {
    /// Register host app `org.mgasr.MgAsr` on the portal connection (bounded).
    /// Must be called and succeed before `create_session`.
    fn register_host_app<'a>(
        &'a self,
        timeout: Duration,
    ) -> PortalFuture<'a, Result<(), PortalFailure>>;

    /// Create a GlobalShortcuts session and return its event stream with
    /// `Activated`/`Deactivated`/`ShortcutsChanged` subscriptions already active.
    fn create_session(
        &self,
    ) -> PortalFuture<'_, Result<(PortalSession, PortalEventStream), PortalFailure>>;

    /// Call `ListShortcuts` for the session.
    fn list_shortcuts<'a>(
        &'a self,
        session: &'a PortalSession,
    ) -> PortalFuture<'a, Result<Vec<PortalShortcutInfo>, PortalFailure>>;

    /// Call `BindShortcuts` once with all given actions together.
    fn bind_shortcuts<'a>(
        &'a self,
        session: &'a PortalSession,
        actions: &'a [PortalBindAction],
    ) -> PortalFuture<'a, Result<Vec<PortalShortcutInfo>, PortalFailure>>;

    /// Close the session best effort (bounded by caller).
    fn close_session<'a>(&'a self, session: PortalSession) -> PortalFuture<'a, ()>;

    /// Whether this portal backend delivers release events (`Deactivated`).
    /// When `false`, push-to-talk is reported unavailable and toggle is kept.
    fn supports_release_events(&self) -> bool {
        true
    }
}

struct AshpdSessionState {
    gs: GlobalShortcuts<'static>,
    session: Session<'static, GlobalShortcuts<'static>>,
}

/// Real `ashpd` implementation of [`PortalAdapter`].
pub struct AshpdPortal {
    sessions: Mutex<HashMap<String, Arc<AshpdSessionState>>>,
    /// Optional runtime handle on which `register_host_app` executes (daemon's
    /// zbus runtime) so ashpd's shared portal connection lives for daemon lifetime.
    runtime_handle: Option<Handle>,
}

impl AshpdPortal {
    /// Construct `AshpdPortal` running registration on the current portal runtime.
    pub fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            runtime_handle: None,
        }
    }

    /// Construct `AshpdPortal` that runs `register_host_app` on `runtime_handle`
    /// (used by the daemon to keep ashpd's shared connection on the zbus runtime).
    pub fn on_runtime(runtime_handle: Handle) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            runtime_handle: Some(runtime_handle),
        }
    }

    fn lookup_session(&self, path: &str) -> Result<Arc<AshpdSessionState>, PortalFailure> {
        lock(&self.sessions).get(path).cloned().ok_or_else(|| {
            PortalFailure::new(
                PortalFailureKind::Unavailable,
                "GlobalShortcuts session is no longer open",
            )
        })
    }
}

impl Default for AshpdPortal {
    fn default() -> Self {
        Self::new()
    }
}

fn stream_for_activated(stream: zbus::proxy::SignalStream<'static>) -> PortalEventStream {
    Box::pin(stream.filter_map(|msg| {
        ready(
            msg.body()
                .deserialize::<ashpd::desktop::global_shortcuts::Activated>()
                .ok()
                .map(|a| PortalEvent::Activated {
                    session_path: a.session_handle().as_str().to_owned(),
                    action: a.shortcut_id().to_owned(),
                }),
        )
    }))
}

fn stream_for_deactivated(stream: zbus::proxy::SignalStream<'static>) -> PortalEventStream {
    Box::pin(stream.filter_map(|msg| {
        ready(
            msg.body()
                .deserialize::<ashpd::desktop::global_shortcuts::Deactivated>()
                .ok()
                .map(|d| PortalEvent::Deactivated {
                    session_path: d.session_handle().as_str().to_owned(),
                    action: d.shortcut_id().to_owned(),
                }),
        )
    }))
}

fn stream_for_changed(stream: zbus::proxy::SignalStream<'static>) -> PortalEventStream {
    Box::pin(stream.filter_map(|msg| {
        ready(
            msg.body()
                .deserialize::<ashpd::desktop::global_shortcuts::ShortcutsChanged>()
                .ok()
                .map(|sc| {
                    let shortcuts = sc
                        .shortcuts()
                        .iter()
                        .map(PortalShortcutInfo::from_shortcut)
                        .collect();
                    PortalEvent::ShortcutsChanged {
                        session_path: sc.session_handle().as_str().to_owned(),
                        shortcuts,
                    }
                }),
        )
    }))
}

impl PortalAdapter for AshpdPortal {
    fn register_host_app<'a>(
        &'a self,
        timeout: Duration,
    ) -> PortalFuture<'a, Result<(), PortalFailure>> {
        Box::pin(async move {
            let result = match &self.runtime_handle {
                Some(handle) => {
                    let join = handle
                        .spawn(async move { identity::ensure_host_app_registered(timeout).await });
                    join.await.map_err(|e| {
                        PortalFailure::new(
                            PortalFailureKind::Other,
                            format!("host-app registration task failed: {e}"),
                        )
                    })?
                }
                None => identity::ensure_host_app_registered(timeout).await,
            };
            result.map_err(|msg| PortalFailure::new(PortalFailureKind::Unavailable, msg))
        })
    }

    fn create_session(
        &self,
    ) -> PortalFuture<'_, Result<(PortalSession, PortalEventStream), PortalFailure>> {
        Box::pin(async move {
            let gs: GlobalShortcuts<'static> = GlobalShortcuts::new()
                .await
                .map_err(|e| PortalFailure::from_ashpd(&e))?;
            let zgs: &zbus::Proxy<'static> = &gs;
            // Subscribe to signals before session/bind so nothing is missed.
            let activated: zbus::proxy::SignalStream<'static> = zgs
                .receive_signal("Activated")
                .await
                .map_err(|e| PortalFailure::from_zbus(&e))?;
            let deactivated: zbus::proxy::SignalStream<'static> = zgs
                .receive_signal("Deactivated")
                .await
                .map_err(|e| PortalFailure::from_zbus(&e))?;
            let changed: zbus::proxy::SignalStream<'static> = zgs
                .receive_signal("ShortcutsChanged")
                .await
                .map_err(|e| PortalFailure::from_zbus(&e))?;

            let session = gs
                .create_session()
                .await
                .map_err(|e| PortalFailure::from_ashpd(&e))?;
            let path = session_object_path(&session).ok_or_else(|| {
                PortalFailure::new(
                    PortalFailureKind::Other,
                    "could not determine GlobalShortcuts session object path",
                )
            })?;

            let owned_path =
                zbus::zvariant::OwnedObjectPath::try_from(path.as_str()).map_err(|e| {
                    PortalFailure::new(
                        PortalFailureKind::Other,
                        format!("invalid session object path: {e}"),
                    )
                })?;
            let session_proxy: zbus::Proxy<'static> = zbus::Proxy::new(
                zgs.connection(),
                "org.freedesktop.portal.Desktop",
                owned_path,
                "org.freedesktop.portal.Session",
            )
            .await
            .map_err(|e| PortalFailure::from_zbus(&e))?;
            let closed: zbus::proxy::SignalStream<'static> = session_proxy
                .receive_signal("Closed")
                .await
                .map_err(|e| PortalFailure::from_zbus(&e))?;

            let closed_for_map = path.clone();
            let closed_stream: PortalEventStream = Box::pin(closed.filter_map(move |_| {
                ready(Some(PortalEvent::SessionClosed {
                    session_path: closed_for_map.clone(),
                }))
            }));

            let merged: PortalEventStream = Box::pin(select_all(vec![
                stream_for_activated(activated),
                stream_for_deactivated(deactivated),
                stream_for_changed(changed),
                closed_stream,
            ]));

            lock(&self.sessions).insert(path.clone(), Arc::new(AshpdSessionState { gs, session }));
            Ok((PortalSession { path }, merged))
        })
    }

    fn list_shortcuts<'a>(
        &'a self,
        session: &'a PortalSession,
    ) -> PortalFuture<'a, Result<Vec<PortalShortcutInfo>, PortalFailure>> {
        Box::pin(async move {
            let state = self.lookup_session(&session.path)?;
            let req = state
                .gs
                .list_shortcuts(&state.session)
                .await
                .map_err(|e| PortalFailure::from_ashpd(&e))?;
            let list = req.response().map_err(|e| PortalFailure::from_ashpd(&e))?;
            Ok(list
                .shortcuts()
                .iter()
                .map(PortalShortcutInfo::from_shortcut)
                .collect())
        })
    }

    fn bind_shortcuts<'a>(
        &'a self,
        session: &'a PortalSession,
        actions: &'a [PortalBindAction],
    ) -> PortalFuture<'a, Result<Vec<PortalShortcutInfo>, PortalFailure>> {
        Box::pin(async move {
            let state = self.lookup_session(&session.path)?;
            let new_shortcuts: Vec<NewShortcut> = actions
                .iter()
                .map(|a| {
                    let preferred = if a.preferred_trigger.trim().is_empty() {
                        None
                    } else {
                        Some(a.preferred_trigger.as_str())
                    };
                    NewShortcut::new(a.id, a.description).preferred_trigger(preferred)
                })
                .collect();
            let req = state
                .gs
                .bind_shortcuts(&state.session, &new_shortcuts, None)
                .await
                .map_err(|e| PortalFailure::from_ashpd(&e))?;
            let bound = req.response().map_err(|e| PortalFailure::from_ashpd(&e))?;
            Ok(bound
                .shortcuts()
                .iter()
                .map(PortalShortcutInfo::from_shortcut)
                .collect())
        })
    }

    fn close_session<'a>(&'a self, session: PortalSession) -> PortalFuture<'a, ()> {
        Box::pin(async move {
            let removed = lock(&self.sessions).remove(&session.path);
            if let Some(state) = removed {
                let _ = close_session_best_effort(&state.session, Duration::from_secs(2)).await;
            }
        })
    }
}

/// Timeouts bounding portal calls, interactive prompts, and rebind backoff.
#[derive(Debug, Clone, Copy)]
pub struct PortalTimeouts {
    pub register: Duration,
    pub call: Duration,
    pub session: Duration,
    /// How long `spawn_shortcuts` waits for `BindShortcuts` to finish on first run
    /// before returning a live runtime and letting the dialog continue in background.
    pub early_bind_window: Duration,
    /// Maximum total time to wait for a human to complete the `BindShortcuts` dialog.
    pub bind_prompt: Duration,
    /// Delay between a lost portal session and the next bounded rebind attempt.
    pub rebind_backoff: Duration,
    /// Maximum time to close a portal session during shutdown/failure cleanup.
    pub close: Duration,
    /// Sessions that stay open at least this long refill the automatic rebind
    /// budget on loss (prevents prompt loops on crash loops while still recovering
    /// from occasional portal restarts over days of daemon uptime).
    pub stable_session_min_age: Duration,
}

impl Default for PortalTimeouts {
    fn default() -> Self {
        Self {
            register: Duration::from_secs(3),
            call: Duration::from_secs(8),
            session: Duration::from_secs(10),
            early_bind_window: Duration::from_secs(5),
            bind_prompt: Duration::from_secs(90),
            rebind_backoff: Duration::from_millis(1000),
            close: Duration::from_secs(2),
            stable_session_min_age: Duration::from_secs(30),
        }
    }
}

const MAX_TOTAL_REBINDS: u32 = 3;

fn unavailable_error(reason: impl Into<String>) -> ShortcutError {
    ShortcutError::unavailable_with_instructions(reason.into())
}

enum CallOutcome<T> {
    Done(T),
    Failed(PortalFailure),
    Stopped,
}

async fn wait_stop(stop_rx: &mut watch::Receiver<bool>) {
    loop {
        if *stop_rx.borrow_and_update() {
            return;
        }
        if stop_rx.changed().await.is_err() {
            return;
        }
    }
}

async fn call_bounded<F, T>(
    fut: F,
    dur: Duration,
    stop_rx: &mut watch::Receiver<bool>,
) -> CallOutcome<T>
where
    F: Future<Output = Result<T, PortalFailure>>,
{
    tokio::select! {
        _ = wait_stop(stop_rx) => CallOutcome::Stopped,
        res = tokio::time::timeout(dur, fut) => match res {
            Ok(Ok(v)) => CallOutcome::Done(v),
            Ok(Err(e)) => CallOutcome::Failed(e),
            Err(_) => CallOutcome::Failed(PortalFailure::new(
                PortalFailureKind::Timeout,
                format!("portal call timed out after {:.1}s", dur.as_secs_f64()),
            )),
        }
    }
}

async fn interruptible_sleep(dur: Duration, stop_rx: &mut watch::Receiver<bool>) -> bool {
    tokio::select! {
        _ = wait_stop(stop_rx) => true,
        _ = tokio::time::sleep(dur) => false,
    }
}

async fn close_session_bounded(
    adapter: &Arc<dyn PortalAdapter>,
    session: PortalSession,
    close_timeout: Duration,
) {
    let fut = adapter.close_session(session);
    let _ = tokio::time::timeout(close_timeout, fut).await;
}

fn shortcuts_to_map(list: &[PortalShortcutInfo]) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for s in list {
        if SHORTCUT_ACTION_IDS.contains(&s.id.as_str()) {
            map.insert(s.id.clone(), s.trigger_description.clone());
        }
    }
    map
}

fn bind_actions_from_config(config: &ShortcutConfig) -> Vec<PortalBindAction> {
    [
        SHORTCUT_ACTION_IDS[0],
        SHORTCUT_ACTION_IDS[1],
        SHORTCUT_ACTION_IDS[2],
    ]
    .into_iter()
    .zip([
        config.toggle.clone(),
        config.english.clone(),
        config.persian.clone(),
    ])
    .zip(SHORTCUT_DESCRIPTIONS)
    .map(|((id, preferred), description)| PortalBindAction {
        id,
        description,
        preferred_trigger: preferred,
    })
    .collect()
}

enum EventFlow {
    Continue,
    StopReceiverDropped,
    SessionLost,
}

fn handle_portal_event(
    event: PortalEvent,
    my_session_path: &str,
    shared: &SharedShortcutStatus,
    dispatcher: &mut EventDispatcher,
    command_tx: &Sender<ShortcutCommand>,
) -> EventFlow {
    match event {
        PortalEvent::Activated {
            session_path,
            action,
        } => {
            if session_path != my_session_path {
                return EventFlow::Continue;
            }
            if let Some(cmd) = dispatcher.handle_event(&action, ShortcutEdge::Press)
                && command_tx.send(cmd).is_err()
            {
                return EventFlow::StopReceiverDropped;
            }
            EventFlow::Continue
        }
        PortalEvent::Deactivated {
            session_path,
            action,
        } => {
            if session_path != my_session_path {
                return EventFlow::Continue;
            }
            if let Some(cmd) = dispatcher.handle_event(&action, ShortcutEdge::Release)
                && command_tx.send(cmd).is_err()
            {
                return EventFlow::StopReceiverDropped;
            }
            EventFlow::Continue
        }
        PortalEvent::ShortcutsChanged {
            session_path,
            shortcuts,
        } => {
            if session_path == my_session_path {
                let entries: Vec<(String, String)> = shortcuts
                    .into_iter()
                    .map(|s| (s.id, s.trigger_description))
                    .collect();
                shared.apply_changed_triggers(entries);
            }
            EventFlow::Continue
        }
        PortalEvent::SessionClosed { session_path } => {
            if session_path == my_session_path {
                EventFlow::SessionLost
            } else {
                EventFlow::Continue
            }
        }
    }
}

struct PortalWorkerParams {
    adapter: Arc<dyn PortalAdapter>,
    config: ShortcutConfig,
    push_to_talk: bool,
    timeouts: PortalTimeouts,
    shared: Arc<SharedShortcutStatus>,
    command_tx: Sender<ShortcutCommand>,
}

enum SessionStep {
    Stopped,
    Rebind,
}

fn startup_fail(
    params: &PortalWorkerParams,
    startup_tx: &mut Option<Sender<Result<(), ShortcutError>>>,
    reason: &str,
) {
    params.shared.mark_unavailable(reason);
    if let Some(tx) = startup_tx.take() {
        let _ = tx.try_send(Err(unavailable_error(reason)));
    }
}

fn apply_bind_response(shared: &SharedShortcutStatus, list: &[PortalShortcutInfo]) -> bool {
    let map = shortcuts_to_map(list);
    let any_bound = SHORTCUT_ACTION_IDS
        .iter()
        .any(|id| map.get(*id).is_some_and(|t| !t.trim().is_empty()));
    shared.apply_bound_triggers(&map);
    any_bound
}

fn is_stop_set(stop_rx: &watch::Receiver<bool>) -> bool {
    *stop_rx.borrow()
}

fn send_startup_ok(startup_tx: &mut Option<Sender<Result<(), ShortcutError>>>) {
    if let Some(tx) = startup_tx.take() {
        let _ = tx.try_send(Ok(()));
    }
}

fn handle_event_flow(
    ev: Option<PortalEvent>,
    session_path: &str,
    params: &PortalWorkerParams,
    dispatcher: &mut EventDispatcher,
) -> EventFlow {
    match ev {
        Some(event) => handle_portal_event(
            event,
            session_path,
            &params.shared,
            dispatcher,
            &params.command_tx,
        ),
        None => EventFlow::SessionLost,
    }
}

async fn run_session_event_loop(
    params: &PortalWorkerParams,
    session: &PortalSession,
    events: &mut PortalEventStream,
    stop_rx: &mut watch::Receiver<bool>,
    dispatcher: &mut EventDispatcher,
) -> SessionStep {
    loop {
        tokio::select! {
            _ = wait_stop(stop_rx) => {
                close_session_bounded(&params.adapter, session.clone(), params.timeouts.close).await;
                return SessionStep::Stopped;
            }
            ev = events.next() => {
                match handle_event_flow(ev, &session.path, params, dispatcher) {
                    EventFlow::Continue => {}
                    EventFlow::StopReceiverDropped => {
                        close_session_bounded(&params.adapter, session.clone(), params.timeouts.close).await;
                        return SessionStep::Stopped;
                    }
                    EventFlow::SessionLost => {
                        close_session_bounded(&params.adapter, session.clone(), params.timeouts.close).await;
                        return SessionStep::Rebind;
                    }
                }
            }
        }
    }
}

async fn run_one_session(
    params: &PortalWorkerParams,
    session: PortalSession,
    mut events: PortalEventStream,
    startup_tx: &mut Option<Sender<Result<(), ShortcutError>>>,
    stop_rx: &mut watch::Receiver<bool>,
    dispatcher: &mut EventDispatcher,
) -> SessionStep {
    // 1. ListShortcuts check first (failure is non-fatal; still bind once).
    match call_bounded(
        params.adapter.list_shortcuts(&session),
        params.timeouts.call,
        stop_rx,
    )
    .await
    {
        CallOutcome::Done(listed) => {
            let map = shortcuts_to_map(&listed);
            if map.values().any(|t| !t.trim().is_empty()) {
                params.shared.apply_bound_triggers(&map);
            }
        }
        CallOutcome::Failed(_) => {}
        CallOutcome::Stopped => {
            close_session_bounded(&params.adapter, session.clone(), params.timeouts.close).await;
            return SessionStep::Stopped;
        }
    }
    params.shared.set_status_note(
        "binding global shortcuts via GlobalShortcuts portal (one BindShortcuts for all actions)...",
    );

    // 2. ONE BindShortcuts call for all three actions together.
    let actions = bind_actions_from_config(&params.config);
    let mut bind_fut = Box::pin(params.adapter.bind_shortcuts(&session, &actions));
    let early_deadline = tokio::time::Instant::now() + params.timeouts.early_bind_window;
    let mut early_outcome: Option<Result<Vec<PortalShortcutInfo>, PortalFailure>> = None;

    loop {
        let remaining = early_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        tokio::select! {
            res = &mut bind_fut => {
                early_outcome = Some(res);
                break;
            }
            _ = tokio::time::sleep(remaining) => break,
            _ = wait_stop(stop_rx) => {
                close_session_bounded(&params.adapter, session.clone(), params.timeouts.close).await;
                return SessionStep::Stopped;
            }
            ev = events.next() => {
                match handle_event_flow(ev, &session.path, params, dispatcher) {
                    EventFlow::Continue => {}
                    EventFlow::StopReceiverDropped => {
                        close_session_bounded(&params.adapter, session.clone(), params.timeouts.close).await;
                        return SessionStep::Stopped;
                    }
                    EventFlow::SessionLost => {
                        close_session_bounded(&params.adapter, session.clone(), params.timeouts.close).await;
                        return SessionStep::Rebind;
                    }
                }
            }
        }
    }

    match early_outcome {
        Some(Ok(list)) => {
            let any_bound = apply_bind_response(&params.shared, &list);
            if !any_bound {
                if startup_tx.is_some() {
                    startup_fail(
                        params,
                        startup_tx,
                        "portal BindShortcuts returned an empty or unbound shortcut list",
                    );
                    close_session_bounded(&params.adapter, session.clone(), params.timeouts.close)
                        .await;
                    return SessionStep::Stopped;
                }
                // Rebind returned empty: remain connected for ShortcutsChanged without re-prompting.
                return run_session_event_loop(params, &session, &mut events, stop_rx, dispatcher)
                    .await;
            }
            send_startup_ok(startup_tx);
            return run_session_event_loop(params, &session, &mut events, stop_rx, dispatcher)
                .await;
        }
        Some(Err(f)) => {
            if startup_tx.is_some() {
                startup_fail(
                    params,
                    startup_tx,
                    &format!("portal BindShortcuts failed: {}", f.message),
                );
                close_session_bounded(&params.adapter, session.clone(), params.timeouts.close)
                    .await;
                return SessionStep::Stopped;
            }
            params
                .shared
                .mark_unavailable(format!("portal rebind BindShortcuts failed: {}", f.message));
            close_session_bounded(&params.adapter, session.clone(), params.timeouts.close).await;
            return SessionStep::Rebind;
        }
        None => {}
    }

    // Early window elapsed: a desktop confirmation dialog is likely still open.
    params.shared.set_status_note(
        "GlobalShortcuts BindShortcuts confirmation dialog is pending in desktop settings...",
    );
    send_startup_ok(startup_tx);

    let prompt_deadline = tokio::time::Instant::now() + params.timeouts.bind_prompt;
    loop {
        let remaining = prompt_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            params.shared.mark_unavailable(
                "portal BindShortcuts timed out waiting for desktop confirmation",
            );
            break;
        }
        tokio::select! {
            res = &mut bind_fut => {
                match res {
                    Ok(list) => {
                        let _ = apply_bind_response(&params.shared, &list);
                    }
                    Err(f) => {
                        params.shared.mark_unavailable(format!("portal BindShortcuts failed: {}", f.message));
                    }
                }
                break;
            }
            _ = tokio::time::sleep(remaining) => {
                params.shared.mark_unavailable("portal BindShortcuts timed out waiting for desktop confirmation");
                break;
            }
            _ = wait_stop(stop_rx) => {
                close_session_bounded(&params.adapter, session.clone(), params.timeouts.close).await;
                return SessionStep::Stopped;
            }
            ev = events.next() => {
                match handle_event_flow(ev, &session.path, params, dispatcher) {
                    EventFlow::Continue => {}
                    EventFlow::StopReceiverDropped => {
                        close_session_bounded(&params.adapter, session.clone(), params.timeouts.close).await;
                        return SessionStep::Stopped;
                    }
                    EventFlow::SessionLost => {
                        close_session_bounded(&params.adapter, session.clone(), params.timeouts.close).await;
                        return SessionStep::Rebind;
                    }
                }
            }
        }
    }

    run_session_event_loop(params, &session, &mut events, stop_rx, dispatcher).await
}

fn rebind_exhausted(total_rebinds: u32) -> bool {
    total_rebinds >= MAX_TOTAL_REBINDS
}

async fn run_portal_with_startup(
    params: PortalWorkerParams,
    startup_tx_raw: Sender<Result<(), ShortcutError>>,
    mut stop_rx: watch::Receiver<bool>,
) {
    let mut startup_tx = Some(startup_tx_raw);
    params.shared.set_backend(BACKEND_PORTAL);
    params.shared.set_push_to_talk_capability(
        params.push_to_talk,
        params.adapter.supports_release_events(),
    );
    let mut dispatcher = EventDispatcher::new(
        params.push_to_talk,
        params.adapter.supports_release_events(),
    );
    let mut total_rebinds: u32 = 0;

    'outer: loop {
        if is_stop_set(&stop_rx) {
            break 'outer;
        }

        // 0. Host-app registration strictly before any portal proxy/session call.
        match call_bounded(
            params.adapter.register_host_app(params.timeouts.register),
            params.timeouts.register,
            &mut stop_rx,
        )
        .await
        {
            CallOutcome::Done(()) => {}
            CallOutcome::Failed(f) => {
                if startup_tx.is_some() {
                    startup_fail(
                        &params,
                        &mut startup_tx,
                        &format!(
                            "portal host-app registration ({APP_ID}) failed before portal calls: {}",
                            f.message
                        ),
                    );
                } else {
                    params.shared.mark_unavailable(format!(
                        "register_host_app failed during rebind: {}",
                        f.message
                    ));
                }
                break 'outer;
            }
            CallOutcome::Stopped => break 'outer,
        }

        // 1. Create GlobalShortcuts session (subscriptions happen inside adapter).
        if startup_tx.is_none() {
            // This is an automatic rebind after a previously reported session.
            if rebind_exhausted(total_rebinds) {
                params.shared.mark_unavailable(
                    "GlobalShortcuts portal session was lost; automatic rebind limit reached",
                );
                break 'outer;
            }
            total_rebinds += 1;
        }
        let (session, events) = match call_bounded(
            params.adapter.create_session(),
            params.timeouts.session,
            &mut stop_rx,
        )
        .await
        {
            CallOutcome::Done(pair) => pair,
            CallOutcome::Failed(f) => {
                if startup_tx.is_some() {
                    startup_fail(
                        &params,
                        &mut startup_tx,
                        &format!(
                            "GlobalShortcuts portal session creation failed: {}",
                            f.message
                        ),
                    );
                    break 'outer;
                }
                params.shared.mark_unavailable(format!(
                    "GlobalShortcuts portal rebind session creation failed: {}",
                    f.message
                ));
                if interruptible_sleep(params.timeouts.rebind_backoff, &mut stop_rx).await {
                    break 'outer;
                }
                continue 'outer;
            }
            CallOutcome::Stopped => break 'outer,
        };

        let session_opened_at = tokio::time::Instant::now();
        let step = run_one_session(
            &params,
            session,
            events,
            &mut startup_tx,
            &mut stop_rx,
            &mut dispatcher,
        )
        .await;

        match step {
            SessionStep::Stopped => break 'outer,
            SessionStep::Rebind => {
                if is_stop_set(&stop_rx) {
                    break 'outer;
                }
                if session_opened_at.elapsed() >= params.timeouts.stable_session_min_age {
                    total_rebinds = 0;
                }
                params.shared.mark_unavailable(
                    "GlobalShortcuts portal session was closed; attempting to rebind",
                );
                if interruptible_sleep(params.timeouts.rebind_backoff, &mut stop_rx).await {
                    break 'outer;
                }
            }
        }
    }

    if let Some(tx) = startup_tx.take() {
        // Worker exited before ever reporting startup readiness.
        let _ = tx.try_send(Err(unavailable_error(
            "portal shortcut worker stopped before bindings were ready",
        )));
    }
}

/// Spawn portal shortcuts on a dedicated OS thread running its own Tokio runtime
/// with the default timeouts.
pub fn spawn_portal_shortcuts_with(
    adapter: Arc<dyn PortalAdapter>,
    config: &ShortcutConfig,
    push_to_talk: bool,
) -> Result<(ShortcutRuntime, Receiver<ShortcutCommand>), ShortcutError> {
    spawn_portal_shortcuts_with_timeouts(adapter, config, push_to_talk, PortalTimeouts::default())
}

/// Spawn portal shortcuts with explicit timeouts (useful for tests/custom adapters).
pub fn spawn_portal_shortcuts_with_timeouts(
    adapter: Arc<dyn PortalAdapter>,
    config: &ShortcutConfig,
    push_to_talk: bool,
    timeouts: PortalTimeouts,
) -> Result<(ShortcutRuntime, Receiver<ShortcutCommand>), ShortcutError> {
    let shared = Arc::new(SharedShortcutStatus::new(
        config,
        BACKEND_PORTAL,
        push_to_talk,
        adapter.supports_release_events(),
    ));
    spawn_portal_shortcuts_with_shared(
        adapter,
        config,
        push_to_talk,
        shared,
        timeouts,
        Arc::new(AtomicBool::new(false)),
    )
}

/// Full portal spawner used by both public entry points and the daemon runner
/// (which supplies shared Doctor status and an external daemon-shutdown flag).
pub fn spawn_portal_shortcuts_with_shared(
    adapter: Arc<dyn PortalAdapter>,
    config: &ShortcutConfig,
    push_to_talk: bool,
    shared: Arc<SharedShortcutStatus>,
    timeouts: PortalTimeouts,
    external_stopping: Arc<AtomicBool>,
) -> Result<(ShortcutRuntime, Receiver<ShortcutCommand>), ShortcutError> {
    let (command_tx, command_rx) = unbounded::<ShortcutCommand>();
    let (startup_tx, startup_rx) = crossbeam_channel::bounded::<Result<(), ShortcutError>>(1);
    let (stop_tx, stop_rx) = watch::channel(false);

    shared.set_backend(BACKEND_PORTAL);
    shared.set_push_to_talk_capability(push_to_talk, adapter.supports_release_events());

    let params = PortalWorkerParams {
        adapter,
        config: config.clone(),
        push_to_talk,
        timeouts,
        shared: Arc::clone(&shared),
        command_tx,
    };
    let worker_shared = Arc::clone(&shared);
    let join = thread::Builder::new()
        .name("mg-asr-portal-shortcuts".to_owned())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    let msg = format!("failed to build portal Tokio runtime: {err}");
                    worker_shared.mark_unavailable(&msg);
                    let _ = startup_tx.try_send(Err(unavailable_error(msg)));
                    return;
                }
            };
            rt.block_on(run_portal_with_startup(params, startup_tx, stop_rx));
        })
        .map_err(|err| {
            ShortcutError::Backend(format!("failed to spawn portal shortcut thread: {err}"))
        })?;

    // Bounded startup wait on crossbeam channel; checks external_stopping too.
    let max_startup_wait = timeouts
        .register
        .saturating_add(timeouts.session)
        .saturating_add(timeouts.early_bind_window)
        .saturating_add(Duration::from_secs(2));
    let deadline = tokio::time::Instant::now() + max_startup_wait;

    loop {
        if external_stopping.load(Ordering::SeqCst) {
            stop_tx.send_replace(true);
            join.thread().unpark();
            let _ = join.join();
            return Err(unavailable_error("shortcut startup cancelled"));
        }
        match startup_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(Ok(())) => {
                return Ok((ShortcutRuntime::new(shared, stop_tx, join), command_rx));
            }
            Ok(Err(err)) => {
                let _ = join.join();
                return Err(err);
            }
            Err(RecvTimeoutError::Timeout) => {
                if tokio::time::Instant::now() >= deadline {
                    stop_tx.send_replace(true);
                    join.thread().unpark();
                    let _ = join.join();
                    return Err(unavailable_error(
                        "portal shortcut startup timed out before GlobalShortcuts session was ready",
                    ));
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                let _ = join.join();
                return Err(unavailable_error(
                    "portal shortcut worker exited during startup",
                ));
            }
        }
    }
}
