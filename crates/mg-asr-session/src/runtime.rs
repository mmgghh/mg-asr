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

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded, never, select, unbounded};
use mg_asr_audio::{AudioError, AudioEvent, CaptureHandle, spawn_capture};
use mg_asr_core::{
    AsrEvent, DeliveryIntent, FinalizedSegment, InputSource, Language, PostprocSettings,
    RuntimeCommand, RuntimeError, RuntimeEvent, SegmentView, SessionPhase, SessionSnapshot,
    StartRequest, Transcript, join_words,
};
use mg_asr_engine::{EngineError, EngineEvent, EngineHandle, EngineMode, SessionOptions};
use mg_asr_post::{PostError, PostprocPipeline, ProcessedSegment, Punctuator};

use crate::resources::PostprocResources;

const COMMAND_ACK_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_THREADS: u16 = 4;
const DEFAULT_BEAM: u8 = 4;

/// Bounded capacity of the single Persian punctuation worker queue.
///
/// When full, the oldest pending job is dropped before enqueueing so live
/// capture/audio handling is never blocked by slow or stalled punctuation jobs.
const PERSIAN_QUEUE_CAPACITY: usize = 8;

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

/// A queued Persian punctuation job for one finalized segment.
struct PersianJob {
    /// Session generation the job belongs to; results from stale generations are ignored.
    generation: u64,
    /// Finalized segment index within that session.
    index: usize,
    /// Fast-path text to punctuate (already normalized, if enabled).
    text: String,
}

/// A completed Persian punctuation job, posted back to the controller.
struct PersianResult {
    generation: u64,
    index: usize,
    candidate: Result<String, PostError>,
}

/// Single low-priority worker thread running the optional Persian punctuator.
///
/// The controller never blocks on this worker: enqueue drops the oldest pending
/// job when the bounded queue is full, and results are posted back through an
/// unbounded channel that the controller drains in its select loop. The worker
/// thread is detached on drop so a hung model call can never stall shutdown.
struct PostprocWorker {
    job_tx: Sender<PersianJob>,
    /// Controller-side receiver used only to drop the oldest queued job (when
    /// the queue is full) and to drain queued jobs on cancel/delivery.
    drop_rx: Receiver<PersianJob>,
    result_rx: Receiver<PersianResult>,
    _join: Option<JoinHandle<()>>,
}

impl PostprocWorker {
    fn new(punctuator: Arc<dyn Punctuator>) -> Option<Self> {
        let (job_tx, job_rx) = bounded::<PersianJob>(PERSIAN_QUEUE_CAPACITY);
        let drop_rx = job_rx.clone();
        let (result_tx, result_rx) = unbounded::<PersianResult>();
        let join = std::thread::Builder::new()
            .name("mg-asr-persian-punct".to_owned())
            .spawn(move || {
                while let Ok(job) = job_rx.recv() {
                    let candidate =
                        catch_unwind(AssertUnwindSafe(|| punctuator.punctuate(&job.text)));
                    let candidate = match candidate {
                        Ok(result) => result,
                        Err(_) => Err(PostError::PunctuatorFailed(
                            "punctuator panicked".to_owned(),
                        )),
                    };
                    if result_tx
                        .send(PersianResult {
                            generation: job.generation,
                            index: job.index,
                            candidate,
                        })
                        .is_err()
                    {
                        // Controller dropped: stop the worker.
                        break;
                    }
                }
            })
            .ok()?;
        Some(Self {
            job_tx,
            drop_rx,
            result_rx,
            _join: Some(join),
        })
    }

    /// Enqueue a job without ever blocking. When the queue is full the oldest
    /// pending job is dropped, so slow punctuation never stalls live capture.
    /// Returns every job that could not be queued (dropped oldest or failed
    /// send) so the controller can clear its pending flag and set a fallback.
    fn enqueue(&self, job: PersianJob) -> Vec<PersianJob> {
        let mut dropped = Vec::new();
        let mut job = Some(job);
        while let Some(current) = job.take() {
            match self.job_tx.try_send(current) {
                Ok(()) => break,
                Err(crossbeam_channel::TrySendError::Full(current)) => {
                    if let Ok(oldest) = self.drop_rx.try_recv() {
                        dropped.push(oldest);
                        job = Some(current);
                    } else {
                        // Worker may have popped an item between try_send and
                        // try_recv, or the queue is gone; never block.
                        dropped.push(current);
                        break;
                    }
                }
                Err(crossbeam_channel::TrySendError::Disconnected(current)) => {
                    dropped.push(current);
                    break;
                }
            }
        }
        dropped
    }

    /// Drop all queued (not yet started) jobs.
    fn drain(&self) {
        while self.drop_rx.try_recv().is_ok() {}
    }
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
    /// Optional Persian punctuation worker (present only when a Persian
    /// punctuator was loaded into `PostprocResources`).
    worker: Option<PostprocWorker>,
}

impl Controller {
    fn new(
        engine: EngineHandle,
        resources: PostprocResources,
        capture_factory: Arc<dyn CaptureFactory>,
        event_tx: Sender<RuntimeEvent>,
        shared_snapshot: Arc<Mutex<SessionSnapshot>>,
    ) -> Self {
        let mut resources = resources;
        let worker = match resources.persian.clone() {
            Some(punctuator) => match PostprocWorker::new(punctuator) {
                Some(worker) => Some(worker),
                None => {
                    // Could not spawn the worker thread: fall back to fast text
                    // rather than marking every Persian segment pending forever.
                    resources.persian = None;
                    None
                }
            },
            None => None,
        };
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
            worker,
        }
    }

    fn run(&mut self, cmd_rx: Receiver<ControllerCommand>) {
        let engine_rx: Receiver<EngineEvent> = self.engine.events().clone();
        let never_audio: Receiver<AudioEvent> = never();
        let never_engine: Receiver<EngineEvent> = never();
        let never_result: Receiver<PersianResult> = never();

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
            let result_rx = match &self.worker {
                Some(worker) => worker.result_rx.clone(),
                None => never_result.clone(),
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
                recv(result_rx) -> msg => {
                    if let Ok(result) = msg {
                        self.handle_persian_result(result);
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
        self.drain_pending();
    }

    /// Drop all queued (not yet started) Persian punctuation jobs.
    fn drain_pending(&self) {
        if let Some(worker) = &self.worker {
            worker.drain();
        }
    }

    /// Invalidate in-flight and queued Persian punctuation jobs by bumping the
    /// session generation (so any result already running is rejected on arrival)
    /// and draining the queue so no further jobs run. Pending segments are
    /// settled to their fast text with a nonfatal fallback reason.
    fn cancel_pending(&mut self) {
        self.generation += 1;
        self.drain_pending();
        self.settle_pending(Some("punctuator_cancelled"));
    }

    /// Clear `pending` on every segment still waiting for punctuation. When
    /// `reason` is given, record it as a nonfatal fallback if none is present.
    fn settle_pending(&mut self, reason: Option<&str>) {
        for segment in &mut self.processed_segments {
            if !segment.pending {
                continue;
            }
            segment.pending = false;
            if segment.fallback.is_none()
                && let Some(reason) = reason
            {
                segment.fallback = Some(reason.to_owned());
            }
        }
    }

    fn fail_session(&mut self, message: String) {
        self.stop_capture();
        let _ = self.engine.cancel();
        self.phase = SessionPhase::Error;
        self.error = Some(message.clone());
        self.elapsed_ms = self.current_elapsed_ms();
        self.started_at = None;
        // Error is a terminal state: invalidate any in-flight Persian overlays.
        self.cancel_pending();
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
        // A new session invalidates any in-flight Persian punctuation from a
        // prior (finished or cancelled) session; drop any queued jobs too.
        self.drain_pending();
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
            err.log_debug_detail_if_enabled("session");
            let message = err.safe_message();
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
        // Delivery sessions always deliver deterministic fast text: at Stop,
        // invalidate in-flight jobs, drain the queue, and settle pending segments
        // before the engine finishes. TUI sessions keep their async overlay.
        if self.is_delivery_session() {
            self.cancel_pending();
        }

        if let Err(err) = self.engine.finish() {
            err.log_debug_detail_if_enabled("session");
            let message = err.safe_message();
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
                    err.log_debug_detail_if_enabled("session");
                    self.fail_session(format!(
                        "failed to push audio to ASR engine: {}",
                        err.safe_message()
                    ));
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

    /// Delivery sessions deliver deterministic fast text only. TUI sessions
    /// (`DeliveryIntent::None`) keep the asynchronous Persian overlay.
    fn delivery_intent(&self) -> DeliveryIntent {
        self.request
            .as_ref()
            .map(|request| request.delivery)
            .unwrap_or_default()
    }

    fn is_delivery_session(&self) -> bool {
        !matches!(self.delivery_intent(), DeliveryIntent::None)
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
                    let delivery = self.delivery_intent();
                    // Delivery sessions deliver the fast text immediately and must
                    // never be rewritten by a late Persian overlay: drop queued jobs,
                    // invalidate anything in flight, and settle pending segments
                    // before emitting the final snapshot. TUI sessions
                    // (DeliveryIntent::None) keep applying late results.
                    if self.is_delivery_session() {
                        self.cancel_pending();
                    }
                    self.phase = SessionPhase::Finished;
                    self.error = None;
                    let final_snapshot = self.emit_snapshot();
                    let text = final_snapshot.processed_text;
                    let _ = self
                        .event_tx
                        .send(RuntimeEvent::Finished { text, delivery });
                }
            }
            EngineEvent::Finished(Err(err)) => {
                if self.phase == SessionPhase::Listening || self.phase == SessionPhase::Finishing {
                    err.log_debug_detail_if_enabled("session");
                    self.fail_session(format!("ASR session failed: {}", err.safe_message()));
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
            let job = processed.pending.then(|| PersianJob {
                generation: self.generation,
                index: segment.index,
                text: processed.text.clone(),
            });
            if let Some(slot) = self.processed_segments.last_mut() {
                *slot = processed;
            }
            self.finalized_raw.push(segment.clone());
            // Persian punctuation runs asynchronously: if the fast path marked the
            // segment pending, enqueue it on the single low-priority worker. The
            // fast text (and the `pending` flag) is visible in snapshots. Jobs
            // dropped on queue overflow are settled to fast text with a fallback.
            if let (Some(worker), Some(job)) = (&self.worker, job) {
                let dropped = worker.enqueue(job);
                for dropped_job in dropped {
                    let _ = self.apply_persian_result(PersianResult {
                        generation: dropped_job.generation,
                        index: dropped_job.index,
                        candidate: Err(PostError::PunctuatorFailed(
                            "punctuation queue overflow".to_owned(),
                        )),
                    });
                }
            }
            self.emit_snapshot();
        }
        !segments.is_empty()
    }

    /// Apply a completed Persian punctuation result to the matching finalized
    /// segment, rejecting results that belong to a stale session generation or
    /// an unknown segment index. Returns whether a segment changed.
    fn apply_persian_result(&mut self, result: PersianResult) -> bool {
        if result.generation != self.generation {
            // Stale session (cancelled, restarted, or delivered already).
            return false;
        }
        if self.is_delivery_session() {
            // Delivery sessions never receive asynchronous overlay text, even if
            // the worker completed before Stop. Pending segments are settled to
            // fast text by `handle_stop`/`cancel_pending`.
            return false;
        }
        let Some(position) = self
            .processed_segments
            .iter()
            .position(|seg| seg.index == result.index)
        else {
            return false;
        };
        let Some(segment) = self.finalized_raw.get(position) else {
            return false;
        };
        let base = self.processed_segments[position].clone();
        let overlaid = self
            .pipeline
            .apply_persian_candidate(segment, &base, result.candidate);
        self.processed_segments[position] = overlaid;
        true
    }

    fn handle_persian_result(&mut self, result: PersianResult) {
        if self.apply_persian_result(result) {
            self.emit_snapshot();
        }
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
