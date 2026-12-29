//! Resident daemon lifecycle and D-Bus runner.
//!
//! - Current-thread Tokio runtime drives zbus and the `Event` signal forwarder.
//! - Session runtime events cross from crossbeam channels over a dedicated
//!   blocking bridge thread into a Tokio unbounded channel (never blocking the
//!   runtime controller on D-Bus writes, and never blocking D-Bus on delivery).
//! - Well-known name `org.mgasr.MgAsr` is requested with `DoNotQueue`. If the name
//!   is already owned, the second daemon exits cleanly (`DaemonExit::NameTaken`)
//!   without touching config, models, portals, or the first daemon.
//! - `DaemonService` auto-wires real clipboard/paste delivery hooks when
//!   `options.delivery_hooks` is `None` (injected hooks in tests are preserved);
//!   `CopyLast` stays clipboard-only and `DeliveryIntent::None` never delivers.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle as StdJoinHandle;
use std::time::Duration;

use mg_asr_core::RuntimeEvent;
use signal_hook::consts::{SIGINT, SIGTERM};
use tokio::runtime::{Builder, Handle};
use tokio::sync::watch;
use zbus::fdo::{RequestNameFlags, RequestNameReply};
use zbus::object_server::SignalEmitter;

use crate::dbus::{MgAsrDbus, MgAsrDbusSignals, OBJECT_PATH, SERVICE_NAME};
use crate::identity;
use crate::service::DaemonService;

pub use crate::service::DaemonOptions;

/// Outcome when a daemon runner exits on its own (without error).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonExit {
    /// Ran as primary owner and later stopped cleanly.
    Stopped,
    /// Another instance already owned `org.mgasr.MgAsr`; exited cleanly (exit 0).
    NameTaken,
}

/// Result of [`spawn_daemon`] on a private/in-process runner.
pub enum SpawnedDaemon {
    Running(DaemonHandle),
    NameTaken,
}

/// Handle to a background-thread daemon spawned by [`spawn_daemon`].
pub struct DaemonHandle {
    stop_tx: watch::Sender<bool>,
    join: Option<StdJoinHandle<Result<DaemonExit, String>>>,
}

impl DaemonHandle {
    /// Request clean daemon shutdown (non-blocking).
    pub fn stop(&self) {
        let _ = self.stop_tx.send(true);
    }

    /// Signal shutdown and join the daemon thread.
    pub fn join(mut self) -> Result<DaemonExit, String> {
        self.stop();
        match self.join.take() {
            Some(join) => join
                .join()
                .unwrap_or_else(|_| Err("daemon thread panicked".to_owned())),
            None => Ok(DaemonExit::Stopped),
        }
    }
}

impl Drop for DaemonHandle {
    fn drop(&mut self) {
        self.stop();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn build_current_thread_runtime() -> Result<tokio::runtime::Runtime, String> {
    Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("failed to build daemon Tokio runtime: {err}"))
}

/// Run the daemon on the current thread with a current-thread Tokio runtime until
/// SIGINT/SIGTERM (when `options.handle_signals` is true), session bus loss, or
/// explicit stop. Used by `mg-asr daemon`.
pub fn run_daemon(options: DaemonOptions) -> Result<DaemonExit, String> {
    if options.config_path.is_none() {
        let _ = mg_asr_core::ensure_state_dir();
    }
    let rt = build_current_thread_runtime()?;
    let (stop_tx, stop_rx) = watch::channel(false);
    let result = rt.block_on(run_daemon_async(options, stop_rx, None));
    drop(stop_tx);
    result
}

/// Spawn the daemon on its own background thread and block until it either owns
/// `org.mgasr.MgAsr` and is serving D-Bus, exits cleanly on `NameTaken`, or fails.
pub fn spawn_daemon(mut options: DaemonOptions) -> Result<SpawnedDaemon, String> {
    // In-process/library runners never touch process-global signal handlers.
    options.handle_signals = false;
    let (stop_tx, stop_rx) = watch::channel(false);
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<bool, String>>(1);

    let join = std::thread::Builder::new()
        .name("mg-asr-daemon".to_owned())
        .spawn(move || -> Result<DaemonExit, String> {
            let rt = build_current_thread_runtime()?;
            rt.block_on(run_daemon_async(options, stop_rx, Some(ready_tx)))
        })
        .map_err(|err| format!("failed to spawn daemon thread: {err}"))?;

    match ready_rx.recv_timeout(Duration::from_secs(20)) {
        Ok(Ok(true)) => Ok(SpawnedDaemon::Running(DaemonHandle {
            stop_tx,
            join: Some(join),
        })),
        Ok(Ok(false)) => match join.join() {
            Ok(Ok(DaemonExit::NameTaken)) => Ok(SpawnedDaemon::NameTaken),
            Ok(Ok(DaemonExit::Stopped)) => Ok(SpawnedDaemon::NameTaken),
            Ok(Err(err)) => Err(err),
            Err(_) => Err("daemon thread panicked on NameTaken exit".to_owned()),
        },
        Ok(Err(msg)) => {
            let _ = join.join();
            Err(msg)
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            let _ = stop_tx.send(true);
            let _ = join.join();
            Err("timed out waiting for daemon to acquire D-Bus name".to_owned())
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => match join.join() {
            Ok(Err(err)) => Err(err),
            Ok(Ok(_)) => Err("daemon exited before reporting readiness".to_owned()),
            Err(_) => Err("daemon thread panicked during startup".to_owned()),
        },
    }
}

fn send_ready(
    ready_tx: &Option<mpsc::SyncSender<Result<bool, String>>>,
    value: Result<bool, String>,
) {
    if let Some(tx) = ready_tx {
        let _ = tx.send(value);
    }
}

async fn ping_bus(conn: &zbus::Connection) -> zbus::Result<String> {
    let proxy = zbus::Proxy::new(
        conn,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    )
    .await?;
    proxy.call::<_, _, String>("GetId", &()).await
}

async fn bus_watchdog(conn: zbus::Connection) {
    loop {
        tokio::time::sleep(Duration::from_secs(3)).await;
        match tokio::time::timeout(Duration::from_secs(2), ping_bus(&conn)).await {
            Ok(Ok(_)) => {}
            _ => return,
        }
    }
}

async fn run_daemon_async(
    mut options: DaemonOptions,
    mut stop_rx: watch::Receiver<bool>,
    ready_tx: Option<mpsc::SyncSender<Result<bool, String>>>,
) -> Result<DaemonExit, String> {
    let bus_address = options.bus_address.clone();
    let handle_signals = options.handle_signals;
    let prewarm = options.prewarm_runtime;
    let register_host_app = options.register_host_app;
    // Spawn global shortcuts automatically only when no ShortcutHooks were injected
    // (injected fakes in tests suppress portal/X11 startup entirely). Shortcuts never
    // start on NameTaken daemons because startup happens after name ownership below.
    let auto_shortcuts = options.shortcut_hooks.is_none() && options.enable_shortcuts;
    let mut daemon_shortcut_hooks: Option<Arc<crate::shortcuts::DaemonShortcutHooks>> = None;
    if auto_shortcuts {
        let cfg_path = options
            .config_path
            .clone()
            .unwrap_or_else(mg_asr_core::paths::config_path);
        let cfg = mg_asr_core::load_config_from(&cfg_path)
            .map(|(c, _)| c)
            .unwrap_or_default();
        let hooks = Arc::new(crate::shortcuts::DaemonShortcutHooks::with_runtime_handle(
            &cfg.shortcuts,
            cfg.general.push_to_talk,
            crate::shortcuts::ShortcutSessionEnv::from_env(),
            Some(Handle::current()),
        ));
        options.shortcut_hooks = Some(hooks.clone() as Arc<dyn crate::service::ShortcutHooks>);
        daemon_shortcut_hooks = Some(hooks);
    }
    let service = DaemonService::new(options);

    let builder = match bus_address {
        Some(addr) => zbus::connection::Builder::address(addr.as_str()),
        None => zbus::connection::Builder::session(),
    };
    let builder = match builder {
        Ok(b) => b,
        Err(err) => {
            let msg = format!("invalid session D-Bus address: {err}");
            send_ready(&ready_tx, Err(msg.clone()));
            return Err(msg);
        }
    };
    let conn = match builder.serve_at(OBJECT_PATH, MgAsrDbus::new(service.clone())) {
        Ok(b) => match b.build().await {
            Ok(conn) => conn,
            Err(err) => {
                let msg = format!("failed to connect to session D-Bus: {err}");
                send_ready(&ready_tx, Err(msg.clone()));
                return Err(msg);
            }
        },
        Err(err) => {
            let msg = format!("failed to register D-Bus object at {OBJECT_PATH}: {err}");
            send_ready(&ready_tx, Err(msg.clone()));
            return Err(msg);
        }
    };

    // Explicit DoNotQueue: never queue behind an existing owner. NameTaken exits 0.
    let name_reply = conn
        .request_name_with_flags(SERVICE_NAME, RequestNameFlags::DoNotQueue.into())
        .await;
    match name_reply {
        Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner) => {}
        Ok(_) | Err(zbus::Error::NameTaken) => {
            drop(conn);
            send_ready(&ready_tx, Ok(false));
            return Ok(DaemonExit::NameTaken);
        }
        Err(err) => {
            let msg = format!("failed to request D-Bus name {SERVICE_NAME}: {err}");
            drop(conn);
            send_ready(&ready_tx, Err(msg.clone()));
            return Err(msg);
        }
    }

    let emitter = match SignalEmitter::new(&conn, OBJECT_PATH) {
        Ok(em) => em,
        Err(err) => {
            let msg = format!("failed to create D-Bus signal emitter: {err}");
            service.shutdown();
            drop(conn);
            send_ready(&ready_tx, Err(msg.clone()));
            return Err(msg);
        }
    };

    // Emit an initial snapshot event so listeners can observe initial state, and
    // GetSnapshot always returns the current snapshot (including initial Idle).
    if let Ok(json) = serde_json::to_string(&RuntimeEvent::Snapshot(service.get_snapshot())) {
        let _ = emitter.event(&json).await;
    }

    let Some(mut event_rx) = service.take_event_receiver() else {
        service.shutdown();
        drop(conn);
        let msg = "daemon event receiver was already taken".to_owned();
        send_ready(&ready_tx, Err(msg.clone()));
        return Err(msg);
    };
    let forwarder = tokio::spawn(async move {
        while let Some(json) = event_rx.recv().await {
            if emitter.event(&json).await.is_err() {
                break;
            }
        }
    });

    // Non-blocking host-app registration on this same runtime; skipped entirely headless.
    if register_host_app {
        identity::spawn_host_app_registration_if_plausible(
            &Handle::current(),
            identity::DEFAULT_REGISTER_TIMEOUT,
        );
    }

    // Prewarm models/runtime off the D-Bus thread so Toggle is fast once ready.
    if prewarm {
        let warm_service = service.clone();
        let _ = std::thread::Builder::new()
            .name("mg-asr-engine-prewarm".to_owned())
            .spawn(move || {
                let _ = warm_service.ensure_runtime();
            });
    }

    let term_flag = Arc::new(AtomicBool::new(false));
    let mut sig_ids = Vec::new();
    if handle_signals {
        for sig in [SIGTERM, SIGINT] {
            if let Ok(id) = signal_hook::flag::register(sig, Arc::clone(&term_flag)) {
                sig_ids.push(id);
            }
        }
    }

    // Start global shortcut bridge after owning the D-Bus name (never on NameTaken
    // or before serving). Startup is non-blocking: bridge thread does all I/O.
    if let Some(hooks) = daemon_shortcut_hooks {
        hooks.start(service.clone());
    }

    send_ready(&ready_tx, Ok(true));

    let mut watchdog = Box::pin(bus_watchdog(conn.clone()));
    loop {
        tokio::select! {
            changed = stop_rx.changed() => {
                if changed.is_err() || *stop_rx.borrow() {
                    break;
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(100)) => {
                if term_flag.load(Ordering::SeqCst) {
                    break;
                }
            }
            _ = &mut watchdog => {
                break;
            }
        }
    }

    for id in sig_ids {
        signal_hook::low_level::unregister(id);
    }
    drop(watchdog);
    service.shutdown();
    forwarder.abort();
    let _ = conn.close().await;
    drop(service);

    Ok(DaemonExit::Stopped)
}
