//! Privacy hardening tests for file and daemon paths.
//!
//! These tests run the real `mg-asr` binary with fake ASR/capture/clipboard
//! helpers on isolated XDG directories and a private `dbus-daemon`. They assert:
//! - transcript sentinel never appears in logs, error output, config, state,
//!   notifications, or doctor JSON unless `--debug-transcripts` is enabled;
//! - `--debug-transcripts` emits transcript text only on stderr;
//! - error cases (missing file, corrupt audio, missing models) never echo a
//!   prior transcript sentinel.

#![cfg(unix)]

use assert_cmd::Command as AssertCommand;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command as StdCommand, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

const SENTINEL: &str = "SENTINEL_TRANSCRIPT_4C9E";
const SECRET_SENTINEL: &str = "sk-PRIVACY-SECRET-SENTINEL-7F11";
const SERVICE_NAME: &str = "org.mgasr.MgAsr";
const OBJECT_PATH: &str = "/org/mgasr/MgAsr";
const INTERFACE_NAME: &str = "org.mgasr.MgAsr1";
const NOTIFY_SERVICE: &str = "org.freedesktop.Notifications";
const NOTIFY_PATH: &str = "/org/freedesktop/Notifications";
const TIMEOUT: Duration = Duration::from_secs(20);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn fake_listen_core() -> PathBuf {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("fake_listen_core.sh");
    let mut perms = fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).unwrap();
    path
}

struct FileFixture {
    _temp: TempDir,
    root: PathBuf,
    wav: PathBuf,
    model_dir: PathBuf,
    absent_punct_dir: PathBuf,
}

impl FileFixture {
    fn new() -> Self {
        let temp = tempfile::Builder::new()
            .prefix("mg-asr-privacy-file-")
            .tempdir_in("/tmp/opencode")
            .unwrap_or_else(|_| tempfile::tempdir().expect("temp dir"));
        let root = temp.path().to_path_buf();
        let model_dir = root.join("models");
        let absent_punct_dir = root.join("absent-en-punct");
        for dir in [&model_dir, &absent_punct_dir] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(model_dir.join("en-fa.tzf"), b"dummy asr model").unwrap();
        fs::write(model_dir.join("silero_vad.onnx"), b"dummy vad model").unwrap();

        let wav = root.join("sample.wav");
        let ffmpeg = std::env::var_os("MG_ASR_FFMPEG").unwrap_or_else(|| "ffmpeg".into());
        let status = StdCommand::new(ffmpeg)
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=0.5",
            ])
            .arg("-vn")
            .args(["-ac", "1", "-ar", "16000", "-c:a", "pcm_s16le"])
            .arg(&wav)
            .status()
            .expect("spawn ffmpeg to generate fixture WAV");
        assert!(status.success(), "ffmpeg failed to generate fixture WAV");

        Self {
            _temp: temp,
            root,
            wav,
            model_dir,
            absent_punct_dir,
        }
    }

    fn command(&self) -> AssertCommand {
        let mut cmd = AssertCommand::new(env!("CARGO_BIN_EXE_mg-asr"));
        cmd.env("HOME", &self.root)
            .env("XDG_CONFIG_HOME", self.root.join("xdg-config"))
            .env("XDG_STATE_HOME", self.root.join("xdg-state"))
            .env("XDG_DATA_HOME", self.root.join("xdg-data"))
            .env("MG_ASR_BACKEND", "child")
            .env("MG_ASR_TINYASR_CLI", fake_listen_core())
            .env("MG_ASR_MODEL_DIR", &self.model_dir)
            .env("MG_ASR_EN_PUNCT_DIR", &self.absent_punct_dir)
            .env_remove("FAKE_LISTEN_CORE_MODE")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY");
        cmd
    }

    fn assert_xdg_dirs_clean(&self, label: &str) {
        for dir in [
            self.root.join("xdg-config"),
            self.root.join("xdg-state"),
            self.root.join("xdg-data"),
        ] {
            assert_no_sentinel_in_tree(&dir, SENTINEL, label);
        }
    }
}

fn assert_no_sentinel_in_tree(root: &Path, sentinel: &str, label: &str) {
    if !root.exists() {
        return;
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let meta = fs::symlink_metadata(&path).expect("metadata");
        if meta.is_dir() {
            for entry in fs::read_dir(&path).expect("read_dir") {
                stack.push(entry.expect("entry").path());
            }
        } else if meta.is_file() {
            let bytes = fs::read(&path).expect("read file");
            assert!(
                !bytes
                    .windows(sentinel.len())
                    .any(|w| w == sentinel.as_bytes()),
                "{label}: transcript sentinel leaked into {}",
                path.display()
            );
        }
    }
}

#[test]
fn file_path_keeps_transcript_out_of_logs_state_and_errors_unless_debug_flag() {
    let fx = FileFixture::new();

    let out = fx.root.join("out.txt");
    let assert = fx
        .command()
        .env("FAKE_LISTEN_CORE_MODE", "sentinel")
        .arg("file")
        .arg(&fx.wav)
        .args(["--lang", "en", "--output"])
        .arg(&out)
        .assert()
        .success();
    let output = assert.get_output();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.stdout.is_empty(),
        "stdout must be empty with --output"
    );
    assert!(
        stderr.is_empty(),
        "file success without --debug-transcripts must not log: {stderr}"
    );
    assert!(fs::read_to_string(&out).unwrap().contains(SENTINEL));
    fx.assert_xdg_dirs_clean("file success");

    // Default stdout is the explicit export destination, not a log; stderr stays clean.
    let assert = fx
        .command()
        .env("FAKE_LISTEN_CORE_MODE", "sentinel")
        .arg("file")
        .arg(&fx.wav)
        .args(["--lang", "en"])
        .assert()
        .success();
    let output = assert.get_output();
    assert!(String::from_utf8_lossy(&output.stdout).contains(SENTINEL));
    assert!(
        String::from_utf8_lossy(&output.stderr).is_empty(),
        "stderr leaked: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // With --debug-transcripts, transcript text appears only on stderr (output goes to file).
    let debug_out = fx.root.join("debug-out.txt");
    let assert = fx
        .command()
        .env("FAKE_LISTEN_CORE_MODE", "sentinel")
        .args(["--debug-transcripts", "file"])
        .arg(&fx.wav)
        .args(["--lang", "en", "--output"])
        .arg(&debug_out)
        .assert()
        .success();
    let output = assert.get_output();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.stdout.is_empty(), "stdout: {stdout}");
    assert!(
        stderr.contains(SENTINEL),
        "debug-transcripts must log transcript to stderr: {stderr}"
    );
    assert!(
        stderr.contains("debug-transcripts"),
        "debug log must be labeled: {stderr}"
    );
    assert!(fs::read_to_string(&debug_out).unwrap().contains(SENTINEL));
    fx.assert_xdg_dirs_clean("file debug");

    // Global flag is also accepted after the subcommand.
    let debug_out2 = fx.root.join("debug-out2.txt");
    let assert = fx
        .command()
        .env("FAKE_LISTEN_CORE_MODE", "sentinel")
        .arg("file")
        .arg(&fx.wav)
        .args(["--lang", "en", "--output"])
        .arg(&debug_out2)
        .arg("--debug-transcripts")
        .assert()
        .success();
    let output = assert.get_output();
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(SENTINEL),
        "subcommand-position global --debug-transcripts must work"
    );

    // Error cases after a transcript session never echo prior transcript input.
    let missing = fx.root.join("does-not-exist.wav");
    let assert = fx
        .command()
        .arg("file")
        .arg(&missing)
        .args(["--lang", "en", "--backend", "native"])
        .assert()
        .code(1);
    let output = assert.get_output();
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.is_empty(), "missing audio must report an error");
    assert!(
        !stderr.contains(SENTINEL),
        "missing-file error leaked transcript: {stderr}"
    );

    let corrupt = fx.root.join("corrupt.wav");
    fs::write(
        &corrupt,
        format!("not audio data {SENTINEL} {SECRET_SENTINEL}"),
    )
    .unwrap();
    let assert = fx
        .command()
        .arg("file")
        .arg(&corrupt)
        .args(["--lang", "en", "--backend", "native"])
        .assert()
        .code(1);
    let output = assert.get_output();
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.is_empty(), "corrupt audio must report an error");
    assert!(
        !stderr.contains(SENTINEL) && !stderr.contains(SECRET_SENTINEL),
        "corrupt-audio error echoed file content: {stderr}"
    );

    // Invalid/dummy required model files selected first trigger the native model
    // load failure path (even when system model directories exist on the host).
    let assert = fx
        .command()
        .env("MG_ASR_MODEL_DIR", &fx.model_dir)
        .arg("file")
        .arg(&fx.wav)
        .args(["--lang", "en", "--backend", "native"])
        .assert()
        .code(1);
    let output = assert.get_output();
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.is_empty(), "missing models must report an error");
    assert!(
        !stderr.contains(SENTINEL) && !stderr.contains(SECRET_SENTINEL),
        "missing-model error leaked transcript/secret: {stderr}"
    );
    fx.assert_xdg_dirs_clean("file errors");
}

struct PrivateBus {
    child: Child,
    _stdout: BufReader<ChildStdout>,
    address: String,
}

impl PrivateBus {
    fn start() -> Self {
        let mut child = StdCommand::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn private dbus-daemon");
        let stdout = child.stdout.take().expect("dbus-daemon stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader.read_line(&mut line).expect("read bus address");
        let address = line.trim().to_owned();
        assert!(
            address.starts_with("unix:"),
            "unexpected bus address: {line}"
        );
        Self {
            child,
            _stdout: reader,
            address,
        }
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct FakeNotifications {
    received: Arc<Mutex<Vec<(String, String)>>>,
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl FakeNotifications {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        _app_name: &str,
        _replaces_id: u32,
        _app_icon: &str,
        summary: &str,
        body: &str,
        _actions: Vec<String>,
        _hints: HashMap<String, zbus::zvariant::OwnedValue>,
        _expire_timeout: i32,
    ) -> u32 {
        lock(&self.received).push((summary.to_owned(), body.to_owned()));
        1
    }

    fn get_server_information(&self) -> (&str, &str, &str, &str) {
        ("fake-notifications", "mg-asr-tests", "1.0", "1")
    }
}

struct NotificationServer {
    received: Arc<Mutex<Vec<(String, String)>>>,
    _conn: zbus::blocking::Connection,
}

impl NotificationServer {
    fn start(bus_address: &str) -> Self {
        let received = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let server = FakeNotifications {
            received: Arc::clone(&received),
        };
        let conn = zbus::blocking::connection::Builder::address(bus_address)
            .expect("notification builder")
            .serve_at(NOTIFY_PATH, server)
            .expect("serve fake notifications")
            .build()
            .expect("connect fake notifications");
        conn.request_name(NOTIFY_SERVICE)
            .expect("own Notifications name");
        Self {
            received,
            _conn: conn,
        }
    }

    fn take(&self) -> Vec<(String, String)> {
        std::mem::take(&mut *lock(&self.received))
    }
}

struct DaemonFixture {
    _temp: TempDir,
    root: PathBuf,
    bin_dir: PathBuf,
    model_dir: PathBuf,
    bus: PrivateBus,
    notifications: NotificationServer,
}

impl DaemonFixture {
    fn new() -> Self {
        let temp = tempfile::Builder::new()
            .prefix("mg-asr-privacy-daemon-")
            .tempdir_in("/tmp/opencode")
            .unwrap_or_else(|_| tempfile::tempdir().expect("temp dir"));
        let root = temp.path().to_path_buf();
        let bin_dir = root.join("bin");
        let model_dir = root.join("models");
        let punct_dir = root.join("empty-punct");
        for dir in [&bin_dir, &model_dir, &punct_dir] {
            fs::create_dir_all(dir).expect("create fixture dir");
        }
        fs::write(model_dir.join("en-fa.tzf"), b"fake-tzf").expect("write fake tzf");
        fs::write(model_dir.join("silero_vad.onnx"), b"fake-vad").expect("write fake vad");

        write_executable(
            &bin_dir,
            "pactl",
            r#"#!/bin/sh
if [ "$1" = "info" ]; then
  printf 'Server Name: PulseAudio (on PipeWire 1.2.0)\nDefault Source: fake-mic\n'
  exit 0
fi
if [ "$1" = "get-default-source" ]; then
  printf 'fake-mic\n'
  exit 0
fi
if [ "$1" = "-f" ]; then
  printf '[]\n'
  exit 0
fi
exit 0
"#,
        );
        write_executable(
            &bin_dir,
            "pw-record",
            r#"#!/bin/sh
while :; do
  dd if=/dev/zero bs=3200 count=1 2>/dev/null || exit 1
done
"#,
        );
        write_executable(
            &bin_dir,
            "wl-copy",
            r#"#!/bin/sh
if [ -n "${MG_ASR_PRIVACY_FLAG:-}" ] && [ -f "$MG_ASR_PRIVACY_FLAG" ]; then
  echo "clipboard helper failed" >&2
  exit 7
fi
cat > "${MG_ASR_PRIVACY_CLIPBOARD:?}"
"#,
        );

        let bus = PrivateBus::start();
        let notifications = NotificationServer::start(&bus.address);
        Self {
            _temp: temp,
            root,
            bin_dir,
            model_dir,
            bus,
            notifications,
        }
    }

    fn base_command(&self) -> StdCommand {
        let mut cmd = StdCommand::new(env!("CARGO_BIN_EXE_mg-asr"));
        let path_env = format!("{}:/usr/bin:/bin", self.bin_dir.display());
        cmd.env("PATH", path_env)
            .env("HOME", &self.root)
            .env("XDG_CONFIG_HOME", self.root.join("xdg-config"))
            .env("XDG_STATE_HOME", self.root.join("xdg-state"))
            .env("XDG_DATA_HOME", self.root.join("xdg-data"))
            .env("XDG_RUNTIME_DIR", self.root.join("xdg-runtime"))
            .env("DBUS_SESSION_BUS_ADDRESS", &self.bus.address)
            .env("XDG_SESSION_TYPE", "wayland")
            .env("MG_ASR_BACKEND", "child")
            .env("MG_ASR_TINYASR_CLI", fake_listen_core())
            .env("FAKE_LISTEN_CORE_MODE", "sentinel")
            .env("MG_ASR_MODEL_DIR", &self.model_dir)
            .env("MG_ASR_EN_PUNCT_DIR", self.root.join("empty-punct"))
            .env("MG_ASR_PRIVACY_CLIPBOARD", self.root.join("clipboard.txt"))
            .env("MG_ASR_PRIVACY_FLAG", self.root.join("fail-clipboard"))
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .env_remove("XDG_CURRENT_DESKTOP")
            .env_remove("DBUS_STARTER_ADDRESS")
            .env_remove("DBUS_STARTER_BUS_TYPE")
            .stdin(Stdio::null());
        fs::create_dir_all(self.root.join("xdg-runtime")).expect("create xdg runtime");
        cmd
    }

    fn spawn_daemon(&self, tag: &str, debug_transcripts: bool) -> DaemonChild {
        self.spawn_daemon_with_mode(tag, debug_transcripts, "sentinel")
    }

    fn spawn_daemon_with_mode(
        &self,
        tag: &str,
        debug_transcripts: bool,
        mode: &str,
    ) -> DaemonChild {
        let out_path = self.root.join(format!("{tag}.stdout"));
        let err_path = self.root.join(format!("{tag}.stderr"));
        let out_file = File::create(&out_path).expect("create stdout log file");
        let err_file = File::create(&err_path).expect("create stderr log file");
        let mut cmd = self.base_command();
        cmd.env("FAKE_LISTEN_CORE_MODE", mode);
        if debug_transcripts {
            cmd.arg("--debug-transcripts");
        }
        cmd.args(["daemon", "--hidden"])
            .stdout(Stdio::from(out_file))
            .stderr(Stdio::from(err_file));
        let child = cmd.spawn().expect("spawn mg-asr daemon child");
        DaemonChild {
            child,
            out_path,
            err_path,
        }
    }

    fn wait_ready(&self, guard: &mut DaemonChild) -> zbus::blocking::Connection {
        let conn = zbus::blocking::connection::Builder::address(self.bus.address.as_str())
            .expect("valid bus address")
            .method_timeout(Duration::from_secs(5))
            .build()
            .expect("client connect to private bus");
        let proxy = zbus::blocking::Proxy::new(&conn, SERVICE_NAME, OBJECT_PATH, INTERFACE_NAME)
            .expect("service proxy");
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if !guard.is_running() {
                let (out, err) = guard.captured_logs();
                panic!("daemon exited before ready:\nstdout:\n{out}\nstderr:\n{err}");
            }
            if let Ok(json) = proxy.call::<_, _, String>("GetSnapshot", &())
                && serde_json::from_str::<Value>(&json).is_ok()
            {
                return conn;
            }
            if Instant::now() >= deadline {
                let (out, err) = guard.captured_logs();
                panic!("daemon not ready:\nstdout:\n{out}\nstderr:\n{err}");
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn assert_xdg_dirs_clean(&self, label: &str) {
        for dir in [
            self.root.join("xdg-config"),
            self.root.join("xdg-state"),
            self.root.join("xdg-data"),
        ] {
            assert_no_sentinel_in_tree(&dir, SENTINEL, label);
        }
    }
}

fn write_executable(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).expect("write executable script");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod script");
    path
}

struct DaemonChild {
    child: Child,
    out_path: PathBuf,
    err_path: PathBuf,
}

impl DaemonChild {
    fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn terminate(&mut self) {
        let pid = self.child.id().to_string();
        let _ = StdCommand::new("kill")
            .args(["-TERM", &pid])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.wait();
    }

    fn captured_logs(&self) -> (String, String) {
        (
            fs::read_to_string(&self.out_path).unwrap_or_default(),
            fs::read_to_string(&self.err_path).unwrap_or_default(),
        )
    }
}

impl Drop for DaemonChild {
    fn drop(&mut self) {
        if self.is_running() {
            self.terminate();
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn call_toggle(proxy: &zbus::blocking::Proxy<'_>, lang: &str) -> Result<(), String> {
    proxy
        .call::<_, _, ()>("Toggle", &(lang,))
        .map_err(|err| err.to_string())
}

fn wait_finished(proxy: &zbus::blocking::Proxy<'_>) -> Value {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let json: String = proxy
            .call("GetSnapshot", &())
            .expect("GetSnapshot after stop");
        let snap: Value = serde_json::from_str(&json).expect("snapshot json");
        if snap["phase"] == json!("finished") {
            return snap;
        }
        assert!(Instant::now() < deadline, "session did not finish: {json}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn doctor_json(proxy: &zbus::blocking::Proxy<'_>) -> Value {
    let raw: String = proxy.call("Doctor", &()).expect("Doctor call");
    assert_doctor_redacted(&raw);
    serde_json::from_str(&raw).expect("doctor JSON")
}

fn assert_doctor_redacted(raw: &str) {
    let lower = raw.to_lowercase();
    assert!(!lower.contains("api_key"), "doctor leaked api_key: {raw}");
    assert!(!lower.contains("token"), "doctor leaked token: {raw}");
    assert!(!raw.contains(SENTINEL), "doctor leaked transcript: {raw}");
    assert!(
        !raw.contains(SECRET_SENTINEL),
        "doctor leaked secret: {raw}"
    );
}

fn wait_for_notifications(fixture: &DaemonFixture, min_count: usize) -> Vec<(String, String)> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let received = lock(&fixture.notifications.received);
        if received.len() >= min_count {
            drop(received);
            return fixture.notifications.take();
        }
        drop(received);
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {min_count} notifications"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

fn wait_for_clipboard(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(text) = fs::read_to_string(path)
            && text.contains(SENTINEL)
        {
            return;
        }
        assert!(Instant::now() < deadline, "clipboard was not written");
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn daemon_keeps_transcript_out_of_logs_notifications_config_and_state() {
    let fx = DaemonFixture::new();
    let mut daemon = fx.spawn_daemon("plain", false);
    let conn = fx.wait_ready(&mut daemon);
    let proxy = zbus::blocking::Proxy::new(&conn, SERVICE_NAME, OBJECT_PATH, INTERFACE_NAME)
        .expect("service proxy");

    call_toggle(&proxy, "en").expect("toggle start");
    call_toggle(&proxy, "en").expect("toggle stop");
    let snap = wait_finished(&proxy);
    assert!(
        snap["raw_text"].as_str().unwrap_or("").contains(SENTINEL),
        "fixture session must contain sentinel: {snap}"
    );

    wait_for_clipboard(&fx.root.join("clipboard.txt"));
    let notices = wait_for_notifications(&fx, 3);
    let allowed = [
        "Listening (English)",
        "Stopped",
        "Copied — press Ctrl+V to paste",
    ];
    for (title, body) in &notices {
        assert_eq!(title, "mg-asr");
        assert!(
            allowed.contains(&body.as_str()),
            "unexpected notification body: {body}"
        );
        assert!(!body.contains(SENTINEL) && !title.contains(SENTINEL));
    }
    for expected in allowed {
        assert!(
            notices.iter().any(|(_, body)| body == expected),
            "missing expected notification {expected}: {notices:?}"
        );
    }

    let doctor = doctor_json(&proxy);
    assert_eq!(doctor["dbus_running"], Value::Bool(true));

    // After a finished transcript, a failing clipboard copy error must not echo
    // the retained transcript text from daemon state.
    fs::write(fx.root.join("fail-clipboard"), b"1").unwrap();
    let err = proxy
        .call::<_, _, ()>("CopyLast", &())
        .expect_err("CopyLast must fail with failing helper");
    let err_text = format!("{err}");
    assert!(
        !err_text.contains(SENTINEL)
            && !err_text.contains("prefix")
            && !err_text.contains("suffix"),
        "CopyLast error leaked transcript: {err_text}"
    );

    // Invalid Start request containing a sentinel never echoes the value.
    let bad_req = json!({"language": SENTINEL}).to_string();
    let err = proxy
        .call::<_, _, ()>("Start", &(bad_req.as_str(),))
        .expect_err("invalid Start must fail");
    let err_text = format!("{err}");
    assert!(
        !err_text.contains(SENTINEL),
        "Start error leaked request value: {err_text}"
    );

    // Remove fail flag so subsequent operations shuts down cleanly.
    let _ = fs::remove_file(fx.root.join("fail-clipboard"));

    daemon.terminate();
    let (out, err) = daemon.captured_logs();
    for stream in [out.as_str(), err.as_str()] {
        assert!(
            !stream.contains(SENTINEL),
            "daemon log leaked transcript without --debug-transcripts: {stream}"
        );
    }
    assert!(out.is_empty(), "daemon stdout must stay empty: {out}");
    fx.assert_xdg_dirs_clean("daemon plain");
    assert!(
        !fx.root.join("xdg-config/mg-asr/config.toml").exists()
            || !fs::read_to_string(fx.root.join("xdg-config/mg-asr/config.toml"))
                .unwrap()
                .contains(SENTINEL)
    );

    // Standalone doctor CLI with the same XDG/model environment is also redacted.
    let doctor_cli = fx
        .base_command()
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .args(["doctor", "--json"])
        .output()
        .expect("run standalone doctor");
    assert!(doctor_cli.status.success());
    let raw = String::from_utf8_lossy(&doctor_cli.stdout);
    assert_doctor_redacted(&raw);
    let _: Value = serde_json::from_str(&raw).expect("standalone doctor JSON");
}

#[test]
fn child_backend_stderr_sentinel_failure_never_leaks_to_cli_snapshot_dbus_or_notifications() {
    // File CLI: fake child prints transcript sentinel to stdout/stderr and exits 7.
    let file_fx = FileFixture::new();
    let assert = file_fx
        .command()
        .env("FAKE_LISTEN_CORE_MODE", "fail")
        .arg("file")
        .arg(&file_fx.wav)
        .args(["--lang", "en", "--format", "json"])
        .assert()
        .code(1);
    let output = assert.get_output();
    assert!(output.stdout.is_empty(), "failed file mode must not export");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains(SENTINEL),
        "file child-failure error leaked sentinel: {stderr}"
    );
    assert!(
        stderr.contains("child"),
        "expected fixed child-failure category: {stderr}"
    );
    file_fx.assert_xdg_dirs_clean("file child failure");

    // Daemon: fake child prints sentinel to stderr and exits nonzero at finish.
    let fx = DaemonFixture::new();
    let mut daemon = fx.spawn_daemon_with_mode("fail", false, "fail");
    let conn = fx.wait_ready(&mut daemon);
    let proxy = zbus::blocking::Proxy::new(&conn, SERVICE_NAME, OBJECT_PATH, INTERFACE_NAME)
        .expect("service proxy");

    call_toggle(&proxy, "en").expect("toggle start");
    call_toggle(&proxy, "en").expect("toggle stop");

    let deadline = Instant::now() + TIMEOUT;
    let snap = loop {
        let json: String = proxy.call("GetSnapshot", &()).expect("GetSnapshot");
        assert!(
            !json.contains(SENTINEL),
            "D-Bus snapshot leaked sentinel: {json}"
        );
        let snap: Value = serde_json::from_str(&json).expect("snapshot JSON");
        if snap["phase"] == json!("error") {
            break snap;
        }
        assert!(
            snap["phase"] != json!("finished"),
            "failing child must not finish successfully: {json}"
        );
        assert!(
            Instant::now() < deadline,
            "daemon did not reach error phase: {json}"
        );
        thread::sleep(Duration::from_millis(20));
    };
    let error = snap["error"].as_str().unwrap_or_default();
    assert!(!error.contains(SENTINEL), "snapshot error leaked: {error}");
    assert!(
        error.contains("child") || error.contains("ASR session failed"),
        "expected fixed child-failure category: {error}"
    );

    // Raw GetSnapshot JSON and explicit CLI `status --json` stay sentinel-free.
    let raw_snapshot: String = proxy.call("GetSnapshot", &()).expect("GetSnapshot");
    assert!(!raw_snapshot.contains(SENTINEL));
    let status_out = fx
        .base_command()
        .env("FAKE_LISTEN_CORE_MODE", "fail")
        .args(["status", "--json"])
        .output()
        .expect("run status --json");
    assert!(
        status_out.status.success(),
        "status --json failed: {}",
        String::from_utf8_lossy(&status_out.stderr)
    );
    let status_stdout = String::from_utf8_lossy(&status_out.stdout);
    assert!(
        !status_stdout.contains(SENTINEL),
        "status --json leaked sentinel: {status_stdout}"
    );
    let status_stderr = String::from_utf8_lossy(&status_out.stderr);
    assert!(!status_stderr.contains(SENTINEL));

    // Notifications are fixed strings and never contain the sentinel.
    let notify_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let received = lock(&fx.notifications.received);
        if received
            .iter()
            .any(|(_, body)| body == "Transcription failed")
        {
            drop(received);
            break;
        }
        drop(received);
        assert!(
            Instant::now() < notify_deadline,
            "timed out waiting for fixed failure notification"
        );
        thread::sleep(Duration::from_millis(25));
    }
    let notices = fx.notifications.take();
    for (title, body) in &notices {
        assert!(!title.contains(SENTINEL) && !body.contains(SENTINEL));
    }
    assert!(
        notices
            .iter()
            .any(|(_, body)| body == "Transcription failed"),
        "expected fixed failure notification: {notices:?}"
    );

    daemon.terminate();
    let (out, err) = daemon.captured_logs();
    assert!(!out.contains(SENTINEL) && !err.contains(SENTINEL));
    assert!(out.is_empty(), "daemon stdout must stay empty: {out}");
    fx.assert_xdg_dirs_clean("daemon child failure");
}

#[test]
fn daemon_debug_transcripts_logs_only_to_stderr() {
    let fx = DaemonFixture::new();
    let mut daemon = fx.spawn_daemon("debug", true);
    let conn = fx.wait_ready(&mut daemon);
    let proxy = zbus::blocking::Proxy::new(&conn, SERVICE_NAME, OBJECT_PATH, INTERFACE_NAME)
        .expect("service proxy");

    call_toggle(&proxy, "en").expect("toggle start");
    call_toggle(&proxy, "en").expect("toggle stop");
    let snap = wait_finished(&proxy);
    assert!(snap["raw_text"].as_str().unwrap_or("").contains(SENTINEL));

    wait_for_clipboard(&fx.root.join("clipboard.txt"));
    let notices = wait_for_notifications(&fx, 3);
    for (title, body) in &notices {
        assert!(!body.contains(SENTINEL) && !title.contains(SENTINEL));
    }

    let doctor = doctor_json(&proxy);
    assert_doctor_redacted(&doctor.to_string());

    daemon.terminate();
    let (out, err) = daemon.captured_logs();
    assert!(out.is_empty(), "daemon stdout must stay empty: {out}");
    assert!(
        err.contains(SENTINEL),
        "--debug-transcripts must log transcript to stderr: {err}"
    );
    assert!(
        err.contains("debug-transcripts"),
        "debug log should identify debug-transcripts: {err}"
    );
    fx.assert_xdg_dirs_clean("daemon debug");
    assert!(
        !fs::read_to_string(fx.root.join("clipboard.txt"))
            .unwrap_or_default()
            .is_empty(),
        "explicit clipboard delivery may hold transcript"
    );
}

#[test]
fn ensure_daemon_forwards_debug_transcripts_to_detached_daemon() {
    let fx = DaemonFixture::new();
    let output = fx
        .base_command()
        .args(["--debug-transcripts", "daemon", "--ensure"])
        .output()
        .expect("run daemon --ensure");
    assert!(
        output.status.success(),
        "daemon --ensure failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.is_empty(),
        "daemon --ensure stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );

    let conn = zbus::blocking::connection::Builder::address(fx.bus.address.as_str())
        .expect("connect private bus")
        .method_timeout(Duration::from_secs(5))
        .build()
        .expect("build bus connection");
    let bus_proxy = zbus::blocking::Proxy::new(
        &conn,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    )
    .expect("dbus proxy");
    let owner: String = bus_proxy
        .call("GetNameOwner", &(SERVICE_NAME,))
        .expect("daemon name owner");
    let pid: u32 = bus_proxy
        .call("GetConnectionUnixProcessID", &(owner.as_str(),))
        .expect("daemon pid");
    let cmdline = fs::read(format!("/proc/{pid}/cmdline")).expect("read daemon cmdline");
    let cmdline = String::from_utf8_lossy(&cmdline).replace('\0', " ");
    assert!(
        cmdline.contains("--debug-transcripts"),
        "detached daemon did not receive --debug-transcripts: {cmdline}"
    );
    assert!(
        cmdline.contains(" daemon"),
        "detached process is not the daemon: {cmdline}"
    );

    let _ = StdCommand::new("kill")
        .args(["-TERM", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Path::new(&format!("/proc/{pid}")).exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    if Path::new(&format!("/proc/{pid}")).exists() {
        let _ = StdCommand::new("kill")
            .args(["-KILL", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[test]
fn daemon_secret_config_values_never_reach_doctor_or_logs() {
    let fx = DaemonFixture::new();
    let cfg_dir = fx.root.join("xdg-config/mg-asr");
    fs::create_dir_all(&cfg_dir).unwrap();
    fs::write(
        cfg_dir.join("config.toml"),
        format!("version = 1\n[providers.test]\napi_key = \"{SECRET_SENTINEL}\"\n"),
    )
    .unwrap();

    let mut daemon = fx.spawn_daemon("secret", false);
    let conn = fx.wait_ready(&mut daemon);
    let proxy = zbus::blocking::Proxy::new(&conn, SERVICE_NAME, OBJECT_PATH, INTERFACE_NAME)
        .expect("service proxy");
    let doctor = doctor_json(&proxy);
    assert_doctor_redacted(&doctor.to_string());

    daemon.terminate();
    let (out, err) = daemon.captured_logs();
    assert!(!out.contains(SECRET_SENTINEL) && !err.contains(SECRET_SENTINEL));
}
