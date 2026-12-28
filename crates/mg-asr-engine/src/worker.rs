use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use crossbeam_channel::{Receiver, SendTimeoutError, Sender, bounded, select_biased, unbounded};
use mg_asr_core::AsrEvent;

use crate::backend::{AsrBackend, EngineMode, SessionOptions};
use crate::error::EngineError;

const PCM_QUEUE_CAPACITY: usize = 200;
const PUSH_SEND_TIMEOUT: Duration = Duration::from_secs(2);

/// Commands handled by the single engine owner thread.
#[derive(Debug)]
pub enum EngineCommand {
    Start {
        mode: EngineMode,
        options: SessionOptions,
        ack: Sender<Result<(), EngineError>>,
    },
    Audio(Vec<f32>),
    Finish,
    Cancel,
}

/// Events emitted by the engine worker for the active session.
#[derive(Debug, Clone, PartialEq)]
pub enum EngineEvent {
    Events(Vec<AsrEvent>),
    Finished(Result<(), EngineError>),
    Cancelled,
}

/// Client handle to the engine actor. Cheap to share behind `Arc` (`start`, `push`,
/// `finish`, and `cancel` take `&self`). Dropping the handle cancels any active
/// session and joins the owner thread.
pub struct EngineHandle {
    cmd_tx: Option<Sender<EngineCommand>>,
    pcm_tx: Option<Sender<Vec<f32>>>,
    event_rx: Receiver<EngineEvent>,
    active: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl EngineHandle {
    /// Spawn the single owner thread for `backend`. The backend never leaves that thread.
    pub fn spawn(backend: Box<dyn AsrBackend>) -> Self {
        let (cmd_tx, cmd_rx) = unbounded::<EngineCommand>();
        let (pcm_tx, pcm_rx) = bounded::<Vec<f32>>(PCM_QUEUE_CAPACITY);
        let (event_tx, event_rx) = unbounded::<EngineEvent>();
        let active = Arc::new(AtomicBool::new(false));

        let worker_active = Arc::clone(&active);
        let join = std::thread::Builder::new()
            .name("mg-asr-engine".to_owned())
            .spawn(move || run_worker(backend, cmd_rx, pcm_rx, event_tx, worker_active))
            .expect("failed to spawn engine worker thread");

        Self {
            cmd_tx: Some(cmd_tx),
            pcm_tx: Some(pcm_tx),
            event_rx,
            active,
            join: Some(join),
        }
    }

    /// Start a session and wait for the owner thread's acknowledgement.
    pub fn start(&self, mode: EngineMode, options: SessionOptions) -> Result<(), EngineError> {
        if self.active.load(Ordering::Acquire) {
            return Err(EngineError::Busy);
        }
        let (ack_tx, ack_rx) = bounded(1);
        self.cmd_sender()?
            .send(EngineCommand::Start {
                mode,
                options,
                ack: ack_tx,
            })
            .map_err(|_| EngineError::ChannelClosed)?;
        ack_rx.recv().map_err(|_| EngineError::ChannelClosed)?
    }

    /// Enqueue one chunk of 16 kHz mono `f32` PCM on the bounded audio queue.
    pub fn push(&self, pcm: Vec<f32>) -> Result<(), EngineError> {
        if !self.active.load(Ordering::Acquire) {
            return Err(EngineError::InvalidState("no active session"));
        }
        let tx = self.pcm_tx.as_ref().ok_or(EngineError::ChannelClosed)?;
        if tx.is_full() {
            return Err(EngineError::QueueFull);
        }
        match tx.send_timeout(pcm, PUSH_SEND_TIMEOUT) {
            Ok(()) => Ok(()),
            Err(SendTimeoutError::Timeout(_)) => Err(EngineError::QueueFull),
            Err(SendTimeoutError::Disconnected(_)) => Err(EngineError::ChannelClosed),
        }
    }

    /// Enqueue a request to finish the active session; completion arrives as `EngineEvent::Finished`.
    pub fn finish(&self) -> Result<(), EngineError> {
        self.cmd_sender()?
            .send(EngineCommand::Finish)
            .map_err(|_| EngineError::ChannelClosed)
    }

    /// Enqueue a request to cancel the active session; acknowledgement arrives as `EngineEvent::Cancelled`.
    pub fn cancel(&self) -> Result<(), EngineError> {
        self.cmd_sender()?
            .send(EngineCommand::Cancel)
            .map_err(|_| EngineError::ChannelClosed)
    }

    /// Receiver for engine event batches, completion, and cancellation.
    pub fn events(&self) -> &Receiver<EngineEvent> {
        &self.event_rx
    }

    fn cmd_sender(&self) -> Result<&Sender<EngineCommand>, EngineError> {
        self.cmd_tx.as_ref().ok_or(EngineError::ChannelClosed)
    }
}

impl Drop for EngineHandle {
    fn drop(&mut self) {
        // Drop command and PCM senders so a blocked worker wakes with disconnect,
        // cancels any active session on its thread, and exits.
        self.cmd_tx.take();
        self.pcm_tx.take();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn drain_pcm(pcm_rx: &Receiver<Vec<f32>>) {
    while pcm_rx.try_recv().is_ok() {}
}

fn start_backend(
    mode: EngineMode,
    backend: &mut dyn AsrBackend,
    options: &SessionOptions,
) -> Result<(), EngineError> {
    match mode {
        EngineMode::Stream => backend.start_stream(options),
        EngineMode::File => backend.start_file(options),
    }
}

fn push_backend(
    mode: EngineMode,
    backend: &mut dyn AsrBackend,
    pcm: Vec<f32>,
) -> Result<Vec<AsrEvent>, EngineError> {
    match mode {
        EngineMode::Stream => backend.push_stream(&pcm),
        EngineMode::File => backend.push_file(&pcm),
    }
}

fn finish_backend(
    mode: EngineMode,
    backend: &mut dyn AsrBackend,
) -> Result<Vec<AsrEvent>, EngineError> {
    match mode {
        EngineMode::Stream => backend.finish_stream(),
        EngineMode::File => backend.finish_file(),
    }
}

fn send_events(event_tx: &Sender<EngineEvent>, events: Vec<AsrEvent>) {
    if !events.is_empty() {
        let _ = event_tx.send(EngineEvent::Events(events));
    }
}

fn fail_to_idle(
    backend: &mut dyn AsrBackend,
    active_mode: &mut Option<EngineMode>,
    active: &AtomicBool,
    pcm_rx: &Receiver<Vec<f32>>,
    event_tx: &Sender<EngineEvent>,
    err: EngineError,
) {
    backend.cancel();
    *active_mode = None;
    active.store(false, Ordering::Release);
    drain_pcm(pcm_rx);
    let _ = event_tx.send(EngineEvent::Finished(Err(err)));
}

fn handle_pcm(
    pcm: Vec<f32>,
    backend: &mut dyn AsrBackend,
    active_mode: &mut Option<EngineMode>,
    active: &AtomicBool,
    pcm_rx: &Receiver<Vec<f32>>,
    event_tx: &Sender<EngineEvent>,
) {
    let Some(mode) = *active_mode else {
        return;
    };
    match push_backend(mode, backend, pcm) {
        Ok(events) => send_events(event_tx, events),
        Err(err) => fail_to_idle(backend, active_mode, active, pcm_rx, event_tx, err),
    }
}

fn handle_finish(
    backend: &mut dyn AsrBackend,
    active_mode: &mut Option<EngineMode>,
    active: &AtomicBool,
    pcm_rx: &Receiver<Vec<f32>>,
    event_tx: &Sender<EngineEvent>,
) {
    if active_mode.is_none() {
        return;
    }

    // Process every PCM chunk that was already enqueued before Finish so no
    // pushed audio is lost even though control and PCM use separate channels.
    while let Ok(pcm) = pcm_rx.try_recv() {
        handle_pcm(pcm, backend, active_mode, active, pcm_rx, event_tx);
        if active_mode.is_none() {
            // A push failed and already emitted Finished(Err) and cancelled.
            return;
        }
    }

    let Some(mode) = *active_mode else {
        return;
    };
    match finish_backend(mode, backend) {
        Ok(events) => {
            *active_mode = None;
            active.store(false, Ordering::Release);
            send_events(event_tx, events);
            let _ = event_tx.send(EngineEvent::Finished(Ok(())));
        }
        Err(err) => {
            fail_to_idle(backend, active_mode, active, pcm_rx, event_tx, err);
        }
    }
}

fn handle_cancel(
    backend: &mut dyn AsrBackend,
    active_mode: &mut Option<EngineMode>,
    active: &AtomicBool,
    pcm_rx: &Receiver<Vec<f32>>,
    event_tx: &Sender<EngineEvent>,
) {
    if active_mode.is_some() {
        backend.cancel();
    }
    *active_mode = None;
    active.store(false, Ordering::Release);
    drain_pcm(pcm_rx);
    let _ = event_tx.send(EngineEvent::Cancelled);
}

fn handle_start(
    mode: EngineMode,
    options: SessionOptions,
    ack: Sender<Result<(), EngineError>>,
    backend: &mut dyn AsrBackend,
    active_mode: &mut Option<EngineMode>,
    active: &AtomicBool,
    pcm_rx: &Receiver<Vec<f32>>,
) {
    if active_mode.is_some() {
        let _ = ack.send(Err(EngineError::Busy));
        return;
    }

    drain_pcm(pcm_rx);
    match start_backend(mode, backend, &options) {
        Ok(()) => {
            drain_pcm(pcm_rx);
            *active_mode = Some(mode);
            active.store(true, Ordering::Release);
            let _ = ack.send(Ok(()));
        }
        Err(err) => {
            *active_mode = None;
            active.store(false, Ordering::Release);
            let _ = ack.send(Err(err));
        }
    }
}

fn run_worker(
    mut backend: Box<dyn AsrBackend>,
    cmd_rx: Receiver<EngineCommand>,
    pcm_rx: Receiver<Vec<f32>>,
    event_tx: Sender<EngineEvent>,
    active: Arc<AtomicBool>,
) {
    let mut active_mode: Option<EngineMode> = None;

    loop {
        select_biased! {
            recv(cmd_rx) -> msg => {
                let Ok(cmd) = msg else {
                    // Handle dropped: leave no live session on the backend.
                    if active_mode.is_some() {
                        backend.cancel();
                    }
                    break;
                };
                match cmd {
                    EngineCommand::Start {
                        mode,
                        options,
                        ack,
                    } => handle_start(
                        mode,
                        options,
                        ack,
                        backend.as_mut(),
                        &mut active_mode,
                        &active,
                        &pcm_rx,
                    ),
                    EngineCommand::Audio(pcm) => handle_pcm(
                        pcm,
                        backend.as_mut(),
                        &mut active_mode,
                        &active,
                        &pcm_rx,
                        &event_tx,
                    ),
                    EngineCommand::Finish => handle_finish(
                        backend.as_mut(),
                        &mut active_mode,
                        &active,
                        &pcm_rx,
                        &event_tx,
                    ),
                    EngineCommand::Cancel => handle_cancel(
                        backend.as_mut(),
                        &mut active_mode,
                        &active,
                        &pcm_rx,
                        &event_tx,
                    ),
                }
            }
            recv(pcm_rx) -> msg => {
                match msg {
                    Ok(pcm) => handle_pcm(
                        pcm,
                        backend.as_mut(),
                        &mut active_mode,
                        &active,
                        &pcm_rx,
                        &event_tx,
                    ),
                    Err(_) => {
                        if active_mode.is_some() {
                            backend.cancel();
                        }
                        break;
                    }
                }
            }
        }
    }

    active.store(false, Ordering::Release);
}
