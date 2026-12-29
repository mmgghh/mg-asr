//! Optional Persian insert-only punctuation overlay (Horizon-Labs
//! `punctuation-restoration-small`, ModernBERT token classification).
//!
//! The ONNX model and tokenizer live in the separate Rust worker process
//! `mg-asr-fa-punct` because `sherpa-onnx` and `ort` statically bundle
//! conflicting ONNX Runtime copies. [`PersianPunctuator`] validates the local
//! model pack structure without hashing, and starts the worker lazily on the
//! first [`Punctuator::punctuate`] call. Lazy startup means an installed but
//! disabled pack costs no resident memory; the worker validates the manifest
//! version/license/checksums once when it starts and loads its model there.
//! Per-segment timeouts and worker crashes return [`PostError::PunctuatorFailed`]
//! so the pipeline keeps the fast text; worker stdout carries transcript text
//! only over the private pipe and is never logged.
//!
//! A worker that fails startup, times out, crashes, or breaks the protocol is
//! killed and the punctuator fails closed for the remaining lifetime of this
//! value: later calls fail immediately with [`PostError::PunctuatorFailed`]
//! instead of respawning a possibly broken model on every segment. Raw and
//! normalized text remain visible and usable throughout.

use std::env;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::error::PostError;
use crate::guard::words_equivalent;
use crate::model_pack;
use crate::pipeline::Punctuator;

pub use mg_asr_punct_core::persian::{
    MAX_WINDOW_WORDS, OVERLAP_WORDS, PERSIAN_PUNCTUATOR_ID, punctuate_windows, reassemble,
    render_mark, split_word_spans, word_marks_from_tokens,
};

/// Default maximum wait for the worker to load the model pack at startup.
const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
/// Default per-segment punctuation timeout (model p95 is ~100 ms for 100 words).
const DEFAULT_SEGMENT_TIMEOUT: Duration = Duration::from_secs(5);
/// Worker executable name installed alongside `mg-asr`.
const WORKER_BINARY_NAME: &str = "mg-asr-fa-punct";
/// Environment override pointing directly at the worker executable.
const WORKER_ENV: &str = "MG_ASR_FA_PUNCT_WORKER";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Client handle to the out-of-process Persian punctuation worker.
pub struct PersianPunctuator {
    model_dir: PathBuf,
    worker_program: PathBuf,
    threads: u16,
    startup_timeout: Duration,
    segment_timeout: Duration,
    state: Mutex<WorkerState>,
}

impl std::fmt::Debug for PersianPunctuator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PersianPunctuator")
            .field("threads", &self.threads)
            .field("startup_timeout", &self.startup_timeout)
            .field("segment_timeout", &self.segment_timeout)
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
struct WorkerState {
    /// Running worker process, started on first use and reused afterwards.
    worker: Option<Worker>,
    /// Set after startup failure, timeout, crash, or protocol failure so a
    /// broken worker is never respawned once per segment (fail closed).
    failed: bool,
}

struct Worker {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    reader: Option<JoinHandle<()>>,
    next_id: u64,
    dead: bool,
}

impl Worker {
    fn kill(&mut self) {
        self.dead = true;
        self.stdin.take();
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.kill();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

impl PersianPunctuator {
    /// Validate the pack in `model_dir` and locate the worker binary for
    /// `threads` (capped at 2 for background work). The worker process is
    /// spawned lazily on the first [`Punctuator::punctuate`] call.
    pub fn load(model_dir: &Path, threads: u16) -> Result<Self, PostError> {
        let worker = worker_binary_path().ok_or_else(|| {
            PostError::ModelLoad(format!(
                "{WORKER_BINARY_NAME} worker binary not found (install it alongside mg-asr or set {WORKER_ENV})"
            ))
        })?;
        Self::load_with_worker(
            model_dir,
            &worker,
            threads,
            DEFAULT_STARTUP_TIMEOUT,
            DEFAULT_SEGMENT_TIMEOUT,
        )
    }

    /// Like [`load`](Self::load) with explicit startup and per-segment timeouts
    /// (used by tests so timeout behavior is fast and deterministic). The
    /// worker is still spawned lazily on first use.
    pub fn load_with_timeouts(
        model_dir: &Path,
        threads: u16,
        startup_timeout: Duration,
        segment_timeout: Duration,
    ) -> Result<Self, PostError> {
        let worker = worker_binary_path().ok_or_else(|| {
            PostError::ModelLoad(format!(
                "{WORKER_BINARY_NAME} worker binary not found (install it alongside mg-asr or set {WORKER_ENV})"
            ))
        })?;
        Self::load_with_worker(
            model_dir,
            &worker,
            threads,
            startup_timeout,
            segment_timeout,
        )
    }

    /// Load using an explicit worker program path.
    ///
    /// Validates pack structure/metadata and that `worker_program` exists, but
    /// does not spawn the worker or hash model files until the first
    /// [`Punctuator::punctuate`] call. The worker validates the manifest and
    /// checksums and loads its model once when it starts.
    pub fn load_with_worker(
        model_dir: &Path,
        worker_program: &Path,
        threads: u16,
        startup_timeout: Duration,
        segment_timeout: Duration,
    ) -> Result<Self, PostError> {
        let pack = model_pack::validate_pack_files(model_dir)?;
        let labels = model_pack::labels_from_json_or_manifest(model_dir, &pack)?;
        if labels.is_empty() {
            return Err(PostError::ModelLoad(
                "Persian punctuation pack has no usable labels".to_owned(),
            ));
        }
        if !worker_program.is_file() {
            return Err(PostError::ModelLoad(format!(
                "{WORKER_BINARY_NAME} worker binary not found at {}",
                worker_program.display()
            )));
        }
        Ok(Self {
            model_dir: model_dir.to_path_buf(),
            worker_program: worker_program.to_path_buf(),
            threads: threads.clamp(1, 2),
            startup_timeout,
            segment_timeout,
            state: Mutex::new(WorkerState::default()),
        })
    }

    /// Returns `true` when the pack's manifest parses with a usable label table
    /// and every required model/tokenizer file exists as a non-empty regular
    /// file. Does not hash the model, spawn the worker, or load the model.
    pub fn is_available(model_dir: &Path) -> bool {
        let Ok(pack) = model_pack::validate_pack_files(model_dir) else {
            return false;
        };
        model_pack::labels_from_json_or_manifest(model_dir, &pack)
            .map(|labels| !labels.is_empty())
            .unwrap_or(false)
    }
}

impl Punctuator for PersianPunctuator {
    fn id(&self) -> &'static str {
        PERSIAN_PUNCTUATOR_ID
    }

    fn punctuate(&self, text: &str) -> Result<String, PostError> {
        if text.trim().is_empty() {
            return Ok(String::new());
        }
        let mut state = lock(&self.state);
        if state.failed {
            return Err(PostError::PunctuatorFailed(
                "Persian punctuation worker is unavailable".to_owned(),
            ));
        }
        if state.worker.is_none() {
            match spawn_worker(
                &self.model_dir,
                &self.worker_program,
                self.threads,
                self.startup_timeout,
            ) {
                Ok(worker) => state.worker = Some(worker),
                Err(_) => {
                    state.failed = true;
                    return Err(PostError::PunctuatorFailed(
                        "Persian punctuation worker failed to start".to_owned(),
                    ));
                }
            }
        }
        let outcome = {
            let worker = state.worker.as_mut().expect("worker initialized above");
            request_worker(worker, text, self.segment_timeout)
        };
        if state.worker.as_ref().is_some_and(|worker| worker.dead) {
            state.worker = None;
            state.failed = true;
        }
        outcome
    }
}

/// Spawn the worker process, start its stdout reader, and wait for the
/// readiness handshake. Any failure kills and reaps the child before returning.
fn spawn_worker(
    model_dir: &Path,
    worker_program: &Path,
    threads: u16,
    startup_timeout: Duration,
) -> Result<Worker, PostError> {
    let mut command = Command::new(worker_program);
    command
        .arg("--model-dir")
        .arg(model_dir)
        .arg("--threads")
        .arg(threads.clamp(1, 2).to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().map_err(|err| {
        PostError::ModelLoad(format!(
            "failed to spawn {WORKER_BINARY_NAME} worker: {err}"
        ))
    })?;
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(PostError::ModelLoad(
            "worker stdio pipes unavailable".to_owned(),
        ));
    };

    let (tx, lines) = channel::<String>();
    let reader = match std::thread::Builder::new()
        .name("mg-asr-fa-punct-reader".to_owned())
        .spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                let Ok(line) = line else {
                    break;
                };
                if tx.send(line).is_err() {
                    break;
                }
            }
        }) {
        Ok(handle) => handle,
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(PostError::ModelLoad(
                "failed to spawn worker reader thread".to_owned(),
            ));
        }
    };

    let mut worker = Worker {
        child: Some(child),
        stdin: Some(stdin),
        lines,
        reader: Some(reader),
        next_id: 0,
        dead: false,
    };

    match worker.lines.recv_timeout(startup_timeout) {
        Ok(line) => {
            let ready = serde_json::from_str::<serde_json::Value>(&line)
                .ok()
                .and_then(|value| value.get("ready").and_then(serde_json::Value::as_bool))
                .unwrap_or(false);
            if !ready {
                worker.kill();
                return Err(PostError::ModelLoad(
                    "Persian punctuation worker failed to load model pack".to_owned(),
                ));
            }
        }
        Err(RecvTimeoutError::Timeout) => {
            worker.kill();
            return Err(PostError::ModelLoad(
                "timed out waiting for Persian punctuation worker".to_owned(),
            ));
        }
        Err(RecvTimeoutError::Disconnected) => {
            worker.kill();
            return Err(PostError::ModelLoad(
                "Persian punctuation worker exited before ready".to_owned(),
            ));
        }
    }
    Ok(worker)
}

/// Send one request to a ready worker and wait up to `timeout` for its
/// response. Timeout, crash, pipe, and protocol failures kill the worker and
/// return [`PostError::PunctuatorFailed`]. Word-equivalence violations and
/// worker-reported failures leave the worker alive and return an error so the
/// pipeline keeps the fast text.
fn request_worker(worker: &mut Worker, text: &str, timeout: Duration) -> Result<String, PostError> {
    if worker.dead || worker.child.is_none() || worker.stdin.is_none() {
        worker.kill();
        return Err(PostError::PunctuatorFailed(
            "Persian punctuation worker is unavailable".to_owned(),
        ));
    }
    let deadline = std::time::Instant::now() + timeout;
    worker.next_id = worker.next_id.wrapping_add(1);
    let id = worker.next_id;
    let request = serde_json::json!({ "id": id, "text": text });
    let line = match serde_json::to_string(&request) {
        Ok(line) => line,
        Err(_) => {
            worker.kill();
            return Err(PostError::PunctuatorFailed(
                "failed to encode request".to_owned(),
            ));
        }
    };

    let write_ok = worker.stdin.as_mut().is_some_and(|stdin| {
        writeln!(stdin, "{line}")
            .and_then(|()| stdin.flush())
            .is_ok()
    });
    if !write_ok {
        worker.kill();
        return Err(PostError::PunctuatorFailed(
            "Persian punctuation worker pipe failed".to_owned(),
        ));
    }

    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    match worker.lines.recv_timeout(remaining) {
        Ok(line) => {
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
                worker.kill();
                return Err(PostError::PunctuatorFailed(
                    "Persian punctuation worker sent a malformed response".to_owned(),
                ));
            };
            if value.get("id").and_then(serde_json::Value::as_u64) != Some(id) {
                worker.kill();
                return Err(PostError::PunctuatorFailed(
                    "Persian punctuation worker response id mismatch".to_owned(),
                ));
            }
            if let Some(candidate) = value.get("ok").and_then(serde_json::Value::as_str) {
                let candidate = candidate.to_owned();
                if !words_equivalent(text, &candidate) {
                    return Err(PostError::PunctuatorFailed(
                        "Persian punctuation changed or dropped words".to_owned(),
                    ));
                }
                return Ok(candidate);
            }
            if value
                .get("error")
                .and_then(serde_json::Value::as_str)
                .is_some()
            {
                return Err(PostError::PunctuatorFailed(
                    "Persian punctuation worker reported a failure".to_owned(),
                ));
            }
            worker.kill();
            Err(PostError::PunctuatorFailed(
                "Persian punctuation worker response missing result".to_owned(),
            ))
        }
        Err(RecvTimeoutError::Timeout) => {
            worker.kill();
            Err(PostError::PunctuatorFailed(
                "Persian punctuation timed out".to_owned(),
            ))
        }
        Err(RecvTimeoutError::Disconnected) => {
            worker.kill();
            Err(PostError::PunctuatorFailed(
                "Persian punctuation worker exited".to_owned(),
            ))
        }
    }
}

/// Locate the `mg-asr-fa-punct` worker executable: explicit env override,
/// sibling/parent of the current executable (installed and `target/debug`), or
/// `PATH`.
pub fn worker_binary_path() -> Option<PathBuf> {
    if let Some(override_path) = env::var_os(WORKER_ENV).filter(|value| !value.is_empty()) {
        let path = PathBuf::from(override_path);
        return path.is_file().then_some(path);
    }
    if let Ok(exe) = env::current_exe() {
        for dir in exe.ancestors().skip(1).take(3) {
            let candidate = dir.join(WORKER_BINARY_NAME);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(WORKER_BINARY_NAME);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
