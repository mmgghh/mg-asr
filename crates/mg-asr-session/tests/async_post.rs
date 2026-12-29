//! Async Persian punctuation overlay tests: fast text is emitted immediately,
//! the single low-priority worker applies results only when the session
//! generation and segment index still match, and delivery sessions deliver fast
//! text without waiting for punctuation.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use mg_asr_audio::{AudioError, AudioEvent};
use mg_asr_core::{
    AsrEvent, DeliveryIntent, EngineSettings, InputSource, Language, PostprocSettings,
    RuntimeCommand, RuntimeEvent, SessionPhase, SessionSnapshot, StartRequest, Word,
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

/// Finalize words in one push: commit + strong EOU + empty commit.
fn finalizing(words: &[&str]) -> Vec<AsrEvent> {
    vec![
        commit(words),
        AsrEvent::Eou {
            at_ms: 300,
            probability: 0.95,
        },
        AsrEvent::Commit { words: Vec::new() },
    ]
}

fn fa_request(persian: bool, delivery: DeliveryIntent) -> StartRequest {
    StartRequest {
        language: Language::Fa,
        input: InputSource::Microphone { device: None },
        postproc: PostprocSettings {
            enabled: true,
            normalize: false,
            english_punctuation: false,
            persian_punctuation: persian,
        },
        engine: EngineSettings {
            threads: None,
            beam: 4,
            low_cpu: false,
        },
        delivery,
    }
}

/// Punctuator that sleeps a fixed delay and appends a Persian comma.
struct DelayedPunctuator {
    delay: Duration,
    calls: Arc<AtomicUsize>,
}

impl DelayedPunctuator {
    fn new(delay: Duration) -> (Self, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Self {
                delay,
                calls: Arc::clone(&calls),
            },
            calls,
        )
    }
}

impl Punctuator for DelayedPunctuator {
    fn id(&self) -> &'static str {
        "stub-delayed-fa"
    }

    fn punctuate(&self, text: &str) -> Result<String, PostError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if !self.delay.is_zero() {
            thread::sleep(self.delay);
        }
        Ok(format!("{text}،"))
    }
}

/// Punctuator that signals when it starts and blocks until released, so tests
/// can deterministically order "job in flight" against other transitions.
struct GatedPunctuator {
    entered: Arc<Sender<()>>,
    release: Arc<Receiver<()>>,
}

impl Punctuator for GatedPunctuator {
    fn id(&self) -> &'static str {
        "stub-gated-fa"
    }

    fn punctuate(&self, text: &str) -> Result<String, PostError> {
        let _ = self.entered.send(());
        let _ = self.release.recv_timeout(TIMEOUT);
        Ok(format!("{text}،"))
    }
}

struct FailingPunctuator;

impl Punctuator for FailingPunctuator {
    fn id(&self) -> &'static str {
        "stub-failing-fa"
    }

    fn punctuate(&self, _text: &str) -> Result<String, PostError> {
        Err(PostError::PunctuatorFailed("model crashed".to_owned()))
    }
}

/// Blocks only the first call until released; later calls return immediately.
/// Lets a test release a stale first-session result and then observe the new
/// session's own result apply to the same segment index.
struct GateFirstPunctuator {
    first: std::sync::atomic::AtomicBool,
    entered: Arc<Sender<()>>,
    release: Arc<Receiver<()>>,
}

impl Punctuator for GateFirstPunctuator {
    fn id(&self) -> &'static str {
        "stub-gate-first-fa"
    }

    fn punctuate(&self, text: &str) -> Result<String, PostError> {
        if self.first.swap(false, Ordering::SeqCst) {
            let _ = self.entered.send(());
            let _ = self.release.recv_timeout(TIMEOUT);
        }
        Ok(format!("{text}،"))
    }
}

#[derive(Default)]
struct FakeBackendShared {
    start_stream_options: Vec<SessionOptions>,
    pushed_chunks: Vec<Vec<f32>>,
    finish_stream_calls: usize,
    cancel_calls: usize,
    push_results: VecDeque<Result<Vec<AsrEvent>, EngineError>>,
    finish_events: Vec<AsrEvent>,
    /// Optional (entered, release) gate that blocks `finish_stream` so tests can
    /// hold the session in `Finishing` while exercising async post-processing.
    finish_gate: Option<(Sender<()>, Receiver<()>)>,
}

struct FakeBackend {
    shared: Arc<Mutex<FakeBackendShared>>,
}

impl AsrBackend for FakeBackend {
    fn start_stream(&mut self, options: &SessionOptions) -> Result<(), EngineError> {
        lock(&self.shared).start_stream_options.push(*options);
        Ok(())
    }

    fn push_stream(&mut self, pcm: &[f32]) -> Result<Vec<AsrEvent>, EngineError> {
        let mut state = lock(&self.shared);
        state.pushed_chunks.push(pcm.to_vec());
        state.push_results.pop_front().unwrap_or(Ok(Vec::new()))
    }

    fn finish_stream(&mut self) -> Result<Vec<AsrEvent>, EngineError> {
        let (events, gate) = {
            let mut state = lock(&self.shared);
            state.finish_stream_calls += 1;
            let events = state.finish_events.clone();
            let gate = state.finish_gate.take();
            (events, gate)
        };
        if let Some((entered, release)) = gate {
            let _ = entered.send(());
            let _ = release.recv_timeout(TIMEOUT);
        }
        Ok(events)
    }

    fn start_file(&mut self, _options: &SessionOptions) -> Result<(), EngineError> {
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
    senders: Vec<Sender<AudioEvent>>,
    stop_count: usize,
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

impl CaptureFactory for FakeCaptureFactory {
    fn spawn(
        &self,
        _source: InputSource,
    ) -> Result<(Box<dyn CaptureControl>, Receiver<AudioEvent>), AudioError> {
        let (tx, rx) = unbounded::<AudioEvent>();
        let mut shared = lock(&self.shared);
        shared.senders.push(tx);
        Ok((
            Box::new(FakeCaptureControl {
                shared: Arc::clone(&self.shared),
            }),
            rx,
        ))
    }
}

struct Harness {
    handle: RuntimeHandle,
    backend: Arc<Mutex<FakeBackendShared>>,
    capture: Arc<Mutex<FakeCaptureShared>>,
}

impl Harness {
    fn new(
        persian: Option<Arc<dyn Punctuator>>,
        backend_setup: impl FnOnce(&mut FakeBackendShared),
    ) -> Self {
        let backend_shared = Arc::new(Mutex::new(FakeBackendShared::default()));
        backend_setup(&mut lock(&backend_shared));
        let backend = FakeBackend {
            shared: Arc::clone(&backend_shared),
        };
        let engine = EngineHandle::spawn(Box::new(backend));
        let capture = Arc::new(Mutex::new(FakeCaptureShared::default()));
        let factory = FakeCaptureFactory {
            shared: Arc::clone(&capture),
        };
        let resources = PostprocResources::new(None, persian);
        let handle = RuntimeHandle::spawn_with_capture(engine, resources, Arc::new(factory));
        Self {
            handle,
            backend: backend_shared,
            capture,
        }
    }

    fn start(&self, request: &StartRequest) -> SessionSnapshot {
        self.handle
            .command(RuntimeCommand::Start(request.clone()))
            .expect("start accepted");
        self.wait_snapshot(|s| s.phase == SessionPhase::Listening)
    }

    fn send_audio(&self, chunk: Vec<f32>) {
        let tx = lock(&self.capture).senders[0].clone();
        let _ = tx.send(AudioEvent::Chunk(chunk));
    }

    fn recv(&self) -> RuntimeEvent {
        self.handle
            .events()
            .recv_timeout(TIMEOUT)
            .expect("runtime event before timeout")
    }

    fn wait_snapshot(&self, mut pred: impl FnMut(&SessionSnapshot) -> bool) -> SessionSnapshot {
        loop {
            if let RuntimeEvent::Snapshot(s) = self.recv()
                && pred(&s)
            {
                return s;
            }
        }
    }

    fn wait_finished(&self) -> (String, DeliveryIntent) {
        loop {
            if let RuntimeEvent::Finished { text, delivery } = self.recv() {
                return (text, delivery);
            }
        }
    }

    fn snapshot(&self) -> SessionSnapshot {
        self.handle.snapshot()
    }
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
fn fast_segment_visible_before_async_resolves_then_overlay_applies() {
    let (punct, calls) = DelayedPunctuator::new(Duration::from_millis(150));
    let harness = Harness::new(Some(Arc::new(punct)), |backend| {
        backend
            .push_results
            .push_back(Ok(finalizing(&["سلام", "دنیا"])));
    });

    harness.start(&fa_request(true, DeliveryIntent::None));
    harness.send_audio(vec![0.1; 1600]);

    // Fast path: pending flag true while the worker is still running.
    let fast = harness.wait_snapshot(|s| s.segments.len() == 1 && s.segments[0].pending);
    assert_eq!(fast.segments[0].raw, "سلام دنیا");
    assert_eq!(fast.segments[0].processed, "سلام دنیا");
    assert!(fast.segments[0].stages.is_empty());

    // Overlay later: same segment, comma inserted, pending cleared.
    let overlaid = harness.wait_snapshot(|s| {
        s.segments.len() == 1
            && !s.segments[0].pending
            && s.segments[0]
                .stages
                .iter()
                .any(|st| st == "stub-delayed-fa")
    });
    assert_eq!(overlaid.segments[0].index, 0);
    assert_eq!(overlaid.segments[0].raw, "سلام دنیا");
    assert_eq!(overlaid.segments[0].processed, "سلام دنیا،");
    assert_eq!(overlaid.segments[0].fallback, None);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn stale_result_from_cancelled_session_is_ignored() {
    let (entered_tx, entered_rx) = unbounded::<()>();
    let (release_tx, release_rx) = unbounded::<()>();
    let punct = GatedPunctuator {
        entered: Arc::new(entered_tx),
        release: Arc::new(release_rx),
    };
    let harness = Harness::new(Some(Arc::new(punct)), |backend| {
        backend.push_results.push_back(Ok(finalizing(&["سلام"])));
    });

    harness.start(&fa_request(true, DeliveryIntent::None));
    harness.send_audio(vec![0.1; 1600]);
    harness.wait_snapshot(|s| s.segments.len() == 1 && s.segments[0].pending);

    // Let the worker start, then cancel the session.
    entered_rx
        .recv_timeout(TIMEOUT)
        .expect("worker entered punctuate");
    harness
        .handle
        .command(RuntimeCommand::Cancel)
        .expect("cancel accepted");
    harness.wait_snapshot(|s| s.phase == SessionPhase::Idle);

    release_tx.send(()).expect("release punctuator");

    // The stale result must not resurrect any segment or change the idle state.
    let deadline = Instant::now() + Duration::from_millis(300);
    while Instant::now() < deadline {
        match harness
            .handle
            .events()
            .recv_timeout(Duration::from_millis(20))
        {
            Ok(RuntimeEvent::Snapshot(s)) => {
                assert_eq!(s.phase, SessionPhase::Idle);
                assert!(s.segments.is_empty(), "stale overlay must be dropped");
            }
            Ok(RuntimeEvent::Finished { .. }) => panic!("no Finished after cancel"),
            Ok(RuntimeEvent::Error(_)) => {}
            Err(_) => break,
        }
    }
    assert_eq!(harness.snapshot().processed_text, "");
}

#[test]
fn failing_job_leaves_fast_text_and_sets_nonfatal_fallback() {
    let harness = Harness::new(Some(Arc::new(FailingPunctuator)), |backend| {
        backend.push_results.push_back(Ok(finalizing(&["سلام"])));
    });
    harness.start(&fa_request(true, DeliveryIntent::None));
    harness.send_audio(vec![0.1; 1600]);

    let fallback = harness.wait_snapshot(|s| {
        s.segments
            .first()
            .is_some_and(|seg| seg.fallback.as_deref() == Some("punctuator_failed"))
    });
    assert_eq!(fallback.segments[0].processed, "سلام", "fast text retained");
    assert_eq!(fallback.segments[0].raw, "سلام");
    assert!(!fallback.segments[0].pending);
}

#[test]
fn queue_overflow_drops_oldest_and_does_not_block_live_audio() {
    let (entered_tx, entered_rx) = unbounded::<()>();
    let (release_tx, release_rx) = unbounded::<()>();
    let punct = GateFirstPunctuator {
        first: std::sync::atomic::AtomicBool::new(true),
        entered: Arc::new(entered_tx),
        release: Arc::new(release_rx),
    };
    let words: Vec<String> = (0..14).map(|i| format!("w{i}")).collect();
    let harness = Harness::new(Some(Arc::new(punct)), |backend| {
        for word in &words {
            backend
                .push_results
                .push_back(Ok(finalizing(&[word.as_str()])));
        }
    });

    harness.start(&fa_request(true, DeliveryIntent::None));
    // First chunk: the worker picks up segment 0 and blocks on the gate.
    harness.send_audio(vec![0.25; 1600]);
    entered_rx
        .recv_timeout(TIMEOUT)
        .expect("worker entered first job");
    // Next 13 chunks: queue capacity 8 drops the oldest queued jobs 1..=5.
    for _ in 1..14 {
        harness.send_audio(vec![0.25; 1600]);
    }

    // Audio itself must never be dropped by the controller.
    wait_for(|| lock(&harness.backend).pushed_chunks.len() == 14);
    let snap = harness.wait_snapshot(|s| {
        s.segments.len() == 14
            && s.segments
                .iter()
                .filter(|seg| seg.fallback.as_deref() == Some("punctuator_failed"))
                .count()
                == 5
    });
    assert!(snap.segments[0].pending, "first job is still in flight");
    for (idx, seg) in snap.segments.iter().enumerate().skip(1).take(5) {
        assert!(!seg.pending, "dropped segment {idx} should be settled");
        assert_eq!(
            seg.fallback.as_deref(),
            Some("punctuator_failed"),
            "oldest queued segment {idx} should record overflow fallback"
        );
        assert!(seg.stages.is_empty());
    }
    for (idx, seg) in snap.segments.iter().enumerate().skip(6) {
        assert!(seg.pending, "queued segment {idx} should remain pending");
        assert_eq!(seg.fallback, None);
    }

    // Stop must complete promptly with punctuation-free fast text; Finished
    // never waits for the in-flight job.
    harness
        .handle
        .command(RuntimeCommand::Stop)
        .expect("stop accepted while jobs queued");
    let (text, delivery) = harness.wait_finished();
    assert_eq!(delivery, DeliveryIntent::None);
    assert_eq!(
        text,
        words.join(" "),
        "fast text for all segments, no punctuation"
    );
    assert!(!text.contains('،'));

    // Release the worker and cancel to invalidate late TUI results, then shut down.
    release_tx.send(()).expect("release first job");
    harness
        .handle
        .command(RuntimeCommand::Cancel)
        .expect("cancel accepted");
    wait_for(|| harness.snapshot().phase == SessionPhase::Idle);
}

#[test]
fn finished_emits_immediately_with_fast_text_while_job_pending() {
    let (entered_tx, entered_rx) = unbounded::<()>();
    let (release_tx, release_rx) = unbounded::<()>();
    let punct = GatedPunctuator {
        entered: Arc::new(entered_tx),
        release: Arc::new(release_rx),
    };
    let mut shared = FakeBackendShared::default();
    shared.push_results.push_back(Ok(finalizing(&["سلام"])));
    shared.finish_events = vec![commit(&["دنیا"])];
    let backend_shared = Arc::new(Mutex::new(shared));

    let engine = EngineHandle::spawn(Box::new(FakeBackend {
        shared: Arc::clone(&backend_shared),
    }));
    let capture = Arc::new(Mutex::new(FakeCaptureShared::default()));
    let factory = FakeCaptureFactory {
        shared: Arc::clone(&capture),
    };
    let resources = PostprocResources::new(None, Some(Arc::new(punct)));
    let handle = RuntimeHandle::spawn_with_capture(engine, resources, Arc::new(factory));

    handle
        .command(RuntimeCommand::Start(fa_request(
            true,
            DeliveryIntent::None,
        )))
        .expect("start");
    handle
        .events()
        .recv_timeout(TIMEOUT)
        .expect("listening snapshot");
    let tx = lock(&capture).senders[0].clone();
    let _ = tx.send(AudioEvent::Chunk(vec![0.1; 1600]));

    // Segment 0 finalized (pending) and worker entered.
    entered_rx
        .recv_timeout(TIMEOUT)
        .expect("segment 0 worker entered");

    // Stop: Finished must arrive immediately with fast text while the job is still pending.
    handle.command(RuntimeCommand::Stop).expect("stop accepted");
    let deadline = Instant::now() + Duration::from_secs(2);
    let (text, delivery) = loop {
        match handle.events().recv_timeout(Duration::from_millis(20)) {
            Ok(RuntimeEvent::Finished { text, delivery }) => break (text, delivery),
            Err(_) => assert!(Instant::now() < deadline, "Finished never arrived"),
            _ => {}
        }
    };
    assert_eq!(delivery, DeliveryIntent::None);
    assert_eq!(text, "سلام دنیا", "fast text, no wait for punctuation");

    // TUI session: after release, the late result still updates the snapshot.
    release_tx.send(()).expect("release");
    wait_for(|| handle.snapshot().processed_text.contains('،'));
    drop(handle);
}

#[test]
fn delivery_session_cancels_pending_at_stop_and_delivers_fast_text() {
    let (entered_tx, entered_rx) = unbounded::<()>();
    let (release_tx, release_rx) = unbounded::<()>();
    let punct = GatedPunctuator {
        entered: Arc::new(entered_tx),
        release: Arc::new(release_rx),
    };
    let harness = Harness::new(Some(Arc::new(punct)), |backend| {
        backend.push_results.push_back(Ok(finalizing(&["سلام"])));
        backend.finish_events = vec![commit(&["دنیا"])];
    });

    harness.start(&fa_request(true, DeliveryIntent::Clipboard));
    harness.send_audio(vec![0.1; 1600]);
    harness.wait_snapshot(|s| s.segments.len() == 1 && s.segments[0].pending);
    entered_rx.recv_timeout(TIMEOUT).expect("worker entered");

    let (text, delivery) = {
        harness
            .handle
            .command(RuntimeCommand::Stop)
            .expect("stop accepted");
        harness.wait_finished()
    };
    assert_eq!(delivery, DeliveryIntent::Clipboard);
    assert_eq!(text, "سلام دنیا", "clipboard gets fast text");

    // The in-flight result is invalidated: releasing it must not rewrite the
    // delivered text.
    release_tx.send(()).expect("release");
    thread::sleep(Duration::from_millis(150));
    let snap = harness.snapshot();
    assert_eq!(snap.phase, SessionPhase::Finished);
    assert_eq!(
        snap.processed_text, "سلام دنیا",
        "no late rewrite after delivery"
    );
    assert!(
        !snap
            .segments
            .iter()
            .any(|seg| seg.stages.iter().any(|st| st == "stub-gated-fa")),
        "punctuation must not be applied after delivery"
    );
}

#[test]
fn delivery_session_never_applies_result_before_stop_or_during_finishing() {
    let (punct, calls) = DelayedPunctuator::new(Duration::ZERO);
    let (finish_entered_tx, finish_entered_rx) = unbounded::<()>();
    let (finish_release_tx, finish_release_rx) = unbounded::<()>();
    let harness = Harness::new(Some(Arc::new(punct)), |backend| {
        backend.push_results.push_back(Ok(finalizing(&["سلام"])));
        backend.finish_events = vec![commit(&["دنیا"])];
        backend.finish_gate = Some((finish_entered_tx, finish_release_rx));
    });

    harness.start(&fa_request(true, DeliveryIntent::Clipboard));
    harness.send_audio(vec![0.25; 1600]);
    // Wait until the worker has completed segment 0; a delivery session must
    // ignore its overlay even before Stop.
    wait_for(|| calls.load(Ordering::SeqCst) >= 1);
    let observe_until = Instant::now() + Duration::from_millis(150);
    while Instant::now() < observe_until {
        let snap = harness.snapshot();
        if snap.segments.len() == 1 {
            assert_eq!(snap.segments[0].processed, "سلام", "fast text only");
            assert!(
                !snap.segments[0]
                    .stages
                    .iter()
                    .any(|stage| stage == "stub-delayed-fa")
            );
        }
        thread::sleep(Duration::from_millis(10));
    }

    // Stop transitions to Finishing while finish_stream is held by the gate;
    // the final segment is only emitted when finish_stream returns.
    harness
        .handle
        .command(RuntimeCommand::Stop)
        .expect("stop accepted");
    finish_entered_rx
        .recv_timeout(TIMEOUT)
        .expect("finish_stream entered");
    thread::sleep(Duration::from_millis(100));
    finish_release_tx.send(()).expect("release finish_stream");

    let (text, delivery) = harness.wait_finished();
    assert_eq!(delivery, DeliveryIntent::Clipboard);
    assert_eq!(text, "سلام دنیا", "delivery must contain fast text only");
    assert!(!text.contains('،'));
    let snap = harness.snapshot();
    assert_eq!(snap.phase, SessionPhase::Finished);
    assert!(snap.segments.iter().all(|seg| !seg.pending));
    assert!(
        snap.segments
            .iter()
            .all(|seg| !seg.stages.iter().any(|stage| stage == "stub-delayed-fa"))
    );
}

#[test]
fn absent_pack_never_marks_segments_pending() {
    let harness = Harness::new(None, |backend| {
        backend
            .push_results
            .push_back(Ok(finalizing(&["سلام", "دنیا"])));
    });
    harness.start(&fa_request(true, DeliveryIntent::None));
    harness.send_audio(vec![0.1; 1600]);

    let fast = harness.wait_snapshot(|s| s.segments.len() == 1);
    assert!(!fast.segments[0].pending);
    assert_eq!(fast.segments[0].processed, "سلام دنیا");
    // Drain any residual events; no punctuator was ever invoked.
    harness
        .handle
        .command(RuntimeCommand::Shutdown)
        .expect("shutdown");
}

#[test]
fn late_tui_result_after_new_start_is_discarded() {
    let (entered_tx, entered_rx) = unbounded::<()>();
    let (release_tx, release_rx) = unbounded::<()>();
    let punct = GateFirstPunctuator {
        first: std::sync::atomic::AtomicBool::new(true),
        entered: Arc::new(entered_tx),
        release: Arc::new(release_rx),
    };
    let mut shared = FakeBackendShared::default();
    shared.push_results.push_back(Ok(finalizing(&["سلام"])));
    let backend_shared = Arc::new(Mutex::new(shared));
    let engine = EngineHandle::spawn(Box::new(FakeBackend {
        shared: Arc::clone(&backend_shared),
    }));
    let capture = Arc::new(Mutex::new(FakeCaptureShared::default()));
    let factory = FakeCaptureFactory {
        shared: Arc::clone(&capture),
    };
    let resources = PostprocResources::new(None, Some(Arc::new(punct)));
    let handle = RuntimeHandle::spawn_with_capture(engine, resources, Arc::new(factory));

    // First TUI session: segment 0 is pending in the gated worker, then Finished.
    handle
        .command(RuntimeCommand::Start(fa_request(
            true,
            DeliveryIntent::None,
        )))
        .expect("first start");
    handle
        .events()
        .recv_timeout(TIMEOUT)
        .expect("first listening snapshot");
    let _ = lock(&capture).senders[0].send(AudioEvent::Chunk(vec![0.1; 1600]));
    entered_rx
        .recv_timeout(TIMEOUT)
        .expect("first job entered worker");
    handle.command(RuntimeCommand::Stop).expect("first stop");
    // Finished emits immediately with fast text while the job is still pending.
    loop {
        if let RuntimeEvent::Finished { text, .. } =
            handle.events().recv_timeout(TIMEOUT).expect("event")
        {
            assert_eq!(text, "سلام");
            break;
        }
    }

    // New Start with a new finalized segment at the same index 0.
    lock(&backend_shared)
        .push_results
        .push_back(Ok(finalizing(&["تازه"])));
    handle
        .command(RuntimeCommand::Start(fa_request(
            true,
            DeliveryIntent::None,
        )))
        .expect("second start");
    loop {
        match handle.events().recv_timeout(TIMEOUT).expect("event") {
            RuntimeEvent::Snapshot(s) if s.phase == SessionPhase::Listening => break,
            _ => {}
        }
    }
    let _ = lock(&capture).senders[1].send(AudioEvent::Chunk(vec![0.1; 1600]));

    // Release the old session's result; it must be ignored and the new session's
    // own result must produce only its own text.
    release_tx.send(()).expect("release first job");
    wait_for(|| {
        let snap = handle.snapshot();
        snap.segments.len() == 1 && snap.segments[0].processed == "تازه،"
    });
    let snap = handle.snapshot();
    assert_eq!(snap.segments.len(), 1);
    assert_eq!(snap.segments[0].raw, "تازه");
    assert_eq!(snap.segments[0].processed, "تازه،");
    assert!(
        !snap.segments.iter().any(|seg| seg.raw.contains("سلام")),
        "stale session segment leaked into new session"
    );
    assert_eq!(snap.processed_text, "تازه،");
    handle
        .command(RuntimeCommand::Shutdown)
        .expect("shutdown accepted");
}
