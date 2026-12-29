//! Real D-Bus integration tests for `DbusClient` (`TuiClient`) against a fake
//! backend/capture daemon on an isolated private session bus.

#![cfg(unix)]

use std::io::{BufRead, BufReader};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, unbounded};
use mg_asr_audio::{AudioError, AudioEvent, InputDevice, InputKind, InputSource};
use mg_asr_core::{
    AsrEvent, ClientError, DeliveryIntent, Language, RuntimeEvent, SessionPhase, StartRequest,
    TuiClient, Word,
};
use mg_asr_desktop::DbusClient;
use mg_asr_desktop::daemon::{DaemonHandle, DaemonOptions, SpawnedDaemon, spawn_daemon};
use mg_asr_desktop::service::ShortcutHooks;
use mg_asr_engine::{AsrBackend, EngineError, EngineHandle, SessionOptions};
use mg_asr_session::{CaptureControl, CaptureFactory, PostprocResources};
use tempfile::TempDir;

const TIMEOUT: Duration = Duration::from_secs(6);

struct PrivateBus {
    child: Child,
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
        reader.read_line(&mut line).expect("read bus address");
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

struct FakeBackend {
    lang: Language,
}

impl FakeBackend {
    fn words(&self) -> Vec<Word> {
        let texts: [&str; 2] = match self.lang {
            Language::En => ["alpha", "beta"],
            Language::Fa => ["سلام", "دنیا"],
        };
        texts
            .iter()
            .enumerate()
            .map(|(i, t)| Word {
                text: (*t).to_owned(),
                start_ms: (i as u64) * 120,
                end_ms: (i as u64) * 120 + 100,
                join: false,
            })
            .collect()
    }
}

impl AsrBackend for FakeBackend {
    fn start_stream(&mut self, options: &SessionOptions) -> Result<(), EngineError> {
        self.lang = options.language;
        Ok(())
    }

    fn push_stream(&mut self, _pcm: &[f32]) -> Result<Vec<AsrEvent>, EngineError> {
        Ok(Vec::new())
    }

    fn finish_stream(&mut self) -> Result<Vec<AsrEvent>, EngineError> {
        Ok(vec![AsrEvent::Commit {
            words: self.words(),
        }])
    }

    fn start_file(&mut self, _options: &SessionOptions) -> Result<(), EngineError> {
        Ok(())
    }

    fn push_file(&mut self, _pcm: &[f32]) -> Result<Vec<AsrEvent>, EngineError> {
        Ok(Vec::new())
    }

    fn finish_file(&mut self) -> Result<Vec<AsrEvent>, EngineError> {
        Ok(Vec::new())
    }

    fn cancel(&mut self) {}
}

struct FakeCaptureControl {
    _tx: crossbeam_channel::Sender<AudioEvent>,
}

impl CaptureControl for FakeCaptureControl {
    fn stop(self: Box<Self>) {}
}

struct FakeCaptureFactory;

impl CaptureFactory for FakeCaptureFactory {
    fn spawn(
        &self,
        _source: InputSource,
    ) -> Result<(Box<dyn CaptureControl>, Receiver<AudioEvent>), AudioError> {
        let (tx, rx) = unbounded::<AudioEvent>();
        Ok((Box::new(FakeCaptureControl { _tx: tx }), rx))
    }
}

struct FakeClipboard;

impl mg_asr_core::ClipboardSink for FakeClipboard {
    fn copy(&self, _text: &str) -> Result<(), String> {
        Ok(())
    }
}

struct FakeShortcutHooks;

impl ShortcutHooks for FakeShortcutHooks {
    fn backend_name(&self) -> String {
        "fake".to_owned()
    }
}

struct Rig {
    bus: PrivateBus,
    _temp: TempDir,
    config_path: std::path::PathBuf,
}

impl Rig {
    fn new() -> Self {
        let temp = tempfile::Builder::new()
            .prefix("mg-asr-dbus-client-test-")
            .tempdir_in("/tmp/opencode")
            .unwrap_or_else(|_| tempfile::tempdir().expect("tempdir"));
        let config_path = temp.path().join("xdg").join("config.toml");
        Self {
            bus: PrivateBus::start(),
            _temp: temp,
            config_path,
        }
    }

    fn start_daemon(&self) -> DaemonHandle {
        let options = DaemonOptions {
            hidden: true,
            bus_address: Some(self.bus.address.clone()),
            config_path: Some(self.config_path.clone()),
            engine: Some(EngineHandle::spawn(Box::new(FakeBackend {
                lang: Language::En,
            }))),
            capture_factory: Some(Arc::new(FakeCaptureFactory)),
            postproc_resources: Some(PostprocResources::default()),
            clipboard: Some(Arc::new(FakeClipboard)),
            clipboard_backend: Some("fake".to_owned()),
            input_lister: Some(Arc::new(|| {
                Ok(vec![InputDevice {
                    id: "fake-mic".to_owned(),
                    label: "Fake Microphone".to_owned(),
                    kind: InputKind::Microphone,
                    is_default: true,
                }])
            })),
            delivery_hooks: Some(Arc::new(NullDeliveryHooks)),
            shortcut_hooks: Some(Arc::new(FakeShortcutHooks)),
            prewarm_runtime: false,
            register_host_app: false,
            enable_shortcuts: false,
            ..DaemonOptions::default()
        };
        match spawn_daemon(options).expect("spawn daemon") {
            SpawnedDaemon::Running(h) => h,
            SpawnedDaemon::NameTaken => panic!("unexpected NameTaken"),
        }
    }
}

struct NullDeliveryHooks;

impl mg_asr_desktop::service::DeliveryHooks for NullDeliveryHooks {
    fn on_finished(&self, _text: &str, _intent: DeliveryIntent) {}
}

fn base_request(lang: Language, delivery: DeliveryIntent) -> StartRequest {
    StartRequest {
        language: lang,
        input: InputSource::Microphone { device: None },
        postproc: mg_asr_core::PostprocSettings::default(),
        engine: mg_asr_core::EngineSettings::default(),
        delivery,
    }
}

fn wait_for_event(
    rx: &crossbeam_channel::Receiver<RuntimeEvent>,
    label: &str,
    mut pred: impl FnMut(&RuntimeEvent) -> bool,
) {
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(ev) => {
                if pred(&ev) {
                    return;
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                panic!("{label}: event channel disconnected before expected event")
            }
        }
    }
    panic!("{label}: timed out waiting for expected event");
}

#[test]
fn dbus_client_implements_tui_client_with_per_subscriber_broadcast() {
    let rig = Rig::new();
    let daemon = rig.start_daemon();

    let client = DbusClient::connect_address(&rig.bus.address).expect("DbusClient connect");
    let snap = client.snapshot().expect("initial snapshot");
    assert_eq!(snap.phase, SessionPhase::Idle);

    let inputs = client.list_inputs().expect("list inputs");
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].id, "fake-mic");

    // Two independent subscribers must each receive the full event broadcast.
    let rx1 = client.subscribe().expect("subscribe 1");
    let rx2 = client.subscribe().expect("subscribe 2");

    client.toggle("fa").expect("toggle fa starts listening");
    for (label, rx) in [("rx1", &rx1), ("rx2", &rx2)] {
        // Drain initial snapshot events first, then find Listening (fa).
        wait_for_event(rx, label, |ev| {
            matches!(
                ev,
                RuntimeEvent::Snapshot(s)
                    if s.phase == SessionPhase::Listening && s.language == Some(Language::Fa)
            )
        });
    }
    assert_eq!(
        client.snapshot().expect("listening snapshot").language,
        Some(Language::Fa)
    );

    // CopyLast while listening is rejected without transcript text.
    let err = client
        .copy_last()
        .expect_err("copy_last while listening rejected");
    assert!(matches!(err, ClientError::Rejected(_)), "got {err:?}");
    assert!(!err.to_string().contains("سلام"));

    // Stop finishes session; both subscribers see Finished.
    client.stop().expect("stop listening");
    for (label, rx) in [("rx1", &rx1), ("rx2", &rx2)] {
        wait_for_event(
            rx,
            label,
            |ev| matches!(ev, RuntimeEvent::Finished { text, .. } if text.contains("سلام")),
        );
    }
    let fin = client.snapshot().expect("finished snapshot");
    assert_eq!(fin.phase, SessionPhase::Finished);
    assert!(fin.raw_text.contains("سلام"));

    // Cancel resets to Idle.
    client.cancel().expect("cancel to idle");
    assert_eq!(
        client.snapshot().expect("idle snap").phase,
        SessionPhase::Idle
    );

    // Start via TuiClient + duplicate start rejected (Busy -> Rejected) without leaks.
    client
        .start(base_request(Language::En, DeliveryIntent::None))
        .expect("TuiClient start en");
    let busy_err = client
        .start(base_request(Language::En, DeliveryIntent::None))
        .expect_err("second start while listening rejected");
    assert!(
        matches!(busy_err, ClientError::Rejected(_)),
        "got {busy_err:?}"
    );
    assert!(!busy_err.to_string().contains("alpha"));
    assert_eq!(client.snapshot().unwrap().phase, SessionPhase::Listening);

    // Drop the TUI client: listener threads must stop and close subscriber channels,
    // while the daemon keeps running and keeps its active Listening session!
    drop(client);
    for rx in [&rx1, &rx2] {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(_) => continue, // drain remaining buffered events
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                    assert!(
                        Instant::now() < deadline,
                        "subscriber channel did not disconnect after DbusClient drop"
                    );
                }
            }
        }
    }

    // Fresh connection proves daemon survived client drop and never cancelled session.
    let reattached = DbusClient::connect_address(&rig.bus.address).expect("reattach DbusClient");
    let still = reattached.snapshot().expect("snapshot after detach");
    assert_eq!(
        still.phase,
        SessionPhase::Listening,
        "daemon session remains Listening after TUI client drop"
    );

    drop(reattached);
    daemon.join().expect("daemon clean join");
}

#[test]
fn dbus_client_maps_unavailable_service_and_bad_address_without_panicking() {
    let rig = Rig::new();
    // Bus running, no daemon owning org.mgasr.MgAsr.
    let client = DbusClient::connect_address(&rig.bus.address).expect("connect to bare bus");
    let err = client
        .snapshot()
        .expect_err("GetSnapshot without owner fails");
    assert!(
        matches!(err, ClientError::Unavailable(_)),
        "expected Unavailable, got {err:?}"
    );

    let bad_addr = format!("unix:path={}/no-such-bus.sock", rig._temp.path().display());
    let err = DbusClient::connect_address(&bad_addr).expect_err("connect to missing socket fails");
    assert!(matches!(err, ClientError::Unavailable(_)), "got {err:?}");
}
