//! Integration tests for the resident daemon JSON-over-D-Bus service.
//!
//! Each test runs on its own private `dbus-daemon` session bus and injects fake
//! ASR backend, fake capture, fake clipboard, and fake punctuator so no real
//! models, audio devices, or user session buses are touched.

#![cfg(unix)]

use std::io::{BufRead, BufReader};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::Duration;

use crossbeam_channel::{Receiver as CrossReceiver, Sender as CrossSender, unbounded};
use futures_util::{Stream, StreamExt};
use mg_asr_audio::{AudioError, AudioEvent, InputDevice, InputKind, InputSource};
use mg_asr_core::{
    AsrEvent, DeliveryIntent, EngineSettings, Language, PostprocSettings, RuntimeEvent,
    SessionPhase, SessionSnapshot, StartRequest, Word,
};
use mg_asr_desktop::daemon::{
    DaemonExit, DaemonHandle, DaemonOptions, SpawnedDaemon, run_daemon, spawn_daemon,
};
use mg_asr_desktop::dbus::{MgAsr1Proxy, SERVICE_NAME};
use mg_asr_desktop::identity;
use mg_asr_desktop::service::{DeliveryHooks, ShortcutHooks};
use mg_asr_engine::{AsrBackend, EngineError, EngineHandle, SessionOptions};
use mg_asr_post::{PostError, Punctuator};
use mg_asr_session::{CaptureControl, CaptureFactory, PostprocResources};
use serde_json::Value;
use tempfile::TempDir;

const TIMEOUT: Duration = Duration::from_secs(5);
const TRANSCRIPT_SENTINEL: &str = "TRANSCRIPT_LEAK_SENTINEL_9F31";
const REQUIRED_DOCTOR_KEYS: [&str; 14] = [
    "session_type",
    "desktop",
    "dbus_running",
    "shortcut_backend",
    "shortcut_bindings",
    "clipboard_backend",
    "paste_backend",
    "audio_server",
    "input_backend",
    "model_dir",
    "models",
    "postproc",
    "capabilities",
    "warnings",
];

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn word(text: &str, start_ms: u64) -> Word {
    Word {
        text: text.to_owned(),
        start_ms,
        end_ms: start_ms + 100,
        join: false,
    }
}

struct PrivateBus {
    child: Child,
    // Keep stdout pipe open until after `Drop` kills and reaps the daemon.
    _stdout: BufReader<ChildStdout>,
    address: String,
}

impl PrivateBus {
    fn start() -> Self {
        let mut child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn private dbus-daemon");
        let stdout = child.stdout.take().expect("dbus-daemon stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .expect("read dbus-daemon address line");
        let address = line.trim().to_owned();
        assert!(
            address.starts_with("unix:"),
            "unexpected bus address: {line}"
        );
        Self {
            child,
            _stdout: reader,
            address,
        }
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Default)]
struct FakeBackendStats {
    start_calls: usize,
    finish_calls: usize,
    options: Vec<SessionOptions>,
}

struct FakeBackend {
    stats: Arc<Mutex<FakeBackendStats>>,
    current_lang: Language,
    gated_finish: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
}

impl FakeBackend {
    fn finish_events(&self) -> Vec<AsrEvent> {
        let words = match self.current_lang {
            Language::En => vec![word("hello", 0), word("world", 120)],
            Language::Fa => vec![word("سلام", 0), word("دنیا", 120)],
        };
        vec![AsrEvent::Commit { words }]
    }
}

impl AsrBackend for FakeBackend {
    fn start_stream(&mut self, options: &SessionOptions) -> Result<(), EngineError> {
        self.current_lang = options.language;
        let mut stats = lock(&self.stats);
        stats.start_calls += 1;
        stats.options.push(*options);
        Ok(())
    }

    fn push_stream(&mut self, _pcm: &[f32]) -> Result<Vec<AsrEvent>, EngineError> {
        Ok(Vec::new())
    }

    fn finish_stream(&mut self) -> Result<Vec<AsrEvent>, EngineError> {
        lock(&self.stats).finish_calls += 1;
        if let Some((entered_tx, release_rx)) = self.gated_finish.take() {
            let _ = entered_tx.send(());
            let _ = release_rx.recv_timeout(TIMEOUT);
        }
        Ok(self.finish_events())
    }

    fn start_file(&mut self, _options: &SessionOptions) -> Result<(), EngineError> {
        Ok(())
    }

    fn push_file(&mut self, _pcm: &[f32]) -> Result<Vec<AsrEvent>, EngineError> {
        Ok(Vec::new())
    }

    fn finish_file(&mut self) -> Result<Vec<AsrEvent>, EngineError> {
        Ok(self.finish_events())
    }

    fn cancel(&mut self) {}
}

struct FakeCaptureControl {
    _tx: CrossSender<AudioEvent>,
}

impl CaptureControl for FakeCaptureControl {
    fn stop(self: Box<Self>) {}
}

struct FakeCaptureFactory {
    sources: Arc<Mutex<Vec<InputSource>>>,
}

impl CaptureFactory for FakeCaptureFactory {
    fn spawn(
        &self,
        source: InputSource,
    ) -> Result<(Box<dyn CaptureControl>, CrossReceiver<AudioEvent>), AudioError> {
        lock(&self.sources).push(source);
        let (tx, rx) = unbounded::<AudioEvent>();
        Ok((Box::new(FakeCaptureControl { _tx: tx }), rx))
    }
}

struct ShoutingPunctuator;

impl Punctuator for ShoutingPunctuator {
    fn id(&self) -> &'static str {
        "fake-shout"
    }

    fn punctuate(&self, text: &str) -> Result<String, PostError> {
        Ok(format!("{}.", text.to_uppercase()))
    }
}

#[derive(Default)]
struct FakeClipboard {
    copied: Mutex<Vec<String>>,
    fail_with: Mutex<Option<String>>,
}

impl mg_asr_core::ClipboardSink for FakeClipboard {
    fn copy(&self, text: &str) -> Result<(), String> {
        if let Some(err) = lock(&self.fail_with).as_ref() {
            return Err(err.clone());
        }
        lock(&self.copied).push(text.to_owned());
        Ok(())
    }
}

struct RecordingDeliveryHooks {
    tx: mpsc::Sender<(String, DeliveryIntent)>,
}

impl DeliveryHooks for RecordingDeliveryHooks {
    fn on_finished(&self, text: &str, intent: DeliveryIntent) {
        let _ = self.tx.send((text.to_owned(), intent));
    }
}

struct FakeShortcutHooks;

impl ShortcutHooks for FakeShortcutHooks {
    fn backend_name(&self) -> String {
        "fake-shortcuts".to_owned()
    }
}

struct FakeKit {
    backend_stats: Arc<Mutex<FakeBackendStats>>,
    capture_sources: Arc<Mutex<Vec<InputSource>>>,
    clipboard: Arc<FakeClipboard>,
    delivery_tx: mpsc::Sender<(String, DeliveryIntent)>,
}

fn build_fake_options(
    bus_address: Option<String>,
    config_path: std::path::PathBuf,
    kit: FakeKit,
    finish_gate: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
) -> DaemonOptions {
    let FakeKit {
        backend_stats,
        capture_sources,
        clipboard,
        delivery_tx,
    } = kit;
    let backend = FakeBackend {
        stats: backend_stats,
        current_lang: Language::En,
        gated_finish: finish_gate,
    };
    let engine = Some(EngineHandle::spawn(Box::new(backend)));
    let capture = Arc::new(FakeCaptureFactory {
        sources: capture_sources,
    });
    let resources = PostprocResources::new(Some(Arc::new(ShoutingPunctuator)), None);
    let clipboard_sink = clipboard as Arc<dyn mg_asr_core::ClipboardSink>;
    let delivery_hooks = Arc::new(RecordingDeliveryHooks { tx: delivery_tx });
    let shortcut_hooks = Arc::new(FakeShortcutHooks);
    DaemonOptions {
        hidden: true,
        bus_address,
        config_path: Some(config_path),
        engine,
        capture_factory: Some(capture),
        postproc_resources: Some(resources),
        clipboard: Some(clipboard_sink),
        clipboard_backend: Some("fake-clipboard".to_owned()),
        delivery_hooks: Some(delivery_hooks),
        shortcut_hooks: Some(shortcut_hooks),
        input_lister: Some(Arc::new(|| {
            Ok(vec![InputDevice {
                id: "fake-mic".to_owned(),
                label: "Fake Microphone".to_owned(),
                kind: InputKind::Microphone,
                is_default: true,
            }])
        })),
        // Ambient shell has WAYLAND_DISPLAY/DISPLAY set; only the dedicated headless
        // child test enables host-app registration (with display vars removed).
        register_host_app: false,
        ..DaemonOptions::default()
    }
}

struct TestRig {
    _bus: PrivateBus,
    _temp: TempDir,
    bus_address: String,
    config_path: std::path::PathBuf,
    backend_stats: Arc<Mutex<FakeBackendStats>>,
    capture_sources: Arc<Mutex<Vec<InputSource>>>,
    clipboard: Arc<FakeClipboard>,
    delivery_tx: mpsc::Sender<(String, DeliveryIntent)>,
    delivery_rx: mpsc::Receiver<(String, DeliveryIntent)>,
}

impl TestRig {
    fn new() -> Self {
        Self::with_config(|_| {})
    }

    fn with_config(edit: impl FnOnce(&mut mg_asr_core::Config)) -> Self {
        let bus = PrivateBus::start();
        let temp = tempfile::Builder::new()
            .prefix("mg-asr-dbus-test-")
            .tempdir_in("/tmp/opencode")
            .unwrap_or_else(|_| tempfile::tempdir().expect("temp dir"));
        let config_path = temp
            .path()
            .join("xdg-config")
            .join("mg-asr")
            .join("config.toml");
        let mut cfg = mg_asr_core::Config::default();
        edit(&mut cfg);
        let parent = config_path.parent().expect("config parent");
        std::fs::create_dir_all(parent).expect("create config dir");
        mg_asr_core::save_config_atomic(&config_path, &cfg).expect("write initial config");
        let (delivery_tx, delivery_rx) = mpsc::channel();
        Self {
            bus_address: bus.address.clone(),
            _bus: bus,
            _temp: temp,
            config_path,
            backend_stats: Arc::new(Mutex::new(FakeBackendStats::default())),
            capture_sources: Arc::new(Mutex::new(Vec::new())),
            clipboard: Arc::new(FakeClipboard::default()),
            delivery_tx,
            delivery_rx,
        }
    }

    fn options(&self) -> DaemonOptions {
        self.options_with(None)
    }

    fn options_with(
        &self,
        finish_gate: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
    ) -> DaemonOptions {
        build_fake_options(
            Some(self.bus_address.clone()),
            self.config_path.clone(),
            FakeKit {
                backend_stats: Arc::clone(&self.backend_stats),
                capture_sources: Arc::clone(&self.capture_sources),
                clipboard: Arc::clone(&self.clipboard),
                delivery_tx: self.delivery_tx.clone(),
            },
            finish_gate,
        )
    }

    async fn connect(&self) -> zbus::Connection {
        connect_to(&self.bus_address).await
    }

    fn start_daemon(&self) -> DaemonHandle {
        match spawn_daemon(self.options()).expect("spawn daemon") {
            SpawnedDaemon::Running(handle) => handle,
            SpawnedDaemon::NameTaken => panic!("daemon unexpectedly hit NameTaken"),
        }
    }
}

async fn connect_to(address: &str) -> zbus::Connection {
    zbus::connection::Builder::address(address)
        .expect("valid bus address")
        .method_timeout(TIMEOUT)
        .build()
        .await
        .expect("client connect to private bus")
}

async fn make_proxy(conn: &zbus::Connection) -> MgAsr1Proxy<'_> {
    MgAsr1Proxy::new(conn).await.expect("create MgAsr1 proxy")
}

async fn get_snapshot(proxy: &MgAsr1Proxy<'_>) -> SessionSnapshot {
    let json = tokio::time::timeout(TIMEOUT, proxy.get_snapshot())
        .await
        .expect("GetSnapshot timed out")
        .expect("GetSnapshot failed");
    serde_json::from_str(&json).expect("GetSnapshot returns SessionSnapshot JSON")
}

async fn doctor_json(proxy: &MgAsr1Proxy<'_>) -> Value {
    let raw = tokio::time::timeout(TIMEOUT, proxy.doctor())
        .await
        .expect("Doctor timed out")
        .expect("Doctor failed");
    serde_json::from_str(&raw).expect("Doctor returns valid JSON")
}

fn dbus_error_text(err: &zbus::Error) -> String {
    match err {
        zbus::Error::MethodError(_, Some(detail), _) => detail.clone(),
        other => other.to_string(),
    }
}

fn base_request(language: Language, delivery: DeliveryIntent) -> StartRequest {
    StartRequest {
        language,
        input: InputSource::Microphone { device: None },
        postproc: PostprocSettings::default(),
        engine: EngineSettings::default(),
        delivery,
    }
}

async fn name_has_owner(conn: &zbus::Connection, name: &str) -> bool {
    let proxy = zbus::Proxy::new(
        conn,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    )
    .await
    .expect("dbus proxy");
    tokio::time::timeout(TIMEOUT, proxy.call::<_, _, bool>("NameHasOwner", &(name,)))
        .await
        .expect("NameHasOwner timed out")
        .expect("NameHasOwner failed")
}

async fn next_signal<S, T>(stream: &mut S) -> T
where
    S: Stream<Item = T> + Unpin,
{
    tokio::time::timeout(TIMEOUT, stream.next())
        .await
        .expect("timed out waiting for D-Bus signal")
        .expect("signal stream ended unexpectedly")
}

async fn next_finished<S, T>(
    stream: &mut S,
    extract: impl Fn(&T) -> String,
) -> (String, DeliveryIntent)
where
    S: Stream<Item = T> + Unpin,
{
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let item = next_signal(stream).await;
            let payload = extract(&item);
            if let Ok(RuntimeEvent::Finished { text, delivery }) =
                serde_json::from_str::<RuntimeEvent>(&payload)
            {
                return (text, delivery);
            }
        }
    })
    .await
    .expect("Finished event timed out")
}

#[tokio::test]
async fn introspection_exposes_exact_interface_methods_and_signal() {
    let rig = TestRig::new();
    let handle = rig.start_daemon();
    let conn = rig.connect().await;

    let msg = tokio::time::timeout(
        TIMEOUT,
        conn.call_method(
            Some(SERVICE_NAME),
            mg_asr_desktop::dbus::OBJECT_PATH,
            Some("org.freedesktop.DBus.Introspectable"),
            "Introspect",
            &(),
        ),
    )
    .await
    .expect("Introspect timed out")
    .expect("Introspect call failed");
    let xml: String = msg
        .body()
        .deserialize::<String>()
        .expect("Introspect XML string");

    assert!(
        xml.contains("<interface name=\"org.mgasr.MgAsr1\">"),
        "interface name mismatch: {xml}"
    );
    for method in [
        "Start",
        "Stop",
        "Cancel",
        "Toggle",
        "GetSnapshot",
        "ListInputs",
        "CopyLast",
        "SetAutoPaste",
        "Doctor",
    ] {
        assert!(
            xml.contains(&format!("<method name=\"{method}\">")),
            "missing method {method}: {xml}"
        );
    }
    assert!(
        xml.contains("<signal name=\"Event\">"),
        "missing Event signal: {xml}"
    );
    assert!(
        xml.contains("<signal name=\"Event\">\n      <arg type=\"s\"")
            || xml.contains("type=\"s\"")
    );

    // Extract the Start method block: must have exactly one `in` arg of type `s` and no out args.
    let start_pos = xml.find("<method name=\"Start\">").expect("Start block");
    let start_end = xml[start_pos..].find("</method>").expect("Start block end") + start_pos;
    let start_block = &xml[start_pos..start_end];
    assert_eq!(start_block.matches("<arg ").count(), 1, "{start_block}");
    assert!(start_block.contains("type=\"s\"") && start_block.contains("direction=\"in\""));

    for method in ["GetSnapshot", "ListInputs", "Doctor"] {
        let pos = xml.find(&format!("<method name=\"{method}\">")).unwrap();
        let end = xml[pos..].find("</method>").unwrap() + pos;
        let block = &xml[pos..end];
        assert_eq!(block.matches("<arg ").count(), 1, "{block}");
        assert!(
            block.contains("type=\"s\"") && block.contains("direction=\"out\""),
            "{block}"
        );
    }
    for method in ["Stop", "Cancel", "CopyLast"] {
        let pos = xml.find(&format!("<method name=\"{method}\">")).unwrap();
        let end = xml[pos..].find("</method>").unwrap() + pos;
        let block = &xml[pos..end];
        assert_eq!(block.matches("<arg ").count(), 0, "{block}");
    }

    handle.join().expect("daemon clean join");
}

#[tokio::test]
async fn name_owned_idle_snapshot_inputs_and_doctor_keys() {
    let rig = TestRig::new();
    let handle = rig.start_daemon();
    let conn = rig.connect().await;
    let proxy = make_proxy(&conn).await;

    assert!(name_has_owner(&conn, SERVICE_NAME).await);
    let snap = get_snapshot(&proxy).await;
    assert_eq!(snap.phase, SessionPhase::Idle);
    assert!(snap.raw_text.is_empty());
    assert!(snap.processed_text.is_empty());

    let inputs_raw = tokio::time::timeout(TIMEOUT, proxy.list_inputs())
        .await
        .expect("ListInputs timed out")
        .expect("ListInputs failed");
    let inputs: Vec<InputDevice> = serde_json::from_str(&inputs_raw).expect("inputs JSON");
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].id, "fake-mic");

    let doctor = doctor_json(&proxy).await;
    for key in REQUIRED_DOCTOR_KEYS {
        assert!(
            doctor.get(key).is_some(),
            "Doctor missing key {key}: {doctor}"
        );
    }
    assert_eq!(doctor["dbus_running"], Value::Bool(true));
    assert!(doctor["warnings"].is_array());

    handle.join().expect("daemon clean join");
}

#[tokio::test]
async fn toggle_en_starts_second_toggle_stops_finished_event_and_processed_text() {
    let rig = TestRig::new();
    let handle = rig.start_daemon();
    let conn = rig.connect().await;
    let proxy = make_proxy(&conn).await;

    let mut events = proxy.receive_event().await.expect("subscribe Event signal");
    tokio::time::timeout(TIMEOUT, proxy.toggle("en"))
        .await
        .expect("Toggle en timed out")
        .expect("Toggle en failed");

    let snap = get_snapshot(&proxy).await;
    assert_eq!(snap.phase, SessionPhase::Listening);
    assert_eq!(snap.language, Some(Language::En));

    // Second Toggle while listening stops instead of starting a second session.
    tokio::time::timeout(TIMEOUT, proxy.toggle("en"))
        .await
        .expect("second Toggle timed out")
        .expect("second Toggle failed");

    let (text, delivery) = next_finished(&mut events, |ev| {
        ev.args()
            .map(|a| a.payload().to_string())
            .unwrap_or_default()
    })
    .await;
    assert_eq!(delivery, DeliveryIntent::Clipboard);
    assert_eq!(text, "HELLO WORLD.");

    let (delivered_text, delivered_intent) = rig
        .delivery_rx
        .recv_timeout(TIMEOUT)
        .expect("delivery hook invoked on Finished");
    assert_eq!(delivered_text, "HELLO WORLD.");
    assert_eq!(delivered_intent, DeliveryIntent::Clipboard);

    let snap = get_snapshot(&proxy).await;
    assert_eq!(snap.phase, SessionPhase::Finished);
    assert_eq!(snap.raw_text, "hello world");
    assert_eq!(snap.processed_text, "HELLO WORLD.");

    let stats = lock(&rig.backend_stats);
    assert_eq!(stats.start_calls, 1, "must not start a second session");
    assert_eq!(stats.finish_calls, 1);
    drop(stats);
    drop(events);

    handle.join().expect("daemon clean join");
}

#[tokio::test]
async fn start_and_toggle_while_listening_or_finishing_return_error_strings() {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let rig = TestRig::new();
    let handle = match spawn_daemon(rig.options_with(Some((entered_tx, release_rx))))
        .expect("spawn daemon")
    {
        SpawnedDaemon::Running(h) => h,
        SpawnedDaemon::NameTaken => panic!("unexpected NameTaken"),
    };
    let conn = rig.connect().await;
    let proxy = make_proxy(&conn).await;
    let mut events = proxy.receive_event().await.expect("subscribe Event signal");

    let req_json = serde_json::to_string(&base_request(Language::En, DeliveryIntent::None))
        .expect("serialize StartRequest");
    tokio::time::timeout(TIMEOUT, proxy.start(&req_json))
        .await
        .expect("Start timed out")
        .expect("first Start succeeds");
    assert_eq!(get_snapshot(&proxy).await.phase, SessionPhase::Listening);

    // Start while Listening -> error string, not second session.
    let err = proxy
        .start(&req_json)
        .await
        .expect_err("Start while listening must fail");
    let msg = dbus_error_text(&err);
    assert!(
        msg.to_lowercase().contains("active"),
        "unexpected error: {msg}"
    );
    assert!(!msg.contains("hello"));

    // Stop -> backend blocks finish on gate, keeping phase Finishing.
    proxy.stop().await.expect("Stop while listening");
    entered_rx
        .recv_timeout(TIMEOUT)
        .expect("backend entered finish_stream");
    assert_eq!(get_snapshot(&proxy).await.phase, SessionPhase::Finishing);

    let err = proxy
        .start(&req_json)
        .await
        .expect_err("Start while Finishing must fail");
    let msg = dbus_error_text(&err);
    assert!(
        msg.to_lowercase().contains("finish") || msg.to_lowercase().contains("active"),
        "unexpected Finishing Start error: {msg}"
    );

    let err = proxy
        .toggle("fa")
        .await
        .expect_err("Toggle while Finishing must fail");
    let msg = dbus_error_text(&err);
    assert!(!msg.is_empty(), "toggle error string must be non-empty");

    release_tx.send(()).expect("release finish gate");

    // Release-gated session should complete cleanly now.
    let (finished_text, _) = next_finished(&mut events, |ev| {
        ev.args()
            .map(|a| a.payload().to_string())
            .unwrap_or_default()
    })
    .await;
    assert_eq!(finished_text, "HELLO WORLD.");

    // Valid JSON with invalid variant value must not echo value in error string.
    let sentinel_req = serde_json::json!({
        "language": TRANSCRIPT_SENTINEL,
        "input": { "microphone": { "device": null } }
    })
    .to_string();
    let err = proxy
        .start(&sentinel_req)
        .await
        .expect_err("invalid language JSON rejected");
    let msg = dbus_error_text(&err);
    assert!(
        !msg.contains(TRANSCRIPT_SENTINEL),
        "Start error leaked input value: {msg}"
    );

    // Invalid toggle language returns clear error and does not start session.
    proxy
        .toggle("de")
        .await
        .expect_err("invalid language rejected");

    proxy.cancel().await.expect("Cancel ok");
    assert_eq!(get_snapshot(&proxy).await.phase, SessionPhase::Idle);
    assert_eq!(lock(&rig.backend_stats).start_calls, 1);

    drop(events);
    handle.join().expect("daemon clean join");
}

#[tokio::test]
async fn toggle_uses_config_defaults_persists_language_auto_paste_and_resolves_threads() {
    let rig = TestRig::with_config(|cfg| {
        cfg.general.language = Language::En;
        cfg.delivery.auto_paste = true;
        cfg.input.microphone = Some("configured-mic".to_owned());
        cfg.engine.threads = None;
    });
    let expected_threads = mg_asr_core::Config::default().resolve_threads();
    assert!((2..=4).contains(&expected_threads));

    let handle = rig.start_daemon();
    let conn = rig.connect().await;
    let proxy = make_proxy(&conn).await;
    let mut events = proxy.receive_event().await.expect("subscribe events");

    // Toggle("") uses last-used language (en) and config auto_paste=true -> ClipboardAndPaste.
    proxy.toggle("").await.expect("Toggle empty");
    let snap = get_snapshot(&proxy).await;
    assert_eq!(snap.phase, SessionPhase::Listening);
    assert_eq!(snap.language, Some(Language::En));
    assert_eq!(
        snap.input,
        Some(InputSource::Microphone {
            device: Some("configured-mic".to_owned())
        })
    );
    assert_eq!(
        lock(&rig.backend_stats).options[0].threads,
        expected_threads
    );

    proxy.toggle("").await.expect("second Toggle stops");
    let (_, delivery1) = next_finished(&mut events, |ev| {
        ev.args()
            .map(|a| a.payload().to_string())
            .unwrap_or_default()
    })
    .await;
    assert_eq!(delivery1, DeliveryIntent::ClipboardAndPaste);

    // Toggle("fa") starts fa and persists it.
    proxy.toggle("fa").await.expect("Toggle fa starts");
    assert_eq!(get_snapshot(&proxy).await.language, Some(Language::Fa));
    let (on_disk, _) = mg_asr_core::load_config_from(&rig.config_path).expect("load saved config");
    assert_eq!(on_disk.general.language, Language::Fa);

    proxy.toggle("fa").await.expect("stop fa session");
    let _ = next_finished(&mut events, |ev| {
        ev.args()
            .map(|a| a.payload().to_string())
            .unwrap_or_default()
    })
    .await;

    // Toggle("") now uses persisted fa; SetAutoPaste(false) persists and switches delivery to Clipboard.
    proxy
        .set_auto_paste(false)
        .await
        .expect("SetAutoPaste(false)");
    let (saved, _) = mg_asr_core::load_config_from(&rig.config_path).expect("reload config");
    assert!(!saved.delivery.auto_paste);

    proxy
        .toggle("")
        .await
        .expect("Toggle empty uses persisted fa");
    let snap = get_snapshot(&proxy).await;
    assert_eq!(snap.language, Some(Language::Fa));
    proxy.stop().await.expect("stop third session");
    let (_, delivery3) = next_finished(&mut events, |ev| {
        ev.args()
            .map(|a| a.payload().to_string())
            .unwrap_or_default()
    })
    .await;
    assert_eq!(delivery3, DeliveryIntent::Clipboard);

    drop(events);
    handle.join().expect("daemon clean join");
}

#[tokio::test]
async fn toggle_uses_configured_system_output_postproc_and_engine() {
    let configured_postproc = PostprocSettings {
        enabled: false,
        normalize: false,
        english_punctuation: false,
        persian_punctuation: true,
    };
    let rig = TestRig::with_config(|cfg| {
        cfg.general.language = Language::En;
        cfg.input.active = InputKind::SystemOutput;
        cfg.input.system_output = Some("configured-sink".to_owned());
        cfg.postproc = configured_postproc;
        cfg.engine = EngineSettings {
            threads: Some(3),
            beam: 6,
            low_cpu: true,
        };
    });
    let handle = rig.start_daemon();
    let conn = rig.connect().await;
    let proxy = make_proxy(&conn).await;

    proxy
        .toggle("")
        .await
        .expect("Toggle empty starts system output");
    let snap = get_snapshot(&proxy).await;
    assert_eq!(snap.phase, SessionPhase::Listening);
    assert_eq!(snap.language, Some(Language::En));
    assert_eq!(
        snap.input,
        Some(InputSource::SystemOutput {
            sink: Some("configured-sink".to_owned())
        })
    );
    assert_eq!(snap.postproc, configured_postproc);
    assert_eq!(
        lock(&rig.capture_sources).as_slice(),
        &[InputSource::SystemOutput {
            sink: Some("configured-sink".to_owned())
        }]
    );
    let options = lock(&rig.backend_stats).options.clone();
    assert_eq!(options.len(), 1);
    assert_eq!(options[0].threads, 3);
    assert_eq!(options[0].beam, 6);
    assert!(options[0].low_cpu);

    proxy.cancel().await.expect("Cancel");
    handle.join().expect("daemon clean join");
}

#[tokio::test]
async fn start_honors_config_defaults_and_persists_overrides_preserving_auto_threads() {
    let configured_postproc = PostprocSettings {
        enabled: false,
        normalize: false,
        english_punctuation: false,
        persian_punctuation: false,
    };
    let rig = TestRig::with_config(|cfg| {
        cfg.general.language = Language::Fa;
        cfg.input.active = InputKind::SystemOutput;
        cfg.input.system_output = Some("configured-sink".to_owned());
        cfg.postproc = configured_postproc;
        cfg.engine = EngineSettings {
            threads: None,
            beam: 7,
            low_cpu: true,
        };
    });
    let expected_threads = mg_asr_core::Config::default().resolve_threads();
    let handle = rig.start_daemon();
    let conn = rig.connect().await;
    let proxy = make_proxy(&conn).await;

    // Omitted StartRequest fields take configured language/input/postproc/engine.
    proxy
        .start("{}")
        .await
        .expect("Start with all fields omitted");
    let snap = get_snapshot(&proxy).await;
    assert_eq!(snap.phase, SessionPhase::Listening);
    assert_eq!(snap.language, Some(Language::Fa));
    assert_eq!(
        snap.input,
        Some(InputSource::SystemOutput {
            sink: Some("configured-sink".to_owned())
        })
    );
    assert_eq!(snap.postproc, configured_postproc);
    let options = lock(&rig.backend_stats).options.clone();
    assert_eq!(options[0].threads, expected_threads);
    assert_eq!(options[0].beam, 7);
    assert!(options[0].low_cpu);
    let (saved, _) = mg_asr_core::load_config_from(&rig.config_path).expect("saved config");
    assert_eq!(saved.engine.threads, None, "auto threads must stay auto");
    assert_eq!(saved.engine.beam, 7);
    assert!(saved.engine.low_cpu);
    assert_eq!(saved.postproc, configured_postproc);
    proxy.cancel().await.expect("Cancel");

    // Explicit overrides persist; explicit auto threads stays None in config.
    let req = serde_json::json!({
        "language": "en",
        "input": {"microphone": {"device": "explicit-mic"}},
        "postproc": {
            "enabled": true,
            "normalize": false,
            "english_punctuation": false,
            "persian_punctuation": false
        },
        "engine": {"threads": null, "beam": 2, "low_cpu": false},
        "delivery": "none"
    })
    .to_string();
    proxy
        .start(&req)
        .await
        .expect("Start with explicit overrides");
    let snap = get_snapshot(&proxy).await;
    assert_eq!(snap.language, Some(Language::En));
    assert_eq!(
        snap.input,
        Some(InputSource::Microphone {
            device: Some("explicit-mic".to_owned())
        })
    );
    assert!(snap.postproc.enabled);
    assert!(!snap.postproc.normalize);
    assert!(!snap.postproc.english_punctuation);
    assert!(!snap.postproc.persian_punctuation);

    let options = lock(&rig.backend_stats).options.clone();
    assert_eq!(options[1].threads, expected_threads);
    assert_eq!(options[1].beam, 2);
    assert!(!options[1].low_cpu);

    let (saved, _) = mg_asr_core::load_config_from(&rig.config_path).expect("saved config");
    assert_eq!(saved.general.language, Language::En);
    assert_eq!(saved.input.active, InputKind::Microphone);
    assert_eq!(saved.input.microphone.as_deref(), Some("explicit-mic"));
    assert!(saved.postproc.enabled);
    assert!(!saved.postproc.normalize);
    assert_eq!(
        saved.engine.threads, None,
        "explicit auto threads must not collapse to a concrete Some value"
    );
    assert_eq!(saved.engine.beam, 2);
    assert!(!saved.engine.low_cpu);
    proxy.cancel().await.expect("Cancel");

    // Explicit concrete thread count is persisted as selected.
    proxy
        .start(r#"{"engine":{"threads":5}}"#)
        .await
        .expect("Start with explicit concrete threads");
    let options = lock(&rig.backend_stats).options.clone();
    assert_eq!(options[2].threads, 5);
    let (saved, _) = mg_asr_core::load_config_from(&rig.config_path).expect("saved config");
    assert_eq!(saved.engine.threads, Some(5));
    assert_eq!(saved.engine.beam, 2);
    assert!(!saved.engine.low_cpu);
    proxy.cancel().await.expect("Cancel");

    handle.join().expect("daemon clean join");
}

#[tokio::test]
async fn tui_start_delivery_none_is_honored_and_copy_last_uses_clipboard_safely() {
    let rig = TestRig::new();
    let handle = rig.start_daemon();
    let conn = rig.connect().await;
    let proxy = make_proxy(&conn).await;

    // CopyLast before anything finished -> clear error, no transcript.
    let err = proxy
        .copy_last()
        .await
        .expect_err("CopyLast idle must fail");
    let msg = dbus_error_text(&err);
    assert!(
        msg.contains("finished") || msg.contains("no transcript"),
        "unexpected CopyLast error: {msg}"
    );

    let mut req = base_request(Language::En, DeliveryIntent::None);
    req.engine.threads = None;
    let req_json = serde_json::to_string(&req).expect("req json");
    let mut events = proxy.receive_event().await.expect("subscribe Event signal");
    proxy.start(&req_json).await.expect("TUI Start");

    // While listening, CopyLast also fails and never leaks transcript text.
    let err = proxy
        .copy_last()
        .await
        .expect_err("CopyLast listening must fail");
    assert!(!dbus_error_text(&err).contains("hello"));

    proxy.stop().await.expect("Stop");
    let (text, delivery) = next_finished(&mut events, |ev| {
        ev.args()
            .map(|a| a.payload().to_string())
            .unwrap_or_default()
    })
    .await;
    assert_eq!(text, "HELLO WORLD.");
    assert_eq!(delivery, DeliveryIntent::None, "TUI delivery None honored");

    let (hook_text, hook_intent) = rig.delivery_rx.recv_timeout(TIMEOUT).expect("hook called");
    assert_eq!(hook_text, "HELLO WORLD.");
    assert_eq!(hook_intent, DeliveryIntent::None);

    // Explicit CopyLast copies processed text through clipboard sink.
    proxy.copy_last().await.expect("CopyLast after Finished");
    assert_eq!(
        lock(&rig.clipboard.copied).as_slice(),
        &["HELLO WORLD.".to_owned()]
    );

    // Clipboard failure returns clean error string that never leaks transcript.
    *lock(&rig.clipboard.fail_with) = Some("clipboard unavailable: fake helper missing".to_owned());
    let err = proxy
        .copy_last()
        .await
        .expect_err("CopyLast must fail cleanly");
    let msg = dbus_error_text(&err);
    assert!(
        msg.contains("clipboard"),
        "unexpected clipboard error: {msg}"
    );
    assert!(
        !msg.contains("HELLO") && !msg.contains("hello"),
        "leaked transcript: {msg}"
    );

    drop(events);
    handle.join().expect("daemon clean join");
}

#[tokio::test]
async fn second_daemon_name_taken_exits_cleanly_and_first_keeps_serving() {
    let rig1 = TestRig::new();
    let handle1 = rig1.start_daemon();
    let conn = rig1.connect().await;
    let proxy = make_proxy(&conn).await;

    // Second daemon on the same bus and same service name -> NameTaken clean exit.
    let rig2_config = rig1
        .config_path
        .parent()
        .expect("cfg parent")
        .join("second")
        .join("config.toml");
    let mut opts2 = rig1.options();
    opts2.config_path = Some(rig2_config.clone());
    opts2.bus_address = Some(rig1.bus_address.clone());
    match spawn_daemon(opts2).expect("second daemon start attempt") {
        SpawnedDaemon::NameTaken => {}
        SpawnedDaemon::Running(h) => {
            let _ = h.join();
            panic!("second daemon must get NameTaken and exit cleanly");
        }
    }
    assert!(
        !rig2_config.exists(),
        "NameTaken daemon must not write config or disrupt first"
    );

    // First daemon still owns the name and answers methods.
    assert!(name_has_owner(&conn, SERVICE_NAME).await);
    let snap = get_snapshot(&proxy).await;
    assert_eq!(snap.phase, SessionPhase::Idle);
    let doctor = doctor_json(&proxy).await;
    assert_eq!(doctor["dbus_running"], Value::Bool(true));

    // Also verify blocking `run_daemon` entry exits cleanly with NameTaken outcome.
    let mut opts3 = rig1.options();
    opts3.bus_address = Some(rig1.bus_address.clone());
    let blocking_result = tokio::task::spawn_blocking(move || run_daemon(opts3))
        .await
        .expect("join task");
    assert_eq!(
        blocking_result.expect("run_daemon ok"),
        DaemonExit::NameTaken
    );

    handle1.join().expect("first daemon clean join");
}

#[tokio::test]
async fn start_capture_failure_returns_error_and_daemon_keeps_serving() {
    struct FailingCapture;
    impl CaptureFactory for FailingCapture {
        fn spawn(
            &self,
            _source: InputSource,
        ) -> Result<(Box<dyn CaptureControl>, CrossReceiver<AudioEvent>), AudioError> {
            Err(AudioError::Unavailable(
                "fake capture source missing".to_owned(),
            ))
        }
    }

    let rig = TestRig::new();
    let mut opts = rig.options();
    opts.capture_factory = Some(Arc::new(FailingCapture));
    let handle = match spawn_daemon(opts).expect("spawn daemon") {
        SpawnedDaemon::Running(h) => h,
        SpawnedDaemon::NameTaken => panic!("unexpected NameTaken"),
    };
    let conn = rig.connect().await;
    let proxy = make_proxy(&conn).await;

    let req_json = serde_json::to_string(&base_request(Language::En, DeliveryIntent::Clipboard))
        .expect("request json");
    let err = proxy.start(&req_json).await.expect_err("Start must fail");
    let msg = dbus_error_text(&err);
    assert!(msg.contains("capture"), "unexpected capture error: {msg}");
    assert!(!msg.contains("hello") && !msg.contains("world"));

    // Daemon keeps serving GetSnapshot, Cancel, and Doctor without panic/hang.
    let snap = get_snapshot(&proxy).await;
    assert_eq!(snap.phase, SessionPhase::Error);
    proxy.cancel().await.expect("Cancel after failed start");
    assert_eq!(get_snapshot(&proxy).await.phase, SessionPhase::Idle);
    let doctor = doctor_json(&proxy).await;
    assert_eq!(doctor["dbus_running"], Value::Bool(true));

    handle.join().expect("daemon clean join");
}

#[test]
fn headless_without_display_serves_dbus_and_reports_missing_desktop_capabilities() {
    if std::env::var_os("MG_ASR_HEADLESS_CHILD").is_some() {
        run_headless_child();
        return;
    }

    let bus = PrivateBus::start();
    let temp = tempfile::Builder::new()
        .prefix("mg-asr-headless-")
        .tempdir_in("/tmp/opencode")
        .unwrap_or_else(|_| tempfile::tempdir().expect("temp dir"));
    let config_path = temp.path().join("cfg").join("config.toml");
    let exe = std::env::current_exe().expect("current test executable");
    let output = Command::new(exe)
        .args([
            "--exact",
            "headless_without_display_serves_dbus_and_reports_missing_desktop_capabilities",
            "--nocapture",
        ])
        .env("MG_ASR_HEADLESS_CHILD", "1")
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .env("MG_ASR_HEADLESS_CONFIG", &config_path)
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DISPLAY")
        .env_remove("XDG_SESSION_TYPE")
        .env_remove("XDG_CURRENT_DESKTOP")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run headless child process");

    assert!(
        output.status.success(),
        "headless child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn run_headless_child() {
    assert!(std::env::var_os("WAYLAND_DISPLAY").is_none());
    assert!(std::env::var_os("DISPLAY").is_none());
    assert!(!identity::graphical_session_plausible());

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build child tokio runtime");
    rt.block_on(async {
        let handle_rt = tokio::runtime::Handle::current();
        assert!(
            !identity::spawn_host_app_registration_if_plausible(
                &handle_rt,
                Duration::from_millis(50)
            ),
            "headless daemon must not spawn portal host-app registration"
        );

        let config_path = std::env::var_os("MG_ASR_HEADLESS_CONFIG")
            .expect("MG_ASR_HEADLESS_CONFIG")
            .into();
        let backend_stats = Arc::new(Mutex::new(FakeBackendStats::default()));
        let capture_sources = Arc::new(Mutex::new(Vec::new()));
        let clipboard = Arc::new(FakeClipboard::default());
        let (delivery_tx, _delivery_rx) = mpsc::channel();
        // bus_address None exercises default session-bus discovery via DBUS_SESSION_BUS_ADDRESS.
        let mut opts = build_fake_options(
            None,
            config_path,
            FakeKit {
                backend_stats,
                capture_sources,
                clipboard,
                delivery_tx,
            },
            None,
        );
        // Enable runner's host-app hook explicitly: graphical_session_plausible() is
        // false in this headless child so it must NOT touch portals or activate them.
        opts.register_host_app = true;
        let handle = match spawn_daemon(opts).expect("spawn headless daemon") {
            SpawnedDaemon::Running(h) => h,
            SpawnedDaemon::NameTaken => panic!("headless daemon got unexpected NameTaken"),
        };

        let conn = zbus::Connection::session()
            .await
            .expect("child session bus connect");
        let proxy = make_proxy(&conn).await;
        assert!(name_has_owner(&conn, SERVICE_NAME).await);
        assert_eq!(get_snapshot(&proxy).await.phase, SessionPhase::Idle);

        let doctor = doctor_json(&proxy).await;
        for key in REQUIRED_DOCTOR_KEYS {
            assert!(doctor.get(key).is_some(), "missing Doctor key {key}");
        }
        assert_eq!(doctor["session_type"], Value::Null);
        assert_eq!(doctor["desktop"], Value::Null);
        assert_eq!(doctor["dbus_running"], Value::Bool(true));
        assert_eq!(doctor["capabilities"]["clipboard"], Value::Bool(false));
        assert_eq!(
            doctor["capabilities"]["global_shortcuts"],
            Value::Bool(false)
        );
        assert_eq!(doctor["capabilities"]["auto_paste"], Value::Bool(false));
        let warnings = doctor["warnings"].as_array().expect("warnings array");
        assert!(!warnings.is_empty(), "headless warnings must be non-empty");
        let joined = warnings
            .iter()
            .filter_map(|w| w.as_str())
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        assert!(
            joined.contains("missing") && joined.contains("desktop"),
            "warnings should report missing desktop capabilities: {joined}"
        );

        // Toggle still works without display, and Doctor never leaks transcript text.
        let mut events = proxy
            .receive_event()
            .await
            .expect("subscribe headless events");
        proxy.toggle("en").await.expect("headless Toggle start");
        proxy.toggle("").await.expect("headless Toggle stop");
        let (text, _) = next_finished(&mut events, |ev| {
            ev.args()
                .map(|a| a.payload().to_string())
                .unwrap_or_default()
        })
        .await;
        assert_eq!(text, "HELLO WORLD.");
        let snap = get_snapshot(&proxy).await;
        assert_eq!(snap.processed_text, "HELLO WORLD.");

        let raw_doctor = proxy.doctor().await.expect("Doctor after session");
        assert!(
            !raw_doctor.contains("hello")
                && !raw_doctor.contains("HELLO")
                && !raw_doctor.contains("world"),
            "Doctor leaked transcript text"
        );

        drop(events);
        handle.join().expect("headless daemon clean join");
    });
}
