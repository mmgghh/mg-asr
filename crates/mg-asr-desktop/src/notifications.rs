//! Text-free desktop notifications and fixed state/outcome builders.
//!
//! Privacy invariants:
//! - Notification bodies and titles are compile-time fixed strings (`&'static str`
//!   selected only from state/outcome enums) — transcript text and error details
//!   are never accepted by the outcome builders and never interpolated.
//! - `DesktopNotifier::notify_delivery` uses a bounded `try_send` onto a dedicated
//!   worker thread, so event/delivery threads never block on notification D-Bus I/O.
//! - All notification backend errors/timeouts are silently ignored and never
//!   logged to stdout or stderr.

use std::collections::HashMap;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, bounded, select_biased};
use mg_asr_core::{DeliveryIntent, Language, SessionPhase};
use zbus::zvariant::OwnedValue;

use crate::delivery::{DeliveryNotice, DeliveryNotifier, DeliveryOutcome};

/// Fixed notification summary/title for every notification.
pub const NOTIFICATION_TITLE: &str = "mg-asr";

const NOTIFY_SERVICE: &str = "org.freedesktop.Notifications";
const NOTIFY_PATH: &str = "/org/freedesktop/Notifications";
const NOTIFY_IFACE: &str = "org.freedesktop.Notifications";
const NOTIFY_TIMEOUT: Duration = Duration::from_secs(1);
const QUEUE_CAPACITY: usize = 32;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Construct a notification from a compile-time fixed body string.
fn notice(body: &'static str, is_error: bool) -> DeliveryNotice {
    DeliveryNotice {
        title: NOTIFICATION_TITLE.to_owned(),
        body: body.to_owned(),
        is_error,
    }
}

/// State: dictation started (`Listening (English)` / `Listening (Persian)`).
pub fn listening(language: Language) -> DeliveryNotice {
    match language {
        Language::En => notice("Listening (English)", false),
        Language::Fa => notice("Listening (Persian)", false),
    }
}

/// State: dictation stopped without an error.
pub fn stopped() -> DeliveryNotice {
    notice("Stopped", false)
}

/// Outcome: transcript copied to clipboard; user pastes with Ctrl+V.
pub fn copied() -> DeliveryNotice {
    notice("Copied — press Ctrl+V to paste", false)
}

/// Outcome: auto-paste sent text to the focused window.
pub fn pasted() -> DeliveryNotice {
    notice("Pasted", false)
}

/// Outcome: auto-paste failed or is unavailable; clipboard copy is kept.
pub fn copied_paste_failed() -> DeliveryNotice {
    notice("Copied — press Ctrl+V to paste", false)
}

/// Outcome: clipboard copy failed (no detail strings included).
pub fn copy_failed() -> DeliveryNotice {
    notice("Copy failed", true)
}

/// State: recognition/post-processing session failed.
pub fn transcription_failed() -> DeliveryNotice {
    notice("Transcription failed", true)
}

/// Fixed notification for a [`DeliveryOutcome`]. Detail strings inside failure
/// variants are deliberately ignored so backend messages can never leak text.
pub fn for_delivery_outcome(outcome: &DeliveryOutcome) -> DeliveryNotice {
    match outcome {
        DeliveryOutcome::Copied => copied(),
        DeliveryOutcome::CopiedAndPasted => pasted(),
        DeliveryOutcome::CopiedPasteFailed(_) => copied_paste_failed(),
        DeliveryOutcome::CopyFailed(_) => copy_failed(),
    }
}

/// Fixed state notification for a daemon phase transition, or `None` when no
/// state notice should be shown.
///
/// - Scoped to delivery-enabled (shortcut/CLI-driven) sessions: TUI sessions pass
///   `DeliveryIntent::None` and already display live state on screen, so they get
///   no `Listening`/`Stopped` desktop notifications (no TUI spam).
/// - `listening(...)` fires only on entry into `Listening` (`prev != next` guard),
///   never on repeated `Listening` snapshots.
/// - `stopped()` fires on clean stop (`Listening -> Finishing`) or cancel of an
///   active dictation (`Listening -> Idle` or `Finishing -> Idle`). It never fires
///   on `Finishing -> Finished` (delivery outcome notice covers completion) or on
///   `Error` transitions (handled by `transcription_failed()`).
pub fn for_state_transition(
    prev: SessionPhase,
    next: SessionPhase,
    language: Option<Language>,
    delivery: DeliveryIntent,
) -> Option<DeliveryNotice> {
    if prev == next || delivery == DeliveryIntent::None {
        return None;
    }
    match (prev, next) {
        (_, SessionPhase::Listening) => Some(listening(language.unwrap_or(Language::En))),
        (SessionPhase::Listening, SessionPhase::Finishing)
        | (SessionPhase::Listening, SessionPhase::Idle)
        | (SessionPhase::Finishing, SessionPhase::Idle) => Some(stopped()),
        _ => None,
    }
}

/// Pluggable sink for showing a text-free notification (used by tests to inject
/// failures or inspect deliveries, and by the default zbus desktop backend).
pub trait NotificationSink: Send + Sync {
    /// Show a notification. Errors are ignored by [`DesktopNotifier`].
    fn show(&self, notice: &DeliveryNotice) -> Result<(), String>;
}

/// Default `org.freedesktop.Notifications` backend via zbus over the session bus.
///
/// Connects lazily on the notifier worker thread (never blocks callers), bounds
/// every D-Bus call with a short method timeout, and caches the connection until
/// a call fails (then reconnects on the next notification). Never touches a
/// graphical display server directly, so headless sessions simply fail and ignore.
struct ZbusNotificationSink {
    conn: Mutex<Option<zbus::blocking::Connection>>,
}

impl ZbusNotificationSink {
    fn new() -> Self {
        Self {
            conn: Mutex::new(None),
        }
    }

    fn call_notify(&self, notice: &DeliveryNotice) -> Result<(), String> {
        let mut guard = lock(&self.conn);
        if guard.is_none() {
            let built = zbus::blocking::connection::Builder::session()
                .map_err(|err| format!("session bus address unavailable: {err}"))?
                .method_timeout(NOTIFY_TIMEOUT)
                .build()
                .map_err(|err| format!("session bus connect failed: {err}"))?;
            *guard = Some(built);
        }
        let conn = guard.as_ref().expect("connection just initialized");
        // Only deliver to a notification service that is ALREADY running on the
        // session bus. Never trigger D-Bus auto-activation (avoids spawning a
        // notification daemon on private test buses or headless sessions).
        let owner_check = (|| -> zbus::Result<bool> {
            let bus_proxy = zbus::blocking::Proxy::new(
                conn,
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
            )?;
            bus_proxy.call("NameHasOwner", &(NOTIFY_SERVICE,))
        })();
        match owner_check {
            Ok(true) => {}
            Ok(false) => return Ok(()),
            Err(err) => {
                *guard = None;
                return Err(format!("NameHasOwner failed: {err}"));
            }
        }

        let result = (|| -> zbus::Result<u32> {
            let proxy =
                zbus::blocking::Proxy::new(conn, NOTIFY_SERVICE, NOTIFY_PATH, NOTIFY_IFACE)?;
            let hints: HashMap<String, OwnedValue> = HashMap::new();
            let args = (
                NOTIFICATION_TITLE,
                0u32,
                "",
                notice.title.as_str(),
                notice.body.as_str(),
                Vec::<String>::new(),
                hints,
                -1i32,
            );
            proxy.call("Notify", &args)
        })();
        match result {
            Ok(_) => Ok(()),
            Err(err) => {
                // Drop cached connection so a restarted daemon/bus can be picked up next time.
                *guard = None;
                Err(format!("Notify failed: {err}"))
            }
        }
    }
}

impl NotificationSink for ZbusNotificationSink {
    fn show(&self, notice: &DeliveryNotice) -> Result<(), String> {
        self.call_notify(notice)
    }
}

struct NotifierWorker {
    tx: Sender<DeliveryNotice>,
    stop_tx: crossbeam_channel::Sender<()>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for NotifierWorker {
    fn drop(&mut self) {
        let _ = self.stop_tx.try_send(());
        if let Some(join) = lock(&self.join).take() {
            let _ = join.join();
        }
    }
}

/// Asynchronous, failure-ignoring desktop notifier implementing `DeliveryNotifier`.
///
/// All notification work runs on one dedicated worker thread per `DesktopNotifier`
/// (shared across clones). `notify_delivery` is a non-blocking bounded `try_send`.
pub struct DesktopNotifier {
    worker: Arc<NotifierWorker>,
}

impl fmt::Debug for DesktopNotifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DesktopNotifier").finish_non_exhaustive()
    }
}

impl Clone for DesktopNotifier {
    fn clone(&self) -> Self {
        Self {
            worker: Arc::clone(&self.worker),
        }
    }
}

impl DesktopNotifier {
    /// Construct a desktop notifier using the system `org.freedesktop.Notifications`
    /// D-Bus service via zbus (no `notify-rust` subprocesses or libraries).
    pub fn system() -> Self {
        Self::with_sink(Arc::new(ZbusNotificationSink::new()))
    }

    /// Construct a desktop notifier with a custom `NotificationSink` (tests/DI).
    pub fn with_sink(sink: Arc<dyn NotificationSink>) -> Self {
        let (tx, rx) = bounded::<DeliveryNotice>(QUEUE_CAPACITY);
        let (stop_tx, stop_rx) = bounded::<()>(1);
        let join = std::thread::Builder::new()
            .name("mg-asr-notifier".to_owned())
            .spawn(move || worker_loop(&rx, &stop_rx, sink.as_ref()))
            .ok();

        Self {
            worker: Arc::new(NotifierWorker {
                tx,
                stop_tx,
                join: Mutex::new(join),
            }),
        }
    }

    /// Non-blocking fire-and-forget convenience wrapper for `notify_delivery`.
    pub fn notify(&self, notice: &DeliveryNotice) {
        self.notify_delivery(notice);
    }
}

impl DeliveryNotifier for DesktopNotifier {
    fn notify_delivery(&self, notice: &DeliveryNotice) {
        // Non-blocking bounded send: full queue simply drops the notification.
        let _ = self.worker.tx.try_send(notice.clone());
    }
}

fn worker_loop(rx: &Receiver<DeliveryNotice>, stop_rx: &Receiver<()>, sink: &dyn NotificationSink) {
    loop {
        select_biased! {
            recv(stop_rx) -> _ => break,
            recv(rx) -> msg => {
                let Ok(notice) = msg else { break };
                // Errors and even a buggy custom sink panic never escape the worker
                // thread and are never logged (no transcript/error output).
                let _ = catch_unwind(AssertUnwindSafe(|| sink.show(&notice)));
            }
        }
    }
}
