//! Binary-level tests for `mg-asr` daemon control commands, `--ensure` lifecycle,
//! no-session-bus failure semantics, and unchanged `file` behavior.
//!
//! Every test creates its own isolated `dbus-daemon` session bus and fake
//! `pactl`/`pw-record`/`tinyasr-listen-core` scripts with temporary XDG dirs — it
//! passes both standalone and under `dbus-run-session`, and never touches a real
//! user bus, real audio device, or real ASR model.

#![cfg(unix)]

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use mg_asr_core::{InputDevice, Language, SessionPhase, SessionSnapshot};
use serde_json::Value;
use tempfile::TempDir;

const SERVICE_NAME: &str = "org.mgasr.MgAsr";
const TIMEOUT: Duration = Duration::from_secs(20);
const TRANSCRIPT_SENTINELS: [&str; 2] = ["qzxalpha", "qzxbeta"];
const SECRET_SENTINEL: &str = "sk-CLI-CONTROL-SECRET-SENTINEL-4411";

const REQUIRED_DOCTOR_KEYS: [&str; 14] = [
    "session_type",
    "desktop",
    "dbus_running",
    "shortcut_backend",
    "shortcut_bindings",
    "clipboard_backend",
    "paste_backend",
    "audio_server",
    "input_backend",
    "model_dir",
    "models",
    "postproc",
    "capabilities",
    "warnings",
];

struct PrivateBus {
    child: Child,
    _stdout: BufReader<ChildStdout>,
    address: String,
}

impl PrivateBus {
    fn start() -> Self {
        let mut child = Command::new("dbus-daemon")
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

    fn connect(&self) -> zbus::blocking::Connection {
        zbus::blocking::connection::Builder::address(self.address.as_str())
            .expect("valid bus address")
            .method_timeout(Duration::from_secs(3))
            .build()
            .expect("connect to private bus")
    }

    fn name_has_owner(&self) -> bool {
        let conn = self.connect();
        let proxy = zbus::blocking::Proxy::new(
            &conn,
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
        )
        .expect("dbus proxy");
        proxy
            .call::<_, _, bool>("NameHasOwner", &(SERVICE_NAME,))
            .unwrap_or(false)
    }

    fn owner_pid(&self) -> Option<u32> {
        if !self.name_has_owner() {
            return None;
        }
        let conn = self.connect();
        let proxy = zbus::blocking::Proxy::new(
            &conn,
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
        )
        .ok()?;
        proxy
            .call::<_, _, u32>("GetConnectionUnixProcessID", &(SERVICE_NAME,))
            .ok()
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct ChildGuard {
    child: Child,
    out_path: PathBuf,
    err_path: PathBuf,
}

impl ChildGuard {
    fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn terminate_gracefully(&mut self) -> ExitStatus {
        let pid = self.child.id().to_string();
        let _ = Command::new("kill")
            .args(["-TERM", &pid])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        wait_exit(&mut self.child, Duration::from_secs(10))
    }

    fn captured_logs(&self) -> (String, String) {
        (
            fs::read_to_string(&self.out_path).unwrap_or_default(),
            fs::read_to_string(&self.err_path).unwrap_or_default(),
        )
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.is_running() {
            self.terminate_gracefully();
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_exit(child: &mut Child, timeout: Duration) -> ExitStatus {
    let pid = child.id();
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().expect("try_wait child") {
            return status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("child pid {pid} did not exit within {timeout:?}");
        }
        thread::sleep(Duration::from_millis(15));
    }
}

fn pid_gone(pid: u32) -> bool {
    let proc_dir = PathBuf::from(format!("/proc/{pid}"));
    if !proc_dir.exists() {
        return true;
    }
    // A zombie is already dead and merely awaiting reaping.
    fs::read_to_string(proc_dir.join("stat"))
        .ok()
        .and_then(|s| {
            s.rsplit(')')
                .next()
                .map(|rest| rest.trim_start().starts_with('Z'))
        })
        .unwrap_or(false)
}

fn run_bounded(mut cmd: Command, timeout: Duration) -> (ExitStatus, String, String) {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn command under test");
    let mut out_pipe = child.stdout.take().expect("stdout pipe");
    let mut err_pipe = child.stderr.take().expect("stderr pipe");

    // Drain pipes on helper threads so large outputs can never fill pipe buffers.
    let out_handle = thread::spawn(move || {
        let mut s = String::new();
        let _ = (&mut out_pipe)
            .take(16 * 1024 * 1024)
            .read_to_string(&mut s);
        s
    });
    let err_handle = thread::spawn(move || {
        let mut s = String::new();
        let _ = (&mut err_pipe)
            .take(16 * 1024 * 1024)
            .read_to_string(&mut s);
        s
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("command timed out after {timeout:?}: {cmd:?}");
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(err) => panic!("try_wait failed: {err}"),
        }
    };
    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    (status, stdout, stderr)
}

struct FakeEnv {
    bus: PrivateBus,
    _temp: TempDir,
    root: PathBuf,
    bin_dir: PathBuf,
    model_dir: PathBuf,
    punct_dir: PathBuf,
    wav: PathBuf,
}

impl FakeEnv {
    fn new() -> Self {
        let temp = tempfile::Builder::new()
            .prefix("mg-asr-cli-control-")
            .tempdir_in("/tmp/opencode")
            .unwrap_or_else(|_| tempfile::tempdir().expect("temp dir"));
        let root = temp.path().to_path_buf();
        let bin_dir = root.join("bin");
        let model_dir = root.join("models");
        let punct_dir = root.join("empty-punct");
        for dir in [&bin_dir, &model_dir, &punct_dir] {
            fs::create_dir_all(dir).expect("create fixture dir");
        }
        fs::create_dir_all(root.join("xdg-runtime")).expect("create xdg runtime");
        fs::write(model_dir.join("en-fa.tzf"), b"fake-tzf").expect("write fake tzf");
        fs::write(model_dir.join("silero_vad.onnx"), b"fake-vad").expect("write fake vad");

        write_executable(
            &bin_dir,
            "pactl",
            r#"#!/bin/sh
if [ "$1" = "info" ]; then
  printf 'Server Name: PulseAudio (on PipeWire 1.2.0)\nDefault Source: fake-mic-source\n'
  exit 0
fi
if [ "$1" = "get-default-source" ]; then
  printf 'fake-mic-source\n'
  exit 0
fi
if [ "$1" = "-f" ]; then
  printf '[{"name":"fake-mic-source","description":"Fake Test Microphone"}]\n'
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
            "fake-listen-core",
            r#"#!/bin/sh
cat >/dev/null
printf '%s\n' '[{"type":"commit","words":[{"text":"qzxalpha","start":0.0,"end":0.2},{"text":"qzxbeta","start":0.2,"end":0.4}]}]'
exit 0
"#,
        );

        let wav = root.join("sample.wav");
        write_silence_wav(&wav);

        let bus = PrivateBus::start();
        Self {
            bus,
            _temp: temp,
            root,
            bin_dir,
            model_dir,
            punct_dir,
            wav,
        }
    }

    fn base_command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mg-asr"));
        let path_env = format!("{}:/usr/bin:/bin", self.bin_dir.display());
        cmd.env("PATH", path_env)
            .env("HOME", &self.root)
            .env("XDG_CONFIG_HOME", self.root.join("xdg-config"))
            .env("XDG_STATE_HOME", self.root.join("xdg-state"))
            .env("XDG_DATA_HOME", self.root.join("xdg-data"))
            .env("XDG_RUNTIME_DIR", self.root.join("xdg-runtime"))
            .env("DBUS_SESSION_BUS_ADDRESS", &self.bus.address)
            .env("MG_ASR_BACKEND", "child")
            .env("MG_ASR_TINYASR_CLI", self.bin_dir.join("fake-listen-core"))
            .env("MG_ASR_MODEL_DIR", &self.model_dir)
            .env("MG_ASR_EN_PUNCT_DIR", &self.punct_dir)
            .env("MG_ASR_FA_PUNCT_DIR", &self.punct_dir)
            .env("OPENAI_API_KEY", SECRET_SENTINEL)
            .env("MG_ASR_TEST_SECRET_SENTINEL", SECRET_SENTINEL)
            .env_remove("FAKE_LISTEN_CORE_MODE")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .env_remove("XDG_SESSION_TYPE")
            .env_remove("XDG_CURRENT_DESKTOP")
            .env_remove("DBUS_STARTER_ADDRESS")
            .env_remove("DBUS_STARTER_BUS_TYPE");
        cmd
    }

    fn run(&self, args: &[&str]) -> (ExitStatus, String, String) {
        let mut cmd = self.base_command();
        cmd.args(args);
        run_bounded(cmd, TIMEOUT)
    }

    fn run_no_bus(&self, args: &[&str]) -> (ExitStatus, String, String) {
        let empty_runtime = self.root.join("isolated-empty-runtime");
        fs::create_dir_all(&empty_runtime).expect("create empty runtime dir");
        let mut cmd = self.base_command();
        cmd.args(args)
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env("XDG_RUNTIME_DIR", &empty_runtime);
        run_bounded(cmd, Duration::from_secs(12))
    }

    fn spawn_daemon(&self, tag: &str) -> ChildGuard {
        let out_path = self.root.join(format!("{tag}.stdout"));
        let err_path = self.root.join(format!("{tag}.stderr"));
        let out_file = File::create(&out_path).expect("create daemon stdout file");
        let err_file = File::create(&err_path).expect("create daemon stderr file");
        let mut cmd = self.base_command();
        cmd.arg("daemon")
            .arg("--hidden")
            .stdout(Stdio::from(out_file))
            .stderr(Stdio::from(err_file));
        let child = cmd.spawn().expect("spawn mg-asr daemon child");
        ChildGuard {
            child,
            out_path,
            err_path,
        }
    }

    fn wait_ready(&self, guard: &mut ChildGuard) {
        let deadline = Instant::now() + TIMEOUT;
        while Instant::now() < deadline {
            if !guard.is_running() {
                let (out, err) = guard.captured_logs();
                panic!("daemon exited before ready:\nstdout:\n{out}\nstderr:\n{err}");
            }
            if self.bus.name_has_owner()
                && let Ok(conn) =
                    zbus::blocking::connection::Builder::address(self.bus.address.as_str())
                        .expect("valid bus address")
                        .method_timeout(Duration::from_millis(500))
                        .build()
                && let Ok(proxy) = zbus::blocking::Proxy::new(
                    &conn,
                    SERVICE_NAME,
                    "/org/mgasr/MgAsr",
                    "org.mgasr.MgAsr1",
                )
                && let Ok(json) = proxy.call::<_, _, String>("GetSnapshot", &())
                && serde_json::from_str::<SessionSnapshot>(&json).is_ok()
            {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        panic!("daemon did not become ready within {TIMEOUT:?}");
    }

    fn status_snapshot(&self) -> SessionSnapshot {
        let (status, stdout, stderr) = self.run(&["status", "--json"]);
        assert!(
            status.success(),
            "status --json failed: {status}; stderr: {stderr}"
        );
        assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
        serde_json::from_str(&stdout).expect("status --json returns SessionSnapshot JSON")
    }

    fn wait_for_phase(&self, expected: SessionPhase) -> SessionSnapshot {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let snap = self.status_snapshot();
            if snap.phase == expected {
                return snap;
            }
            assert!(
                Instant::now() < deadline,
                "phase {:?} not reached (current {:?})",
                expected,
                snap.phase
            );
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn cleanup_daemons(&self) {
        if let Some(pid) = self.bus.owner_pid()
            && pid != std::process::id()
        {
            let pid_str = pid.to_string();
            let _ = Command::new("kill")
                .args(["-TERM", &pid_str])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let deadline = Instant::now() + Duration::from_secs(8);
            while !pid_gone(pid) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(25));
            }
            if !pid_gone(pid) {
                let _ = Command::new("kill")
                    .args(["-KILL", &pid_str])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.bus.name_has_owner() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for FakeEnv {
    fn drop(&mut self) {
        self.cleanup_daemons();
    }
}

fn write_executable(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).expect("write executable script");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod script");
    path
}

fn write_silence_wav(path: &Path) {
    let sample_rate: u32 = 16_000;
    let num_samples: u32 = 3_200; // 200 ms mono s16le
    let data_size: u32 = num_samples * 2;
    let mut bytes = Vec::with_capacity(44 + data_size as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_size).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes()); // PCM
    bytes.extend_from_slice(&1u16.to_le_bytes()); // mono
    bytes.extend_from_slice(&sample_rate.to_le_bytes());
    bytes.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_size.to_le_bytes());
    bytes.resize(bytes.len() + data_size as usize, 0);
    fs::write(path, bytes).expect("write WAV fixture");
}

fn assert_doctor_shape(value: &Value) {
    for key in REQUIRED_DOCTOR_KEYS {
        assert!(value.get(key).is_some(), "Doctor missing key {key}");
    }
}

fn assert_no_transcript_or_secret(label: &str, out: &str, err: &str) {
    for stream in [out, err] {
        for s in TRANSCRIPT_SENTINELS {
            assert!(
                !stream.contains(s),
                "{label} leaked transcript {s}: {stream}"
            );
        }
        assert!(
            !stream.contains(SECRET_SENTINEL),
            "{label} leaked secret: {stream}"
        );
        assert!(!stream.contains("panicked"), "{label} panicked: {stream}");
    }
}

#[test]
fn cli_help_lists_new_control_subcommands_and_flags() {
    let env = FakeEnv::new();
    let (status, stdout, _) = env.run(&["--help"]);
    assert!(status.success());
    for sub in [
        "toggle", "stop", "cancel", "status", "devices", "doctor", "daemon", "file", "tui",
    ] {
        assert!(stdout.contains(sub), "top help missing {sub}: {stdout}");
    }

    let (status, stdout, _) = env.run(&["toggle", "--help"]);
    assert!(status.success(), "toggle --help failed");
    assert!(
        stdout.contains("--lang"),
        "toggle help missing --lang: {stdout}"
    );

    for sub in ["status", "devices", "doctor"] {
        let (status, stdout, _) = env.run(&[sub, "--help"]);
        assert!(status.success(), "{sub} --help failed");
        assert!(
            stdout.contains("--json"),
            "{sub} help missing --json: {stdout}"
        );
    }

    let (status, stdout, _) = env.run(&["daemon", "--help"]);
    assert!(status.success());
    assert!(stdout.contains("--hidden"), "daemon help: {stdout}");
    assert!(
        stdout.contains("--ensure"),
        "daemon help missing --ensure: {stdout}"
    );
}

#[test]
fn daemon_ensure_is_idempotent_and_single_flight_on_private_bus() {
    let env = FakeEnv::new();

    let (status, out, err) = env.run(&["daemon", "--ensure"]);
    assert!(
        status.success(),
        "first daemon --ensure failed: {out}\n{err}"
    );
    assert_eq!(out, "", "daemon --ensure must not print to stdout");
    assert_no_transcript_or_secret("daemon --ensure", &out, &err);
    let pid1 = env
        .bus
        .owner_pid()
        .expect("daemon owns bus name after ensure");

    // Concurrent and sequential ensures reuse the same daemon without disruption.
    let (a, b) = thread::scope(|s| {
        let h1 = s.spawn(|| env.run(&["daemon", "--ensure"]));
        let h2 = s.spawn(|| env.run(&["daemon", "--ensure"]));
        (h1.join().unwrap(), h2.join().unwrap())
    });
    assert!(a.0.success() && b.0.success(), "concurrent ensure failed");
    assert_eq!(
        env.bus.owner_pid(),
        Some(pid1),
        "ensure must not replace or duplicate running daemon"
    );

    // Plain second `mg-asr daemon` also exits 0 on NameTaken.
    let (code, _out, err) = env.run(&["daemon", "--hidden"]);
    assert!(code.success(), "second plain daemon must exit 0: {err}");
    assert_eq!(env.bus.owner_pid(), Some(pid1));

    env.cleanup_daemons();
    assert_eq!(env.bus.owner_pid(), None, "no stray daemon after cleanup");
    assert!(
        pid_gone(pid1),
        "daemon pid {pid1} exited after SIGTERM cleanup"
    );
}

#[test]
fn cli_controls_with_running_fake_daemon_status_toggle_devices_doctor() {
    let env = FakeEnv::new();
    let mut daemon = env.spawn_daemon("main-daemon");
    env.wait_ready(&mut daemon);

    // Initial snapshot JSON and concise human status.
    let initial = env.status_snapshot();
    assert_eq!(initial.phase, SessionPhase::Idle);
    let (code, human_idle, err_idle) = env.run(&["status"]);
    assert!(code.success() && err_idle.is_empty());
    assert!(
        human_idle.to_lowercase().contains("idle"),
        "human status: {human_idle}"
    );
    assert_no_transcript_or_secret("idle status", &human_idle, &err_idle);

    // Devices JSON + human.
    let (code, dev_json, err_dev) = env.run(&["devices", "--json"]);
    assert!(
        code.success() && err_dev.is_empty(),
        "devices --json: {err_dev}"
    );
    let inputs: Vec<InputDevice> = serde_json::from_str(&dev_json).expect("devices JSON array");
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].id, "fake-mic-source");
    assert!(inputs[0].is_default);
    let (code, human_dev, err_hdev) = env.run(&["devices"]);
    assert!(code.success() && err_hdev.is_empty());
    assert!(
        human_dev.contains("fake-mic-source") || human_dev.contains("Fake Test Microphone"),
        "human devices: {human_dev}"
    );

    // `toggle --lang fa` starts and persists `fa`.
    let (code, out, err) = env.run(&["toggle", "--lang", "fa"]);
    assert!(code.success(), "toggle --lang fa failed: {out}\n{err}");
    assert_no_transcript_or_secret("toggle --lang fa", &out, &err);
    let listening = env.wait_for_phase(SessionPhase::Listening);
    assert_eq!(listening.language, Some(Language::Fa));
    assert_eq!(
        listening.input,
        Some(mg_asr_core::InputSource::Microphone { device: None })
    );

    let cfg_path = env.root.join("xdg-config/mg-asr/config.toml");
    assert!(
        cfg_path.is_file(),
        "daemon persisted config at {}",
        cfg_path.display()
    );
    let (cfg, _) = mg_asr_core::load_config_from(&cfg_path).expect("load persisted config");
    assert_eq!(
        cfg.general.language,
        Language::Fa,
        "last-used language persisted as fa"
    );
    assert!(
        !fs::read_to_string(&cfg_path)
            .unwrap()
            .contains(SECRET_SENTINEL)
    );

    // Second `toggle` stops; poll to Finished. Human status must NEVER print transcript.
    let (code, _out, err) = env.run(&["toggle"]);
    assert!(code.success(), "second toggle failed: {err}");
    let finished = env.wait_for_phase(SessionPhase::Finished);
    assert!(
        finished.raw_text.contains("qzxalpha"),
        "finished snapshot has fake transcript in explicit JSON API"
    );
    let (code, human_fin, err_hfin) = env.run(&["status"]);
    assert!(code.success() && err_hfin.is_empty());
    assert_no_transcript_or_secret("human finished status", &human_fin, &err_hfin);
    assert!(
        human_fin.to_lowercase().contains("finished"),
        "human status shows phase: {human_fin}"
    );

    // `stop` and `cancel` exit 0 (both active and idle), cancel resets to Idle.
    let (code, _, err) = env.run(&["stop"]);
    assert!(code.success(), "stop failed: {err}");
    let (code, _, err) = env.run(&["cancel"]);
    assert!(code.success(), "cancel failed: {err}");
    assert_eq!(env.wait_for_phase(SessionPhase::Idle).raw_text, "");
    let (code, _, err) = env.run(&["stop"]);
    assert!(code.success(), "idle stop failed: {err}");
    let (code, _, err) = env.run(&["cancel"]);
    assert!(code.success(), "idle cancel failed: {err}");

    // `doctor --json` queries daemon and has all required keys, no secrets.
    let (code, doc_out, doc_err) = env.run(&["doctor", "--json"]);
    assert!(
        code.success() && doc_err.is_empty(),
        "doctor --json failed: {doc_err}"
    );
    assert_no_transcript_or_secret("doctor --json", &doc_out, &doc_err);
    let doc: Value = serde_json::from_str(&doc_out).expect("doctor valid JSON");
    assert_doctor_shape(&doc);
    assert_eq!(doc["dbus_running"], Value::Bool(true));

    // Daemon stdout/stderr must never contain transcript, secrets, or panics.
    let exit = daemon.terminate_gracefully();
    assert!(exit.success(), "daemon SIGTERM exit: {exit}");
    let (dout, derr) = daemon.captured_logs();
    assert_no_transcript_or_secret("daemon logs", &dout, &derr);
}

#[test]
fn control_command_auto_launches_daemon_and_reuses_it() {
    let env = FakeEnv::new();
    assert!(!env.bus.name_has_owner(), "no daemon running initially");

    // Control command sees no daemon -> launches `mg-asr daemon --ensure` detached -> retries -> works.
    let (code, out, err) = env.run(&["toggle", "--lang", "fa"]);
    assert!(
        code.success(),
        "auto-launch toggle failed: status={code}\nstdout={out}\nstderr={err}"
    );
    assert_no_transcript_or_secret("auto-launch toggle", &out, &err);
    let pid1 = env.bus.owner_pid().expect("daemon now owns bus name");
    let listening = env.wait_for_phase(SessionPhase::Listening);
    assert_eq!(listening.language, Some(Language::Fa));

    // Status/devices connect to the same resident daemon (no second spawn).
    let _ = env.status_snapshot();
    let (code, _, err) = env.run(&["devices", "--json"]);
    assert!(code.success(), "devices after auto-launch: {err}");
    assert_eq!(env.bus.owner_pid(), Some(pid1), "reused same daemon PID");

    // Ensure again -> exit 0, still same PID.
    let (code, _, err) = env.run(&["daemon", "--ensure"]);
    assert!(code.success(), "daemon --ensure on running daemon: {err}");
    assert_eq!(env.bus.owner_pid(), Some(pid1));

    // Stop/cancel exit 0 and daemon remains resident until cleaned up.
    assert!(env.run(&["stop"]).0.success());
    assert!(env.run(&["cancel"]).0.success());
    assert!(env.run(&["status"]).0.success());
    assert_eq!(
        env.bus.owner_pid(),
        Some(pid1),
        "daemon stays resident after stop/cancel"
    );

    env.cleanup_daemons();
    assert_eq!(
        env.bus.owner_pid(),
        None,
        "no stray daemon left after cleanup"
    );
    assert!(pid_gone(pid1), "detached daemon exited cleanly on SIGTERM");
}

#[test]
fn no_session_bus_control_commands_exit_1_while_file_and_doctor_work() {
    let env = FakeEnv::new();
    let commands: Vec<Vec<&str>> = vec![
        vec!["toggle"],
        vec!["toggle", "--lang", "fa"],
        vec!["stop"],
        vec!["cancel"],
        vec!["status", "--json"],
        vec!["status"],
        vec!["devices", "--json"],
        vec!["devices"],
    ];
    for args in commands {
        let (status, stdout, stderr) = env.run_no_bus(&args);
        assert_eq!(
            status.code(),
            Some(1),
            "no-bus {args:?} must exit 1, got {status}; stdout={stdout}; stderr={stderr}"
        );
        assert!(
            !stderr.trim().is_empty(),
            "no-bus {args:?} must print an actionable stderr message"
        );
        assert_no_transcript_or_secret("no-bus control", &stdout, &stderr);
    }

    // Bare `mg-asr` and `mg-asr tui` without session bus exit 1 before entering raw mode.
    for args in [vec![], vec!["tui"]] {
        let (status, stdout, stderr) = env.run_no_bus(&args);
        assert_eq!(
            status.code(),
            Some(1),
            "no-bus {args:?} must exit 1; stdout={stdout}; stderr={stderr}"
        );
        assert!(
            !stderr.trim().is_empty(),
            "actionable error message expected"
        );
        assert!(
            !stdout.contains("\x1b[?1049h") && !stdout.contains("\x1b[?1049"),
            "must not enter alternate screen before ensuring D-Bus client: {stdout:?}"
        );
        assert_no_transcript_or_secret("no-bus tui", &stdout, &stderr);
    }

    // `tui --embedded` never consults D-Bus even without a bus: here it reaches
    // terminal raw mode (and fails only because test stdin is not a TTY).
    let (emb_code, emb_out, emb_err) = env.run_no_bus(&["tui", "--embedded"]);
    assert_eq!(
        emb_code.code(),
        Some(1),
        "non-TTY embedded raw mode fails cleanly"
    );
    assert!(
        !emb_err.contains("session D-Bus") && emb_err.contains("raw mode"),
        "embedded TUI must not require D-Bus or session bus: {emb_err}"
    );
    assert!(
        !emb_out.contains("\x1b[?1049h"),
        "raw mode failed before alt screen: {emb_out:?}"
    );

    // `daemon --ensure` with no session bus fails fast with exit 1 (never hangs).
    let (code, out, err) = env.run_no_bus(&["daemon", "--ensure"]);
    assert_eq!(code.code(), Some(1), "daemon --ensure no bus: {out}\n{err}");
    assert!(!err.trim().is_empty());
    assert_no_transcript_or_secret("daemon --ensure no bus", &out, &err);

    // `doctor --json` still works standalone without bus/daemon.
    let (code, doc_out, doc_err) = env.run_no_bus(&["doctor", "--json"]);
    assert!(
        code.success(),
        "no-bus doctor --json must exit 0: {doc_err}"
    );
    assert_eq!(doc_err, "");
    assert_no_transcript_or_secret("no-bus doctor", &doc_out, &doc_err);
    let doc: Value = serde_json::from_str(&doc_out).expect("standalone doctor JSON");
    assert_doctor_shape(&doc);
    assert_eq!(doc["dbus_running"], Value::Bool(false));

    // `file` still works with no session bus or daemon (invariant!).
    let wav_str = env.wav.to_str().unwrap().to_owned();
    let (code, file_out, file_err) = env.run_no_bus(&["file", &wav_str, "--lang", "en"]);
    assert!(code.success(), "no-bus file failed: {code}\n{file_err}");
    assert_eq!(file_err, "", "file must not log to stderr on success");
    assert_eq!(file_out.trim(), "qzxalpha qzxbeta");
}

#[test]
fn dead_session_bus_socket_control_commands_exit_1_with_message() {
    let env = FakeEnv::new();
    let dead_sock = env.root.join("definitely-missing-bus.sock");
    for args in [
        vec!["toggle"],
        vec!["status", "--json"],
        vec!["cancel"],
        vec!["tui"],
    ] {
        let mut cmd = env.base_command();
        cmd.args(&args).env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}", dead_sock.display()),
        );
        let (status, stdout, stderr) = run_bounded(cmd, Duration::from_secs(12));
        assert_eq!(
            status.code(),
            Some(1),
            "dead-bus {args:?} must exit 1, got {status}: {stderr}"
        );
        assert!(!stderr.trim().is_empty(), "actionable error expected");
        assert_no_transcript_or_secret("dead-bus control", &stdout, &stderr);
    }
}

#[test]
fn attached_tui_client_over_dbus_q_detaches_d_discards_and_daemon_survives() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use mg_asr_core::TuiClient;
    use mg_asr_desktop::DbusClient;
    use mg_asr_tui::{AppMode, AppState};

    let env = FakeEnv::new();
    let mut daemon = env.spawn_daemon("attach-daemon");
    env.wait_ready(&mut daemon);
    let daemon_pid = env.bus.owner_pid().expect("daemon pid");

    // Default TUI mode uses DbusClient + AppMode::Attached over real session-bus signals.
    {
        let client = DbusClient::connect_address(&env.bus.address).expect("DbusClient connect");
        let mut app = AppState::with_client(&client, AppMode::Attached);
        app.language = Language::Fa;
        let rx = client.subscribe().expect("subscribe attached events");

        app.handle_key(
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
            &client,
        );
        let deadline = Instant::now() + Duration::from_secs(8);
        while app.phase() != SessionPhase::Listening && Instant::now() < deadline {
            if let Ok(ev) = rx.recv_timeout(Duration::from_millis(50)) {
                app.apply_event(ev, &client);
            }
        }
        assert_eq!(app.phase(), SessionPhase::Listening);
        assert_eq!(app.snapshot.language, Some(Language::Fa));

        // `q` only detaches: no cancel/stop sent to daemon.
        app.handle_key(
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
            &client,
        );
        assert!(app.should_quit);
        assert_eq!(client.snapshot().unwrap().phase, SessionPhase::Listening);
    } // Dropping AppState + DbusClient detaches only.

    // Daemon still alive, still owns name, still listening on the same session.
    assert!(daemon.is_running());
    assert_eq!(env.bus.owner_pid(), Some(daemon_pid));

    {
        let client = DbusClient::connect_address(&env.bus.address).expect("reattach DbusClient");
        let mut app = AppState::with_client(&client, AppMode::Attached);
        assert_eq!(
            app.phase(),
            SessionPhase::Listening,
            "reattached TUI observes ongoing daemon dictation"
        );
        assert_eq!(app.snapshot.language, Some(Language::Fa));

        // Stop via Ctrl+R: real daemon `Event` D-Bus signals + `Finished` refresh drive AppState.
        let rx = client.subscribe().expect("subscribe before stop");
        app.handle_key(
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
            &client,
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.phase() != SessionPhase::Finished && Instant::now() < deadline {
            if let Ok(ev) = rx.recv_timeout(Duration::from_millis(100)) {
                app.apply_event(ev, &client);
            }
        }
        assert_eq!(
            app.phase(),
            SessionPhase::Finished,
            "D-Bus Finished event updated AppState"
        );
        assert!(
            app.snapshot.raw_text.contains("qzxalpha"),
            "snapshot refresh after Finished fetched final text from daemon"
        );
        assert!(app.action_availability().save);
        let (sc, human_s, se) = env.run(&["status"]);
        assert!(sc.success() && se.is_empty());
        assert_no_transcript_or_secret("human status while Finished via TUI", &human_s, &se);

        // `d` discards/cancels session; TUI stays open and session resets to Idle.
        app.handle_key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &client,
        );
        assert!(!app.should_quit);
        assert_eq!(app.phase(), SessionPhase::Idle);
        assert!(app.snapshot.raw_text.is_empty());
        assert_eq!(client.snapshot().unwrap().phase, SessionPhase::Idle);
    }

    // Daemon survived both attach cycles and still answers CLI status.
    assert!(daemon.is_running());
    assert_eq!(env.bus.owner_pid(), Some(daemon_pid));
    assert_eq!(env.status_snapshot().phase, SessionPhase::Idle);

    let exit = daemon.terminate_gracefully();
    assert!(exit.success());
    let (out, err) = daemon.captured_logs();
    assert_no_transcript_or_secret("daemon after attached TUI cycles", &out, &err);
}
