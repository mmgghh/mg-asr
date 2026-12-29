//! Attached-mode `AppState` transitions driven through a simulated D-Bus `TuiClient`.
//!
//! R13: this test (like `mg-asr-tui`) only knows `mg-asr-core` contracts and
//! `mg-asr-tui` state types — no D-Bus or audio crates. `SimulatedDaemonClient`
//! mimics the `DbusClient` contract: snapshot pulls plus a per-subscriber broadcast
//! stream of `RuntimeEvent` values received over crossbeam channels.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, unbounded};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use mg_asr_core::{
    ClientError, DeliveryIntent, InputDevice, InputKind, InputSource, Language, RuntimeEvent,
    SessionPhase, SessionSnapshot, StartRequest, TuiClient,
};
use mg_asr_tui::{AppMode, AppState, StatusKind, TranscriptView};

const TRANSCRIPT_SENTINEL: &str = "SECRET_TRANSCRIPT_SENTINEL_5B71";
const TIMEOUT: Duration = Duration::from_secs(2);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn key(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)
}

fn ctrl_r() -> KeyEvent {
    KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)
}

fn listening_snapshot(lang: Language, partial: &str) -> SessionSnapshot {
    SessionSnapshot {
        phase: SessionPhase::Listening,
        language: Some(lang),
        input: Some(InputSource::Microphone { device: None }),
        partial_text: partial.to_owned(),
        ..SessionSnapshot::default()
    }
}

fn finished_snapshot(lang: Language, raw: &str, processed: &str) -> SessionSnapshot {
    SessionSnapshot {
        phase: SessionPhase::Finished,
        language: Some(lang),
        input: Some(InputSource::Microphone { device: None }),
        raw_text: raw.to_owned(),
        processed_text: processed.to_owned(),
        ..SessionSnapshot::default()
    }
}

/// Client simulating a daemon behind a JSON-like boundary: callers mutate daemon
/// state via the test harness methods; `TuiClient` methods issue commands that
/// broadcast runtime events to each subscriber's own crossbeam channel.
struct SimulatedDaemonClient {
    server_snapshot: Arc<Mutex<SessionSnapshot>>,
    subscribers: Arc<Mutex<Vec<Sender<RuntimeEvent>>>>,
    calls: Arc<Mutex<Vec<&'static str>>>,
    fail_start: Arc<Mutex<Option<String>>>,
}

impl SimulatedDaemonClient {
    fn new(initial: SessionSnapshot) -> Self {
        Self {
            server_snapshot: Arc::new(Mutex::new(initial)),
            subscribers: Arc::new(Mutex::new(Vec::new())),
            calls: Arc::new(Mutex::new(Vec::new())),
            fail_start: Arc::new(Mutex::new(None)),
        }
    }

    fn broadcast(&self, event: RuntimeEvent) {
        lock(&self.subscribers).retain(|tx| tx.send(event.clone()).is_ok());
    }

    fn set_and_broadcast_snapshot(&self, snap: SessionSnapshot) {
        *lock(&self.server_snapshot) = snap.clone();
        self.broadcast(RuntimeEvent::Snapshot(snap));
    }

    fn emit_finished(&self, snap: SessionSnapshot, delivery: DeliveryIntent) {
        let text = snap.processed_text.clone();
        *lock(&self.server_snapshot) = snap.clone();
        self.broadcast(RuntimeEvent::Snapshot(snap));
        self.broadcast(RuntimeEvent::Finished { text, delivery });
    }

    fn emit_error(&self, message: &str) {
        let mut snap = lock(&self.server_snapshot).clone();
        snap.phase = SessionPhase::Error;
        snap.error = Some(message.to_owned());
        *lock(&self.server_snapshot) = snap;
        self.broadcast(RuntimeEvent::Error(message.to_owned()));
    }

    fn calls(&self) -> Vec<&'static str> {
        lock(&self.calls).clone()
    }

    fn call_count(&self, name: &str) -> usize {
        self.calls().iter().filter(|c| **c == name).count()
    }
}

impl TuiClient for SimulatedDaemonClient {
    fn snapshot(&self) -> Result<SessionSnapshot, ClientError> {
        Ok(lock(&self.server_snapshot).clone())
    }

    fn start(&self, request: StartRequest) -> Result<(), ClientError> {
        lock(&self.calls).push("start");
        if let Some(msg) = lock(&self.fail_start).clone() {
            return Err(ClientError::Rejected(msg));
        }
        self.set_and_broadcast_snapshot(listening_snapshot(request.language, ""));
        Ok(())
    }

    fn stop(&self) -> Result<(), ClientError> {
        lock(&self.calls).push("stop");
        let next = SessionSnapshot {
            phase: SessionPhase::Finishing,
            ..lock(&self.server_snapshot).clone()
        };
        self.set_and_broadcast_snapshot(next);
        Ok(())
    }

    fn cancel(&self) -> Result<(), ClientError> {
        lock(&self.calls).push("cancel");
        self.set_and_broadcast_snapshot(SessionSnapshot::default());
        Ok(())
    }

    fn copy_last(&self) -> Result<(), ClientError> {
        lock(&self.calls).push("copy_last");
        Ok(())
    }

    fn list_inputs(&self) -> Result<Vec<InputDevice>, ClientError> {
        Ok(vec![InputDevice {
            id: "sim-mic".to_owned(),
            label: "Simulated Mic".to_owned(),
            kind: InputKind::Microphone,
            is_default: true,
        }])
    }

    fn subscribe(&self) -> Result<Receiver<RuntimeEvent>, ClientError> {
        // Per-subscriber broadcast: each subscriber gets its own fresh channel.
        let (tx, rx) = unbounded();
        lock(&self.subscribers).push(tx);
        Ok(rx)
    }
}

/// Drain all currently queued events from `rx` into `app` (bounded batch).
fn drain_events(app: &mut AppState, rx: &Receiver<RuntimeEvent>, client: &dyn TuiClient) -> usize {
    let mut count = 0;
    for _ in 0..64 {
        match rx.try_recv() {
            Ok(ev) => {
                app.apply_event(ev, client);
                count += 1;
            }
            Err(_) => break,
        }
    }
    count
}

fn recv_until(
    app: &mut AppState,
    rx: &Receiver<RuntimeEvent>,
    client: &dyn TuiClient,
    predicate: impl Fn(&AppState) -> bool,
) {
    let deadline = std::time::Instant::now() + TIMEOUT;
    while std::time::Instant::now() < deadline {
        if predicate(app) {
            return;
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(ev) => {
                app.apply_event(ev, client);
                drain_events(app, rx, client);
            }
            Err(_) => break,
        }
    }
    assert!(predicate(app), "condition not reached: {app:?}");
}

/// Simple local/embedded-style `TuiClient` driven by an external event stream for
/// transition parity comparison (its `subscribe` channel is fed directly).
struct LocalStreamClient {
    snapshot: Arc<Mutex<SessionSnapshot>>,
    rx: Receiver<RuntimeEvent>,
    tx: Sender<RuntimeEvent>,
}

impl LocalStreamClient {
    fn new() -> Self {
        let (tx, rx) = unbounded();
        Self {
            snapshot: Arc::new(Mutex::new(SessionSnapshot::default())),
            rx,
            tx,
        }
    }

    fn push_snapshot(&self, snap: SessionSnapshot) {
        *lock(&self.snapshot) = snap.clone();
        self.tx.send(RuntimeEvent::Snapshot(snap)).unwrap();
    }

    fn push_finished(&self, snap: SessionSnapshot) {
        let text = snap.processed_text.clone();
        *lock(&self.snapshot) = snap.clone();
        self.tx.send(RuntimeEvent::Snapshot(snap)).unwrap();
        self.tx
            .send(RuntimeEvent::Finished {
                text,
                delivery: DeliveryIntent::None,
            })
            .unwrap();
    }
}

impl TuiClient for LocalStreamClient {
    fn snapshot(&self) -> Result<SessionSnapshot, ClientError> {
        Ok(lock(&self.snapshot).clone())
    }
    fn start(&self, request: StartRequest) -> Result<(), ClientError> {
        self.push_snapshot(listening_snapshot(request.language, ""));
        Ok(())
    }
    fn stop(&self) -> Result<(), ClientError> {
        let next = SessionSnapshot {
            phase: SessionPhase::Finishing,
            ..lock(&self.snapshot).clone()
        };
        self.push_snapshot(next);
        Ok(())
    }
    fn cancel(&self) -> Result<(), ClientError> {
        self.push_snapshot(SessionSnapshot::default());
        Ok(())
    }
    fn copy_last(&self) -> Result<(), ClientError> {
        Ok(())
    }
    fn list_inputs(&self) -> Result<Vec<InputDevice>, ClientError> {
        Ok(Vec::new())
    }
    fn subscribe(&self) -> Result<Receiver<RuntimeEvent>, ClientError> {
        Ok(self.rx.clone())
    }
}

#[test]
fn dbus_client_subscribe_is_per_subscriber_broadcast() {
    let daemon = SimulatedDaemonClient::new(SessionSnapshot::default());
    let rx_a = daemon.subscribe().expect("subscribe a");
    let rx_b = daemon.subscribe().expect("subscribe b");

    daemon.set_and_broadcast_snapshot(listening_snapshot(Language::En, "partial"));

    // Both subscribers must observe the event independently (no competing clone).
    for rx in [&rx_a, &rx_b] {
        match rx.recv_timeout(TIMEOUT).expect("event received") {
            RuntimeEvent::Snapshot(snap) => assert_eq!(snap.partial_text, "partial"),
            other => panic!("expected snapshot event, got phase of {other:?}"),
        }
        assert!(
            rx.try_recv().is_err(),
            "each event delivered once per subscriber"
        );
    }
}

#[test]
fn snapshot_and_event_stream_drive_same_transitions_as_embedded() {
    let daemon = SimulatedDaemonClient::new(SessionSnapshot::default());
    let local = LocalStreamClient::new();

    let mut attached = AppState::with_client(&daemon, AppMode::Attached);
    let mut embedded = AppState::with_client(&local, AppMode::Embedded);
    attached.language = Language::Fa;
    embedded.language = Language::Fa;

    let attached_rx = daemon.subscribe().expect("attached subscribe");
    let local_rx = local.subscribe().expect("local subscribe");

    assert_eq!(attached.phase(), SessionPhase::Idle);
    assert_eq!(attached.phase(), embedded.phase());

    // 1. Start via Ctrl+R on both -> Listening snapshot arrives on both streams.
    attached.handle_key(ctrl_r(), &daemon);
    embedded.handle_key(ctrl_r(), &local);
    recv_until(&mut attached, &attached_rx, &daemon, |a| {
        a.phase() == SessionPhase::Listening
    });
    recv_until(&mut embedded, &local_rx, &local, |a| {
        a.phase() == SessionPhase::Listening
    });
    assert_eq!(attached.snapshot, embedded.snapshot);
    assert_eq!(attached.effective_language(), Language::Fa);

    // 2. Settings stay locked while listening on both.
    attached.handle_key(key('l'), &daemon);
    embedded.handle_key(key('l'), &local);
    assert_eq!(attached.status_kind, StatusKind::Locked);
    assert_eq!(embedded.status_kind, StatusKind::Locked);
    assert_eq!(attached.language, Language::Fa);

    // 3. Partial snapshot updates arrive over the channel.
    let partial_snap = listening_snapshot(Language::Fa, "جزئی");
    daemon.set_and_broadcast_snapshot(partial_snap.clone());
    local.push_snapshot(partial_snap);
    recv_until(&mut attached, &attached_rx, &daemon, |a| {
        a.snapshot.partial_text == "جزئی"
    });
    recv_until(&mut embedded, &local_rx, &local, |a| {
        a.snapshot.partial_text == "جزئی"
    });
    assert_eq!(attached.snapshot, embedded.snapshot);

    // 4. Stop via Ctrl+R -> Finishing, then Finished snapshot + Finished event.
    attached.handle_key(ctrl_r(), &daemon);
    embedded.handle_key(ctrl_r(), &local);
    recv_until(&mut attached, &attached_rx, &daemon, |a| {
        a.phase() == SessionPhase::Finishing
    });
    recv_until(&mut embedded, &local_rx, &local, |a| {
        a.phase() == SessionPhase::Finishing
    });
    assert_eq!(attached.phase(), embedded.phase());

    let fin = finished_snapshot(Language::Fa, "خام", "پردازش‌شده");
    daemon.emit_finished(fin.clone(), DeliveryIntent::None);
    local.push_finished(fin);
    recv_until(&mut attached, &attached_rx, &daemon, |a| {
        a.phase() == SessionPhase::Finished
    });
    recv_until(&mut embedded, &local_rx, &local, |a| {
        a.phase() == SessionPhase::Finished
    });
    assert_eq!(attached.snapshot, embedded.snapshot);
    assert!(attached.action_availability().save);
    assert!(attached.action_availability().copy);

    // 5. Raw/Processed Tab toggle works identically.
    attached.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &daemon);
    embedded.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &local);
    assert_eq!(attached.view, TranscriptView::Raw);
    assert_eq!(attached.view, embedded.view);
    assert_eq!(attached.selected_view_text(), embedded.selected_view_text());

    // 6. Discard with `d` cancels daemon session and resets to Idle on both.
    attached.handle_key(key('d'), &daemon);
    embedded.handle_key(key('d'), &local);
    assert_eq!(daemon.call_count("cancel"), 1);
    assert_eq!(attached.phase(), SessionPhase::Idle);
    assert_eq!(embedded.phase(), SessionPhase::Idle);
    assert!(attached.snapshot.raw_text.is_empty());
    assert!(attached.snapshot.processed_text.is_empty());
}

#[test]
fn attached_q_and_ctrl_c_detach_without_cancelling_but_d_cancels() {
    let sentinel_raw = format!("raw {TRANSCRIPT_SENTINEL}");
    let listening = SessionSnapshot {
        phase: SessionPhase::Listening,
        language: Some(Language::En),
        raw_text: sentinel_raw,
        ..SessionSnapshot::default()
    };

    // `q` in Attached mode only detaches.
    let daemon_q = SimulatedDaemonClient::new(listening.clone());
    let mut app_q = AppState::with_client(&daemon_q, AppMode::Attached);
    app_q.handle_key(key('q'), &daemon_q);
    assert!(app_q.should_quit, "q must quit/detach attached TUI");
    assert_eq!(
        daemon_q.call_count("cancel"),
        0,
        "q must not cancel daemon dictation"
    );
    assert_eq!(
        daemon_q.call_count("stop"),
        0,
        "q must not stop daemon dictation"
    );
    assert_eq!(
        daemon_q.snapshot().unwrap().phase,
        SessionPhase::Listening,
        "daemon session keeps listening after attached TUI quits"
    );

    // Ctrl+C in Attached mode also only detaches.
    let daemon_ctrl_c = SimulatedDaemonClient::new(listening.clone());
    let mut app_ctrl_c = AppState::with_client(&daemon_ctrl_c, AppMode::Attached);
    app_ctrl_c.handle_key(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        &daemon_ctrl_c,
    );
    assert!(app_ctrl_c.should_quit);
    assert_eq!(daemon_ctrl_c.call_count("cancel"), 0);

    // `d` discards/cancels without quitting the TUI.
    let daemon_d = SimulatedDaemonClient::new(listening.clone());
    let mut app_d = AppState::with_client(&daemon_d, AppMode::Attached);
    app_d.handle_key(key('d'), &daemon_d);
    assert!(!app_d.should_quit, "d discards session, not the TUI");
    assert_eq!(
        daemon_d.call_count("cancel"),
        1,
        "d must cancel active dictation"
    );
    assert_eq!(app_d.phase(), SessionPhase::Idle);

    // Embedded contrast: `q` cancels active session before quitting.
    let local = LocalStreamClient::new();
    local.push_snapshot(listening);
    let _ = local.rx.try_recv();
    let mut embedded = AppState::with_client(&local, AppMode::Embedded);
    assert_eq!(embedded.phase(), SessionPhase::Listening);
    embedded.handle_key(key('q'), &local);
    assert!(embedded.should_quit);
    assert_eq!(
        local.snapshot().unwrap().phase,
        SessionPhase::Idle,
        "embedded q cancels the local session before quitting"
    );
}

#[test]
fn attached_events_and_errors_never_expose_transcript_in_debug_or_status() {
    let daemon = SimulatedDaemonClient::new(finished_snapshot(
        Language::En,
        &format!("raw {TRANSCRIPT_SENTINEL}"),
        &format!("processed {TRANSCRIPT_SENTINEL}"),
    ));
    let mut app = AppState::with_client(&daemon, AppMode::Attached);
    let rx = daemon.subscribe().expect("subscribe");

    daemon.emit_error("capture device disconnected (non-transcript)");
    recv_until(&mut app, &rx, &daemon, |a| {
        a.status_kind == StatusKind::Error
    });
    assert!(!format!("{app:?}").contains(TRANSCRIPT_SENTINEL));

    // Rejected start surfaces a non-transcript status without clobbering text into logs.
    *lock(&daemon.fail_start) = Some("session busy or finishing".to_owned());
    app.handle_key(key('d'), &daemon);
    app.handle_key(ctrl_r(), &daemon);
    assert_eq!(app.status_kind, StatusKind::Error);
    assert!(
        !app.status_message
            .as_deref()
            .unwrap_or("")
            .contains(TRANSCRIPT_SENTINEL)
    );
    assert!(!format!("{app:?}").contains(TRANSCRIPT_SENTINEL));
    assert!(!format!("{:?}", daemon.calls()).contains(TRANSCRIPT_SENTINEL));
}
