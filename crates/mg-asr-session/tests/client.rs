use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, unbounded};
use mg_asr_audio::{AudioError, AudioEvent};
use mg_asr_core::{
    AsrEvent, ClientError, InputDevice, InputKind, InputSource, Language, PostprocSettings,
    RuntimeEvent, SessionPhase, StartRequest, TuiClient, Word,
};
use mg_asr_engine::{AsrBackend, EngineError, EngineHandle, SessionOptions};
use mg_asr_session::{
    CaptureControl, CaptureFactory, EmbeddedClient, PostprocResources, RuntimeHandle,
};

const TIMEOUT: Duration = Duration::from_secs(5);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn word(text: &str) -> Word {
    Word {
        text: text.to_owned(),
        start_ms: 0,
        end_ms: 100,
        join: false,
    }
}

struct SimpleBackend {
    commit_on_finish: Vec<String>,
    pushed: Arc<Mutex<usize>>,
}

impl AsrBackend for SimpleBackend {
    fn start_stream(&mut self, _options: &SessionOptions) -> Result<(), EngineError> {
        Ok(())
    }

    fn push_stream(&mut self, _pcm: &[f32]) -> Result<Vec<AsrEvent>, EngineError> {
        *lock(&self.pushed) += 1;
        Ok(vec![mg_asr_core::AsrEvent::Partial {
            open: vec![word("livetail")],
            tail: Vec::new(),
        }])
    }

    fn finish_stream(&mut self) -> Result<Vec<AsrEvent>, EngineError> {
        Ok(vec![AsrEvent::Commit {
            words: self
                .commit_on_finish
                .iter()
                .map(|w| word(w))
                .collect::<Vec<_>>(),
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

struct DummyCaptureControl;
impl CaptureControl for DummyCaptureControl {
    fn stop(self: Box<Self>) {}
}

struct FakeFactory {
    spawn_error: Option<AudioError>,
    tx_keepalive: Mutex<Vec<Sender<AudioEvent>>>,
}

impl CaptureFactory for FakeFactory {
    fn spawn(
        &self,
        _source: InputSource,
    ) -> Result<(Box<dyn CaptureControl>, Receiver<AudioEvent>), AudioError> {
        if let Some(err) = &self.spawn_error {
            return Err(err.clone());
        }
        let (tx, rx) = unbounded();
        lock(&self.tx_keepalive).push(tx);
        Ok((Box::new(DummyCaptureControl), rx))
    }
}

fn make_runtime(words: &[&str], spawn_error: Option<AudioError>) -> Arc<RuntimeHandle> {
    let engine = EngineHandle::spawn(Box::new(SimpleBackend {
        commit_on_finish: words.iter().map(|w| (*w).to_owned()).collect(),
        pushed: Arc::new(Mutex::new(0)),
    }));
    let factory = FakeFactory {
        spawn_error,
        tx_keepalive: Mutex::new(Vec::new()),
    };
    Arc::new(RuntimeHandle::spawn_with_capture(
        engine,
        PostprocResources::default(),
        Arc::new(factory),
    ))
}

fn start_request() -> StartRequest {
    StartRequest {
        language: Language::En,
        input: InputSource::Microphone { device: None },
        postproc: PostprocSettings::default(),
        engine: mg_asr_core::EngineSettings::default(),
        delivery: mg_asr_core::DeliveryIntent::None,
    }
}

#[test]
fn embedded_client_is_send_sync_and_implements_tui_client_end_to_end() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<EmbeddedClient>();

    let runtime = make_runtime(&["Hello", "world"], None);
    let client: &dyn TuiClient = &EmbeddedClient::new(Arc::clone(&runtime));

    assert_eq!(client.snapshot().unwrap().phase, SessionPhase::Idle);
    let events = client.subscribe().expect("subscribe");

    client.start(start_request()).expect("start accepted");
    assert_eq!(client.snapshot().unwrap().phase, SessionPhase::Listening);
    assert_eq!(client.snapshot().unwrap().language, Some(Language::En));

    // Subscriber receives snapshots emitted by runtime.
    let deadline = std::time::Instant::now() + TIMEOUT;
    let mut saw_listening = false;
    while std::time::Instant::now() < deadline {
        match events.recv_timeout(Duration::from_millis(200)) {
            Ok(RuntimeEvent::Snapshot(s)) if s.phase == SessionPhase::Listening => {
                saw_listening = true;
                break;
            }
            Ok(_) => continue,
            Err(_) => break,
        }
    }
    assert!(
        saw_listening,
        "subscriber did not receive Listening snapshot"
    );

    // Second start while Listening is rejected and mapped to ClientError::Rejected.
    let err = client.start(start_request()).unwrap_err();
    assert!(
        matches!(err, ClientError::Rejected(_)),
        "expected Rejected(Busy), got {err:?}"
    );
    assert_eq!(client.snapshot().unwrap().phase, SessionPhase::Listening);

    client.stop().expect("stop accepted");
    let mut saw_finished_event = false;
    let deadline = std::time::Instant::now() + TIMEOUT;
    while std::time::Instant::now() < deadline {
        match events.recv_timeout(Duration::from_millis(200)) {
            Ok(RuntimeEvent::Finished { text, .. }) => {
                assert_eq!(text, "Hello world");
                saw_finished_event = true;
                break;
            }
            Ok(_) => continue,
            Err(_) => break,
        }
    }
    assert!(saw_finished_event, "expected Finished event on subscriber");
    let snap = client.snapshot().unwrap();
    assert_eq!(snap.phase, SessionPhase::Finished);
    assert_eq!(snap.raw_text, "Hello world");

    client.cancel().expect("cancel accepted");
    let snap = client.snapshot().unwrap();
    assert_eq!(snap.phase, SessionPhase::Idle);
    assert!(snap.raw_text.is_empty());
}

#[test]
fn missing_microphone_start_maps_capture_failure_to_client_unavailable_and_error_snapshot() {
    let runtime = make_runtime(
        &["unused"],
        Some(AudioError::Unavailable(
            "no microphone sources reported by audio server".to_owned(),
        )),
    );
    let client = EmbeddedClient::new(runtime);

    let err = TuiClient::start(&client, start_request()).unwrap_err();
    match err {
        ClientError::Unavailable(message) => {
            assert!(
                message.contains("no microphone sources reported"),
                "message should describe input error: {message}"
            );
        }
        other => panic!("expected Unavailable for missing mic, got {other:?}"),
    }

    let snap = client.snapshot().unwrap();
    assert_eq!(snap.phase, SessionPhase::Error);
    assert!(
        snap.error.unwrap_or_default().contains("no microphone"),
        "snapshot error holds clear input error"
    );
}

#[derive(Default)]
struct RecordingSink {
    copied: Mutex<Vec<String>>,
    fail_with: Option<String>,
}

impl mg_asr_core::ClipboardSink for RecordingSink {
    fn copy(&self, text: &str) -> Result<(), String> {
        if let Some(err) = &self.fail_with {
            return Err(err.clone());
        }
        lock(&self.copied).push(text.to_owned());
        Ok(())
    }
}

#[test]
fn copy_last_delegates_to_injected_clipboard_sink_or_reports_unavailable() {
    let runtime = make_runtime(&["first", "second"], None);
    {
        let bare = EmbeddedClient::new(Arc::clone(&runtime));
        let err = bare.copy_last().unwrap_err();
        assert!(matches!(err, ClientError::Unavailable(_)));
        assert!(!err.to_string().is_empty());
    }

    let sink = Arc::new(RecordingSink::default());
    let client = EmbeddedClient::new(runtime).with_clipboard_sink(sink.clone());
    TuiClient::start(&client, start_request()).unwrap();
    TuiClient::stop(&client).unwrap();
    let deadline = std::time::Instant::now() + TIMEOUT;
    while client.snapshot().unwrap().phase != SessionPhase::Finished
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(client.snapshot().unwrap().phase, SessionPhase::Finished);

    client.copy_last().expect("copy_last succeeds with sink");
    assert_eq!(lock(&sink.copied).last().unwrap(), "first second");

    client
        .copy_text("raw custom text")
        .expect("copy_text explicit");
    assert_eq!(lock(&sink.copied).last().unwrap(), "raw custom text");

    client.set_prefer_raw(true);
    client.copy_last().unwrap();
    assert_eq!(lock(&sink.copied).last().unwrap(), "first second");
}

#[test]
fn failing_clipboard_sink_error_maps_to_client_unavailable_without_transcript_leak() {
    let runtime = make_runtime(&["text"], None);
    let sink = Arc::new(RecordingSink {
        copied: Mutex::new(Vec::new()),
        fail_with: Some("wl-copy exited with status 1".to_owned()),
    });
    let client = EmbeddedClient::new(runtime).with_clipboard_sink(sink);
    let err = client.copy_text("sensitive words").unwrap_err();
    assert!(matches!(err, ClientError::Unavailable(ref m) if m.contains("wl-copy")));
    assert!(!err.to_string().contains("sensitive words"));
}

#[test]
fn list_inputs_delegates_to_lister_and_maps_audio_errors() {
    let runtime = make_runtime(&[], None);
    let called = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let called_clone = Arc::clone(&called);
    let client = EmbeddedClient::new(runtime).with_input_lister(move || {
        called_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(vec![InputDevice {
            id: "default-mic".to_owned(),
            label: "Default Mic".to_owned(),
            kind: InputKind::Microphone,
            is_default: true,
        }])
    });

    let inputs = client.list_inputs().expect("injected inputs");
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].id, "default-mic");
    assert_eq!(called.load(std::sync::atomic::Ordering::SeqCst), 1);

    let runtime2 = make_runtime(&[], None);
    let failing = EmbeddedClient::new(runtime2).with_input_lister(|| {
        Err(AudioError::Unavailable(
            "pactl not found on PATH".to_owned(),
        ))
    });
    let err = failing.list_inputs().unwrap_err();
    assert!(matches!(err, ClientError::Unavailable(ref m) if m.contains("pactl not found")));
}
