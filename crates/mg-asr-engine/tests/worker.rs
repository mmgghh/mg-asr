use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};
use mg_asr_core::{AsrEvent, Language, Word};
use mg_asr_engine::{
    AsrBackend, EngineError, EngineEvent, EngineHandle, EngineMode, SessionOptions,
};

fn options(language: Language) -> SessionOptions {
    SessionOptions {
        language,
        threads: 2,
        beam: 4,
        low_cpu: false,
    }
}

fn word(text: &str) -> Word {
    Word {
        text: text.to_owned(),
        start_ms: 0,
        end_ms: 100,
        join: false,
    }
}

#[derive(Debug, Default)]
struct FakeState {
    start_stream_options: Vec<SessionOptions>,
    start_file_options: Vec<SessionOptions>,
    push_stream_calls: usize,
    push_file_calls: usize,
    finish_stream_calls: usize,
    finish_file_calls: usize,
    cancel_calls: usize,
}

struct PushGate {
    entered_tx: Sender<()>,
    release_rx: Receiver<()>,
}

struct FakeBackend {
    state: Arc<Mutex<FakeState>>,
    fail_on_push: bool,
    fail_on_finish: bool,
    push_gate: Option<PushGate>,
}

impl FakeBackend {
    fn new(load_counter: &Arc<AtomicUsize>, state: &Arc<Mutex<FakeState>>) -> Self {
        // Simulates loading model files once when constructing the backend.
        load_counter.fetch_add(1, Ordering::SeqCst);
        Self {
            state: Arc::clone(state),
            fail_on_push: false,
            fail_on_finish: false,
            push_gate: None,
        }
    }

    fn push_events(&self, is_file: bool) -> Vec<AsrEvent> {
        let label = if is_file { "file-push" } else { "stream-push" };
        vec![AsrEvent::Partial {
            open: vec![word(label)],
            tail: Vec::new(),
        }]
    }

    fn finish_events(&self, is_file: bool) -> Vec<AsrEvent> {
        let label = if is_file {
            "file-finish"
        } else {
            "stream-finish"
        };
        vec![AsrEvent::Commit {
            words: vec![word(label)],
        }]
    }
}

impl AsrBackend for FakeBackend {
    fn start_stream(&mut self, options: &SessionOptions) -> Result<(), EngineError> {
        self.state
            .lock()
            .unwrap()
            .start_stream_options
            .push(*options);
        Ok(())
    }

    fn push_stream(&mut self, _pcm: &[f32]) -> Result<Vec<AsrEvent>, EngineError> {
        self.state.lock().unwrap().push_stream_calls += 1;
        if let Some(gate) = self.push_gate.take() {
            let _ = gate.entered_tx.try_send(());
            let _ = gate.release_rx.recv_timeout(Duration::from_secs(10));
        }
        if self.fail_on_push {
            return Err(EngineError::Backend("push failed".to_owned()));
        }
        Ok(self.push_events(false))
    }

    fn finish_stream(&mut self) -> Result<Vec<AsrEvent>, EngineError> {
        self.state.lock().unwrap().finish_stream_calls += 1;
        if self.fail_on_finish {
            return Err(EngineError::Backend("finish failed".to_owned()));
        }
        Ok(self.finish_events(false))
    }

    fn start_file(&mut self, options: &SessionOptions) -> Result<(), EngineError> {
        self.state.lock().unwrap().start_file_options.push(*options);
        Ok(())
    }

    fn push_file(&mut self, _pcm: &[f32]) -> Result<Vec<AsrEvent>, EngineError> {
        self.state.lock().unwrap().push_file_calls += 1;
        if self.fail_on_push {
            return Err(EngineError::Backend("push failed".to_owned()));
        }
        Ok(self.push_events(true))
    }

    fn finish_file(&mut self) -> Result<Vec<AsrEvent>, EngineError> {
        self.state.lock().unwrap().finish_file_calls += 1;
        if self.fail_on_finish {
            return Err(EngineError::Backend("finish failed".to_owned()));
        }
        Ok(self.finish_events(true))
    }

    fn cancel(&mut self) {
        self.state.lock().unwrap().cancel_calls += 1;
    }
}

fn recv_event(handle: &EngineHandle) -> EngineEvent {
    handle
        .events()
        .recv_timeout(Duration::from_secs(5))
        .expect("engine event before timeout")
}

fn recv_until_finished(handle: &EngineHandle) -> Vec<EngineEvent> {
    let mut seen = Vec::new();
    loop {
        let event = recv_event(handle);
        let done = matches!(event, EngineEvent::Finished(_));
        seen.push(event);
        if done {
            break;
        }
    }
    seen
}

#[test]
fn start_audio_finish_emits_event_batches_then_finished_ok() {
    let load_counter = Arc::new(AtomicUsize::new(0));
    let state = Arc::new(Mutex::new(FakeState::default()));
    let handle = EngineHandle::spawn(Box::new(FakeBackend::new(&load_counter, &state)));

    handle
        .start(EngineMode::Stream, options(Language::En))
        .expect("start stream");
    handle.push(vec![0.0; 1600]).expect("push 1");
    handle.push(vec![0.0; 1600]).expect("push 2");
    handle.finish().expect("finish");

    let events = recv_until_finished(&handle);
    assert_eq!(
        events,
        vec![
            EngineEvent::Events(vec![AsrEvent::Partial {
                open: vec![word("stream-push")],
                tail: Vec::new(),
            }]),
            EngineEvent::Events(vec![AsrEvent::Partial {
                open: vec![word("stream-push")],
                tail: Vec::new(),
            }]),
            EngineEvent::Events(vec![AsrEvent::Commit {
                words: vec![word("stream-finish")],
            }]),
            EngineEvent::Finished(Ok(())),
        ]
    );

    let state = state.lock().unwrap();
    assert_eq!(state.start_stream_options.len(), 1);
    assert_eq!(state.push_stream_calls, 2);
    assert_eq!(state.finish_stream_calls, 1);
    assert_eq!(load_counter.load(Ordering::SeqCst), 1);
}

#[test]
fn file_mode_routes_to_file_methods() {
    let load_counter = Arc::new(AtomicUsize::new(0));
    let state = Arc::new(Mutex::new(FakeState::default()));
    let handle = EngineHandle::spawn(Box::new(FakeBackend::new(&load_counter, &state)));

    handle
        .start(EngineMode::File, options(Language::En))
        .expect("start file");
    handle.push(vec![0.0; 1600]).expect("push file chunk");
    handle.finish().expect("finish file");

    let events = recv_until_finished(&handle);
    assert_eq!(events.last(), Some(&EngineEvent::Finished(Ok(()))));
    assert!(
        events[..events.len() - 1]
            .iter()
            .all(|e| matches!(e, EngineEvent::Events(_)))
    );

    let state = state.lock().unwrap();
    assert_eq!(state.start_file_options.len(), 1);
    assert_eq!(state.push_file_calls, 1);
    assert_eq!(state.finish_file_calls, 1);
    assert_eq!(state.start_stream_options.len(), 0);
    assert_eq!(state.push_stream_calls, 0);
    assert_eq!(state.finish_stream_calls, 0);
}

#[test]
fn second_start_while_active_returns_busy() {
    let load_counter = Arc::new(AtomicUsize::new(0));
    let state = Arc::new(Mutex::new(FakeState::default()));
    let handle = EngineHandle::spawn(Box::new(FakeBackend::new(&load_counter, &state)));

    handle
        .start(EngineMode::Stream, options(Language::En))
        .expect("first start");
    let err = handle
        .start(EngineMode::Stream, options(Language::Fa))
        .expect_err("second start while active must be Busy");
    assert_eq!(err, EngineError::Busy);
    let err = handle
        .start(EngineMode::File, options(Language::En))
        .expect_err("file start while stream active must be Busy");
    assert_eq!(err, EngineError::Busy);

    // The original session is still active and finishes cleanly.
    handle.finish().expect("finish original session");
    assert_eq!(
        recv_until_finished(&handle).last(),
        Some(&EngineEvent::Finished(Ok(())))
    );

    let state = state.lock().unwrap();
    assert_eq!(state.start_stream_options.len(), 1);
    assert_eq!(state.start_file_options.len(), 0);
}

#[test]
fn cancel_emits_cancelled_and_returns_to_idle() {
    let load_counter = Arc::new(AtomicUsize::new(0));
    let state = Arc::new(Mutex::new(FakeState::default()));
    let handle = EngineHandle::spawn(Box::new(FakeBackend::new(&load_counter, &state)));

    handle
        .start(EngineMode::Stream, options(Language::En))
        .expect("start En");
    handle.cancel().expect("cancel");

    assert_eq!(recv_event(&handle), EngineEvent::Cancelled);
    assert!(state.lock().unwrap().cancel_calls >= 1);

    // Idle again: a fresh session can start and finish normally.
    handle
        .start(EngineMode::Stream, options(Language::Fa))
        .expect("restart after cancel");
    handle.finish().expect("finish after restart");
    assert_eq!(
        recv_until_finished(&handle).last(),
        Some(&EngineEvent::Finished(Ok(())))
    );
}

#[test]
fn starting_fa_after_finishing_en_calls_start_stream_again_without_reload() {
    let load_counter = Arc::new(AtomicUsize::new(0));
    let state = Arc::new(Mutex::new(FakeState::default()));
    let handle = EngineHandle::spawn(Box::new(FakeBackend::new(&load_counter, &state)));
    assert_eq!(load_counter.load(Ordering::SeqCst), 1);

    handle
        .start(EngineMode::Stream, options(Language::En))
        .expect("start En");
    handle.push(vec![0.0; 1600]).expect("push En");
    handle.finish().expect("finish En");
    let en_events = recv_until_finished(&handle);
    assert_eq!(en_events.last(), Some(&EngineEvent::Finished(Ok(()))));

    handle
        .start(EngineMode::Stream, options(Language::Fa))
        .expect("start Fa");
    handle.push(vec![0.0; 1600]).expect("push Fa");
    handle.finish().expect("finish Fa");
    let fa_events = recv_until_finished(&handle);
    assert_eq!(fa_events.last(), Some(&EngineEvent::Finished(Ok(()))));

    let state = state.lock().unwrap();
    assert_eq!(state.start_stream_options.len(), 2);
    assert_eq!(state.start_stream_options[0].language, Language::En);
    assert_eq!(state.start_stream_options[1].language, Language::Fa);
    assert_eq!(load_counter.load(Ordering::SeqCst), 1);
}

#[test]
fn backend_error_becomes_finished_err_and_returns_to_idle() {
    // Error while pushing audio.
    let load_counter = Arc::new(AtomicUsize::new(0));
    let state = Arc::new(Mutex::new(FakeState::default()));
    let mut failing_push = FakeBackend::new(&load_counter, &state);
    failing_push.fail_on_push = true;
    let handle = EngineHandle::spawn(Box::new(failing_push));

    handle
        .start(EngineMode::Stream, options(Language::En))
        .expect("start");
    handle.push(vec![0.0; 1600]).expect("push accepted");
    let events = recv_until_finished(&handle);
    assert_eq!(
        events.last(),
        Some(&EngineEvent::Finished(Err(EngineError::Backend(
            "push failed".to_owned()
        ))))
    );

    // Worker returns to idle after backend failure; can start again.
    handle
        .start(EngineMode::Stream, options(Language::En))
        .expect("restart after push error");
    handle.cancel().expect("cancel second session");
    assert_eq!(recv_event(&handle), EngineEvent::Cancelled);
    drop(handle);

    // Error while finishing.
    let state2 = Arc::new(Mutex::new(FakeState::default()));
    let mut failing_finish = FakeBackend::new(&load_counter, &state2);
    failing_finish.fail_on_finish = true;
    let handle = EngineHandle::spawn(Box::new(failing_finish));
    handle
        .start(EngineMode::Stream, options(Language::En))
        .expect("start for finish error");
    handle.finish().expect("enqueue finish");
    let events = recv_until_finished(&handle);
    assert_eq!(
        events.last(),
        Some(&EngineEvent::Finished(Err(EngineError::Backend(
            "finish failed".to_owned()
        ))))
    );
}

#[test]
fn bounded_audio_channel_rejects_instead_of_growing_without_limit() {
    let (entered_tx, entered_rx) = crossbeam_channel::bounded::<()>(1);
    let (release_tx, release_rx) = crossbeam_channel::bounded::<()>(1);

    let load_counter = Arc::new(AtomicUsize::new(0));
    let state = Arc::new(Mutex::new(FakeState::default()));
    let mut backend = FakeBackend::new(&load_counter, &state);
    backend.push_gate = Some(PushGate {
        entered_tx,
        release_rx,
    });
    let handle = EngineHandle::spawn(Box::new(backend));

    handle
        .start(EngineMode::Stream, options(Language::En))
        .expect("start");
    handle
        .push(vec![0.0; 1600])
        .expect("first chunk accepted for worker");
    entered_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("worker entered blocking push_stream");
    // Keep release_tx alive so a panic below never leaves the worker blocked.

    let start = Instant::now();
    let mut accepted = 0usize;
    for _ in 0..200 {
        if handle.push(vec![0.0; 1600]).is_ok() {
            accepted += 1;
        }
    }
    assert_eq!(accepted, 200, "bounded(200) queue must hold 200 chunks");

    let err = handle.push(vec![0.0; 1600]);
    assert!(
        err.is_err(),
        "push beyond bounded capacity must return an error"
    );

    // Repeated pushes while full must also reject promptly rather than accumulate.
    for _ in 0..50 {
        assert!(handle.push(vec![0.0; 1600]).is_err());
    }
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "rejected pushes must return promptly"
    );

    // Unblock the fake backend and let the worker drain and finish cleanly.
    release_tx.send(()).ok();
    handle.finish().expect("finish");
    let events = recv_until_finished(&handle);
    assert_eq!(events.last(), Some(&EngineEvent::Finished(Ok(()))));
}

#[test]
fn push_after_cancel_is_rejected_and_stale_audio_does_not_leak() {
    let load_counter = Arc::new(AtomicUsize::new(0));
    let state = Arc::new(Mutex::new(FakeState::default()));
    let handle = EngineHandle::spawn(Box::new(FakeBackend::new(&load_counter, &state)));

    handle
        .start(EngineMode::Stream, options(Language::En))
        .expect("start En");
    handle.cancel().expect("cancel En");
    assert_eq!(recv_event(&handle), EngineEvent::Cancelled);
    assert!(handle.push(vec![0.0; 1600]).is_err());

    handle
        .start(EngineMode::Stream, options(Language::Fa))
        .expect("start Fa");
    handle.push(vec![0.0; 1600]).expect("push Fa");
    handle.finish().expect("finish Fa");
    assert_eq!(
        recv_until_finished(&handle).last(),
        Some(&EngineEvent::Finished(Ok(())))
    );
    assert_eq!(state.lock().unwrap().push_stream_calls, 1);
}
