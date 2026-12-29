//! Notification builder, text-free delivery, failure-isolation, and desktop D-Bus
//! notification backend tests.

use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use mg_asr_core::{ClipboardSink, DeliveryIntent, Language, SessionPhase};
use mg_asr_desktop::delivery::{
    DeliveryManager, DeliveryManagerHooks, DeliveryNotice, DeliveryNotifier, DeliveryOutcome,
    PasteBackend, PasteError,
};
use mg_asr_desktop::notifications::{
    DesktopNotifier, NOTIFICATION_TITLE, NotificationSink, copied, copied_paste_failed,
    copy_failed, for_delivery_outcome, for_state_transition, listening, pasted, stopped,
    transcription_failed,
};
use mg_asr_desktop::service::{DaemonOptions, DaemonService, DeliveryHooks};

const TRANSCRIPT_SENTINEL: &str = "NOTIF_TRANSCRIPT_SENTINEL_7D42";
const SECRET_SENTINEL: &str = "sk-SECRET-NOTIFICATION-SENTINEL-91F0";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct FakeClipboard {
    copied: Mutex<Vec<String>>,
    error: Mutex<Option<String>>,
}

impl FakeClipboard {
    fn new() -> Self {
        Self {
            copied: Mutex::new(Vec::new()),
            error: Mutex::new(None),
        }
    }
}

impl ClipboardSink for FakeClipboard {
    fn copy(&self, text: &str) -> Result<(), String> {
        if let Some(err) = lock(&self.error).as_ref() {
            return Err(err.clone());
        }
        lock(&self.copied).push(text.to_owned());
        Ok(())
    }
}

#[derive(Default)]
struct RecordingSink {
    shown: Mutex<Vec<DeliveryNotice>>,
}

impl NotificationSink for RecordingSink {
    fn show(&self, notice: &DeliveryNotice) -> Result<(), String> {
        lock(&self.shown).push(notice.clone());
        Ok(())
    }
}

#[derive(Default)]
struct RecordingNotifier {
    notices: Mutex<Vec<DeliveryNotice>>,
}

impl DeliveryNotifier for RecordingNotifier {
    fn notify_delivery(&self, notice: &DeliveryNotice) {
        lock(&self.notices).push(notice.clone());
    }
}

struct OkPaste;

impl PasteBackend for OkPaste {
    fn paste(&mut self) -> Result<(), PasteError> {
        Ok(())
    }

    fn name(&self) -> &str {
        "fake-paste"
    }
}

#[test]
fn builders_emit_exact_fixed_state_and_outcome_strings() {
    assert_eq!(NOTIFICATION_TITLE, "mg-asr");

    let en = listening(Language::En);
    assert_eq!(en.title, "mg-asr");
    assert_eq!(en.body, "Listening (English)");
    assert!(!en.is_error);

    let fa = listening(Language::Fa);
    assert_eq!(fa.body, "Listening (Persian)");
    assert_eq!(copied().body, "Copied — press Ctrl+V to paste");
    assert!(!copied().is_error);
    assert_eq!(pasted().body, "Pasted");
    assert!(!pasted().is_error);
    assert_eq!(transcription_failed().body, "Transcription failed");
    assert!(transcription_failed().is_error);
    assert_eq!(stopped().body, "Stopped");
    assert!(!stopped().is_error);
    assert!(!copy_failed().body.is_empty());
    assert!(copy_failed().is_error);

    assert_eq!(for_delivery_outcome(&DeliveryOutcome::Copied), copied());
    assert_eq!(
        for_delivery_outcome(&DeliveryOutcome::CopiedAndPasted),
        pasted()
    );
    assert_eq!(
        for_delivery_outcome(&DeliveryOutcome::CopiedPasteFailed("detail".to_owned())),
        copied_paste_failed()
    );
    assert_eq!(
        for_delivery_outcome(&DeliveryOutcome::CopyFailed("detail".to_owned())),
        copy_failed()
    );
}

#[test]
fn outcome_details_and_sentinels_never_enter_notification_strings() {
    let poison = format!("helper echoed {TRANSCRIPT_SENTINEL} with key {SECRET_SENTINEL}");
    let outcomes = [
        DeliveryOutcome::Copied,
        DeliveryOutcome::CopiedAndPasted,
        DeliveryOutcome::CopiedPasteFailed(poison.clone()),
        DeliveryOutcome::CopyFailed(poison),
    ];
    for outcome in &outcomes {
        let notice = for_delivery_outcome(outcome);
        assert_eq!(notice.title, NOTIFICATION_TITLE);
        for bad in [
            TRANSCRIPT_SENTINEL,
            SECRET_SENTINEL,
            "helper echoed",
            "with key",
        ] {
            assert!(
                !notice.body.contains(bad),
                "body leaked {bad}: {}",
                notice.body
            );
            assert!(!notice.title.contains(bad));
        }
    }

    // End-to-end delivery hooks with hostile error strings and transcript text.
    let clipboard = Arc::new(FakeClipboard::new());
    let paste: Box<dyn PasteBackend> = Box::new(OkPaste);
    let manager = DeliveryManager::new(clipboard.clone(), Some(paste));
    let hooks = DeliveryManagerHooks::new(manager);
    let recorder = Arc::new(RecordingNotifier::default());
    hooks.set_delivery_notifier(recorder.clone());

    hooks.on_finished(TRANSCRIPT_SENTINEL, DeliveryIntent::Clipboard);
    hooks.on_finished(TRANSCRIPT_SENTINEL, DeliveryIntent::None);
    assert_eq!(
        lock(&recorder.notices).len(),
        1,
        "DeliveryIntent::None never sends a delivery notification"
    );

    // Force paste failure via intent after removing paste backend.
    let no_paste_hooks =
        DeliveryManagerHooks::new(DeliveryManager::clipboard_only(clipboard.clone()));
    no_paste_hooks.set_delivery_notifier(recorder.clone());
    no_paste_hooks.on_finished(TRANSCRIPT_SENTINEL, DeliveryIntent::ClipboardAndPaste);

    // Force copy failure whose error string echoes the transcript + secret.
    *lock(&clipboard.error) = Some(format!(
        "xclip failed copying {TRANSCRIPT_SENTINEL} ({SECRET_SENTINEL})"
    ));
    hooks.on_finished(TRANSCRIPT_SENTINEL, DeliveryIntent::Clipboard);

    let notices = lock(&recorder.notices);
    assert_eq!(notices.len(), 3);
    assert_eq!(notices[0].body, copied().body);
    assert_eq!(notices[1].body, copied_paste_failed().body);
    assert_eq!(notices[2].body, copy_failed().body);
    for n in notices.iter() {
        assert!(!n.title.contains(TRANSCRIPT_SENTINEL) && !n.body.contains(TRANSCRIPT_SENTINEL));
        assert!(!n.title.contains(SECRET_SENTINEL) && !n.body.contains(SECRET_SENTINEL));
    }
    // Actual transcript went only to the clipboard sink, as intended.
    assert!(
        lock(&clipboard.copied)
            .iter()
            .any(|t| t == TRANSCRIPT_SENTINEL)
    );
}

#[test]
fn state_transition_notifications_dedupe_and_scope_to_delivery_sessions() {
    use DeliveryIntent::{Clipboard, ClipboardAndPaste, None as NoDelivery};

    for delivery in [Clipboard, ClipboardAndPaste] {
        // Start (Idle -> Listening and Finished/Error restart -> Listening) emits listening once.
        assert_eq!(
            for_state_transition(
                SessionPhase::Idle,
                SessionPhase::Listening,
                Some(Language::Fa),
                delivery
            ),
            Some(listening(Language::Fa))
        );
        assert_eq!(
            for_state_transition(
                SessionPhase::Finished,
                SessionPhase::Listening,
                Some(Language::En),
                delivery
            ),
            Some(listening(Language::En))
        );
        // Repeated Listening snapshots never duplicate the start notice.
        assert_eq!(
            for_state_transition(
                SessionPhase::Listening,
                SessionPhase::Listening,
                Some(Language::Fa),
                delivery
            ),
            None
        );
        // Clean stop emits Stopped once on Listening -> Finishing, not again on Finishing snapshots
        // and not again at Finishing -> Finished (delivery outcome notice covers completion).
        assert_eq!(
            for_state_transition(
                SessionPhase::Listening,
                SessionPhase::Finishing,
                Some(Language::En),
                delivery
            ),
            Some(stopped())
        );
        assert_eq!(
            for_state_transition(
                SessionPhase::Finishing,
                SessionPhase::Finishing,
                Some(Language::En),
                delivery
            ),
            None
        );
        assert_eq!(
            for_state_transition(
                SessionPhase::Finishing,
                SessionPhase::Finished,
                Some(Language::En),
                delivery
            ),
            None
        );
        // Cancel of active dictation emits Stopped; idle/finished cancels do not.
        assert_eq!(
            for_state_transition(
                SessionPhase::Listening,
                SessionPhase::Idle,
                Some(Language::En),
                delivery
            ),
            Some(stopped())
        );
        assert_eq!(
            for_state_transition(
                SessionPhase::Finishing,
                SessionPhase::Idle,
                Some(Language::En),
                delivery
            ),
            Some(stopped())
        );
        assert_eq!(
            for_state_transition(SessionPhase::Idle, SessionPhase::Idle, None, delivery),
            None
        );
        assert_eq!(
            for_state_transition(
                SessionPhase::Finished,
                SessionPhase::Idle,
                Some(Language::En),
                delivery
            ),
            None
        );
        // Error transitions are excluded here (handled by transcription_failed()).
        assert_eq!(
            for_state_transition(
                SessionPhase::Listening,
                SessionPhase::Error,
                Some(Language::En),
                delivery
            ),
            None
        );
    }

    // TUI sessions (DeliveryIntent::None) never emit state notifications.
    for (prev, next) in [
        (SessionPhase::Idle, SessionPhase::Listening),
        (SessionPhase::Listening, SessionPhase::Finishing),
        (SessionPhase::Listening, SessionPhase::Idle),
        (SessionPhase::Finishing, SessionPhase::Idle),
    ] {
        assert_eq!(
            for_state_transition(prev, next, Some(Language::Fa), NoDelivery),
            None
        );
    }
}

#[test]
fn desktop_notifier_with_sink_delivers_fixed_bodies_via_shared_worker() {
    let sink = Arc::new(RecordingSink::default());
    let notifier = DesktopNotifier::with_sink(sink.clone());
    let clone_notifier = notifier.clone();
    notifier.notify(&listening(Language::En));
    clone_notifier.notify(&pasted());

    let deadline = Instant::now() + Duration::from_secs(2);
    while lock(&sink.shown).len() < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let shown = lock(&sink.shown);
    assert_eq!(shown.len(), 2);
    assert_eq!(shown[0].body, "Listening (English)");
    assert_eq!(shown[1].body, "Pasted");
}

#[test]
fn desktop_notifier_ignores_failures_and_never_blocks_caller() {
    struct SlowFailingSink {
        calls: Arc<Mutex<usize>>,
    }
    impl NotificationSink for SlowFailingSink {
        fn show(&self, _notice: &DeliveryNotice) -> Result<(), String> {
            std::thread::sleep(Duration::from_millis(100));
            *lock(&self.calls) += 1;
            Err(format!("notification server down: {TRANSCRIPT_SENTINEL}"))
        }
    }

    let calls = Arc::new(Mutex::new(0usize));
    let sink = Arc::new(SlowFailingSink {
        calls: Arc::clone(&calls),
    });
    let notifier = DesktopNotifier::with_sink(sink);

    let start = Instant::now();
    for _ in 0..8 {
        notifier.notify_delivery(&listening(Language::En));
        notifier.notify_delivery(&copied());
    }
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_millis(100),
        "notify_delivery blocked caller for {elapsed:?}"
    );

    // Worker drains asynchronously and drops errors without panicking.
    let deadline = Instant::now() + Duration::from_secs(6);
    while *lock(&calls) < 16 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        *lock(&calls),
        16,
        "all queued notices attempted without panic"
    );
}

#[test]
fn notifier_failures_and_hook_outcomes_never_write_transcript_to_stderr() {
    const CHILD_ENV: &str = "MG_ASR_NOTIFY_STDERR_CHILD";
    if std::env::var_os(CHILD_ENV).is_some() {
        struct Failing;
        impl NotificationSink for Failing {
            fn show(&self, _notice: &DeliveryNotice) -> Result<(), String> {
                Err(format!(
                    "dbus error containing {TRANSCRIPT_SENTINEL} and {SECRET_SENTINEL}"
                ))
            }
        }
        let sink = Arc::new(Failing);
        let notifier = DesktopNotifier::with_sink(sink);
        notifier.notify_delivery(&transcription_failed());
        notifier.notify_delivery(&pasted());
        std::thread::sleep(Duration::from_millis(300));
        drop(notifier);

        let clipboard = Arc::new(FakeClipboard::new());
        *lock(&clipboard.error) = Some(format!("{TRANSCRIPT_SENTINEL} {SECRET_SENTINEL}"));
        let hooks = DeliveryManagerHooks::new(DeliveryManager::clipboard_only(clipboard));
        hooks.set_delivery_notifier(Arc::new(DesktopNotifier::with_sink(Arc::new(Failing))));
        hooks.on_finished(TRANSCRIPT_SENTINEL, DeliveryIntent::Clipboard);
        std::thread::sleep(Duration::from_millis(300));
        return;
    }

    let output = Command::new(std::env::current_exe().expect("current test exe"))
        .args([
            "--exact",
            "notifier_failures_and_hook_outcomes_never_write_transcript_to_stderr",
            "--nocapture",
        ])
        .env(CHILD_ENV, "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run notification stderr child probe");

    assert!(
        output.status.success(),
        "child failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    for stream in [stdout.as_ref(), stderr.as_ref()] {
        assert!(!stream.contains(TRANSCRIPT_SENTINEL), "leaked: {stream}");
        assert!(!stream.contains(SECRET_SENTINEL), "secret leaked: {stream}");
        assert!(!stream.contains("panicked"), "panicked: {stream}");
    }
    assert!(
        stderr.trim().is_empty(),
        "unexpected stderr output: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// Real session D-Bus end-to-end: fake org.freedesktop.Notifications server + real
// DaemonService default delivery/state notifications through DesktopNotifier.
// ---------------------------------------------------------------------------

const NOTIFY_SERVICE: &str = "org.freedesktop.Notifications";
const NOTIFY_PATH: &str = "/org/freedesktop/Notifications";

struct FakeNotificationServer {
    received: Arc<Mutex<Vec<(String, String)>>>,
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl FakeNotificationServer {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        _app_name: &str,
        _replaces_id: u32,
        _app_icon: &str,
        summary: &str,
        body: &str,
        _actions: Vec<String>,
        _hints: HashMap<String, zbus::zvariant::OwnedValue>,
        _expire_timeout: i32,
    ) -> u32 {
        lock(&self.received).push((summary.to_owned(), body.to_owned()));
        1
    }

    fn get_server_information(&self) -> (&str, &str, &str, &str) {
        ("fake-notifications", "mg-asr-tests", "1.0", "1")
    }
}

#[test]
fn daemon_service_emits_text_free_delivery_and_error_notifications_over_dbus() {
    const CHILD_ENV: &str = "MG_ASR_NOTIFY_DBUS_CHILD";
    if std::env::var_os(CHILD_ENV).is_some() {
        run_dbus_notification_child();
        return;
    }

    // Spawn a dedicated private session bus for this test (no ambient bus needed).
    let mut bus = Command::new("dbus-daemon")
        .args(["--session", "--nofork", "--print-address=1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn private dbus-daemon");
    let stdout = bus.stdout.take().expect("dbus-daemon stdout");
    let mut reader = std::io::BufReader::new(stdout);
    let mut line = String::new();
    std::io::BufRead::read_line(&mut reader, &mut line).expect("read bus address");
    let address = line.trim().to_owned();
    assert!(address.starts_with("unix:"), "bad bus address: {line}");

    let output = Command::new(std::env::current_exe().expect("current test exe"))
        .args([
            "--exact",
            "daemon_service_emits_text_free_delivery_and_error_notifications_over_dbus",
            "--nocapture",
        ])
        .env(CHILD_ENV, "1")
        .env("DBUS_SESSION_BUS_ADDRESS", &address)
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DISPLAY")
        .env_remove("XDG_SESSION_TYPE")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run notification dbus child");

    let _ = bus.kill();
    let _ = bus.wait();

    assert!(
        output.status.success(),
        "dbus notification child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stdout.contains(TRANSCRIPT_SENTINEL) && !stderr.contains(TRANSCRIPT_SENTINEL));
    assert!(!stdout.contains(SECRET_SENTINEL) && !stderr.contains(SECRET_SENTINEL));
}

struct NotificationFakeBackend;

impl mg_asr_engine::AsrBackend for NotificationFakeBackend {
    fn start_stream(
        &mut self,
        _options: &mg_asr_engine::SessionOptions,
    ) -> Result<(), mg_asr_engine::EngineError> {
        Ok(())
    }

    fn push_stream(
        &mut self,
        _pcm: &[f32],
    ) -> Result<Vec<mg_asr_core::AsrEvent>, mg_asr_engine::EngineError> {
        Ok(Vec::new())
    }

    fn finish_stream(&mut self) -> Result<Vec<mg_asr_core::AsrEvent>, mg_asr_engine::EngineError> {
        Ok(vec![mg_asr_core::AsrEvent::Commit {
            words: vec![mg_asr_core::Word {
                text: TRANSCRIPT_SENTINEL.to_owned(),
                start_ms: 0,
                end_ms: 120,
                join: false,
            }],
        }])
    }

    fn start_file(
        &mut self,
        _options: &mg_asr_engine::SessionOptions,
    ) -> Result<(), mg_asr_engine::EngineError> {
        Ok(())
    }

    fn push_file(
        &mut self,
        _pcm: &[f32],
    ) -> Result<Vec<mg_asr_core::AsrEvent>, mg_asr_engine::EngineError> {
        Ok(Vec::new())
    }

    fn finish_file(&mut self) -> Result<Vec<mg_asr_core::AsrEvent>, mg_asr_engine::EngineError> {
        Ok(Vec::new())
    }

    fn cancel(&mut self) {}
}

struct NotificationCaptureControl {
    _tx: crossbeam_channel::Sender<mg_asr_audio::AudioEvent>,
}

impl mg_asr_session::CaptureControl for NotificationCaptureControl {
    fn stop(self: Box<Self>) {}
}

struct ToggleableCaptureFactory {
    fail: Arc<std::sync::atomic::AtomicBool>,
}

impl mg_asr_session::CaptureFactory for ToggleableCaptureFactory {
    fn spawn(
        &self,
        _source: mg_asr_core::InputSource,
    ) -> Result<
        (
            Box<dyn mg_asr_session::CaptureControl>,
            crossbeam_channel::Receiver<mg_asr_audio::AudioEvent>,
        ),
        mg_asr_audio::AudioError,
    > {
        if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(mg_asr_audio::AudioError::Unavailable(format!(
                "fake mic missing ({TRANSCRIPT_SENTINEL})"
            )));
        }
        let (tx, rx) = crossbeam_channel::unbounded();
        Ok((Box::new(NotificationCaptureControl { _tx: tx }), rx))
    }
}

fn run_dbus_notification_child() {
    // Serve fake org.freedesktop.Notifications on the private session bus.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio rt");
    let received = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let server = FakeNotificationServer {
        received: Arc::clone(&received),
    };
    let conn = rt.block_on(async {
        let conn = zbus::connection::Builder::session()
            .expect("session builder")
            .serve_at(NOTIFY_PATH, server)
            .expect("serve fake notifications")
            .build()
            .await
            .expect("connect fake notifications");
        conn.request_name(NOTIFY_SERVICE)
            .await
            .expect("own Notifications name");
        conn
    });

    let temp = tempfile::Builder::new()
        .prefix("mg-asr-notif-dbus-")
        .tempdir_in("/tmp/opencode")
        .unwrap_or_else(|_| tempfile::tempdir().expect("tempdir"));
    let clipboard = Arc::new(FakeClipboard::new());
    let capture_fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let service = DaemonService::new(DaemonOptions {
        hidden: true,
        config_path: Some(temp.path().join("config.toml")),
        engine: Some(mg_asr_engine::EngineHandle::spawn(Box::new(
            NotificationFakeBackend,
        ))),
        capture_factory: Some(Arc::new(ToggleableCaptureFactory {
            fail: Arc::clone(&capture_fail),
        })),
        clipboard: Some(clipboard.clone() as Arc<dyn ClipboardSink>),
        clipboard_backend: Some("fake-clipboard".to_owned()),
        // Leave delivery_hooks None so default production hooks and default notifier are wired.
        delivery_hooks: None,
        handle_signals: false,
        prewarm_runtime: false,
        register_host_app: false,
        enable_shortcuts: false,
        ..DaemonOptions::default()
    });

    // 1. Full daemon session -> Listening state notice + clean-stop Stopped notice +
    // Finished delivery outcome -> clipboard copy + copy notification (each exactly once).
    service.toggle("en").expect("toggle start");
    service.toggle("en").expect("toggle stop");

    let deadline = Instant::now() + Duration::from_secs(8);
    while (lock(&clipboard.copied).is_empty() || lock(&received).len() < 3)
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(25));
    }

    assert!(
        lock(&clipboard.copied)
            .iter()
            .any(|t| t.contains(TRANSCRIPT_SENTINEL)),
        "default delivery hooks must copy finished text to clipboard"
    );

    // 2. Cancel after Finished emits no Stopped notice; next toggle fails capture ->
    // Transcription failed state notification (no error/sentinel text).
    service.cancel().expect("cancel after finish");
    capture_fail.store(true, std::sync::atomic::Ordering::SeqCst);
    let _ = service.toggle("en"); // returns Err; never print it to stderr

    let deadline = Instant::now() + Duration::from_secs(5);
    while lock(&received).len() < 4 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }

    {
        let got = lock(&received);
        let bodies: Vec<&str> = got.iter().map(|(_, b)| b.as_str()).collect();
        assert_eq!(
            bodies,
            vec![
                "Listening (English)",
                "Stopped",
                "Copied — press Ctrl+V to paste",
                "Transcription failed",
            ],
            "expected exact ordered transition/delivery notices with no duplicates"
        );
        for (summary, body) in got.iter() {
            assert_eq!(summary, NOTIFICATION_TITLE);
            assert!(!body.contains(TRANSCRIPT_SENTINEL) && !summary.contains(TRANSCRIPT_SENTINEL));
            assert!(!body.contains("fake mic missing"));
        }
    }

    // 3. TUI-style session (DeliveryIntent::None) emits NO Listening/Stopped/delivery
    // notices and does not auto-copy to clipboard (TUI owns explicit Copy).
    capture_fail.store(false, std::sync::atomic::Ordering::SeqCst);
    let tui_req = serde_json::json!({
        "language": "fa",
        "input": {"microphone": {"device": null}},
        "delivery": "none"
    })
    .to_string();
    service.start(&tui_req).expect("TUI None-delivery start");
    service.stop().expect("TUI None-delivery stop");
    let deadline = Instant::now() + Duration::from_secs(5);
    while service.get_snapshot().phase != SessionPhase::Finished && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(service.get_snapshot().phase, SessionPhase::Finished);
    std::thread::sleep(Duration::from_millis(400)); // allow bridge/delivery threads to run
    assert_eq!(
        lock(&received).len(),
        4,
        "DeliveryIntent::None TUI session must not emit state or delivery notifications: {:?}",
        lock(&received)
    );
    assert_eq!(
        lock(&clipboard.copied).len(),
        1,
        "DeliveryIntent::None must not auto-copy to clipboard"
    );

    service.cancel().expect("cancel after TUI session");
    service.shutdown();
    drop(service);
    drop(conn);
}
