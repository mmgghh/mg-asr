use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};
use mg_asr_core::paths::{MODEL_ASR_FILE, MODEL_VAD_FILE, resolve_model_dir};
use mg_asr_core::{AsrEvent, Language, Word};
use serde::Deserialize;

use crate::backend::{AsrBackend, EngineMode, SessionOptions};
use crate::error::EngineError;

/// Environment variable overriding the installed child executable.
pub const TINYASR_CLI_ENV: &str = "MG_ASR_TINYASR_CLI";

/// Installed fallback executable locations, checked in order.
pub const INSTALLED_TINYASR_CLI_PATHS: [&str; 2] = [
    "/usr/local/libexec/tinyasr/tinyasr-listen-core",
    "/usr/libexec/tinyasr/tinyasr-listen-core",
];

const DEFAULT_FINISH_TIMEOUT: Duration = Duration::from_secs(30);
const EVENT_CHANNEL_CAPACITY: usize = 256;
const STDERR_TAIL_LIMIT: usize = 1024;
const FILE_CHUNK_SAMPLES: usize = 1_600;

/// Resolve the installed `tinyasr-listen-core` executable from the environment.
pub fn resolve_tinyasr_cli() -> Option<PathBuf> {
    let env_override = std::env::var_os(TINYASR_CLI_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let installed: Vec<PathBuf> = INSTALLED_TINYASR_CLI_PATHS
        .iter()
        .map(PathBuf::from)
        .collect();
    resolve_tinyasr_cli_from(env_override.as_deref(), &installed)
}

/// Resolve the child executable from explicit override and installed candidates.
pub fn resolve_tinyasr_cli_from(
    env_override: Option<&Path>,
    installed: &[PathBuf],
) -> Option<PathBuf> {
    if let Some(path) = env_override {
        return if is_executable_file(path) {
            Some(path.to_path_buf())
        } else {
            None
        };
    }
    installed
        .iter()
        .find(|path| is_executable_file(path))
        .cloned()
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Resolve the child executable and model files from the global environment.
pub fn child_backend_from_env() -> Result<ChildBackend, EngineError> {
    let binary = resolve_tinyasr_cli().ok_or_else(|| {
        EngineError::Spawn(format!(
            "no executable tinyasr-listen-core found (set {TINYASR_CLI_ENV} or install {})",
            INSTALLED_TINYASR_CLI_PATHS[0]
        ))
    })?;
    let model_dir = resolve_model_dir().ok_or_else(|| {
        EngineError::ModelLoad(format!(
            "no model directory containing {MODEL_ASR_FILE} and {MODEL_VAD_FILE} found"
        ))
    })?;
    Ok(ChildBackend::new(binary, model_dir))
}

/// Fallback backend that drives the installed `tinyasr-listen-core` child process.
///
/// Each `start_*` spawns a fresh child with the selected language. PCM is
/// written to its stdin as raw `f32le` 16 kHz mono, and stdout JSON event lines
/// are parsed on a reader thread into core [`AsrEvent`] values.
pub struct ChildBackend {
    binary: PathBuf,
    model_tzf: PathBuf,
    vad_onnx: PathBuf,
    finish_timeout: Duration,
    active: Option<ChildSession>,
}

impl ChildBackend {
    /// Create a backend using the given executable and model directory.
    pub fn new(binary: impl AsRef<Path>, model_dir: impl AsRef<Path>) -> Self {
        let model_dir = model_dir.as_ref();
        Self {
            binary: binary.as_ref().to_path_buf(),
            model_tzf: model_dir.join(MODEL_ASR_FILE),
            vad_onnx: model_dir.join(MODEL_VAD_FILE),
            finish_timeout: DEFAULT_FINISH_TIMEOUT,
            active: None,
        }
    }

    fn start_session(
        &mut self,
        mode: EngineMode,
        options: &SessionOptions,
    ) -> Result<(), EngineError> {
        self.cancel_session();

        let threads = options.threads.max(1);
        let beam = if options.beam == 0 { 4 } else { options.beam };
        let mut child = Command::new(&self.binary)
            .arg(&self.model_tzf)
            .arg(&self.vad_onnx)
            .arg(lang_code(options.language))
            .arg(threads.to_string())
            .arg(beam.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| EngineError::Spawn(format!("{}: {err}", self.binary.display())))?;

        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let (Some(stdin), Some(stdout), Some(stderr)) = (stdin, stdout, stderr) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(EngineError::Spawn(
                "child process standard streams unavailable".to_owned(),
            ));
        };

        let (events_tx, events_rx) =
            crossbeam_channel::bounded::<ReaderMsg>(EVENT_CHANNEL_CAPACITY);
        let reader = match thread::Builder::new()
            .name("mg-asr-child-stdout".to_owned())
            .spawn(move || reader_loop(stdout, events_tx))
        {
            Ok(handle) => handle,
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(EngineError::Spawn(format!(
                    "failed to spawn child stdout reader thread: {err}"
                )));
            }
        };

        let stderr_tail = Arc::new(Mutex::new(Vec::new()));
        let stderr_tail_clone = Arc::clone(&stderr_tail);
        let stderr_thread = match thread::Builder::new()
            .name("mg-asr-child-stderr".to_owned())
            .spawn(move || stderr_loop(stderr, stderr_tail_clone))
        {
            Ok(handle) => handle,
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(EngineError::Spawn(format!(
                    "failed to spawn child stderr reader thread: {err}"
                )));
            }
        };

        self.active = Some(ChildSession {
            mode,
            child,
            stdin: Some(stdin),
            events_rx,
            reader: Some(reader),
            stderr: Some(stderr_thread),
            stderr_tail,
        });
        Ok(())
    }

    fn push_session(
        &mut self,
        mode: EngineMode,
        pcm: &[f32],
    ) -> Result<Vec<AsrEvent>, EngineError> {
        let Some(session) = self.active.as_mut() else {
            return Err(EngineError::InvalidState("no active session"));
        };
        if session.mode != mode {
            return Err(EngineError::InvalidState(
                "session mode does not match push method",
            ));
        }

        match push_to_session(session, mode, pcm) {
            Ok(events) => Ok(events),
            Err(err) => {
                let exited = self
                    .active
                    .as_mut()
                    .and_then(|session| session.child.try_wait().ok().flatten())
                    .filter(|status| !status.success());
                self.cancel_session();
                match exited {
                    Some(status) => Err(EngineError::ChildExit(format!(
                        "child exited with {status}"
                    ))),
                    None => Err(err),
                }
            }
        }
    }

    fn finish_session(&mut self, mode: EngineMode) -> Result<Vec<AsrEvent>, EngineError> {
        let Some(session) = self.active.take() else {
            return Err(EngineError::InvalidState("no active session"));
        };
        if session.mode != mode {
            self.active = Some(session);
            return Err(EngineError::InvalidState(
                "session mode does not match finish method",
            ));
        }
        session.finish(self.finish_timeout)
    }

    fn cancel_session(&mut self) {
        let Some(mut session) = self.active.take() else {
            return;
        };
        drop(session.stdin.take());
        let _ = session.child.kill();
        let _ = session.child.wait();
        // Keep draining until the reader thread drops its sender so it cannot
        // stay blocked on the bounded event channel while we join it.
        for _ in session.events_rx.iter() {}
        if let Some(reader) = session.reader.take() {
            let _ = reader.join();
        }
        if let Some(stderr) = session.stderr.take() {
            let _ = stderr.join();
        }
    }
}

impl AsrBackend for ChildBackend {
    fn start_stream(&mut self, options: &SessionOptions) -> Result<(), EngineError> {
        self.start_session(EngineMode::Stream, options)
    }

    fn push_stream(&mut self, pcm: &[f32]) -> Result<Vec<AsrEvent>, EngineError> {
        self.push_session(EngineMode::Stream, pcm)
    }

    fn finish_stream(&mut self) -> Result<Vec<AsrEvent>, EngineError> {
        self.finish_session(EngineMode::Stream)
    }

    fn start_file(&mut self, options: &SessionOptions) -> Result<(), EngineError> {
        self.start_session(EngineMode::File, options)
    }

    fn push_file(&mut self, pcm: &[f32]) -> Result<Vec<AsrEvent>, EngineError> {
        self.push_session(EngineMode::File, pcm)
    }

    fn finish_file(&mut self) -> Result<Vec<AsrEvent>, EngineError> {
        self.finish_session(EngineMode::File)
    }

    fn cancel(&mut self) {
        self.cancel_session();
    }
}

impl Drop for ChildBackend {
    fn drop(&mut self) {
        self.cancel_session();
    }
}

struct ChildSession {
    mode: EngineMode,
    child: Child,
    stdin: Option<ChildStdin>,
    events_rx: Receiver<ReaderMsg>,
    reader: Option<JoinHandle<()>>,
    stderr: Option<JoinHandle<()>>,
    stderr_tail: Arc<Mutex<Vec<u8>>>,
}

enum ReaderMsg {
    Events(Vec<AsrEvent>),
    Failed(String),
}

impl ChildSession {
    fn drain_into(&self, events: &mut Vec<AsrEvent>) -> Result<(), EngineError> {
        loop {
            match self.events_rx.try_recv() {
                Ok(ReaderMsg::Events(batch)) => events.extend(batch),
                Ok(ReaderMsg::Failed(message)) => return Err(EngineError::Backend(message)),
                Err(_) => return Ok(()),
            }
        }
    }

    fn write_pcm(&mut self, pcm: &[f32]) -> Result<(), EngineError> {
        if pcm.is_empty() {
            return Ok(());
        }
        let stdin = self
            .stdin
            .as_mut()
            .ok_or(EngineError::InvalidState("child stdin is closed"))?;
        let mut bytes = Vec::with_capacity(pcm.len() * 4);
        for sample in pcm {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        stdin
            .write_all(&bytes)
            .map_err(|err| EngineError::Backend(format!("failed to write child stdin: {err}")))?;
        stdin
            .flush()
            .map_err(|err| EngineError::Backend(format!("failed to flush child stdin: {err}")))?;
        Ok(())
    }

    fn finish(mut self, timeout: Duration) -> Result<Vec<AsrEvent>, EngineError> {
        // Close stdin so the child observes EOF after the final audio.
        drop(self.stdin.take());

        let mut events = Vec::new();
        let mut failure: Option<EngineError> = None;
        let mut status: Option<ExitStatus> = None;
        let mut timed_out = false;
        let deadline = Instant::now() + timeout;

        loop {
            if let Err(err) = self.drain_into(&mut events) {
                failure = Some(err);
                break;
            }
            match self.child.try_wait() {
                Ok(Some(exit_status)) => {
                    status = Some(exit_status);
                    break;
                }
                Ok(None) => {}
                Err(err) => {
                    failure = Some(EngineError::Backend(format!(
                        "failed to poll child process: {err}"
                    )));
                    break;
                }
            }
            let now = Instant::now();
            if now >= deadline {
                timed_out = true;
                break;
            }
            let wait = (deadline - now).min(Duration::from_millis(10));
            match self.events_rx.recv_timeout(wait) {
                Ok(ReaderMsg::Events(batch)) => events.extend(batch),
                Ok(ReaderMsg::Failed(message)) => {
                    failure = Some(EngineError::Backend(message));
                    break;
                }
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    thread::sleep(wait);
                }
            }
        }

        if status.is_none() {
            let _ = self.child.kill();
            status = self.child.wait().ok();
            if timed_out {
                failure = Some(EngineError::ChildExit(format!(
                    "timed out after {timeout:?} waiting for child exit"
                )));
            }
        }

        // Drain remaining output until the reader thread exits and drops its sender.
        for message in self.events_rx.iter() {
            if failure.is_none() {
                match message {
                    ReaderMsg::Events(batch) => events.extend(batch),
                    ReaderMsg::Failed(message) => {
                        failure = Some(EngineError::Backend(message));
                    }
                }
            }
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        if let Some(stderr) = self.stderr.take() {
            let _ = stderr.join();
        }

        if let Some(err) = failure {
            return Err(err);
        }
        let Some(exit_status) = status else {
            return Err(EngineError::ChildExit(
                "child exit status unavailable".to_owned(),
            ));
        };
        if !exit_status.success() {
            let stderr = stderr_tail_string(&self.stderr_tail);
            let message = if stderr.is_empty() {
                format!("child exited with {exit_status}")
            } else {
                format!("child exited with {exit_status}: {stderr}")
            };
            return Err(EngineError::ChildExit(message));
        }
        Ok(events)
    }
}

fn push_to_session(
    session: &mut ChildSession,
    mode: EngineMode,
    pcm: &[f32],
) -> Result<Vec<AsrEvent>, EngineError> {
    let mut events = Vec::new();
    session.drain_into(&mut events)?;
    if mode == EngineMode::File {
        // File mode streams the same child in 100 ms (1600 samples at 16 kHz) chunks.
        for chunk in pcm.chunks(FILE_CHUNK_SAMPLES) {
            session.write_pcm(chunk)?;
            session.drain_into(&mut events)?;
        }
    } else {
        session.write_pcm(pcm)?;
        session.drain_into(&mut events)?;
    }
    Ok(events)
}

fn lang_code(language: Language) -> &'static str {
    match language {
        Language::En => "en",
        Language::Fa => "fa",
    }
}

fn reader_loop(stdout: ChildStdout, tx: Sender<ReaderMsg>) {
    let mut reader = BufReader::new(stdout);
    let mut buf = Vec::new();
    let mut line_no = 0usize;
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {
                line_no += 1;
                let mut line = buf.as_slice();
                if let Some(stripped) = line.strip_suffix(b"\n") {
                    line = stripped;
                }
                if let Some(stripped) = line.strip_suffix(b"\r") {
                    line = stripped;
                }
                let text = match std::str::from_utf8(line) {
                    Ok(text) => text,
                    Err(_) => {
                        let _ = tx.send(ReaderMsg::Failed(format!(
                            "child stdout line {line_no} is not valid UTF-8"
                        )));
                        break;
                    }
                };
                if text.trim().is_empty() {
                    continue;
                }
                match serde_json::from_str::<Vec<RawEvent>>(text) {
                    Ok(raw_events) => {
                        let events = map_raw_events(raw_events);
                        if !events.is_empty() && tx.send(ReaderMsg::Events(events)).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = tx.send(ReaderMsg::Failed(format!(
                            "invalid child event JSON at line {line_no}: {err}"
                        )));
                        break;
                    }
                }
            }
            Err(err) => {
                let _ = tx.send(ReaderMsg::Failed(format!(
                    "failed to read child stdout: {err}"
                )));
                break;
            }
        }
    }
}

fn stderr_loop(mut stderr: impl Read, tail: Arc<Mutex<Vec<u8>>>) {
    let mut buf = [0u8; 1024];
    loop {
        match stderr.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                if let Ok(mut guard) = tail.lock() {
                    guard.extend_from_slice(&buf[..read]);
                    let len = guard.len();
                    if len > STDERR_TAIL_LIMIT {
                        guard.drain(..len - STDERR_TAIL_LIMIT);
                    }
                }
            }
        }
    }
}

fn stderr_tail_string(tail: &Arc<Mutex<Vec<u8>>>) -> String {
    let bytes = tail.lock().map(|guard| guard.clone()).unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    let mut sanitized = String::with_capacity(text.len());
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_control() {
            pending_space = !sanitized.is_empty();
        } else {
            if pending_space {
                sanitized.push(' ');
                pending_space = false;
            }
            sanitized.push(ch);
        }
    }
    sanitized.trim().to_owned()
}

#[derive(Debug, Deserialize)]
struct RawWord {
    text: String,
    #[serde(default)]
    start: f64,
    #[serde(default)]
    end: f64,
    #[serde(default)]
    join: bool,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
enum RawEvent {
    #[serde(rename = "commit")]
    Commit { words: Vec<RawWord> },
    #[serde(rename = "partial")]
    Partial {
        open: Vec<RawWord>,
        tail: Vec<RawWord>,
    },
    #[serde(rename = "eou")]
    Eou { at: f64, p: f64 },
    #[serde(rename = "replace")]
    Replace {
        #[serde(default)]
        words: Vec<RawWord>,
    },
    #[serde(other)]
    Unknown,
}

fn map_raw_events(events: Vec<RawEvent>) -> Vec<AsrEvent> {
    events
        .into_iter()
        .filter_map(|event| match event {
            RawEvent::Commit { words } => Some(AsrEvent::Commit {
                words: map_words(words),
            }),
            RawEvent::Partial { open, tail } => Some(AsrEvent::Partial {
                open: map_words(open),
                tail: map_words(tail),
            }),
            RawEvent::Eou { at, p } => Some(AsrEvent::Eou {
                at_ms: seconds_to_ms(at),
                probability: p as f32,
            }),
            // Only emitted when a tinypar model is bound; ChildBackend does not
            // bind one, and core AsrEvent has no replace operation.
            RawEvent::Replace { words } => {
                let _ = words;
                None
            }
            RawEvent::Unknown => None,
        })
        .collect()
}

fn map_words(words: Vec<RawWord>) -> Vec<Word> {
    words
        .into_iter()
        .map(|word| Word {
            text: word.text,
            start_ms: seconds_to_ms(word.start),
            end_ms: seconds_to_ms(word.end),
            join: word.join,
        })
        .collect()
}

fn seconds_to_ms(seconds: f64) -> u64 {
    if !seconds.is_finite() || seconds <= 0.0 {
        0
    } else {
        (seconds * 1000.0).round() as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    fn fixture_script() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("fake_listen_core.sh")
    }

    fn temp_model_dir(tag: &str) -> PathBuf {
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "mg-asr-child-unit-{}-{id}-{tag}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join(MODEL_ASR_FILE), b"").unwrap();
        fs::write(path.join(MODEL_VAD_FILE), b"").unwrap();
        path
    }

    fn options(language: Language) -> SessionOptions {
        SessionOptions {
            language,
            threads: 2,
            beam: 2,
            low_cpu: false,
        }
    }

    #[test]
    fn seconds_round_to_nearest_millisecond() {
        assert_eq!(seconds_to_ms(0.0), 0);
        assert_eq!(seconds_to_ms(-0.25), 0);
        assert_eq!(seconds_to_ms(f64::NAN), 0);
        assert_eq!(seconds_to_ms(0.0014), 1);
        assert_eq!(seconds_to_ms(0.0016), 2);
        assert_eq!(seconds_to_ms(1.2344), 1234);
        assert_eq!(seconds_to_ms(1.2346), 1235);
    }

    #[test]
    fn cli_resolution_prefers_env_override_then_installed_order() {
        let fixture = fixture_script();
        let missing =
            std::env::temp_dir().join(format!("mg-asr-missing-cli-{}", std::process::id()));
        assert_eq!(
            resolve_tinyasr_cli_from(Some(&fixture), std::slice::from_ref(&fixture)),
            Some(fixture.clone())
        );
        assert_eq!(
            resolve_tinyasr_cli_from(Some(&missing), std::slice::from_ref(&fixture)),
            None
        );
        assert_eq!(
            resolve_tinyasr_cli_from(None, &[missing.clone(), fixture.clone()]),
            Some(fixture.clone())
        );
        assert_eq!(resolve_tinyasr_cli_from(None, &[missing]), None);
    }

    #[test]
    fn finish_timeout_kills_and_reaps_child() {
        let dir = temp_model_dir("sleep");
        let mut backend = ChildBackend::new(fixture_script(), &dir);
        backend.finish_timeout = Duration::from_millis(200);
        backend
            .start_stream(&options(Language::En))
            .expect("start stream");
        let err = backend.finish_stream().unwrap_err();
        assert!(
            matches!(&err, EngineError::ChildExit(message) if message.contains("timed out")),
            "unexpected error: {err:?}"
        );
        assert!(backend.active.is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}
