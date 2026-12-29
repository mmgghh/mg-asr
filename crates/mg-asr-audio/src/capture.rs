//! Microphone and system-output (sink monitor) capture actor backed by `pw-record` or `parecord`.
//!
//! A dedicated stdout reader thread reassembles 2-byte `s16le` frames across
//! arbitrary read boundaries, converts to `f32` via `i16 / 32768.0`, and emits
//! 1,600-sample (100 ms at 16 kHz) chunks. Stderr is drained concurrently with a
//! bounded in-memory tail (never logged). A monitor thread polls child exit:
//! unexpected exit emits one `SourceLost` after all complete buffered chunks have
//! been sent (even when the consumer pauses and the channel fills), never drops
//! buffered chunks or the terminal event under backpressure, never reconnects or
//! switches devices, and reaps the child. Sends use short `send_timeout` slices
//! that check `stop`, so `CaptureHandle::stop` (and `Drop`) still kills the child's
//! process group, reaps the child, and joins all threads promptly under backpressure.

use std::io::{ErrorKind, Read};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::{Receiver, SendTimeoutError, Sender, bounded};
use mg_asr_core::input::InputSource;

use crate::backend::{CaptureBackend, select_backend};
use crate::command::{
    find_on_path, microphone_args, pipewire_system_output_args, pulse_system_output_args,
    summarize_stderr,
};
use crate::devices::default_sink_name;
use crate::error::AudioError;

/// Samples per 100 ms chunk at 16 kHz mono.
const CHUNK_SAMPLES: usize = 1_600;
/// Read buffer size in bytes for capture stdout.
const READ_BUFFER_BYTES: usize = 8 * 1024;
/// Bounded event channel capacity (chunks of 100 ms).
const EVENT_CHANNEL_CAPACITY: usize = 64;
/// Maximum retained stderr tail bytes for diagnostics (never logged).
const STDERR_TAIL_LIMIT: usize = 4 * 1024;
/// Maximum characters of stderr summary included in a terminal event message.
const STDERR_SUMMARY_MAX_CHARS: usize = 256;

/// Events emitted by a running capture actor.
#[derive(Debug, Clone, PartialEq)]
pub enum AudioEvent {
    /// 100 ms chunk of 16 kHz mono `f32` samples in `[-1, 1]` (1,600 samples).
    Chunk(Vec<f32>),
    /// Capture source ended or child exited unexpectedly; never retried automatically.
    SourceLost(String),
    /// Capture failed due to a local I/O or process-watching error.
    Failed(String),
}

/// Handle controlling a running capture child and its worker threads.
///
/// `stop(self)` kills and reaps the child and joins all threads without blocking
/// on channel backpressure. Dropping the handle performs the same cleanup.
pub struct CaptureHandle {
    child: Arc<Mutex<Child>>,
    child_id: u32,
    stop: Arc<AtomicBool>,
    terminal: Arc<AtomicBool>,
    reader_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
    monitor_thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for CaptureHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CaptureHandle")
            .field("child_id", &self.child_id)
            .finish_non_exhaustive()
    }
}

impl CaptureHandle {
    /// Kill the capture process group, reap the child, and join worker threads.
    pub fn stop(mut self) {
        self.cleanup();
    }

    fn cleanup(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.terminal.store(true, Ordering::SeqCst);
        kill_process_group(self.child_id);
        {
            let mut guard = lock_child(&self.child);
            let _ = guard.kill();
            let _ = guard.wait();
        }
        if let Some(handle) = self.monitor_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for CaptureHandle {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// Spawn microphone or system-output (sink monitor) capture for `source`.
///
/// Selects native PipeWire (`pw-record`) when `pactl info` reports PipeWire and
/// `pw-record` exists on `PATH`, otherwise `parecord`. Requests 16 kHz mono
/// `s16le` and yields 16 kHz mono `f32` in `[-1, 1]` in 1,600-sample chunks.
///
/// For [`InputSource::SystemOutput`] with `sink: None`:
/// - PipeWire resolves the default sink at Start (`pactl get-default-sink`, fallback
///   `Default Sink:` in `pactl info`) and targets that sink with monitor stream
///   properties (`stream.capture.sink=true`, `node.dont-fallback=true`,
///   `node.dont-reconnect=true`). If resolution fails, returns
///   [`AudioError::Unavailable`] without spawning any recorder.
/// - Pulse/PipeWire-Pulse targets `@DEFAULT_MONITOR@`; specific sinks target
///   `<sink>.monitor`. Never captures a microphone or raw ALSA device.
///
/// Returns [`AudioError::Unavailable`] when required capture binaries are missing
/// or the requested target cannot be resolved.
pub fn spawn_capture(
    source: InputSource,
) -> Result<(CaptureHandle, Receiver<AudioEvent>), AudioError> {
    let backend = select_backend();
    let (program_name, args) = match &source {
        InputSource::Microphone { device } => {
            let program_name = match backend {
                CaptureBackend::PipeWire => "pw-record",
                CaptureBackend::Pulse => "parecord",
            };
            (program_name, microphone_args(backend, device.as_deref()))
        }
        InputSource::SystemOutput { sink } => match backend {
            CaptureBackend::PipeWire => {
                let target = resolve_pipewire_sink(sink.as_deref())?;
                ("pw-record", pipewire_system_output_args(&target))
            }
            CaptureBackend::Pulse => {
                let device_arg = match sink.as_deref() {
                    Some(value) if value.trim().is_empty() => {
                        return Err(AudioError::Unavailable(
                            "system-output sink name must not be empty".to_owned(),
                        ));
                    }
                    Some(value) => format!("{value}.monitor"),
                    None => "@DEFAULT_MONITOR@".to_owned(),
                };
                ("parecord", pulse_system_output_args(&device_arg))
            }
        },
    };

    let program_path = find_on_path(program_name).ok_or_else(|| {
        AudioError::Unavailable(format!("{program_name} is not available on PATH"))
    })?;
    let mut command = Command::new(&program_path);
    command
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Put child (and any shell-spawned helpers) in its own process group so
        // stop/cleanup terminates pipe holders together and never hangs on EOF.
        command.process_group(0);
    }
    let mut child = command.spawn().map_err(|err| {
        if err.kind() == ErrorKind::NotFound {
            AudioError::Unavailable(format!("{program_name} could not be executed: {err}"))
        } else {
            AudioError::Spawn(format!("{program_name}: {err}"))
        }
    })?;
    let child_id = child.id();

    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        kill_process_group(child_id);
        let _ = child.kill();
        let _ = child.wait();
        return Err(AudioError::Spawn(format!(
            "{program_name} stdout/stderr pipes were not available"
        )));
    };

    let child = Arc::new(Mutex::new(child));
    let stop = Arc::new(AtomicBool::new(false));
    let terminal = Arc::new(AtomicBool::new(false));
    let reader_done = Arc::new(AtomicBool::new(false));
    let stderr_tail = Arc::new(Mutex::new(Vec::new()));
    let (tx, rx) = bounded(EVENT_CHANNEL_CAPACITY);

    // Spawn stderr drain thread first, then stdout reader, then exit monitor.
    // On any thread-spawn failure, roll back cleanly without leaving orphans.
    let stderr_handle = match thread::Builder::new()
        .name("mg-asr-capture-stderr".to_owned())
        .spawn({
            let tail = Arc::clone(&stderr_tail);
            move || drain_stderr(stderr, tail)
        }) {
        Ok(handle) => handle,
        Err(err) => {
            kill_and_reap(&child, child_id);
            return Err(AudioError::Spawn(format!(
                "failed to spawn capture stderr thread: {err}"
            )));
        }
    };

    let reader_handle = match thread::Builder::new()
        .name("mg-asr-capture-stdout".to_owned())
        .spawn({
            let stop = Arc::clone(&stop);
            let terminal = Arc::clone(&terminal);
            let reader_done = Arc::clone(&reader_done);
            let tx = tx.clone();
            move || read_stdout_loop(stdout, tx, &stop, &terminal, &reader_done)
        }) {
        Ok(handle) => handle,
        Err(err) => {
            stop.store(true, Ordering::SeqCst);
            kill_and_reap(&child, child_id);
            let _ = stderr_handle.join();
            return Err(AudioError::Spawn(format!(
                "failed to spawn capture stdout thread: {err}"
            )));
        }
    };

    let monitor_handle = match thread::Builder::new()
        .name("mg-asr-capture-watch".to_owned())
        .spawn({
            let child = Arc::clone(&child);
            let stop = Arc::clone(&stop);
            let terminal = Arc::clone(&terminal);
            let reader_done = Arc::clone(&reader_done);
            move || {
                monitor_child_exit(
                    child,
                    child_id,
                    program_name,
                    tx,
                    &stop,
                    &terminal,
                    &reader_done,
                    &stderr_tail,
                )
            }
        }) {
        Ok(handle) => handle,
        Err(err) => {
            stop.store(true, Ordering::SeqCst);
            kill_and_reap(&child, child_id);
            let _ = reader_handle.join();
            let _ = stderr_handle.join();
            return Err(AudioError::Spawn(format!(
                "failed to spawn capture monitor thread: {err}"
            )));
        }
    };

    Ok((
        CaptureHandle {
            child,
            child_id,
            stop,
            terminal,
            reader_thread: Some(reader_handle),
            stderr_thread: Some(stderr_handle),
            monitor_thread: Some(monitor_handle),
        },
        rx,
    ))
}

fn resolve_pipewire_sink(sink: Option<&str>) -> Result<String, AudioError> {
    match sink {
        Some(value) if value.trim().is_empty() => Err(AudioError::Unavailable(
            "system-output sink name must not be empty".to_owned(),
        )),
        Some(value) => Ok(value.to_owned()),
        None => default_sink_name().ok_or_else(|| {
            AudioError::Unavailable(
                "could not resolve default sink for system-output capture (pactl get-default-sink and Default Sink in pactl info unavailable)"
                    .to_owned(),
            )
        }),
    }
}

fn lock_child(child: &Arc<Mutex<Child>>) -> MutexGuard<'_, Child> {
    child.lock().unwrap_or_else(PoisonError::into_inner)
}

fn kill_and_reap(child: &Arc<Mutex<Child>>, child_id: u32) {
    kill_process_group(child_id);
    let mut guard = lock_child(child);
    let _ = guard.kill();
    let _ = guard.wait();
}

fn kill_process_group(child_id: u32) {
    #[cfg(unix)]
    {
        if child_id == 0 || child_id > i32::MAX as u32 {
            return;
        }
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        // SAFETY: `kill` is a POSIX syscall; negative pid signals only the
        // process group created for this child via `process_group(0)`.
        unsafe {
            let _ = kill(-(child_id as i32), 9);
        }
    }
    #[cfg(not(unix))]
    let _ = child_id;
}

fn drain_stderr(mut stderr: std::process::ChildStderr, tail: Arc<Mutex<Vec<u8>>>) {
    let mut buf = [0u8; 2_048];
    loop {
        match stderr.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if let Ok(mut guard) = tail.lock() {
                    guard.extend_from_slice(&buf[..n]);
                    if guard.len() > STDERR_TAIL_LIMIT {
                        let excess = guard.len() - STDERR_TAIL_LIMIT;
                        guard.drain(..excess);
                    }
                }
            }
        }
    }
}

fn read_stdout_loop(
    mut stdout: std::process::ChildStdout,
    tx: Sender<AudioEvent>,
    stop: &AtomicBool,
    terminal: &AtomicBool,
    reader_done: &AtomicBool,
) {
    let mut buf = [0u8; READ_BUFFER_BYTES];
    let mut samples: Vec<f32> = Vec::with_capacity(CHUNK_SAMPLES * 2);
    let mut leftover: Option<u8> = None;

    'read: loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let n = match stdout.read(&mut buf) {
            Ok(0) => break, // EOF: monitor reports SourceLost if exit was unexpected.
            Ok(n) => n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => {
                if !stop.load(Ordering::SeqCst)
                    && terminal
                        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                {
                    send_terminal(
                        &tx,
                        AudioEvent::Failed(format!("failed to read capture audio output: {err}")),
                        stop,
                    );
                }
                break;
            }
        };

        let mut idx = 0usize;
        if let Some(first_byte) = leftover.take() {
            let raw = i16::from_le_bytes([first_byte, buf[0]]);
            samples.push(f32::from(raw) / 32768.0);
            idx = 1;
        }
        while idx + 1 < n {
            let raw = i16::from_le_bytes([buf[idx], buf[idx + 1]]);
            samples.push(f32::from(raw) / 32768.0);
            idx += 2;
        }
        if idx < n {
            leftover = Some(buf[idx]);
        }

        while samples.len() >= CHUNK_SAMPLES {
            if stop.load(Ordering::SeqCst) || terminal.load(Ordering::SeqCst) {
                break 'read;
            }
            let chunk: Vec<f32> = samples.drain(..CHUNK_SAMPLES).collect();
            if !send_chunk(&tx, chunk, stop, terminal) {
                break 'read;
            }
        }
    }

    reader_done.store(true, Ordering::SeqCst);
}

fn send_chunk(
    tx: &Sender<AudioEvent>,
    chunk: Vec<f32>,
    stop: &AtomicBool,
    terminal: &AtomicBool,
) -> bool {
    let mut pending = AudioEvent::Chunk(chunk);
    loop {
        if stop.load(Ordering::SeqCst) || terminal.load(Ordering::SeqCst) {
            return false;
        }
        match tx.send_timeout(pending, Duration::from_millis(50)) {
            Ok(()) => return true,
            Err(SendTimeoutError::Timeout(returned)) => pending = returned,
            Err(SendTimeoutError::Disconnected(_)) => return false,
        }
    }
}

fn send_terminal(tx: &Sender<AudioEvent>, event: AudioEvent, stop: &AtomicBool) {
    let mut pending = event;
    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        match tx.send_timeout(pending, Duration::from_millis(50)) {
            Ok(()) => return,
            Err(SendTimeoutError::Timeout(returned)) => pending = returned,
            Err(SendTimeoutError::Disconnected(_)) => return,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn monitor_child_exit(
    child: Arc<Mutex<Child>>,
    child_id: u32,
    program_name: &str,
    tx: Sender<AudioEvent>,
    stop: &AtomicBool,
    terminal: &AtomicBool,
    reader_done: &AtomicBool,
    stderr_tail: &Arc<Mutex<Vec<u8>>>,
) {
    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }

        // Reader already emitted a fatal `Failed` event; ensure child is dead/reaped.
        if terminal.load(Ordering::SeqCst) {
            kill_and_reap(&child, child_id);
            return;
        }

        let poll = {
            let mut guard = lock_child(&child);
            if stop.load(Ordering::SeqCst) {
                None
            } else {
                Some(guard.try_wait())
            }
        };
        let Some(poll) = poll else { return };

        match poll {
            Ok(Some(status)) => {
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                // Child is reaped by try_wait. Kill any orphaned group members so
                // stdout closes once kernel-buffered bytes are drained, then wait
                // without a time cutoff for the reader to push all complete buffered
                // chunks into the channel. The reader only aborts on EOF, `stop`,
                // channel disconnect, or fatal read error, so backpressure never
                // discards chunks. `stop` still interrupts this wait in <=5 ms.
                kill_process_group(child_id);
                while !reader_done.load(Ordering::SeqCst) {
                    if stop.load(Ordering::SeqCst) || terminal.load(Ordering::SeqCst) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(5));
                }

                if terminal
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    let summary = summarize_stderr(stderr_tail, STDERR_SUMMARY_MAX_CHARS);
                    let mut message =
                        format!("audio source lost: {program_name} exited with {status}");
                    if !summary.is_empty() {
                        message.push_str(": ");
                        message.push_str(&summary);
                    }
                    send_terminal(&tx, AudioEvent::SourceLost(message), stop);
                }
                return;
            }
            Ok(None) => {
                // Handle child closing stdout and staying alive without exiting.
                if reader_done.load(Ordering::SeqCst)
                    && terminal
                        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                {
                    kill_and_reap(&child, child_id);
                    let message = format!("audio source lost: {program_name} audio stream closed");
                    send_terminal(&tx, AudioEvent::SourceLost(message), stop);
                    return;
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(err) => {
                if !stop.load(Ordering::SeqCst)
                    && terminal
                        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                {
                    kill_and_reap(&child, child_id);
                    send_terminal(
                        &tx,
                        AudioEvent::Failed(format!("failed to watch capture process: {err}")),
                        stop,
                    );
                }
                return;
            }
        }
    }
}
