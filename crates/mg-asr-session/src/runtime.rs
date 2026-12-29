//! Single-threaded session controller wiring capture -> engine -> transcript -> postproc.
//!
//! Invariants:
//! - One controller thread serializes all state transitions; every command is
//!   acknowledged so `command(Start)` reports `RuntimeError::Busy` synchronously
//!   while `Listening` or `Finishing` and never silently drops a command.
//! - `push`, `finish`, `start`, and `cancel` on `EngineHandle` are called ONLY from
//!   this controller thread (serialized `push`/`finish` caller required by the
//!   engine worker's `handle_finish` PCM drain).
//! - No audio chunk is pushed unless phase is `Listening`. On `Stop`, capture is
//!   stopped and dropped BEFORE `engine.finish()` and phase becomes `Finishing`,
//!   so audio arriving after `Stop`/`Cancel` is never forwarded.
//! - Raw words stay immutable in `Transcript`. Newly finalized segments emit a
//!   raw-first snapshot (`processed == raw`, empty stages, `pending == false`)
//!   before `PostprocPipeline::process_fast` runs and emits the processed snapshot.
//! - Snapshot emission is bounded: at most one per changed non-finalizing engine
//!   event batch, two per newly finalized segment (raw-first + processed), plus
//!   phase transition snapshots. Unchanged partials emit nothing.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded, never, select, unbounded};
use mg_asr_audio::{AudioError, AudioEvent, CaptureHandle, spawn_capture};
use mg_asr_core::{
    AsrEvent, FinalizedSegment, InputSource, Language, PostprocSettings, RuntimeCommand,
    RuntimeError, RuntimeEvent, SegmentView, SessionPhase, SessionSnapshot, StartRequest,
    Transcript, join_words,
};
use mg_asr_engine::{EngineError, EngineEvent, EngineHandle, EngineMode, SessionOptions};
use mg_asr_post::{PostprocPipeline, ProcessedSegment};

use crate::resources::PostprocResources;

const COMMAND_ACK_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_THREADS: u16 = 4;
const DEFAULT_BEAM: u8 = 4;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Control handle for a running capture stream owned by the session controller.
///
/// `CaptureHandle` has private fields and spawns real child processes, so fake
/// factories cannot construct one directly. Returning `Box<dyn CaptureControl>`
/// keeps fake injection possible while production still calls
/// `CaptureHandle::stop` (kill/reap child process group and join worker threads).
pub trait CaptureControl: Send {
    /// Stop capture, reap resources, and join worker threads. Consumes the handle.
    fn stop(self: Box<Self>);
}

impl CaptureControl for CaptureHandle {
    fn stop(self: Box<Self>) {
        CaptureHandle::stop(*self);
    }
}

/// Factory spawning audio capture for a requested `InputSource`.
pub trait CaptureFactory: Send + Sync {
    fn spawn(
        &self,
        source: InputSource,
    ) -> Result<(Box<dyn CaptureControl>, Receiver<AudioEvent>), AudioError>;
}

/// Default `CaptureFactory` delegating to `mg_asr_audio::spawn_capture`.
#[derive(Debug, Default)]
pub struct AudioCaptureFactory;

impl CaptureFactory for AudioCaptureFactory {
    fn spawn(
        &self,
        source: InputSource,
    ) -> Result<(Box<dyn CaptureControl>, Receiver<AudioEvent>), AudioError> {
        let (handle, rx) = spawn_capture(source)?;
        Ok((Box::new(handle), rx))
    }
}

struct ControllerCommand {
    command: RuntimeCommand,
    ack: Sender<Result<(), RuntimeError>>,
}

/// Handle to the session controller thread.
///
/// Dropping `RuntimeHandle` requests `Shutdown` and joins the controller thread,
/// which stops capture and cancels any active engine session before dropping the
/// owned `EngineHandle`.
pub struct RuntimeHandle {
    cmd_tx: Option<Sender<ControllerCommand>>,
    event_rx: Receiver<RuntimeEvent>,
    shared_snapshot: Arc<Mutex<SessionSnapshot>>,
    join: Option<JoinHandle<()>>,
}

impl RuntimeHandle {
    /// Spawn the controller using real `mg_asr_audio::spawn_capture` capture.
    pub fn spawn(engine: EngineHandle, resources: PostprocResources) -> Self {
        Self::spawn_with_capture(engine, resources, Arc::new(AudioCaptureFactory))
    }

    /// Spawn the controller with an injected `CaptureFactory` (used by tests).
    pub fn spawn_with_capture(
        engine: EngineHandle,
        resources: PostprocResources,
        capture: Arc<dyn CaptureFactory>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = unbounded::<ControllerCommand>();
        let (event_tx, event_rx) = unbounded::<RuntimeEvent>();
        let shared_snapshot = Arc::new(Mutex::new(SessionSnapshot::default()));
        let worker_snapshot = Arc::clone(&shared_snapshot);

        let join = std::thread::Builder::new()
            .name("mg-asr-session".to_owned())
            .spawn(move || {
                let mut controller =
                    Controller::new(engine, resources, capture, event_tx, worker_snapshot);
                controller.run(cmd_rx);
            })
            .expect("failed to spawn session controller thread");

        Self {
            cmd_tx: Some(cmd_tx),
            event_rx,
            shared_snapshot,
            join: Some(join),
        }
    }

    /// Send a command and wait for the controller's acknowledgement.
    ///
    /// `Start` returns `Err(RuntimeError::Busy)` synchronously when a session is
    /// `Listening` or `Finishing`. `Stop` and `Cancel` are idempotent. `Shutdown`
    /// is also idempotent (`Ok(())` if the controller already exited).
    pub fn command(&self, command: RuntimeCommand) -> Result<(), RuntimeError> {
        let is_shutdown = matches!(command, RuntimeCommand::Shutdown);
        let Some(cmd_tx) = &self.cmd_tx else {
            return if is_shutdown {
                Ok(())
            } else {
                Err(RuntimeError::ChannelClosed)
            };
        };

        let (ack_tx, ack_rx) = bounded(1);
        if cmd_tx
            .send(ControllerCommand {
                command,
                ack: ack_tx,
            })
            .is_err()
        {
            return if is_shutdown {
                Ok(())
            } else {
                Err(RuntimeError::ChannelClosed)
            };
        }

        match ack_rx.recv_timeout(COMMAND_ACK_TIMEOUT) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => Err(RuntimeError::Timeout),
            Err(RecvTimeoutError::Disconnected) => {
                if is_shutdown {
                    Ok(())
                } else {
                    Err(RuntimeError::ChannelClosed)
                }
            }
        }
    }

    /// Receiver for runtime snapshots, terminal `Finished`, and `Error` events.
    pub fn events(&self) -> &Receiver<RuntimeEvent> {
        &self.event_rx
    }

    /// Most recent snapshot emitted by the controller (convenience for clients).
    pub fn snapshot(&self) -> SessionSnapshot {
        lock(&self.shared_snapshot).clone()
    }
}

impl Drop for RuntimeHandle {
    fn drop(&mut self) {
        let (ack_tx, ack_rx) = bounded(1);
        if let Some(cmd_tx) = self.cmd_tx.take() {
            let _ = cmd_tx.send(ControllerCommand {
                command: RuntimeCommand::Shutdown,
                ack: ack_tx,
            });
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        drop(ack_rx);
    }
}

struct ActiveCapture {
    handle: Box<dyn CaptureControl>,
    rx: Receiver<AudioEvent>,
}

struct Controller {
    engine: EngineHandle,
    resources: PostprocResources,
    capture_factory: Arc<dyn CaptureFactory>,
    event_tx: Sender<RuntimeEvent>,
    shared_snapshot: Arc<Mutex<SessionSnapshot>>,

    phase: SessionPhase,
    request: Option<StartRequest>,
    transcript: Transcript,
    pipeline: PostprocPipeline,
    processed_segments: Vec<ProcessedSegment>,
    finalized_raw: Vec<FinalizedSegment>,
    error: Option<String>,
    started_at: Option<Instant>,
    elapsed_ms: u64,
    capture: Option<ActiveCapture>,
    engine_events_open: bool,
    /// Monotonic session generation; incremented on every Start/Cancel so later
    /// async post-processing stages (Phase 4.2) can reject stale results.
    generation: u64,
}

impl Controller {
    fn new(
        engine: EngineHandle,
        resources: PostprocResources,
        capture_factory: Arc<dyn CaptureFactory>,
        event_tx: Sender<RuntimeEvent>,
        shared_snapshot: Arc<Mutex<SessionSnapshot>>,
    ) -> Self {
        Self {
            engine,
            resources,
            capture_factory,
            event_tx,
            shared_snapshot,
            phase: SessionPhase::Idle,
            request: None,
            transcript: Transcript::new(Language::default()),
            pipeline: PostprocPipeline::new(PostprocSettings::default(), None, None),
            processed_segments: Vec::new(),
            finalized_raw: Vec::new(),
            error: None,
            started_at: None,
            elapsed_ms: 0,
            capture: None,
            engine_events_open: true,
            generation: 0,
        }
    }

    fn run(&mut self, cmd_rx: Receiver<ControllerCommand>) {
        let engine_rx: Receiver<EngineEvent> = self.engine.events().clone();
        let never_audio: Receiver<AudioEvent> = never();
        let never_engine: Receiver<EngineEvent> = never();

        loop {
            let cap_rx = match self.capture.as_ref() {
                Some(capture) => capture.rx.clone(),
                None => never_audio.clone(),
            };
            let eng_rx = if self.engine_events_open {
                engine_rx.clone()
            } else {
                never_engine.clone()
            };

            select! {
                recv(cmd_rx) -> msg => {
                    match msg {
                        Ok(cmd) => {
                            if !self.handle_command(cmd.command, cmd.ack) {
                                break;
                            }
                        }
                        // All RuntimeHandles dropped: shut down cleanly.
                        Err(_) => break,
                    }
                }
                recv(eng_rx) -> msg => {
                    match msg {
                        Ok(event) => self.handle_engine_event(event),
                        Err(_) => {
                            self.engine_events_open = false;
                            if self.phase == SessionPhase::Listening || self.phase == SessionPhase::Finishing {
                                self.fail_session("ASR engine event channel closed unexpectedly".to_owned());
                            }
                        }
                    }
                }
                recv(cap_rx) -> msg => {
                    match msg {
                        Ok(event) => self.handle_audio_event(event),
                        Err(_) => {
                            // Capture is only selected while Some (Listening).
                            self.fail_session("audio capture stream closed unexpectedly".to_owned());
                        }
                    }
                }
            }
        }

        self.stop_capture();
        if self.phase == SessionPhase::Listening || self.phase == SessionPhase::Finishing {
            let _ = self.engine.cancel();
        }
        // Dropping `self.engine` joins the engine worker thread after cancelling.
    }

    fn current_elapsed_ms(&self) -> u64 {
        match self.started_at {
            Some(started) => started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
            None => self.elapsed_ms,
        }
    }

    fn build_snapshot(&self) -> SessionSnapshot {
        let raw_text = self.transcript.committed_text();
        let processed_joined =
            join_non_empty(self.processed_segments.iter().map(|s| s.text.as_str()));
        let processed_text = if processed_joined.is_empty() {
            raw_text.clone()
        } else {
            processed_joined
        };
        let segments = self
            .processed_segments
            .iter()
            .map(|seg| SegmentView {
                index: seg.index,
                raw: seg.raw.clone(),
                processed: seg.text.clone(),
                stages: seg.stages.clone(),
                pending: seg.pending,
                fallback: seg.fallback.clone(),
            })
            .collect();

        SessionSnapshot {
            phase: self.phase,
            language: self.request.as_ref().map(|r| r.language),
            input: self.request.as_ref().map(|r| r.input.clone()),
            postproc: self
                .request
                .as_ref()
                .map(|r| r.postproc)
                .unwrap_or_default(),
            raw_text,
            partial_text: self.transcript.partial_text(),
            processed_text,
            segments,
            error: self.error.clone(),
            elapsed_ms: self.current_elapsed_ms(),
        }
    }

    fn emit_snapshot(&mut self) -> SessionSnapshot {
        let snapshot = self.build_snapshot();
        self.elapsed_ms = snapshot.elapsed_ms;
        *lock(&self.shared_snapshot) = snapshot.clone();
        let _ = self.event_tx.send(RuntimeEvent::Snapshot(snapshot.clone()));
        snapshot
    }

    fn stop_capture(&mut self) {
        if let Some(capture) = self.capture.take() {
            capture.handle.stop();
            drop(capture.rx);
        }
    }

    fn reset_to_idle(&mut self) {
        self.stop_capture();
        self.phase = SessionPhase::Idle;
        self.request = None;
        self.transcript = Transcript::new(Language::default());
        self.pipeline = PostprocPipeline::new(PostprocSettings::default(), None, None);
        self.processed_segments.clear();
        self.finalized_raw.clear();
        self.error = None;
        self.started_at = None;
        self.elapsed_ms = 0;
        self.generation += 1;
    }

    fn fail_session(&mut self, message: String) {
        self.stop_capture();
        let _ = self.engine.cancel();
        self.phase = SessionPhase::Error;
        self.error = Some(message.clone());
        self.elapsed_ms = self.current_elapsed_ms();
        self.started_at = None;
        self.emit_snapshot();
        let _ = self.event_tx.send(RuntimeEvent::Error(message));
    }

    fn handle_command(
        &mut self,
        command: RuntimeCommand,
        ack: Sender<Result<(), RuntimeError>>,
    ) -> bool {
        match command {
            RuntimeCommand::Shutdown => {
                self.stop_capture();
                if self.phase == SessionPhase::Listening || self.phase == SessionPhase::Finishing {
                    let _ = self.engine.cancel();
                }
                let _ = ack.send(Ok(()));
                false
            }
            RuntimeCommand::Start(request) => {
                let result = self.handle_start(request);
                let _ = ack.send(result);
                true
            }
            RuntimeCommand::Stop => {
                let result = self.handle_stop();
                let _ = ack.send(result);
                true
            }
            RuntimeCommand::Cancel => {
                self.stop_capture();
                let _ = self.engine.cancel();
                self.reset_to_idle();
                self.emit_snapshot();
                let _ = ack.send(Ok(()));
                true
            }
        }
    }

    fn handle_start(&mut self, request: StartRequest) -> Result<(), RuntimeError> {
        if self.phase == SessionPhase::Listening || self.phase == SessionPhase::Finishing {
            return Err(RuntimeError::Busy);
        }

        self.generation += 1;
        self.stop_capture();
        self.processed_segments.clear();
        self.finalized_raw.clear();
        self.transcript = Transcript::new(request.language);
        self.pipeline = PostprocPipeline::new(
            request.postproc,
            self.resources.english.clone(),
            self.resources.persian.clone(),
        );
        self.error = None;
        self.elapsed_ms = 0;
        self.started_at = None;
        self.request = Some(request.clone());

        let (handle, rx) = match self.capture_factory.spawn(request.input.clone()) {
            Ok(pair) => pair,
            Err(err) => {
                let message = err.to_string();
                self.phase = SessionPhase::Error;
                self.error = Some(message.clone());
                self.emit_snapshot();
                let _ = self.event_tx.send(RuntimeEvent::Error(message.clone()));
                return Err(RuntimeError::Capture(message));
            }
        };
        self.capture = Some(ActiveCapture { handle, rx });

        let options = SessionOptions {
            language: request.language,
            threads: request
                .engine
                .threads
                .filter(|threads| *threads > 0)
                .unwrap_or(DEFAULT_THREADS),
            beam: if request.engine.beam == 0 {
                DEFAULT_BEAM
            } else {
                request.engine.beam
            },
            low_cpu: request.engine.low_cpu,
        };

        if let Err(err) = self.start_engine_with_retry(options) {
            let message = err.to_string();
            self.fail_session(message.clone());
            return Err(RuntimeError::Engine(message));
        }

        // Engine worker is single-threaded and sends ack after all prior commands
        // completed, so all prior-session engine events are already in the queue.
        while self.engine.events().try_recv().is_ok() {}

        self.phase = SessionPhase::Listening;
        self.engine_events_open = true;
        self.started_at = Some(Instant::now());
        self.elapsed_ms = 0;
        self.emit_snapshot();
        Ok(())
    }

    /// Start the engine on the single engine command queue after cancelling any
    /// lingering session. `EngineHandle::start` pre-checks its `active` atomic,
    /// which a prior asynchronous `engine.cancel()` may not have cleared yet;
    /// enqueueing `cancel` first (FIFO ahead of `Start`) and retrying `Busy`
    /// briefly bridges that window without ever interleaving two sessions.
    fn start_engine_with_retry(&self, options: SessionOptions) -> Result<(), EngineError> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let _ = self.engine.cancel();
            match self.engine.start(EngineMode::Stream, options) {
                Ok(()) => return Ok(()),
                Err(EngineError::Busy) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(err) => return Err(err),
            }
        }
    }

    fn handle_stop(&mut self) -> Result<(), RuntimeError> {
        if self.phase != SessionPhase::Listening {
            // Idempotent during Finishing, Finished, Idle, and Error.
            return Ok(());
        }

        self.elapsed_ms = self.current_elapsed_ms();
        self.started_at = None;
        // Stop and drop capture BEFORE engine.finish() so no further audio is pushed
        // and `push`/`finish` stay strictly serialized from this single thread.
        self.stop_capture();
        self.phase = SessionPhase::Finishing;

        if let Err(err) = self.engine.finish() {
            let message = err.to_string();
            self.fail_session(message.clone());
            return Err(RuntimeError::Engine(message));
        }

        self.emit_snapshot();
        Ok(())
    }

    fn handle_audio_event(&mut self, event: AudioEvent) {
        if self.phase != SessionPhase::Listening {
            return;
        }
        match event {
            AudioEvent::Chunk(pcm) => {
                if let Err(err) = self.engine.push(pcm) {
                    // Never silently drop audio: fail the session visibly.
                    self.fail_session(format!("failed to push audio to ASR engine: {err}"));
                }
            }
            AudioEvent::SourceLost(message) => {
                let message = if message.trim().is_empty() {
                    "audio source lost".to_owned()
                } else {
                    message
                };
                self.fail_session(message);
            }
            AudioEvent::Failed(message) => {
                let message = if message.trim().is_empty() {
                    "audio capture failed".to_owned()
                } else {
                    message
                };
                self.fail_session(message);
            }
        }
    }

    fn handle_engine_event(&mut self, event: EngineEvent) {
        match event {
            EngineEvent::Events(batch) => {
                if self.phase == SessionPhase::Listening || self.phase == SessionPhase::Finishing {
                    self.apply_asr_batch(batch);
                }
            }
            EngineEvent::Finished(Ok(())) => {
                if self.phase == SessionPhase::Finishing {
                    let delta = self.transcript.finish();
                    self.emit_finalized_segments(&delta.finalized);
                    self.phase = SessionPhase::Finished;
                    self.error = None;
                    let final_snapshot = self.emit_snapshot();
                    let text = final_snapshot.processed_text;
                    let delivery = self
                        .request
                        .as_ref()
                        .map(|r| r.delivery)
                        .unwrap_or_default();
                    let _ = self
                        .event_tx
                        .send(RuntimeEvent::Finished { text, delivery });
                }
            }
            EngineEvent::Finished(Err(err)) => {
                if self.phase == SessionPhase::Listening || self.phase == SessionPhase::Finishing {
                    self.fail_session(format!("ASR session failed: {err}"));
                }
            }
            EngineEvent::Cancelled => {
                // Late Cancelled after our own Cancel/Error is ignored because
                // phase is already Idle/Error. Only Listening is unexpected.
                if self.phase == SessionPhase::Listening {
                    self.fail_session("ASR engine cancelled the active session".to_owned());
                }
            }
        }
    }

    fn apply_asr_batch(&mut self, batch: Vec<AsrEvent>) {
        let mut changed = false;
        let mut finalized = Vec::new();
        for event in batch {
            let delta = self.transcript.apply(event);
            changed |= delta.changed;
            finalized.extend(delta.finalized);
        }
        finalized.sort_by_key(|segment| segment.index);
        let emitted_finalized = self.emit_finalized_segments(&finalized);
        if changed && !emitted_finalized {
            self.emit_snapshot();
        }
    }

    fn emit_finalized_segments(&mut self, segments: &[FinalizedSegment]) -> bool {
        for segment in segments {
            let raw = join_words(segment.language, &segment.words);
            self.processed_segments.push(ProcessedSegment {
                index: segment.index,
                raw: raw.clone(),
                text: raw,
                stages: Vec::new(),
                pending: false,
                fallback: None,
            });
            // Raw-first snapshot: segment visible immediately with raw text before
            // fast post-processing runs.
            self.emit_snapshot();

            let processed = self.pipeline.process_fast(segment);
            if let Some(slot) = self.processed_segments.last_mut() {
                *slot = processed;
            }
            self.finalized_raw.push(segment.clone());
            self.emit_snapshot();
        }
        !segments.is_empty()
    }
}

fn join_non_empty<'a>(parts: impl Iterator<Item = &'a str>) -> String {
    let mut out = String::new();
    for part in parts {
        if part.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(part);
    }
    out
}
