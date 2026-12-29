//! Portal host-app identity registration (`org.mgasr.MgAsr`).
//!
//! `ashpd::register_host_app` can block or stall on headless buses (Task 0.3
//! carry-forward). All helpers here bound registration with a timeout and only
//! start it when a graphical session is plausible (`WAYLAND_DISPLAY` or
//! `DISPLAY` non-empty). Callers never block daemon, D-Bus, or Doctor startup on
//! identity registration, and headless sessions never touch portals.

use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use ashpd::AppID;

use crate::probe::APP_ID;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Coalescing, once-per-process tracker for host-app registration on ashpd's
/// shared portal connection.
///
/// Concurrent callers (daemon startup registration and the GlobalShortcuts
/// portal worker) share a single in-flight `register_host_app` future instead of
/// issuing competing `Register` calls. Failed attempts are not cached in the
/// `OnceCell`, so later callers retry cleanly and `last_error` surfaces the
/// reason for `Doctor` warnings.
pub struct HostAppRegistration {
    cell: tokio::sync::OnceCell<()>,
    last_error: Mutex<Option<String>>,
}

impl HostAppRegistration {
    pub const fn new() -> Self {
        Self {
            cell: tokio::sync::OnceCell::const_new(),
            last_error: Mutex::new(None),
        }
    }

    pub async fn ensure_registered(&self, timeout: Duration) -> Result<(), String> {
        match self
            .cell
            .get_or_try_init(|| async {
                match register_host_app_bounded(timeout).await {
                    Ok(()) => Ok(()),
                    Err(err) => {
                        *lock(&self.last_error) = Some(err.clone());
                        Err(err)
                    }
                }
            })
            .await
        {
            Ok(()) => {
                *lock(&self.last_error) = None;
                Ok(())
            }
            Err(err) => Err(err.clone()),
        }
    }

    pub fn is_registered(&self) -> bool {
        self.cell.get().is_some()
    }

    pub fn last_error(&self) -> Option<String> {
        lock(&self.last_error).clone()
    }
}

impl Default for HostAppRegistration {
    fn default() -> Self {
        Self::new()
    }
}

/// Process-wide shared host-app registration tracker.
pub static HOST_APP_REGISTRATION: HostAppRegistration = HostAppRegistration::new();

/// Ensure host app `org.mgasr.MgAsr` is registered on ashpd's shared portal
/// connection, coalescing concurrent callers and bounding with `timeout`.
pub async fn ensure_host_app_registered(timeout: Duration) -> Result<(), String> {
    HOST_APP_REGISTRATION.ensure_registered(timeout).await
}

/// Default bound on `register_host_app` (seconds-scale, never blocks startup).
pub const DEFAULT_REGISTER_TIMEOUT: Duration = Duration::from_secs(3);

fn non_empty_os(value: Option<&OsStr>) -> bool {
    value.is_some_and(|v| !v.is_empty())
}

/// Pure plausibility check from explicit `WAYLAND_DISPLAY`/`DISPLAY` values.
pub fn graphical_session_plausible_from(
    wayland_display: Option<&OsStr>,
    display: Option<&OsStr>,
) -> bool {
    non_empty_os(wayland_display) || non_empty_os(display)
}

/// Whether the current process environment looks like a graphical session.
pub fn graphical_session_plausible() -> bool {
    graphical_session_plausible_from(
        std::env::var_os("WAYLAND_DISPLAY").as_deref(),
        std::env::var_os("DISPLAY").as_deref(),
    )
}

async fn bounded_result<T, E, F>(timeout: Duration, future: F) -> Result<T, String>
where
    F: Future<Output = Result<T, E>>,
    E: std::fmt::Display,
{
    match tokio::time::timeout(timeout, future).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(err)) => Err(err.to_string()),
        Err(_) => Err(format!(
            "register_host_app timed out after {:.1}s",
            timeout.as_secs_f64()
        )),
    }
}

/// Register host app `org.mgasr.MgAsr` on ashpd's session-bus connection with a
/// hard timeout. Must complete before any portal proxy is constructed/used.
pub async fn register_host_app_bounded(timeout: Duration) -> Result<(), String> {
    let app_id = AppID::try_from(APP_ID).map_err(|err| format!("invalid app id: {err}"))?;
    bounded_result(timeout, async move {
        ashpd::register_host_app(app_id)
            .await
            .map_err(|err| format!("ashpd register_host_app failed: {err}"))
    })
    .await
}

/// Spawn bounded host-app registration on the given Tokio runtime handle only if
/// a graphical session is plausible. Returns `true` if a task was spawned.
///
/// Non-blocking and never touches D-Bus or portals when headless.
pub fn spawn_host_app_registration_if_plausible(
    handle: &tokio::runtime::Handle,
    timeout: Duration,
) -> bool {
    spawn_host_app_registration_for_session(
        handle,
        timeout,
        std::env::var_os("WAYLAND_DISPLAY"),
        std::env::var_os("DISPLAY"),
    )
}

/// Explicit environment variant of [`spawn_host_app_registration_if_plausible`]
/// for tests and callers that already captured display variables.
pub fn spawn_host_app_registration_for_session(
    handle: &tokio::runtime::Handle,
    timeout: Duration,
    wayland_display: Option<OsString>,
    display: Option<OsString>,
) -> bool {
    if !graphical_session_plausible_from(wayland_display.as_deref(), display.as_deref()) {
        return false;
    }
    handle.spawn(async move {
        let _ = ensure_host_app_registered(timeout).await;
    });
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::pending;

    #[test]
    fn plausibility_requires_non_empty_display_variable() {
        assert!(!graphical_session_plausible_from(None, None));
        assert!(!graphical_session_plausible_from(
            Some(OsStr::new("")),
            Some(OsStr::new(""))
        ));
        assert!(graphical_session_plausible_from(
            Some(OsStr::new("wayland-1")),
            None
        ));
        assert!(graphical_session_plausible_from(
            None,
            Some(OsStr::new(":1"))
        ));
    }

    #[tokio::test]
    async fn headless_spawn_returns_false_without_touching_bus_or_portals() {
        let handle = tokio::runtime::Handle::current();
        assert!(!spawn_host_app_registration_for_session(
            &handle,
            Duration::from_millis(10),
            None,
            Some(OsString::new()),
        ));
        // Even if a bus address is bogus, headless branch must not use it.
        assert!(!spawn_host_app_registration_for_session(
            &handle,
            Duration::from_millis(10),
            None,
            None,
        ));
    }

    #[tokio::test]
    async fn bounded_result_times_out_pending_future_and_preserves_error() {
        let err = bounded_result(Duration::from_millis(20), pending::<Result<(), &str>>())
            .await
            .expect_err("pending future must time out");
        assert!(err.contains("timed out"), "unexpected error: {err}");

        let ok = bounded_result(Duration::from_secs(1), async { Ok::<_, String>(()) }).await;
        assert_eq!(ok, Ok(()));
    }
}
