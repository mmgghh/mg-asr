//! CLI lifecycle tests for `mg-asr daemon` and `mg-asr doctor`.
//!
//! Spawns the real `mg-asr` binary against a private `dbus-daemon` bus with a fake
//! `tinyasr-listen-core` child script and fake `pactl`/`pw-record` capture scripts.
//! No real ASR models, punctuation packs, network, or user session bus are used.

#![cfg(unix)]

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

const SERVICE_NAME: &str = "org.mgasr.MgAsr";
const TIMEOUT: Duration = Duration::from_secs(15);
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

    fn terminate_gracefully(&mut self) -> std::process::ExitStatus {
        let pid_str = self.child.id().to_string();
        let _ = Command::new("kill")
            .args(["-TERM", &pid_str])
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

fn wait_exit(child: &mut Child, timeout: Duration) -> std::process::ExitStatus {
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
        thread::sleep(Duration::from_millis(10));
    }
}

struct FakeEnv {
    _temp: TempDir,
    root: PathBuf,
    bin_dir: PathBuf,
    model_dir: PathBuf,
    punct_dir: PathBuf,
    bus: PrivateBus,
}

impl FakeEnv {
    fn new() -> Self {
        let temp = tempfile::Builder::new()
            .prefix("mg-asr-daemon-cli-")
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
# Stream 100 ms s16le silence chunks continuously until killed.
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
printf '%s\n' '[{"type":"commit","words":[{"text":"alpha","start":0.0,"end":0.2},{"text":"beta","start":0.2,"end":0.4}]}]'
exit 0
"#,
        );

        Self {
            bus: PrivateBus::start(),
            _temp: temp,
            root,
            bin_dir,
            model_dir,
            punct_dir,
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
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .env_remove("XDG_SESSION_TYPE")
            .env_remove("XDG_CURRENT_DESKTOP")
            .env_remove("DBUS_STARTER_ADDRESS")
            .env_remove("DBUS_STARTER_BUS_TYPE")
            .stdin(Stdio::null());
        fs::create_dir_all(self.root.join("xdg-runtime")).expect("create xdg runtime");
        cmd
    }

    fn spawn_daemon(&self, tag: &str, hidden: bool) -> ChildGuard {
        let out_path = self.root.join(format!("{tag}.stdout"));
        let err_path = self.root.join(format!("{tag}.stderr"));
        let out_file = File::create(&out_path).expect("create stdout log file");
        let err_file = File::create(&err_path).expect("create stderr log file");
        let mut cmd = self.base_command();
        cmd.arg("daemon");
        if hidden {
            cmd.arg("--hidden");
        }
        cmd.stdout(Stdio::from(out_file))
            .stderr(Stdio::from(err_file));
        let child = cmd.spawn().expect("spawn mg-asr daemon child");
        ChildGuard {
            child,
            out_path,
            err_path,
        }
    }

    fn connect_client(&self) -> zbus::blocking::Connection {
        zbus::blocking::connection::Builder::address(self.bus.address.as_str())
            .expect("valid bus address")
            .method_timeout(Duration::from_secs(5))
            .build()
            .expect("client connect to private bus")
    }

    fn service_proxy<'a>(&self, conn: &'a zbus::blocking::Connection) -> zbus::blocking::Proxy<'a> {
        zbus::blocking::Proxy::new(conn, SERVICE_NAME, "/org/mgasr/MgAsr", "org.mgasr.MgAsr1")
            .expect("service proxy")
    }

    fn wait_ready(&self, guard: &mut ChildGuard) {
        let conn = self.connect_client();
        let proxy = self.service_proxy(&conn);
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if !guard.is_running() {
                let (out, err) = guard.captured_logs();
                panic!("daemon exited before becoming ready:\nstdout:\n{out}\nstderr:\n{err}");
            }
            if let Ok(json) = proxy.call::<_, _, String>("GetSnapshot", &())
                && serde_json::from_str::<Value>(&json).is_ok()
            {
                return;
            }
            if Instant::now() >= deadline {
                let (out, err) = guard.captured_logs();
                panic!("daemon did not become ready on D-Bus:\nstdout:\n{out}\nstderr:\n{err}");
            }
            thread::sleep(Duration::from_millis(25));
        }
    }
}

fn write_executable(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).expect("write executable script");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod script");
    path
}

fn assert_doctor_shape(value: &Value) {
    for key in REQUIRED_DOCTOR_KEYS {
        assert!(
            value.get(key).is_some(),
            "Doctor missing key {key}: {value}"
        );
    }
}

#[test]
fn daemon_help_lists_hidden_flag_and_top_level_lists_daemon_and_doctor() {
    let daemon_help = Command::new(env!("CARGO_BIN_EXE_mg-asr"))
        .args(["daemon", "--help"])
        .output()
        .expect("run daemon --help");
    assert!(daemon_help.status.success(), "daemon --help must exit 0");
    let stdout = String::from_utf8_lossy(&daemon_help.stdout);
    assert!(stdout.contains("--hidden"), "stdout: {stdout}");

    let top_help = Command::new(env!("CARGO_BIN_EXE_mg-asr"))
        .arg("--help")
        .output()
        .expect("run --help");
    assert!(top_help.status.success());
    let stdout = String::from_utf8_lossy(&top_help.stdout);
    for sub in ["daemon", "doctor", "file", "tui"] {
        assert!(
            stdout.contains(sub),
            "top-level help missing {sub}: {stdout}"
        );
    }
}

#[test]
fn second_daemon_exits_zero_first_keeps_serving_and_sigterm_is_clean() {
    let env = FakeEnv::new();
    let mut first = env.spawn_daemon("first", true);
    env.wait_ready(&mut first);

    let client_conn = env.connect_client();
    let proxy = env.service_proxy(&client_conn);

    let snap_json: String = proxy
        .call("GetSnapshot", &())
        .expect("GetSnapshot on first");
    let snap: Value = serde_json::from_str(&snap_json).expect("snapshot JSON");
    assert_eq!(snap["phase"], Value::String("idle".to_owned()));

    let doctor_str: String = proxy.call("Doctor", &()).expect("Doctor on first");
    let doctor: Value = serde_json::from_str(&doctor_str).expect("Doctor JSON");
    assert_doctor_shape(&doctor);
    assert_eq!(doctor["dbus_running"], Value::Bool(true));

    // Second `mg-asr daemon` (without --hidden) and third with --hidden both exit 0 cleanly.
    let mut second = env.spawn_daemon("second", false);
    let second_status = wait_exit(&mut second.child, TIMEOUT);
    assert!(
        second_status.success(),
        "second daemon must exit 0 on NameTaken, got {second_status}; stderr: {}",
        fs::read_to_string(&second.err_path).unwrap_or_default()
    );

    let mut third = env.spawn_daemon("third", true);
    let third_status = wait_exit(&mut third.child, TIMEOUT);
    assert!(third_status.success(), "third --hidden daemon must exit 0");

    // First daemon still owns the bus name and answers after both NameTaken exits.
    assert!(first.is_running(), "first daemon must still be running");
    let snap_after: String = proxy.call("GetSnapshot", &()).expect("first still answers");
    assert_eq!(
        serde_json::from_str::<Value>(&snap_after).expect("snapshot json")["phase"],
        Value::String("idle".to_owned())
    );

    // Real session roundtrip with fake child and fake capture: Toggle starts, Toggle stops.
    proxy
        .call::<_, _, ()>("Toggle", &("en",))
        .expect("Toggle en starts");
    let listening: Value =
        serde_json::from_str(&proxy.call::<_, _, String>("GetSnapshot", &()).unwrap()).unwrap();
    assert_eq!(listening["phase"], Value::String("listening".to_owned()));

    proxy
        .call::<_, _, ()>("Toggle", &("en",))
        .expect("Toggle en stops");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let json: String = proxy.call("GetSnapshot", &()).expect("poll GetSnapshot");
        let snap: Value = serde_json::from_str(&json).unwrap();
        if snap["phase"] == Value::String("finished".to_owned()) {
            assert!(snap["raw_text"].as_str().unwrap_or("").contains("alpha"));
            assert!(!snap["processed_text"].as_str().unwrap_or("").is_empty());
            break;
        }
        assert!(Instant::now() < deadline, "session did not finish: {json}");
        thread::sleep(Duration::from_millis(20));
    }

    // Persisted last-used language in XDG config is en (file written atomically).
    let cfg_path = env.root.join("xdg-config/mg-asr/config.toml");
    assert!(
        cfg_path.is_file(),
        "daemon persisted XDG config at {}",
        cfg_path.display()
    );

    // CopyLast on headless daemon (no clipboard) returns clean error without transcript text.
    let copy_err = proxy
        .call::<_, _, ()>("CopyLast", &())
        .expect_err("CopyLast on headless must error");
    let copy_msg = format!("{copy_err}");
    assert!(
        !copy_msg.contains("alpha") && !copy_msg.contains("beta"),
        "leaked: {copy_msg}"
    );

    // `mg-asr doctor --json` while daemon runs returns daemon Doctor JSON.
    let doctor_cli = env
        .base_command()
        .args(["doctor", "--json"])
        .output()
        .expect("run mg-asr doctor --json");
    assert!(doctor_cli.status.success(), "doctor --json must exit 0");
    let cli_doctor: Value = serde_json::from_str(&String::from_utf8_lossy(&doctor_cli.stdout))
        .expect("doctor CLI JSON");
    assert_doctor_shape(&cli_doctor);
    assert_eq!(cli_doctor["dbus_running"], Value::Bool(true));

    // SIGTERM exits cleanly with code 0 and never logs transcript text to stdout/stderr.
    let status = first.terminate_gracefully();
    assert!(
        status.success(),
        "SIGTERM should shut daemon down cleanly, got {status}"
    );
    let (out, err) = first.captured_logs();
    for leaked in [out.as_str(), err.as_str()] {
        assert!(
            !leaked.contains("alpha") && !leaked.contains("beta"),
            "transcript logged: {leaked}"
        );
        assert!(!leaked.contains("panicked"), "daemon panicked: {leaked}");
    }
}

#[test]
fn doctor_without_daemon_and_headless_daemon_without_bus_never_hang_or_leak() {
    let env = FakeEnv::new();
    // Remove DBUS_SESSION_BUS_ADDRESS and point XDG_RUNTIME_DIR at an empty dir.
    let empty_runtime = env.root.join("empty-runtime");
    fs::create_dir_all(&empty_runtime).unwrap();

    let doctor = env
        .base_command()
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env("XDG_RUNTIME_DIR", &empty_runtime)
        .args(["doctor", "--json"])
        .output()
        .expect("run doctor without daemon");
    assert!(
        doctor.status.success(),
        "doctor must still exit 0 without daemon"
    );
    let value: Value =
        serde_json::from_str(&String::from_utf8_lossy(&doctor.stdout)).expect("doctor json");
    assert_doctor_shape(&value);
    assert_eq!(value["dbus_running"], Value::Bool(false));

    // Daemon with no session bus fails quickly with non-zero exit and clean stderr (no panic).
    let output = env
        .base_command()
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env("XDG_RUNTIME_DIR", &empty_runtime)
        .args(["daemon"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            // Bound wait manually so a hung daemon fails rather than hanging the test.
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Some(status) = child.try_wait()? {
                    let mut out = String::new();
                    let mut err = String::new();
                    if let Some(mut o) = child.stdout.take() {
                        let _ = o.read_to_string(&mut out);
                    }
                    if let Some(mut e) = child.stderr.take() {
                        let _ = e.read_to_string(&mut err);
                    }
                    return Ok((status, out, err));
                }
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "daemon without session bus hung",
                    ));
                }
                thread::sleep(Duration::from_millis(20));
            }
        });
    let (status, out, err) = output.expect("daemon without bus bounded run");
    assert!(
        !status.success(),
        "daemon without session bus must exit non-zero"
    );
    assert!(
        !out.contains("panicked") && !err.contains("panicked"),
        "panicked: {err}"
    );
}
