//! D-Bus `TuiClient` implementation over service `org.mgasr.MgAsr`.
//!
//! - Sync `TuiClient` methods call `MgAsr1` methods through a blocking zbus
//!   connection with a bounded method timeout and map failures to `ClientError`
//!   without ever including transcript payloads in errors.
//! - `subscribe` creates a fresh crossbeam channel and a dedicated background
//!   listener task per subscriber (per-subscriber broadcast, never a shared
//!   crossbeam clone of competing consumers). It subscribes to `Event` signals
//!   before fetching an initial snapshot (with short retry), then forwards every
//!   parseable `RuntimeEvent` JSON payload. Dropping `DbusClient` stops and joins
//!   all listener tasks without sending `Cancel`, `Stop`, or shutdown to the daemon.

use std::fmt;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, unbounded};
use futures_util::StreamExt;
use mg_asr_core::{
    ClientError, InputDevice, RuntimeEvent, SessionSnapshot, StartRequest, TuiClient,
};
use tokio::sync::watch;

use crate::dbus::{
    MgAsr1Proxy, MgAsr1ProxyBlocking, OBJECT_PATH, SERVICE_NAME, method_error_message,
};

/// Operational method timeout (12 s) for all `DbusClient` connections created via
/// `connect()`/`connect_address()` (and the production CLI/TUI path). It exceeds
/// the session runtime's internal command-acknowledgement timeout (10 s, private
/// to `mg-asr-session`) so server replies arrive before client `NoReply` timeouts.
pub const OPERATIONAL_METHOD_TIMEOUT: Duration = Duration::from_secs(12);
/// Short timeout used for `subscribe` background setup steps.
const SIGNAL_SETUP_TIMEOUT: Duration = Duration::from_secs(3);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct SubscriptionHandle {
    stop: watch::Sender<bool>,
    join: JoinHandle<()>,
}

struct DbusClientInner {
    conn: zbus::blocking::Connection,
    bus_address: Option<String>,
    subscriptions: Mutex<Vec<SubscriptionHandle>>,
}

impl Drop for DbusClientInner {
    fn drop(&mut self) {
        let handles = match self.subscriptions.get_mut() {
            Ok(list) => std::mem::take(list),
            Err(poisoned) => std::mem::take(poisoned.into_inner()),
        };
        for handle in &handles {
            let _ = handle.stop.send(true);
        }
        for handle in handles {
            let _ = handle.join.join();
        }
        // Never call Stop/Cancel/shutdown on the daemon here: detaching must leave it running.
    }
}

/// `TuiClient` backed by a running `mg-asr` daemon over D-Bus.
pub struct DbusClient {
    inner: DbusClientInner,
}

impl fmt::Debug for DbusClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DbusClient")
            .field("service", &SERVICE_NAME)
            .field("object_path", &OBJECT_PATH)
            .field("bus_address_explicit", &self.inner.bus_address.is_some())
            .finish()
    }
}

impl DbusClient {
    /// Connect to the session bus from the environment (`DBUS_SESSION_BUS_ADDRESS`
    /// or `$XDG_RUNTIME_DIR/bus`). Does not require the daemon name to be owned yet.
    pub fn connect() -> Result<Self, ClientError> {
        Self::connect_builder(
            zbus::blocking::connection::Builder::session()
                .map_err(|err| ClientError::Transport(sanitize_client_message(&err.to_string())))?,
            None,
        )
    }

    /// Connect to an explicit D-Bus address (tests / private buses).
    pub fn connect_address(address: &str) -> Result<Self, ClientError> {
        Self::connect_builder(
            zbus::blocking::connection::Builder::address(address)
                .map_err(|err| ClientError::Transport(sanitize_client_message(&err.to_string())))?,
            Some(address.to_owned()),
        )
    }

    fn connect_builder(
        builder: zbus::blocking::connection::Builder,
        bus_address: Option<String>,
    ) -> Result<Self, ClientError> {
        let conn = builder
            .method_timeout(OPERATIONAL_METHOD_TIMEOUT)
            .build()
            .map_err(|err| {
                ClientError::Unavailable(format!(
                    "cannot connect to session D-Bus: {}",
                    sanitize_client_message(&err.to_string())
                ))
            })?;
        Ok(Self::from_connection_with_address(conn, bus_address))
    }

    /// Wrap an already-established blocking zbus connection, keeping that
    /// connection's method timeout (session bus used for `subscribe` listener
    /// connections unless `bus_address` is also provided). Prefer `connect()` or
    /// `connect_address()` for the standard 12 s operational timeout.
    pub fn from_connection(conn: zbus::blocking::Connection) -> Self {
        Self::from_connection_with_address(conn, None)
    }

    /// Wrap an existing blocking connection and explicit address for signal listeners.
    pub fn from_connection_with_address(
        conn: zbus::blocking::Connection,
        bus_address: Option<String>,
    ) -> Self {
        Self {
            inner: DbusClientInner {
                conn,
                bus_address,
                subscriptions: Mutex::new(Vec::new()),
            },
        }
    }

    fn proxy(&self) -> Result<MgAsr1ProxyBlocking<'_>, ClientError> {
        MgAsr1ProxyBlocking::new(&self.inner.conn).map_err(|err| map_dbus_error(&err))
    }

    /// Call daemon `Toggle` (`"en"`, `"fa"`, or `""` for last-used language).
    pub fn toggle(&self, language: &str) -> Result<(), ClientError> {
        self.proxy()?
            .toggle(language)
            .map_err(|err| map_dbus_error(&err))
    }

    /// Fetch daemon `Doctor` JSON string (text-free capability report).
    pub fn doctor(&self) -> Result<String, ClientError> {
        self.proxy()?.doctor().map_err(|err| map_dbus_error(&err))
    }

    /// Underlying blocking connection reference.
    pub fn connection(&self) -> &zbus::blocking::Connection {
        &self.inner.conn
    }
}

impl TuiClient for DbusClient {
    fn snapshot(&self) -> Result<SessionSnapshot, ClientError> {
        let json = self
            .proxy()?
            .get_snapshot()
            .map_err(|err| map_dbus_error(&err))?;
        // Never include raw `json` in parse errors: snapshots contain transcript text.
        serde_json::from_str::<SessionSnapshot>(&json).map_err(|_| {
            ClientError::Transport("daemon returned malformed SessionSnapshot JSON".to_owned())
        })
    }

    fn start(&self, request: StartRequest) -> Result<(), ClientError> {
        let json = serde_json::to_string(&request).map_err(|_| {
            ClientError::Transport("failed to serialize StartRequest JSON".to_owned())
        })?;
        self.proxy()?
            .start(&json)
            .map_err(|err| map_dbus_error(&err))
    }

    fn stop(&self) -> Result<(), ClientError> {
        self.proxy()?.stop().map_err(|err| map_dbus_error(&err))
    }

    fn cancel(&self) -> Result<(), ClientError> {
        self.proxy()?.cancel().map_err(|err| map_dbus_error(&err))
    }

    fn copy_last(&self) -> Result<(), ClientError> {
        self.proxy()?
            .copy_last()
            .map_err(|err| map_dbus_error(&err))
    }

    fn list_inputs(&self) -> Result<Vec<InputDevice>, ClientError> {
        let json = self
            .proxy()?
            .list_inputs()
            .map_err(|err| map_dbus_error(&err))?;
        serde_json::from_str::<Vec<InputDevice>>(&json).map_err(|_| {
            ClientError::Transport("daemon returned malformed ListInputs JSON".to_owned())
        })
    }

    fn subscribe(&self) -> Result<Receiver<RuntimeEvent>, ClientError> {
        let (tx, rx) = unbounded::<RuntimeEvent>();
        let (stop_tx, stop_rx) = watch::channel(false);
        let bus_address = self.inner.bus_address.clone();

        let join = std::thread::Builder::new()
            .name("mg-asr-dbus-events".to_owned())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build();
                let Ok(rt) = rt else { return };
                rt.block_on(subscriber_main(bus_address, stop_rx, tx));
            })
            .map_err(|err| {
                ClientError::Transport(format!(
                    "failed to spawn D-Bus event listener thread: {err}"
                ))
            })?;

        lock(&self.inner.subscriptions).push(SubscriptionHandle {
            stop: stop_tx,
            join,
        });
        Ok(rx)
    }
}

async fn connect_async(bus_address: Option<&str>) -> Result<zbus::Connection, String> {
    let builder = match bus_address {
        Some(addr) => zbus::connection::Builder::address(addr).map_err(|err| err.to_string())?,
        None => zbus::connection::Builder::session().map_err(|err| err.to_string())?,
    };
    let future = builder.method_timeout(OPERATIONAL_METHOD_TIMEOUT).build();
    tokio::time::timeout(SIGNAL_SETUP_TIMEOUT, future)
        .await
        .map_err(|_| "timed out connecting to session D-Bus".to_owned())?
        .map_err(|err| format!("failed to connect to session D-Bus: {err}"))
}

async fn subscriber_main(
    bus_address: Option<String>,
    mut stop_rx: watch::Receiver<bool>,
    tx: Sender<RuntimeEvent>,
) {
    // Short retry on initial connection (daemon may still be starting its bus object).
    let mut conn = None;
    for attempt in 0..4u32 {
        if *stop_rx.borrow() {
            return;
        }
        match connect_async(bus_address.as_deref()).await {
            Ok(c) => {
                conn = Some(c);
                break;
            }
            Err(_) => {
                if attempt < 3 {
                    tokio::time::sleep(Duration::from_millis(75)).await;
                }
            }
        }
    }
    let Some(conn) = conn else { return };

    let setup = async {
        let proxy = MgAsr1Proxy::new(&conn).await?;
        // Subscribe to signals BEFORE GetSnapshot so no transition is missed.
        let events = proxy.receive_event().await?;
        Ok::<_, zbus::Error>((proxy, events))
    };
    let Ok(Ok((proxy, mut events))) = tokio::time::timeout(SIGNAL_SETUP_TIMEOUT, setup).await
    else {
        let _ = conn.close().await;
        return;
    };

    // Initial snapshot handling with short retry (best-effort; live events still flow on failure).
    for attempt in 0..3u32 {
        if *stop_rx.borrow() {
            let _ = conn.close().await;
            return;
        }
        if let Ok(Ok(json)) =
            tokio::time::timeout(Duration::from_secs(2), proxy.get_snapshot()).await
            && let Ok(snap) = serde_json::from_str::<SessionSnapshot>(&json)
        {
            if tx.send(RuntimeEvent::Snapshot(snap)).is_err() {
                let _ = conn.close().await;
                return;
            }
            break;
        }
        if attempt < 2 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    loop {
        tokio::select! {
            biased;
            _ = stop_rx.changed() => {
                // Explicit stop or stop sender dropped (`DbusClient` dropped).
                break;
            }
            item = events.next() => {
                let Some(signal) = item else { break };
                if let Ok(args) = signal.args() {
                    let payload: &str = args.payload();
                    if let Ok(event) = serde_json::from_str::<RuntimeEvent>(payload)
                        && tx.send(event).is_err()
                    {
                        // Subscriber dropped its Receiver: stop this listener cleanly.
                        break;
                    }
                }
            }
        }
    }

    let _ = conn.close().await;
}

/// Extract a non-transcript D-Bus error message via `method_error_message` and map
/// to `ClientError::{Unavailable, Rejected, Transport}`.
pub fn map_dbus_error(err: &zbus::Error) -> ClientError {
    let raw = method_error_message(err);
    let msg = sanitize_client_message(&raw);
    if let zbus::Error::MethodError(name, _, _) = err {
        let name_str = name.to_string();
        return match name_str.as_str() {
            "org.freedesktop.DBus.Error.ServiceUnknown"
            | "org.freedesktop.DBus.Error.NameHasNoOwner"
            | "org.freedesktop.DBus.Error.StartServiceByName" => ClientError::Unavailable(msg),
            "org.freedesktop.DBus.Error.Failed" => classify_service_failure(msg),
            _ => ClientError::Transport(msg),
        };
    }
    if matches!(err, zbus::Error::InterfaceNotFound) {
        return ClientError::Unavailable(
            "daemon interface org.mgasr.MgAsr1 is not available on the session bus".to_owned(),
        );
    }
    ClientError::Transport(msg)
}

fn classify_service_failure(msg: String) -> ClientError {
    let lower = msg.to_lowercase();
    if lower.contains("channel closed") || lower.contains("did not respond in time") {
        return ClientError::Transport(msg);
    }
    if lower.contains("already active")
        || lower.contains("still finishing")
        || lower.contains("cannot toggle")
        || lower.contains("invalid ")
        || lower.contains("no finished transcript")
    {
        return ClientError::Rejected(msg);
    }
    if lower.contains("unavailable")
        || lower.contains("not available")
        || lower.contains("capture")
        || lower.contains("model")
        || lower.contains("clipboard")
        || lower.contains("asr backend")
        || lower.contains("asr engine")
        || lower.contains("shutting down")
    {
        return ClientError::Unavailable(msg);
    }
    ClientError::Rejected(msg)
}

fn sanitize_client_message(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let joined = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let capped: String = joined.chars().take(240).collect();
    if capped.is_empty() {
        "D-Bus request failed".to_owned()
    } else {
        capped
    }
}
