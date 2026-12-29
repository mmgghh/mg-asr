//! Argument-vector command construction and bounded helper execution.
//!
//! All child processes are spawned directly with `std::process::Command` and an
//! argument array — never through a shell — so device names are passed verbatim.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};

use crate::backend::CaptureBackend;
use crate::error::AudioError;

/// Run `pactl` with fixed `args` (no shell) and null stdin.
///
/// Missing `pactl` (or an unexecutable binary) maps to `AudioError::Unavailable`.
pub(crate) fn run_pactl(args: &[&str]) -> Result<Output, AudioError> {
    Command::new("pactl")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|err| match err.kind() {
            ErrorKind::NotFound => {
                AudioError::Unavailable(format!("pactl not found on PATH: {err}"))
            }
            _ => AudioError::Unavailable(format!("failed to run pactl: {err}")),
        })
}

/// Find an executable regular file for `program` on `PATH`.
pub(crate) fn find_on_path(program: &str) -> Option<PathBuf> {
    let paths = env::var_os("PATH")?;
    for dir in env::split_paths(&paths) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(program);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(unix)]
fn is_executable_file(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(path: &std::path::Path) -> bool {
    path.is_file()
}

/// Build the argument vector (excluding `argv[0]`) for microphone capture.
///
/// PipeWire default: `--raw --format=s16 --rate=16000 --channels=1 -`
/// PipeWire chosen:  `--raw --format=s16 --rate=16000 --channels=1 --target <device> -`
/// Pulse default:    `--raw --device=@DEFAULT_SOURCE@ --rate=16000 --channels=1 --format=s16le --client-name=mg-asr --stream-name=mg-asr`
/// Pulse chosen:     `--device=<device>` in place of `--device=@DEFAULT_SOURCE@`.
///
/// Note: `parecord` writes PCM to stdout only when no positional filename is
/// given, so no trailing positional file argument is passed.
pub(crate) fn microphone_args(backend: CaptureBackend, device: Option<&str>) -> Vec<OsString> {
    let device = device.filter(|value| !value.is_empty());
    match backend {
        CaptureBackend::PipeWire => {
            let mut args: Vec<OsString> = [
                OsStr::new("--raw"),
                OsStr::new("--format=s16"),
                OsStr::new("--rate=16000"),
                OsStr::new("--channels=1"),
            ]
            .into_iter()
            .map(OsStr::to_os_string)
            .collect();
            if let Some(dev) = device {
                args.push(OsString::from("--target"));
                args.push(OsString::from(dev));
            }
            args.push(OsString::from("-"));
            args
        }
        CaptureBackend::Pulse => {
            let device_arg = match device {
                Some(dev) => format!("--device={dev}"),
                None => "--device=@DEFAULT_SOURCE@".to_owned(),
            };
            [
                "--raw".to_owned(),
                device_arg,
                "--rate=16000".to_owned(),
                "--channels=1".to_owned(),
                "--format=s16le".to_owned(),
                "--client-name=mg-asr".to_owned(),
                "--stream-name=mg-asr".to_owned(),
            ]
            .into_iter()
            .map(OsString::from)
            .collect()
        }
    }
}

/// PipeWire stream properties forcing monitor (sink) capture with no fallback
/// to a microphone/default source and no automatic reconnect to another node.
pub(crate) const SYSTEM_CAPTURE_PROPERTIES_JSON: &str =
    r#"{"stream.capture.sink":true,"node.dont-fallback":true,"node.dont-reconnect":true}"#;

/// Build the argument vector for PipeWire native monitor capture of a resolved sink.
///
/// `--target <sink>` and `-P <json>` are separate argv elements (no shell), and the
/// trailing `-` tells `pw-record` to write raw PCM to stdout.
pub(crate) fn pipewire_system_output_args(sink: &str) -> Vec<OsString> {
    [
        "--raw",
        "--format=s16",
        "--rate=16000",
        "--channels=1",
        "--target",
        sink,
        "-P",
        SYSTEM_CAPTURE_PROPERTIES_JSON,
        "-",
    ]
    .into_iter()
    .map(OsString::from)
    .collect()
}

/// Build the argument vector for Pulse/PipeWire-Pulse monitor capture via `parecord`.
///
/// `device_arg` is `<sink>.monitor` for a specific sink, or `@DEFAULT_MONITOR@`
/// for the default-output option. Like microphone capture, no positional output
/// filename is passed so `parecord` writes raw PCM to stdout.
pub(crate) fn pulse_system_output_args(device_arg: &str) -> Vec<OsString> {
    [
        "--raw".to_owned(),
        format!("--device={device_arg}"),
        "--rate=16000".to_owned(),
        "--channels=1".to_owned(),
        "--format=s16le".to_owned(),
        "--client-name=mg-asr".to_owned(),
        "--stream-name=mg-asr".to_owned(),
    ]
    .into_iter()
    .map(OsString::from)
    .collect()
}

/// Produce a short, single-line, control-character-free summary of a bounded stderr tail.
pub(crate) fn summarize_stderr(tail: &Arc<Mutex<Vec<u8>>>, max_chars: usize) -> String {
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
    if char_count > max_chars {
        let skip = char_count - max_chars;
        if let Some((start, _)) = clean.char_indices().nth(skip) {
            return clean[start..].to_owned();
        }
    }
    clean
}
