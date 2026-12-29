use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use mg_asr_audio::{AudioError, AudioEvent};
use mg_asr_core::{
    AsrEvent, DeliveryIntent, EngineSettings, InputSource, Language, PostprocSettings,
    RuntimeCommand, RuntimeError, RuntimeEvent, SessionPhase, SessionSnapshot, StartRequest, Word,
};
use mg_asr_engine::{AsrBackend, EngineError, EngineHandle, SessionOptions};
use mg_asr_post::{PostError, Punctuator};
use mg_asr_session::{CaptureControl, CaptureFactory, PostprocResources, RuntimeHandle};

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

fn commit(words: &[&str]) -> AsrEvent {
    AsrEvent::Commit {
        words: words.iter().map(|w| word(w)).collect(),
    }
}

fn partial(text: &str) -> AsrEvent {
    AsrEvent::Partial {
        open: vec![word(text)],
        tail: Vec::new(),
    }
}

fn base_request(language: Language) -> StartRequest {
    StartRequest {
        language,
        input: InputSource::Microphone { device: None },
        postproc: PostprocSettings {
            enabled: true,
            normalize: true,
            english_punctuation: false,
            persian_punctuation: false,
        },
        engine: EngineSettings {
            threads: None,
            beam: 4,
            low_cpu: false,
        },
        delivery: DeliveryIntent::Clipboard,
    }
}

type Gate = (Sender<()>, Receiver<()>);

#[derive(Default)]
struct FakeBackendShared {
    start_stream_options: Vec<SessionOptions>,
    start_file_calls: usize,
    pushed_chunks: Vec<Vec<f32>>,
    finish_stream_calls: usize,
    cancel_calls: usize,
    push_results: VecDeque<Result<Vec<AsrEvent>, EngineError>>,
    default_push_events: Vec<AsrEvent>,
    finish_events: Vec<AsrEvent>,
    start_error: Option<EngineError>,
    finish_error: Option<EngineError>,
}

struct FakeBackend {
    shared: Arc<Mutex<FakeBackendShared>>,
    block_first_push: Option<Gate>,
    block_finish: Option<Gate>,
}

impl FakeBackend {
    fn new(shared: &Arc<Mutex<FakeBackendShared>>) -> Self {
        Self {
            shared: Arc::clone(shared),
            block_first_push: None,
            block_finish: None,
        }
    }
}

impl AsrBackend for FakeBackend {
    fn start_stream(&mut self, options: &SessionOptions) -> Result<(), EngineError> {
        let mut state = lock(&self.shared);
        state.start_stream_options.push(*options);
        match &state.start_error {
            Some(err) => Err(err.clone()),
            None => Ok(()),
        }
    }

    fn push_stream(&mut self, pcm: &[f32]) -> Result<Vec<AsrEvent>, EngineError> {
        let (scripted, default_events) = {
            let mut state = lock(&self.shared);
            state.pushed_chunks.push(pcm.to_vec());
            let scripted = state.push_results.pop_front();
            (scripted, state.default_push_events.clone())
        };
        if let Some((entered_tx, release_rx)) = self.block_first_push.take() {
            let _ = entered_tx.send(());
            let _ = release_rx.recv_timeout(TIMEOUT);
        }
        scripted.unwrap_or(Ok(default_events))
    }

    fn finish_stream(&mut self) -> Result<Vec<AsrEvent>, EngineError> {
        let (events, err) = {
            let mut state = lock(&self.shared);
            state.finish_stream_calls += 1;
            (state.finish_events.clone(), state.finish_error.clone())
        };
        if let Some((entered_tx, release_rx)) = self.block_finish.take() {
            let _ = entered_tx.send(());
            let _ = release_rx.recv_timeout(TIMEOUT);
        }
        match err {
            Some(err) => Err(err),
            None => Ok(events),
        }
    }

    fn start_file(&mut self, _options: &SessionOptions) -> Result<(), EngineError> {
        lock(&self.shared).start_file_calls += 1;
        Ok(())
    }

    fn push_file(&mut self, _pcm: &[f32]) -> Result<Vec<AsrEvent>, EngineError> {
        Err(EngineError::Backend("unexpected file push".to_owned()))
    }

    fn finish_file(&mut self) -> Result<Vec<AsrEvent>, EngineError> {
        Err(EngineError::Backend("unexpected file finish".to_owned()))
    }

    fn cancel(&mut self) {
        lock(&self.shared).cancel_calls += 1;
    }
}

#[derive(Default)]
struct FakeCaptureShared {
    sources: Vec<InputSource>,
    senders: Vec<Sender<AudioEvent>>,
    stop_count: usize,
    spawn_error: Option<AudioError>,
}

struct FakeCaptureControl {
    shared: Arc<Mutex<FakeCaptureShared>>,
}

impl CaptureControl for FakeCaptureControl {
    fn stop(self: Box<Self>) {
        lock(&self.shared).stop_count += 1;
    }
}

struct FakeCaptureFactory {
    shared: Arc<Mutex<FakeCaptureShared>>,
}

impl FakeCaptureFactory {
    fn new() -> (Self, Arc<Mutex<FakeCaptureShared>>) {
        let shared = Arc::new(Mutex::new(FakeCaptureShared::default()));
        (
            Self {
                shared: Arc::clone(&shared),
            },
            shared,
        )
    }
}

impl CaptureFactory for FakeCaptureFactory {
    fn spawn(
        &self,
        source: InputSource,
    ) -> Result<(Box<dyn CaptureControl>, Receiver<AudioEvent>), AudioError> {
        let mut shared = lock(&self.shared);
        if let Some(err) = &shared.spawn_error {
            return Err(err.clone());
        }
        let (tx, rx) = unbounded::<AudioEvent>();
        shared.sources.push(source);
        shared.senders.push(tx);
        Ok((
            Box::new(FakeCaptureControl {
                shared: Arc::clone(&self.shared),
            }),
            rx,
        ))
    }
}

struct ShoutingPunctuator;

impl Punctuator for ShoutingPunctuator {
    fn id(&self) -> &'static str {
        "stub-shout"
    }

    fn punctuate(&self, text: &str) -> Result<String, PostError> {
        let upper = text.to_uppercase();
        if upper.is_empty() {
            Ok(upper)
        } else {
            Ok(format!("{upper}."))
        }
    }
}

struct FailingPunctuator;

impl Punctuator for FailingPunctuator {
    fn id(&self) -> &'static str {
        "stub-failing"
    }

    fn punctuate(&self, _text: &str) -> Result<String, PostError> {
        Err(PostError::PunctuatorFailed("model crashed".to_owned()))
    }
}

struct Harness {
    handle: RuntimeHandle,
    backend: Arc<Mutex<FakeBackendShared>>,
    capture: Arc<Mutex<FakeCaptureShared>>,
}

impl Harness {
    fn new(resources: PostprocResources, backend_setup: impl FnOnce(&mut FakeBackend)) -> Self {
        let backend_shared = Arc::new(Mutex::new(FakeBackendShared::default()));
        let mut backend = FakeBackend::new(&backend_shared);
        backend_setup(&mut backend);
        let engine = EngineHandle::spawn(Box::new(backend));
        let (factory, capture_shared) = FakeCaptureFactory::new();
        let handle = RuntimeHandle::spawn_with_capture(engine, resources, Arc::new(factory));
        Self {
            handle,
            backend: backend_shared,
            capture: capture_shared,
        }
    }

    fn start(&self, request: &StartRequest) -> SessionSnapshot {
        self.handle
            .command(RuntimeCommand::Start(request.clone()))
            .expect("start command accepted");
        self.wait_snapshot(|s| s.phase == SessionPhase::Listening)
    }

    fn send_audio(&self, session_index: usize, event: AudioEvent) {
        let tx = lock(&self.capture)
            .senders
            .get(session_index)
            .expect("capture session exists")
            .clone();
        // Receiver is dropped by runtime on stop/cancel/error; late sends simply fail.
        let _ = tx.send(event);
    }

    fn recv(&self) -> RuntimeEvent {
        self.handle
            .events()
            .recv_timeout(TIMEOUT)
            .expect("runtime event before timeout")
    }

    fn wait_snapshot(&self, mut pred: impl FnMut(&SessionSnapshot) -> bool) -> SessionSnapshot {
        loop {
            if let RuntimeEvent::Snapshot(snapshot) = self.recv()
                && pred(&snapshot)
            {
                return snapshot;
            }
        }
    }

    fn stop_and_collect_finished(&self) -> (String, DeliveryIntent, Vec<RuntimeEvent>) {
        self.handle
            .command(RuntimeCommand::Stop)
            .expect("stop command accepted");
        let mut seen = Vec::new();
        loop {
            let event = self.recv();
            let found = match &event {
                RuntimeEvent::Finished { text, delivery } => Some((text.clone(), *delivery)),
                _ => None,
            };
            seen.push(event);
            if let Some((text, delivery)) = found {
                return (text, delivery, seen);
            }
        }
    }

    fn assert_no_terminal_for(&self, duration: Duration) {
        self.drain_asserting(duration, true);
    }

    fn assert_no_finished_for(&self, duration: Duration) {
        self.drain_asserting(duration, false);
    }

    fn drain_asserting(&self, duration: Duration, forbid_error: bool) {
        let deadline = Instant::now() + duration;
        loop {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            match self.handle.events().recv_timeout(deadline - now) {
                Ok(RuntimeEvent::Finished { .. }) => {
                    panic!("unexpected Finished event after session already terminated")
                }
                Ok(RuntimeEvent::Error(message)) if forbid_error => {
                    panic!("unexpected Error event: {message}")
                }
                Ok(RuntimeEvent::Snapshot(_) | RuntimeEvent::Error(_)) => {}
                Err(_) => break,
            }
        }
    }
}

fn last_snapshot_in(events: &[RuntimeEvent]) -> &SessionSnapshot {
    events
        .iter()
        .rev()
        .find_map(|event| match event {
            RuntimeEvent::Snapshot(snapshot) => Some(snapshot),
            _ => None,
        })
        .expect("at least one snapshot before terminal event")
}

fn wait_for(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "condition not met before timeout"
        );
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn start_emits_listening_snapshot_and_forwards_audio_unchanged() {
    let harness = Harness::new(PostprocResources::default(), |backend| {
        lock(&backend.shared).default_push_events = vec![partial("hello")];
    });

    let mut request = base_request(Language::En);
    request.engine = EngineSettings {
        threads: Some(3),
        beam: 5,
        low_cpu: true,
    };
    request.postproc.normalize = false;

    let initial = harness.start(&request);
    assert_eq!(initial.phase, SessionPhase::Listening);
    assert_eq!(initial.language, Some(Language::En));
    assert_eq!(initial.input, Some(request.input.clone()));
    assert_eq!(initial.postproc, request.postproc);
    assert_eq!(initial.raw_text, "");
    assert_eq!(initial.partial_text, "");
    assert_eq!(initial.processed_text, "");
    assert!(initial.segments.is_empty());
    assert_eq!(initial.error, None);
    assert!(initial.elapsed_ms < 1_000);

    let options = lock(&harness.backend).start_stream_options.clone();
    assert_eq!(
        options,
        vec![SessionOptions {
            language: Language::En,
            threads: 3,
            beam: 5,
            low_cpu: true,
        }]
    );

    let chunk = vec![0.25_f32; 1600];
    harness.send_audio(0, AudioEvent::Chunk(chunk.clone()));

    let partial_snapshot = harness.wait_snapshot(|s| s.partial_text == "hello");
    assert_eq!(partial_snapshot.raw_text, "");
    assert_eq!(partial_snapshot.partial_text, "hello");
    assert_eq!(partial_snapshot.phase, SessionPhase::Listening);

    let backend = lock(&harness.backend);
    assert_eq!(backend.pushed_chunks, vec![chunk]);
    assert_eq!(backend.start_file_calls, 0);
}

#[test]
fn finalized_segment_emits_raw_first_then_processed_snapshot() {
    let resources = PostprocResources {
        english: Some(Arc::new(ShoutingPunctuator)),
        persian: None,
    };
    let harness = Harness::new(resources, |backend| {
        lock(&backend.shared).push_results.push_back(Ok(vec![
            commit(&["hello", "world"]),
            AsrEvent::Eou {
                at_ms: 400,
                probability: 0.95,
            },
            AsrEvent::Commit { words: Vec::new() },
        ]));
    });

    let mut request = base_request(Language::En);
    request.postproc.english_punctuation = true;
    request.postproc.normalize = false;
    harness.start(&request);

    harness.send_audio(0, AudioEvent::Chunk(vec![0.1; 1600]));

    // Raw-first snapshot must arrive before any processed snapshot for segment 0.
    let raw_first = harness.wait_snapshot(|s| s.segments.len() == 1);
    assert_eq!(raw_first.segments[0].index, 0);
    assert_eq!(raw_first.segments[0].raw, "hello world");
    assert_eq!(raw_first.segments[0].processed, "hello world");
    assert!(raw_first.segments[0].stages.is_empty());
    assert!(!raw_first.segments[0].pending);
    assert_eq!(raw_first.segments[0].fallback, None);

    // The very next event is the processed snapshot (no intermediate snapshots).
    let next = harness.recv();
    let RuntimeEvent::Snapshot(processed) = next else {
        panic!("expected processed snapshot right after raw-first, got {next:?}");
    };
    assert_eq!(processed.segments.len(), 1);
    assert_eq!(processed.segments[0].index, 0);
    assert_eq!(
        processed.segments[0].raw, "hello world",
        "raw stays immutable"
    );
    assert_eq!(processed.segments[0].processed, "HELLO WORLD.");
    assert_eq!(processed.segments[0].stages, vec!["stub-shout".to_owned()]);
    assert!(!processed.segments[0].pending);
    assert_eq!(processed.segments[0].fallback, None);
    assert_eq!(processed.raw_text, "hello world");
    assert_eq!(processed.processed_text, "HELLO WORLD.");

    // Raw-only snapshot earlier did not overwrite raw words when processed arrived.
    assert_eq!(raw_first.raw_text, processed.raw_text);
}

#[test]
fn punctuator_failure_falls_back_and_keeps_raw_intact() {
    let resources = PostprocResources {
        english: Some(Arc::new(FailingPunctuator)),
        persian: None,
    };
    let harness = Harness::new(resources, |backend| {
        lock(&backend.shared).push_results.push_back(Ok(vec![
            commit(&["Hello", "WORLD"]),
            AsrEvent::Eou {
                at_ms: 300,
                probability: 0.9,
            },
            AsrEvent::Commit { words: Vec::new() },
        ]));
    });

    let mut request = base_request(Language::En);
    request.postproc.english_punctuation = true;
    request.postproc.normalize = true;
    harness.start(&request);
    harness.send_audio(0, AudioEvent::Chunk(vec![0.1; 1600]));

    let processed = harness.wait_snapshot(|s| {
        s.segments
            .first()
            .is_some_and(|seg| !seg.stages.is_empty() || seg.fallback.is_some())
    });
    assert_eq!(processed.segments[0].raw, "Hello WORLD");
    assert_eq!(
        processed.segments[0].fallback.as_deref(),
        Some("punctuator_failed")
    );
    assert_eq!(processed.segments[0].stages, vec!["normalize".to_owned()]);
    assert!(!processed.segments[0].processed.is_empty());
}

#[test]
fn stop_finishes_capture_and_engine_finalizes_tail_and_delivers_processed_text() {
    let resources = PostprocResources {
        english: Some(Arc::new(ShoutingPunctuator)),
        persian: None,
    };
    let harness = Harness::new(resources, |backend| {
        let mut state = lock(&backend.shared);
        state.push_results.push_back(Ok(vec![commit(&["hello"])]));
        state.finish_events = vec![commit(&["world"])];
    });

    let mut request = base_request(Language::En);
    request.postproc.english_punctuation = true;
    request.postproc.normalize = false;
    request.delivery = DeliveryIntent::ClipboardAndPaste;
    harness.start(&request);

    harness.send_audio(0, AudioEvent::Chunk(vec![0.2; 1600]));
    let committed = harness.wait_snapshot(|s| s.raw_text == "hello");
    assert_eq!(committed.segments.len(), 0);
    assert_eq!(
        committed.processed_text, "hello",
        "raw fallback before segments"
    );

    let (text, delivery, events) = harness.stop_and_collect_finished();
    assert_eq!(delivery, DeliveryIntent::ClipboardAndPaste);
    assert_eq!(text, "HELLO WORLD.");

    let fin_count = events
        .iter()
        .filter(|e| matches!(e, RuntimeEvent::Finished { .. }))
        .count();
    assert_eq!(fin_count, 1);

    // Raw-first then processed also holds for the tail finalized by Transcript::finish().
    let tail_views: Vec<&mg_asr_core::SegmentView> = events
        .iter()
        .filter_map(|e| match e {
            RuntimeEvent::Snapshot(s) if !s.segments.is_empty() => Some(&s.segments[0]),
            _ => None,
        })
        .collect();
    assert!(tail_views.len() >= 2);
    assert_eq!(tail_views[0].raw, "hello world");
    assert_eq!(tail_views[0].processed, "hello world");
    assert!(tail_views[0].stages.is_empty());
    assert_eq!(tail_views.last().unwrap().processed, "HELLO WORLD.");

    let final_snap = last_snapshot_in(&events);
    assert_eq!(final_snap.phase, SessionPhase::Finished);
    assert_eq!(final_snap.language, Some(Language::En));
    assert_eq!(final_snap.input, Some(request.input.clone()));
    assert_eq!(final_snap.raw_text, "hello world");
    assert_eq!(final_snap.partial_text, "");
    assert_eq!(final_snap.processed_text, text);
    assert_eq!(final_snap.error, None);

    assert_eq!(lock(&harness.capture).stop_count, 1);
    {
        let backend = lock(&harness.backend);
        assert_eq!(backend.finish_stream_calls, 1);
        assert_eq!(backend.pushed_chunks.len(), 1);
    }

    // Audio arriving after Stop is never forwarded to the engine.
    harness.send_audio(0, AudioEvent::Chunk(vec![0.9; 1600]));
    thread::sleep(Duration::from_millis(50));
    assert_eq!(lock(&harness.backend).pushed_chunks.len(), 1);

    // Stop after Finished is a no-op and never emits a second Finished.
    harness
        .handle
        .command(RuntimeCommand::Stop)
        .expect("idempotent stop after finished");
    harness.assert_no_finished_for(Duration::from_millis(100));
    assert_eq!(lock(&harness.backend).finish_stream_calls, 1);
}

#[test]
fn stop_finished_text_uses_delivery_intents_and_raw_fallback_when_postproc_disabled() {
    for (delivery, enabled) in [
        (DeliveryIntent::None, false),
        (DeliveryIntent::Clipboard, true),
        (DeliveryIntent::ClipboardAndPaste, false),
    ] {
        let resources = PostprocResources {
            english: Some(Arc::new(ShoutingPunctuator)),
            persian: None,
        };
        let harness = Harness::new(resources, |backend| {
            lock(&backend.shared).finish_events = vec![commit(&["hello", "world"])];
        });
        let mut request = base_request(Language::En);
        request.delivery = delivery;
        request.postproc.enabled = enabled;
        request.postproc.english_punctuation = true;
        harness.start(&request);

        let (text, got_delivery, events) = harness.stop_and_collect_finished();
        assert_eq!(got_delivery, delivery);
        let expected = if enabled {
            "HELLO WORLD."
        } else {
            "hello world"
        };
        assert_eq!(text, expected);
        assert_eq!(last_snapshot_in(&events).processed_text, expected);
    }
}

#[test]
fn cancel_discards_transcript_returns_to_idle_and_emits_no_finished() {
    let harness = Harness::new(PostprocResources::default(), |backend| {
        lock(&backend.shared).default_push_events = vec![commit(&["discarded"]), partial("draft")];
    });
    let request = base_request(Language::En);
    harness.start(&request);

    harness.send_audio(0, AudioEvent::Chunk(vec![0.3; 1600]));
    harness.wait_snapshot(|s| s.raw_text == "discarded" && s.partial_text == "draft");

    harness
        .handle
        .command(RuntimeCommand::Cancel)
        .expect("cancel accepted");

    let idle = harness.wait_snapshot(|s| s.phase == SessionPhase::Idle);
    assert_eq!(idle.raw_text, "");
    assert_eq!(idle.partial_text, "");
    assert_eq!(idle.processed_text, "");
    assert!(idle.segments.is_empty());
    assert_eq!(idle.language, None);
    assert_eq!(idle.input, None);
    assert_eq!(idle.error, None);
    assert_eq!(idle.elapsed_ms, 0);

    assert_eq!(lock(&harness.capture).stop_count, 1);
    wait_for(|| lock(&harness.backend).cancel_calls >= 1);
    assert_eq!(lock(&harness.backend).finish_stream_calls, 0);

    // Late engine events (Cancelled, etc.) while Idle must not produce Finished or Error.
    harness.assert_no_terminal_for(Duration::from_millis(150));
}

#[test]
fn start_while_listening_or_finishing_returns_busy_synchronously() {
    let (entered_tx, entered_rx) = unbounded::<()>();
    let (release_tx, release_rx) = unbounded::<()>();
    let backend_shared = Arc::new(Mutex::new(FakeBackendShared {
        finish_events: vec![commit(&["done"])],
        ..Default::default()
    }));
    let mut backend = FakeBackend::new(&backend_shared);
    backend.block_finish = Some((entered_tx, release_rx));
    let engine = EngineHandle::spawn(Box::new(backend));
    let (factory, capture_shared) = FakeCaptureFactory::new();
    let handle =
        RuntimeHandle::spawn_with_capture(engine, PostprocResources::default(), Arc::new(factory));

    let first_request = base_request(Language::En);
    handle
        .command(RuntimeCommand::Start(first_request.clone()))
        .expect("first start");
    handle
        .events()
        .recv_timeout(TIMEOUT)
        .expect("listening snapshot");

    // Start while Listening returns Busy and does not replace the active session.
    let mut second_request = base_request(Language::Fa);
    second_request.engine.beam = 7;
    let err = handle
        .command(RuntimeCommand::Start(second_request.clone()))
        .expect_err("start while listening must be Busy");
    assert_eq!(err, RuntimeError::Busy);

    assert_eq!(lock(&capture_shared).sources.len(), 1);
    assert_eq!(lock(&backend_shared).start_stream_options.len(), 1);

    // Enter Finishing by blocking engine finish_stream on the gate.
    handle.command(RuntimeCommand::Stop).expect("stop 1");
    entered_rx
        .recv_timeout(TIMEOUT)
        .expect("engine entered finish");

    let err_finishing = handle
        .command(RuntimeCommand::Start(second_request))
        .expect_err("start while finishing must be Busy");
    assert_eq!(err_finishing, RuntimeError::Busy);
    assert_eq!(lock(&capture_shared).sources.len(), 1);
    assert_eq!(lock(&capture_shared).stop_count, 1);

    // Repeated Stop during Finishing is idempotent (does not block on engine gate or double-finish).
    handle.command(RuntimeCommand::Stop).expect("stop 2");
    handle.command(RuntimeCommand::Stop).expect("stop 3");

    release_tx.send(()).expect("release finish gate");
    let mut finished_events = Vec::new();
    loop {
        let event = handle
            .events()
            .recv_timeout(TIMEOUT)
            .expect("event before timeout");
        let is_finished = matches!(event, RuntimeEvent::Finished { .. });
        finished_events.push(event);
        if is_finished {
            break;
        }
    }
    assert_eq!(
        lock(&backend_shared).finish_stream_calls,
        1,
        "engine finish called once despite repeated Stop"
    );
    assert_eq!(lock(&backend_shared).start_stream_options.len(), 1);
    assert_eq!(
        finished_events
            .iter()
            .filter(|e| matches!(e, RuntimeEvent::Finished { .. }))
            .count(),
        1
    );
    assert_eq!(
        last_snapshot_in(&finished_events).phase,
        SessionPhase::Finished
    );
}

#[test]
fn settings_come_from_start_request_and_restart_changes_language_and_defaults() {
    let backend_shared = Arc::new(Mutex::new(FakeBackendShared::default()));
    let engine = EngineHandle::spawn(Box::new(FakeBackend::new(&backend_shared)));
    let (factory, _capture) = FakeCaptureFactory::new();
    let handle =
        RuntimeHandle::spawn_with_capture(engine, PostprocResources::default(), Arc::new(factory));

    let mut first = base_request(Language::En);
    first.engine = EngineSettings {
        threads: Some(2),
        beam: 3,
        low_cpu: true,
    };
    first.postproc = PostprocSettings {
        enabled: true,
        normalize: false,
        english_punctuation: false,
        persian_punctuation: false,
    };
    first.delivery = DeliveryIntent::None;
    handle
        .command(RuntimeCommand::Start(first.clone()))
        .expect("start en");

    let snap1 = loop {
        if let RuntimeEvent::Snapshot(s) = handle.events().recv_timeout(TIMEOUT).expect("snapshot")
            && s.phase == SessionPhase::Listening
        {
            break s;
        }
    };
    assert_eq!(snap1.language, Some(Language::En));
    assert_eq!(snap1.postproc, first.postproc);

    handle.command(RuntimeCommand::Stop).expect("stop en");
    loop {
        if let RuntimeEvent::Finished { text, delivery } =
            handle.events().recv_timeout(TIMEOUT).unwrap()
        {
            assert_eq!(delivery, DeliveryIntent::None);
            assert_eq!(text, "");
            break;
        }
    }

    // Restart on the same engine with a new language and threads: None (default 4).
    let mut second = base_request(Language::Fa);
    second.engine = EngineSettings {
        threads: None,
        beam: 6,
        low_cpu: false,
    };
    second.postproc = PostprocSettings {
        enabled: false,
        normalize: false,
        english_punctuation: true,
        persian_punctuation: false,
    };
    handle
        .command(RuntimeCommand::Start(second.clone()))
        .expect("start fa");
    let snap2 = loop {
        let ev = handle.events().recv_timeout(TIMEOUT).expect("snapshot");
        if let RuntimeEvent::Snapshot(s) = ev
            && s.phase == SessionPhase::Listening
        {
            break s;
        }
    };
    assert_eq!(snap2.language, Some(Language::Fa));
    assert_eq!(snap2.postproc, second.postproc);

    let opts = lock(&backend_shared).start_stream_options.clone();
    assert_eq!(opts.len(), 2);
    assert_eq!(
        opts[0],
        SessionOptions {
            language: Language::En,
            threads: 2,
            beam: 3,
            low_cpu: true,
        }
    );
    assert_eq!(
        opts[1],
        SessionOptions {
            language: Language::Fa,
            threads: 4,
            beam: 6,
            low_cpu: false,
        }
    );
    assert_eq!(lock(&backend_shared).start_file_calls, 0);

    handle.command(RuntimeCommand::Shutdown).expect("shutdown");
}

#[test]
fn capture_source_loss_and_failed_transition_to_error_without_finished() {
    for event in [
        AudioEvent::SourceLost("audio source lost: headset unplugged".to_owned()),
        AudioEvent::Failed("capture device read failed".to_owned()),
    ] {
        let expected_fragment = match &event {
            AudioEvent::SourceLost(m) | AudioEvent::Failed(m) => m.clone(),
            AudioEvent::Chunk(_) => unreachable!(),
        };
        let harness = Harness::new(PostprocResources::default(), |backend| {
            lock(&backend.shared).default_push_events = vec![commit(&["partial words"])];
        });
        harness.start(&base_request(Language::En));
        harness.send_audio(0, AudioEvent::Chunk(vec![0.1; 1600]));
        harness.wait_snapshot(|s| s.raw_text == "partial words");

        harness.send_audio(0, event);

        let mut seen_snapshots = Vec::new();
        let error_message: String = loop {
            let ev = harness.recv();
            if let RuntimeEvent::Snapshot(s) = &ev {
                seen_snapshots.push(s.clone());
            }
            if let RuntimeEvent::Error(message) = &ev {
                break message.clone();
            }
            assert!(
                !matches!(ev, RuntimeEvent::Finished { .. }),
                "SourceLost/Failed must never emit Finished"
            );
        };
        assert!(error_message.contains(&expected_fragment));
        let error_snapshot = seen_snapshots
            .iter()
            .rev()
            .find(|s| s.phase == SessionPhase::Error)
            .expect("Error snapshot emitted before/with Error event");
        assert_eq!(
            error_snapshot.error.as_deref(),
            Some(error_message.as_str())
        );
        assert_eq!(
            error_snapshot.raw_text, "partial words",
            "raw kept visible on error"
        );

        assert!(lock(&harness.capture).stop_count >= 1);
        wait_for(|| lock(&harness.backend).cancel_calls >= 1);
        harness.assert_no_finished_for(Duration::from_millis(100));

        // Restart from Error starts a clean Listening session with cleared error.
        let restarted = harness.start(&base_request(Language::En));
        assert_eq!(restarted.error, None);
        assert_eq!(restarted.raw_text, "");
        assert!(restarted.segments.is_empty());
    }
}

#[test]
fn engine_push_and_finish_failures_transition_to_error_without_finished() {
    let sentinel = "BACKEND_STDERR_TRANSCRIPT_SENTINEL_7A21";

    // 1. Failure on push_stream while Listening.
    let harness = Harness::new(PostprocResources::default(), |backend| {
        lock(&backend.shared)
            .push_results
            .push_back(Err(EngineError::Backend(format!(
                "backend stderr: {sentinel}"
            ))));
    });
    harness.start(&base_request(Language::En));
    harness.send_audio(0, AudioEvent::Chunk(vec![0.4; 1600]));

    let mut error_snap: Option<SessionSnapshot> = None;
    loop {
        match harness.recv() {
            RuntimeEvent::Snapshot(s) if s.phase == SessionPhase::Error => {
                let error = s.error.as_deref().expect("error snapshot message");
                assert!(!error.contains(sentinel), "snapshot leaked: {error}");
                assert!(error.contains("backend"), "unexpected error: {error}");
                error_snap = Some(s);
            }
            RuntimeEvent::Error(message) => {
                assert!(!message.contains(sentinel), "error leaked: {message}");
                assert!(message.contains("backend"), "unexpected error: {message}");
                break;
            }
            RuntimeEvent::Finished { .. } => panic!("no Finished allowed on engine failure"),
            _ => {}
        }
    }
    assert!(error_snap.is_some(), "Error snapshot emitted");
    assert!(lock(&harness.capture).stop_count >= 1);
    harness.assert_no_finished_for(Duration::from_millis(100));

    // 2. Failure on finish_stream after Stop.
    let harness2 = Harness::new(PostprocResources::default(), |backend| {
        lock(&backend.shared).finish_error = Some(EngineError::ChildExit(format!(
            "child exited with 7: {sentinel}"
        )));
    });
    harness2.start(&base_request(Language::En));
    harness2
        .handle
        .command(RuntimeCommand::Stop)
        .expect("stop accepted");

    let mut error_snap: Option<SessionSnapshot> = None;
    loop {
        match harness2.recv() {
            RuntimeEvent::Error(message) => {
                assert!(!message.contains(sentinel), "error leaked: {message}");
                assert!(message.contains("child"), "unexpected error: {message}");
                break;
            }
            RuntimeEvent::Finished { .. } => {
                panic!("finish_stream error must not emit RuntimeEvent::Finished")
            }
            RuntimeEvent::Snapshot(s) => {
                if s.phase == SessionPhase::Finished {
                    panic!("finish_stream error must not reach SessionPhase::Finished");
                }
                if s.phase == SessionPhase::Error {
                    let error = s.error.as_deref().unwrap_or_default();
                    assert!(!error.contains(sentinel), "snapshot leaked: {error}");
                    error_snap = Some(s);
                }
            }
        }
    }
    let final_snap = error_snap.expect("Error snapshot emitted");
    assert!(final_snap.error.is_some());
    assert_eq!(lock(&harness2.backend).finish_stream_calls, 1);
}

#[test]
fn engine_start_failure_redacts_backend_payload_in_command_error_and_snapshot() {
    let sentinel = "START_BACKEND_STDERR_SENTINEL_9B42";
    let harness = Harness::new(PostprocResources::default(), |backend| {
        lock(&backend.shared).start_error =
            Some(EngineError::Backend(format!("startup stderr: {sentinel}")));
    });

    let err = harness
        .handle
        .command(RuntimeCommand::Start(base_request(Language::En)))
        .expect_err("start failure must be acknowledged as error");
    let message = err.to_string();
    assert!(
        !message.contains(sentinel),
        "command error leaked: {message}"
    );
    assert!(message.contains("backend"), "unexpected error: {message}");

    let snapshot = harness.wait_snapshot(|s| s.phase == SessionPhase::Error);
    let error = snapshot.error.unwrap_or_default();
    assert!(!error.contains(sentinel), "snapshot leaked: {error}");
    assert!(error.contains("backend"), "unexpected snapshot: {error}");
    harness.assert_no_finished_for(Duration::from_millis(100));
}

#[test]
fn restart_after_finish_resets_segments_raw_text_and_timestamps() {
    let harness = Harness::new(PostprocResources::default(), |backend| {
        let mut state = lock(&backend.shared);
        state.push_results.push_back(Ok(vec![
            commit(&["first", "session"]),
            AsrEvent::Eou {
                at_ms: 200,
                probability: 0.95,
            },
            AsrEvent::Commit { words: Vec::new() },
        ]));
        state.push_results.push_back(Ok(vec![partial("live")]));
        state.finish_events = vec![commit(&["more"])];
    });

    harness.start(&base_request(Language::En));
    thread::sleep(Duration::from_millis(80));
    harness.send_audio(0, AudioEvent::Chunk(vec![0.1; 1600]));
    let seg_done = harness.wait_snapshot(|s| s.segments.len() == 1);
    assert_eq!(seg_done.raw_text, "first session");

    harness.send_audio(0, AudioEvent::Chunk(vec![0.1; 1600]));
    let progress = harness.wait_snapshot(|s| s.partial_text == "live");
    assert!(
        progress.elapsed_ms >= 60,
        "session 1 elapsed reflects listening time: {}",
        progress.elapsed_ms
    );

    let (text1, _, events1) = harness.stop_and_collect_finished();
    assert_eq!(text1, "first session more");
    let final1 = last_snapshot_in(&events1);
    assert!(final1.elapsed_ms >= 60);
    assert_eq!(final1.segments.len(), 2);
    assert_eq!(final1.partial_text, "");

    // Fresh Start on a brand-new request: clean text, segments, and timestamps.
    lock(&harness.backend).finish_events = vec![commit(&["fresh"])];
    let second_initial = harness.start(&base_request(Language::Fa));
    assert_eq!(second_initial.language, Some(Language::Fa));
    assert_eq!(second_initial.raw_text, "");
    assert_eq!(second_initial.partial_text, "");
    assert_eq!(second_initial.processed_text, "");
    assert!(second_initial.segments.is_empty());
    assert_eq!(second_initial.error, None);
    assert!(
        second_initial.elapsed_ms < 40,
        "restart resets elapsed_ms (got {})",
        second_initial.elapsed_ms
    );

    let (text2, _, _) = harness.stop_and_collect_finished();
    assert_eq!(text2, "fresh");
}

#[test]
fn stale_capture_and_engine_events_after_cancel_or_restart_are_ignored() {
    let harness = Harness::new(PostprocResources::default(), |backend| {
        let mut state = lock(&backend.shared);
        state.default_push_events = vec![partial("current")];
        state
            .push_results
            .push_back(Ok(vec![commit(&["old", "session"])]));
    });

    harness.start(&base_request(Language::En));
    harness.send_audio(0, AudioEvent::Chunk(vec![0.1; 1600]));
    harness.wait_snapshot(|s| s.raw_text == "old session");

    harness
        .handle
        .command(RuntimeCommand::Cancel)
        .expect("cancel session 1");
    harness.wait_snapshot(|s| s.phase == SessionPhase::Idle);

    // Start session 2 (Fa) immediately; old capture tx (index 0) may still emit into its channel.
    let mut fa_request = base_request(Language::Fa);
    fa_request.postproc.normalize = false;
    harness.start(&fa_request);

    // Send stale chunk on old capture tx and fresh chunk on new capture tx.
    harness.send_audio(0, AudioEvent::Chunk(vec![0.77; 1600]));
    harness.send_audio(1, AudioEvent::Chunk(vec![0.33; 1600]));

    let snap = harness.wait_snapshot(|s| s.partial_text == "current");
    assert_eq!(snap.language, Some(Language::Fa));
    assert_eq!(
        snap.raw_text, "",
        "stale session words never enter new transcript"
    );

    // Give engine worker a moment to process any wrongly forwarded stale audio.
    thread::sleep(Duration::from_millis(100));
    let pushed = lock(&harness.backend).pushed_chunks.clone();
    assert_eq!(
        pushed,
        vec![vec![0.1; 1600], vec![0.33; 1600]],
        "audio from pre-cancel capture must never reach engine"
    );
}

#[test]
fn engine_queue_full_surfaces_visible_error_without_silent_drop() {
    let (entered_tx, entered_rx) = unbounded::<()>();
    let (release_tx, release_rx) = unbounded::<()>();

    let backend_shared = Arc::new(Mutex::new(FakeBackendShared::default()));
    let mut backend = FakeBackend::new(&backend_shared);
    backend.block_first_push = Some((entered_tx, release_rx));
    let engine = EngineHandle::spawn(Box::new(backend));

    let (factory, capture_shared) = FakeCaptureFactory::new();
    let handle =
        RuntimeHandle::spawn_with_capture(engine, PostprocResources::default(), Arc::new(factory));
    handle
        .command(RuntimeCommand::Start(base_request(Language::En)))
        .expect("start");

    let first_tx = lock(&capture_shared).senders[0].clone();
    first_tx
        .send(AudioEvent::Chunk(vec![0.1; 1600]))
        .expect("send chunk 1");
    entered_rx
        .recv_timeout(TIMEOUT)
        .expect("engine worker blocked inside first push_stream");

    // Engine PCM queue holds 200 chunks; pushing 205 more overflows it while worker is blocked.
    // Overflow fails the session and drops capture receiver, so later sends may fail cleanly.
    for _ in 0..205 {
        if first_tx.send(AudioEvent::Chunk(vec![0.2; 1600])).is_err() {
            break;
        }
    }

    let mut error_snapshot: Option<SessionSnapshot> = None;
    let message: String = loop {
        match handle
            .events()
            .recv_timeout(TIMEOUT)
            .expect("error before timeout")
        {
            RuntimeEvent::Snapshot(s) if s.phase == SessionPhase::Error => {
                error_snapshot = Some(s);
            }
            RuntimeEvent::Error(message) => {
                break message;
            }
            RuntimeEvent::Finished { .. } => {
                panic!("queue overflow must never emit Finished")
            }
            _ => {}
        }
    };
    let error_snapshot = error_snapshot.expect("Error snapshot emitted");
    assert!(error_snapshot.error.is_some());
    let lower = message.to_lowercase();
    assert!(
        lower.contains("queue") || lower.contains("full"),
        "error message should explain queue/full condition: {message}"
    );

    assert!(
        lock(&capture_shared).stop_count >= 1,
        "capture stopped on overflow"
    );

    // Release engine worker and verify clean shutdown without hang.
    release_tx.send(()).expect("release engine worker");
    handle
        .command(RuntimeCommand::Shutdown)
        .expect("shutdown after queue-full error");
    drop(handle);
    assert!(lock(&capture_shared).stop_count >= 1);
}

#[test]
fn capture_spawn_failure_reports_error_and_emits_no_finished() {
    let harness = Harness::new(PostprocResources::default(), |_| {});
    lock(&harness.capture).spawn_error =
        Some(AudioError::Unavailable("pw-record missing".to_owned()));

    let err = harness
        .handle
        .command(RuntimeCommand::Start(base_request(Language::En)))
        .expect_err("start fails when capture cannot spawn");
    assert!(matches!(err, RuntimeError::Capture(_)));

    let snap = harness.wait_snapshot(|s| s.phase == SessionPhase::Error);
    assert!(
        snap.error
            .as_deref()
            .is_some_and(|m| m.contains("pw-record missing"))
    );
    assert_eq!(lock(&harness.backend).start_stream_options.len(), 0);
    harness.assert_no_finished_for(Duration::from_millis(100));
}

#[test]
fn snapshot_updates_are_bounded_and_no_hang_under_repeated_identical_events() {
    let harness = Harness::new(PostprocResources::default(), |backend| {
        lock(&backend.shared).default_push_events = vec![partial("same")];
    });
    harness.start(&base_request(Language::En));

    for _ in 0..30 {
        harness.send_audio(0, AudioEvent::Chunk(vec![0.1; 1600]));
    }

    // Drain events for a bounded window and count snapshots: identical partial updates
    // collapse to very few snapshots rather than 30 duplicate snapshots, and never hang.
    thread::sleep(Duration::from_millis(200));
    let mut snapshots = 0usize;
    while let Ok(event) = harness.handle.events().try_recv() {
        if matches!(event, RuntimeEvent::Snapshot(_)) {
            snapshots += 1;
        }
    }
    assert!(
        snapshots <= 5,
        "expected bounded snapshots for 30 identical partial events, got {snapshots}"
    );
    assert_eq!(lock(&harness.backend).pushed_chunks.len(), 30);

    harness
        .handle
        .command(RuntimeCommand::Shutdown)
        .expect("shutdown cleanly");
    let err = harness
        .handle
        .command(RuntimeCommand::Stop)
        .expect_err("commands after shutdown report channel closed");
    assert_eq!(err, RuntimeError::ChannelClosed);
}

#[test]
fn shared_session_types_serde_roundtrip_and_defaults() {
    let mut request = base_request(Language::Fa);
    request.input = InputSource::Microphone {
        device: Some("alsa_input.usb".to_owned()),
    };
    request.engine.threads = Some(4);
    request.delivery = DeliveryIntent::ClipboardAndPaste;

    let json = serde_json::to_string(&request).expect("serialize StartRequest");
    let decoded: StartRequest = serde_json::from_str(&json).expect("deserialize StartRequest");
    assert_eq!(decoded, request);

    let snapshot = SessionSnapshot {
        phase: SessionPhase::Listening,
        language: Some(Language::Fa),
        input: Some(request.input.clone()),
        postproc: request.postproc,
        raw_text: "raw".to_owned(),
        partial_text: "part".to_owned(),
        processed_text: "proc".to_owned(),
        segments: Vec::new(),
        error: None,
        elapsed_ms: 123,
    };
    let json = serde_json::to_string(&snapshot).expect("serialize SessionSnapshot");
    let decoded: SessionSnapshot =
        serde_json::from_str(&json).expect("deserialize SessionSnapshot");
    assert_eq!(decoded, snapshot);

    let event = RuntimeEvent::Finished {
        text: "سلام دنیا".to_owned(),
        delivery: DeliveryIntent::Clipboard,
    };
    let json = serde_json::to_string(&event).expect("serialize RuntimeEvent");
    let decoded: RuntimeEvent = serde_json::from_str(&json).expect("deserialize RuntimeEvent");
    assert_eq!(decoded, event);

    let command = RuntimeCommand::Start(request);
    let json = serde_json::to_string(&command).expect("serialize RuntimeCommand");
    let decoded: RuntimeCommand = serde_json::from_str(&json).expect("deserialize RuntimeCommand");
    assert_eq!(decoded, command);

    assert_eq!(DeliveryIntent::default(), DeliveryIntent::Clipboard);
    assert_eq!(SessionPhase::default(), SessionPhase::Idle);
    assert_eq!(EngineSettings::default().beam, 4);

    let shutdown = RuntimeCommand::Shutdown;
    let json = serde_json::to_string(&shutdown).unwrap();
    let decoded: RuntimeCommand = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, shutdown);
}

#[test]
fn core_tui_client_trait_is_object_safe_and_matches_contract() {
    use mg_asr_core::{ClientError, InputDevice, TuiClient};

    struct NullClient;
    impl TuiClient for NullClient {
        fn snapshot(&self) -> Result<SessionSnapshot, ClientError> {
            Ok(SessionSnapshot::default())
        }
        fn start(&self, _request: StartRequest) -> Result<(), ClientError> {
            Ok(())
        }
        fn stop(&self) -> Result<(), ClientError> {
            Ok(())
        }
        fn cancel(&self) -> Result<(), ClientError> {
            Ok(())
        }
        fn copy_last(&self) -> Result<(), ClientError> {
            Ok(())
        }
        fn list_inputs(&self) -> Result<Vec<InputDevice>, ClientError> {
            Ok(Vec::new())
        }
        fn subscribe(&self) -> Result<crossbeam_channel::Receiver<RuntimeEvent>, ClientError> {
            Ok(unbounded().1)
        }
    }

    let client: &dyn TuiClient = &NullClient;
    assert_eq!(client.snapshot().unwrap().phase, SessionPhase::Idle);
    client.start(base_request(Language::En)).unwrap();
    client.stop().unwrap();
    client.cancel().unwrap();
    client.copy_last().unwrap();
    assert!(client.list_inputs().unwrap().is_empty());
    assert!(client.subscribe().unwrap().is_empty());
}

#[test]
fn cancel_during_finishing_discards_late_engine_results_and_never_emits_finished() {
    let (entered_tx, entered_rx) = unbounded::<()>();
    let (release_tx, release_rx) = unbounded::<()>();

    let backend_shared = Arc::new(Mutex::new(FakeBackendShared {
        finish_events: vec![commit(&["late tail"])],
        ..Default::default()
    }));
    let mut backend = FakeBackend::new(&backend_shared);
    backend.block_finish = Some((entered_tx, release_rx));
    let engine = EngineHandle::spawn(Box::new(backend));
    let (factory, capture_shared) = FakeCaptureFactory::new();
    let handle =
        RuntimeHandle::spawn_with_capture(engine, PostprocResources::default(), Arc::new(factory));

    handle
        .command(RuntimeCommand::Start(base_request(Language::En)))
        .expect("start");
    handle
        .command(RuntimeCommand::Stop)
        .expect("stop enters finishing");
    entered_rx
        .recv_timeout(TIMEOUT)
        .expect("engine in finish_stream");

    // Cancel while Finishing: must return promptly to Idle without waiting for engine gate.
    handle
        .command(RuntimeCommand::Cancel)
        .expect("cancel while finishing");

    // Drain until Idle snapshot arrives.
    loop {
        match handle.events().recv_timeout(TIMEOUT).expect("event") {
            RuntimeEvent::Snapshot(s) if s.phase == SessionPhase::Idle => break,
            RuntimeEvent::Finished { .. } => panic!("no Finished before cancel completed"),
            _ => {}
        }
    }

    // Now let engine finish_stream complete with late words: controller is Idle and must ignore them.
    release_tx.send(()).expect("release engine finish gate");
    let deadline = Instant::now() + Duration::from_millis(200);
    while Instant::now() < deadline {
        match handle
            .events()
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            Ok(RuntimeEvent::Finished { .. }) => {
                panic!("late engine Finished(Ok) after Cancel produced RuntimeEvent::Finished")
            }
            Ok(RuntimeEvent::Snapshot(s)) => {
                assert_eq!(s.phase, SessionPhase::Idle);
                assert_eq!(s.raw_text, "");
                assert!(s.segments.is_empty());
            }
            Ok(RuntimeEvent::Error(_)) => {}
            Err(_) => break,
        }
    }

    assert!(lock(&capture_shared).stop_count >= 1);
    assert_eq!(lock(&backend_shared).finish_stream_calls, 1);

    // New session can start cleanly afterwards on same engine.
    handle
        .command(RuntimeCommand::Start(base_request(Language::Fa)))
        .expect("restart after cancel during finishing");
    handle.command(RuntimeCommand::Shutdown).expect("shutdown");
}

#[test]
fn shutdown_while_listening_stops_capture_cancels_engine_and_emits_no_finished() {
    let harness = Harness::new(PostprocResources::default(), |backend| {
        lock(&backend.shared).default_push_events = vec![commit(&["hello"])];
    });
    harness.start(&base_request(Language::En));
    harness.send_audio(0, AudioEvent::Chunk(vec![0.1; 1600]));
    harness.wait_snapshot(|s| s.raw_text == "hello");

    harness
        .handle
        .command(RuntimeCommand::Shutdown)
        .expect("shutdown while listening");

    assert!(lock(&harness.capture).stop_count >= 1);
    wait_for(|| lock(&harness.backend).cancel_calls >= 1);
    harness.assert_no_finished_for(Duration::from_millis(50));

    // Repeated Shutdown is idempotent.
    harness
        .handle
        .command(RuntimeCommand::Shutdown)
        .expect("second shutdown is ok");
}

#[test]
fn partial_and_commit_snapshots_keep_raw_and_partial_layers_separate() {
    let harness = Harness::new(PostprocResources::default(), |backend| {
        let mut state = lock(&backend.shared);
        state.push_results.push_back(Ok(vec![partial("hello")]));
        state.push_results.push_back(Ok(vec![commit(&["hello"])]));
    });
    harness.start(&base_request(Language::En));

    harness.send_audio(0, AudioEvent::Chunk(vec![0.1; 1600]));
    let p = harness.wait_snapshot(|s| s.partial_text == "hello");
    assert_eq!(p.raw_text, "", "partial words are not in raw_text");
    assert_eq!(p.partial_text, "hello");
    assert!(p.segments.is_empty());

    harness.send_audio(0, AudioEvent::Chunk(vec![0.1; 1600]));
    let c = harness.wait_snapshot(|s| s.raw_text == "hello");
    assert_eq!(c.raw_text, "hello");
    assert_eq!(c.partial_text, "", "commit clears partial");
    assert!(
        c.segments.is_empty(),
        "commit without EOU stays unfinalized"
    );
}
