use std::env;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use crate::error::AudioError;

/// Environment variable overriding the `ffmpeg` executable used by [`decode_file`].
pub const FFMPEG_ENV: &str = "MG_ASR_FFMPEG";

/// 100 ms of 16 kHz mono audio.
const CHUNK_SAMPLES: usize = 1_600;
/// Fixed byte buffer for reads from ffmpeg's stdout.
const READ_BUFFER_BYTES: usize = 8 * 1024;
/// Maximum number of trailing stderr bytes retained for error diagnostics.
const STDERR_TAIL_LIMIT: usize = 4 * 1024;
/// Maximum number of characters included in a sanitized stderr error summary.
const STDERR_SUMMARY_MAX_CHARS: usize = 512;

/// Streaming 16 kHz mono `f32` PCM reader backed by an `ffmpeg` child process.
///
/// Created by [`decode_file`]. Each item is a chunk of up to 1,600 samples
/// (100 ms at 16 kHz); every chunk except the last is exactly 1,600 samples.
/// Dropping the reader kills and reaps the child process and joins its stderr
/// drain thread, so no orphan or zombie `ffmpeg` process is left behind.
pub struct PcmReader {
    child: Option<Child>,
    stdout: Option<ChildStdout>,
    stderr_thread: Option<JoinHandle<()>>,
    stderr_tail: Arc<Mutex<Vec<u8>>>,
    byte_buf: [u8; READ_BUFFER_BYTES],
    pending_bytes: Vec<u8>,
    samples: Vec<f32>,
    eof: bool,
    done: bool,
}

impl PcmReader {
    /// Kill (if requested) and reap the child, then join the stderr drain thread.
    ///
    /// The stderr thread is drained concurrently for the child's whole lifetime
    /// and only joined after the child has exited, so neither pipe can deadlock.
    fn reap_child(&mut self, kill: bool) -> Option<ExitStatus> {
        self.stdout.take();
        let status = match self.child.take() {
            Some(mut child) => {
                if kill {
                    let _ = child.kill();
                }
                child.wait().ok()
            }
            None => None,
        };
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
        status
    }

    fn fail(&mut self, error: AudioError) -> Option<Result<Vec<f32>, AudioError>> {
        self.done = true;
        self.samples.clear();
        self.pending_bytes.clear();
        self.reap_child(true);
        Some(Err(error))
    }

    fn finish_at_eof(&mut self) -> Option<Result<Vec<f32>, AudioError>> {
        self.done = true;
        let status = self.reap_child(false);
        match status {
            Some(status) if status.success() => {}
            Some(status) => {
                self.samples.clear();
                self.pending_bytes.clear();
                let summary = summarize_stderr(&self.stderr_tail);
                let message = if summary.is_empty() {
                    format!("ffmpeg exited with {status}")
                } else {
                    format!("ffmpeg exited with {status}: {summary}")
                };
                return Some(Err(AudioError::Ffmpeg(message)));
            }
            None => {
                self.samples.clear();
                self.pending_bytes.clear();
                return Some(Err(AudioError::Ffmpeg(
                    "failed to reap ffmpeg process".to_owned(),
                )));
            }
        }

        if !self.pending_bytes.is_empty() {
            self.samples.clear();
            self.pending_bytes.clear();
            return Some(Err(AudioError::Decode(
                "truncated f32le sample at end of ffmpeg output".to_owned(),
            )));
        }

        if self.samples.is_empty() {
            return None;
        }
        // Fewer than CHUNK_SAMPLES remain: emit the final partial chunk once.
        Some(Ok(std::mem::take(&mut self.samples)))
    }
}

impl Iterator for PcmReader {
    type Item = Result<Vec<f32>, AudioError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }

        loop {
            if self.samples.len() >= CHUNK_SAMPLES {
                let chunk: Vec<f32> = self.samples.drain(..CHUNK_SAMPLES).collect();
                return Some(Ok(chunk));
            }

            if self.eof {
                return self.finish_at_eof();
            }

            let read_result = match self.stdout.as_mut() {
                Some(stdout) => stdout.read(&mut self.byte_buf),
                None => {
                    return self.fail(AudioError::Decode(
                        "ffmpeg stdout pipe closed unexpectedly".to_owned(),
                    ));
                }
            };

            let n = match read_result {
                Ok(0) => {
                    self.eof = true;
                    continue;
                }
                Ok(n) => n,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => {
                    return self.fail(AudioError::Decode(format!(
                        "failed to read ffmpeg PCM output: {err}"
                    )));
                }
            };

            self.pending_bytes.extend_from_slice(&self.byte_buf[..n]);
            let complete_bytes = self.pending_bytes.len() - (self.pending_bytes.len() % 4);
            let mut non_finite = false;
            for frame in self.pending_bytes[..complete_bytes].chunks_exact(4) {
                let sample = f32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]);
                if !sample.is_finite() {
                    non_finite = true;
                    break;
                }
                self.samples.push(sample.clamp(-1.0, 1.0));
            }
            if non_finite {
                return self.fail(AudioError::Decode(
                    "non-finite sample in ffmpeg PCM output".to_owned(),
                ));
            }
            self.pending_bytes.drain(..complete_bytes);
        }
    }
}

impl Drop for PcmReader {
    fn drop(&mut self) {
        self.reap_child(true);
    }
}

/// Open an audio file and decode it to streaming 16 kHz mono `f32` PCM chunks.
///
/// Spawns `ffmpeg -v error -i <path> -vn -f f32le -ac 1 -ar 16000 -` directly
/// (no shell) with stdin null and stdout/stderr piped. The executable defaults
/// to `ffmpeg` on `PATH` and can be overridden with `MG_ASR_FFMPEG`.
///
/// Returned chunks contain exactly 1,600 samples (100 ms) except a final
/// non-empty partial chunk. Finite samples outside `[-1, 1]` are clamped to
/// `[-1, 1]`; non-finite samples (`NaN`, infinities) or a trailing partial
/// 4-byte frame fail with [`AudioError::Decode`] and never yield invalid PCM.
///
/// ffmpeg's stderr is continuously drained on a dedicated thread (retaining a
/// bounded tail) so large stderr output cannot block the child. Stderr is never
/// logged and only appears in errors as a control-character-free summary.
///
/// After yielding an error or returning `None`, subsequent calls return `None`.
/// Dropping the reader kills and reaps ffmpeg. Unopenable inputs fail up front
/// with [`AudioError::Open`]; decode/exit errors surface from iteration once
/// ffmpeg has started (for example, for corrupt media files).
pub fn decode_file(path: &Path) -> Result<PcmReader, AudioError> {
    let file =
        File::open(path).map_err(|err| AudioError::Open(format!("{}: {err}", path.display())))?;
    let metadata = file
        .metadata()
        .map_err(|err| AudioError::Open(format!("{}: {err}", path.display())))?;
    if metadata.is_dir() {
        return Err(AudioError::Open(format!(
            "{}: is a directory",
            path.display()
        )));
    }
    drop(file);

    let binary = ffmpeg_binary();
    let mut child = Command::new(&binary)
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-vn", "-f", "f32le", "-ac", "1", "-ar", "16000", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| AudioError::Spawn(format!("{}: {err}", binary.display())))?;

    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(AudioError::Spawn(
            "ffmpeg stdout/stderr pipes were not available".to_owned(),
        ));
    };

    let stderr_tail = Arc::new(Mutex::new(Vec::new()));
    let stderr_thread = match thread::Builder::new()
        .name("mg-asr-ffmpeg-stderr".to_owned())
        .spawn({
            let tail = Arc::clone(&stderr_tail);
            move || drain_stderr(stderr, tail)
        }) {
        Ok(handle) => handle,
        Err(err) => {
            drop(stdout);
            let _ = child.kill();
            let _ = child.wait();
            return Err(AudioError::Spawn(format!(
                "failed to spawn ffmpeg stderr drain thread: {err}"
            )));
        }
    };

    Ok(PcmReader {
        child: Some(child),
        stdout: Some(stdout),
        stderr_thread: Some(stderr_thread),
        stderr_tail,
        byte_buf: [0u8; READ_BUFFER_BYTES],
        pending_bytes: Vec::with_capacity(READ_BUFFER_BYTES + 3),
        samples: Vec::with_capacity(CHUNK_SAMPLES * 2),
        eof: false,
        done: false,
    })
}

fn ffmpeg_binary() -> PathBuf {
    env::var_os(FFMPEG_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("ffmpeg"))
}

fn drain_stderr(mut stderr: ChildStderr, tail: Arc<Mutex<Vec<u8>>>) {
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

fn summarize_stderr(tail: &Arc<Mutex<Vec<u8>>>) -> String {
    let bytes = tail.lock().map(|guard| guard.clone()).unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    let mut clean = String::new();
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_control() || ch.is_whitespace() {
            pending_space = !clean.is_empty();
        } else {
            if pending_space {
                clean.push(' ');
                pending_space = false;
            }
            clean.push(ch);
        }
    }

    let char_count = clean.chars().count();
    if char_count > STDERR_SUMMARY_MAX_CHARS {
        let skip = char_count - STDERR_SUMMARY_MAX_CHARS;
        if let Some((start, _)) = clean.char_indices().nth(skip) {
            return clean[start..].to_owned();
        }
    }
    clean
}
