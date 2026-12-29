//! Capability diagnostics (`mg-asr doctor`) tests: structured checks, redaction,
//! isolated Persian worker availability, daemon status, and startup state.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use mg_asr_desktop::doctor::standalone_doctor_json;
use mg_asr_desktop::service::{DaemonOptions, DaemonService, ShortcutHooks};
use serde_json::{Value, json};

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
const SECRET_SENTINEL: &str = "sk-DOCTOR-SECRET-SENTINEL-91A0";
const TRANSCRIPT_SENTINEL: &str = "DOCTOR_TRANSCRIPT_SENTINEL_2C7B";

fn write_executable(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn write_doctor_fixture(root: &Path, worker_present: bool) {
    let config_dir = root.join("xdg-config/mg-asr");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("config.toml"),
        format!(
            "version = 1\n[providers.test]\nbase_url = \"http://127.0.0.1:9\"\napi_key = \"{SECRET_SENTINEL}\"\n"
        ),
    )
    .unwrap();

    let autostart = root.join("xdg-config/autostart/mg-asr-daemon.desktop");
    fs::create_dir_all(autostart.parent().unwrap()).unwrap();
    fs::write(&autostart, "[Desktop Entry]\nType=Application\n").unwrap();

    let unit = root.join("xdg-config/systemd/user/mg-asr.service");
    fs::create_dir_all(unit.parent().unwrap()).unwrap();
    fs::write(&unit, "[Unit]\n").unwrap();
    let wants = root.join("xdg-config/systemd/user/graphical-session.target.wants/mg-asr.service");
    fs::create_dir_all(wants.parent().unwrap()).unwrap();
    fs::write(&wants, "[Unit]\n").unwrap();

    let model_dir = root.join("models");
    fs::create_dir_all(&model_dir).unwrap();
    fs::write(model_dir.join("en-fa.tzf"), b"fake tzf").unwrap();
    fs::write(model_dir.join("silero_vad.onnx"), b"fake vad").unwrap();

    let en_punct = root.join("en-punctuation");
    fs::create_dir_all(&en_punct).unwrap();
    fs::write(en_punct.join("model.int8.onnx"), b"fake en model").unwrap();
    fs::write(en_punct.join("bpe.vocab"), b"fake vocab").unwrap();

    let fa_punct = root.join("fa-punctuation");
    fs::create_dir_all(&fa_punct).unwrap();
    fs::write(
        fa_punct.join("manifest.toml"),
        r#"[package]
version = 1
license = "Apache-2.0"

[labels]
"0" = "0"
"1" = "."

[[files]]
name = "model.onnx"
sha256 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
required = true

[[files]]
name = "tokenizer.json"
sha256 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
required = true
"#,
    )
    .unwrap();
    fs::write(fa_punct.join("model.onnx"), b"fake fa model").unwrap();
    fs::write(fa_punct.join("tokenizer.json"), b"fake tokenizer").unwrap();
    fs::write(fa_punct.join("labels.json"), br#"{"0":"0","1":"."}"#).unwrap();

    if worker_present {
        write_executable(&root.join("worker/mg-asr-fa-punct"), "#!/bin/sh\nexit 0\n");
    }

    let bin = root.join("bin");
    write_executable(
        &bin.join("pactl"),
        "#!/bin/sh\nprintf 'Server Name: PulseAudio (on PipeWire 1.2.0)\\n'\n",
    );
    write_executable(&bin.join("pw-record"), "#!/bin/sh\nexit 0\n");
    write_executable(&bin.join("wl-copy"), "#!/bin/sh\nexit 0\n");
}

fn assert_doctor_shape(value: &Value) {
    for key in REQUIRED_DOCTOR_KEYS {
        assert!(
            value.get(key).is_some(),
            "Doctor missing required key {key}: {value}"
        );
    }
}

fn assert_no_secret_or_transcript(raw: &str) {
    let lower = raw.to_lowercase();
    assert!(
        !lower.contains("api_key"),
        "doctor must not contain api_key: {raw}"
    );
    assert!(
        !lower.contains("token"),
        "doctor must not contain token: {raw}"
    );
    assert!(
        !raw.contains(SECRET_SENTINEL),
        "doctor leaked secret sentinel: {raw}"
    );
    assert!(
        !raw.contains(TRANSCRIPT_SENTINEL),
        "doctor leaked transcript sentinel: {raw}"
    );
}

#[test]
fn standalone_doctor_reports_extended_capabilities_and_redaction() {
    const CHILD_ENV: &str = "MG_ASR_DOCTOR_EXTENDED_CHILD";
    const ROOT_ENV: &str = "MG_ASR_DOCTOR_EXTENDED_ROOT";
    const WORKER_ENV: &str = "MG_ASR_DOCTOR_EXTENDED_WORKER";

    if let Ok(root) = std::env::var(ROOT_ENV) {
        let root = PathBuf::from(root);
        let worker_present = std::env::var(WORKER_ENV).as_deref() == Ok("1");
        let raw = standalone_doctor_json(false);
        assert_no_secret_or_transcript(&raw);
        let v: Value = serde_json::from_str(&raw).expect("valid doctor JSON");
        assert_doctor_shape(&v);

        assert_eq!(v["dbus_running"], json!(false));
        assert_eq!(v["daemon"]["running"], json!(false));
        assert_eq!(v["daemon"]["status"], json!("standalone"));

        // Display is present via explicit WAYLAND_DISPLAY/XDG_SESSION_TYPE, but the
        // session bus address points to a nonexistent socket: portal is unavailable.
        assert_eq!(v["capabilities"]["display"], json!(true));
        assert_eq!(v["portal"]["available"], json!(false));
        assert_ne!(v["portal"]["status"], json!("available"));
        assert_eq!(v["shortcut_backend"], json!("unavailable"));
        assert_eq!(v["capabilities"]["global_shortcuts"], json!(false));
        let bindings = v["shortcut_bindings"]
            .as_array()
            .expect("shortcut_bindings array");
        assert_eq!(bindings.len(), 3, "standalone report lists all actions");
        assert_eq!(bindings[0]["action"], json!("toggle"));
        assert_eq!(bindings[0]["requested"], json!("Ctrl+Alt+Space"));
        assert!(bindings[0]["actual"].is_null());
        let warnings = v["warnings"]
            .as_array()
            .expect("warnings array")
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            warnings.contains("portal shortcuts unavailable; bind `mg-asr toggle` manually"),
            "expected portal fallback warning: {warnings}"
        );
        assert!(warnings.contains("mg-asr toggle --lang"), "{warnings}");

        // Clipboard/paste backends detected for Wayland/display session.
        assert_eq!(v["clipboard_backend"], json!("wl-copy"));
        assert_eq!(v["capabilities"]["clipboard"], json!(true));
        assert_ne!(v["paste_backend"], json!("unavailable"));
        assert_eq!(v["capabilities"]["paste"], json!(true));

        // Audio server/input backend checks.
        assert_eq!(v["audio_server"], json!("pipewire"));
        assert_eq!(v["input_backend"], json!("pw-record"));
        assert_eq!(v["capabilities"]["audio_capture"], json!(true));

        // Model presence and packs.
        assert_eq!(v["models"]["available"], json!(true));
        assert_eq!(v["models"]["asr_model_present"], json!(true));
        assert_eq!(v["models"]["vad_model_present"], json!(true));
        assert_eq!(v["postproc"]["english_pack_available"], json!(true));
        assert_eq!(v["postproc"]["persian_pack_present"], json!(true));
        assert_eq!(
            v["postproc"]["persian_worker_available"],
            json!(worker_present)
        );
        assert_eq!(
            v["postproc"]["persian_pack_available"],
            json!(worker_present)
        );
        assert_eq!(v["capabilities"]["postproc_persian"], json!(worker_present));
        if !worker_present {
            assert!(
                warnings.to_lowercase().contains("worker"),
                "missing isolated worker should warn: {warnings}"
            );
        }

        // Startup integration state.
        assert_eq!(v["autostart"]["installed"], json!(true));
        assert!(
            v["autostart"]["path"]
                .as_str()
                .unwrap_or("")
                .ends_with("mg-asr-daemon.desktop")
        );
        assert_eq!(v["systemd"]["unit_installed"], json!(true));
        assert_eq!(v["systemd"]["enabled"], json!(true));
        assert!(
            v["systemd"]["unit_path"]
                .as_str()
                .unwrap_or("")
                .ends_with("mg-asr.service")
        );

        // Model directory is the configured path in this child process.
        assert_eq!(
            v["model_dir"],
            json!(root.join("models").display().to_string())
        );
        return;
    }

    let temp = tempfile::Builder::new()
        .prefix("mg-asr-doctor-extended-")
        .tempdir_in("/tmp/opencode")
        .unwrap_or_else(|_| tempfile::tempdir().expect("temp dir"));
    write_doctor_fixture(temp.path(), true);

    for worker_present in [false, true] {
        let worker_path = temp.path().join("worker/mg-asr-fa-punct");
        let missing_worker = temp.path().join("worker/missing");
        let worker_arg = if worker_present {
            worker_path.as_path()
        } else {
            missing_worker.as_path()
        };
        let mut cmd = Command::new(std::env::current_exe().expect("current test exe"));
        cmd.args([
            "--exact",
            "standalone_doctor_reports_extended_capabilities_and_redaction",
            "--nocapture",
        ])
        .env(CHILD_ENV, "1")
        .env(ROOT_ENV, temp.path())
        .env(WORKER_ENV, if worker_present { "1" } else { "0" })
        .env("HOME", temp.path())
        .env("PATH", temp.path().join("bin"))
        .env("XDG_CONFIG_HOME", temp.path().join("xdg-config"))
        .env("XDG_STATE_HOME", temp.path().join("xdg-state"))
        .env("XDG_DATA_HOME", temp.path().join("xdg-data"))
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}", temp.path().join("no-bus.sock").display()),
        )
        .env("XDG_SESSION_TYPE", "wayland")
        .env("WAYLAND_DISPLAY", "wayland-test")
        .env_remove("DISPLAY")
        .env_remove("XDG_CURRENT_DESKTOP")
        .env_remove("DBUS_STARTER_ADDRESS")
        .env_remove("DBUS_STARTER_BUS_TYPE")
        .env("MG_ASR_MODEL_DIR", temp.path().join("models"))
        .env("MG_ASR_EN_PUNCT_DIR", temp.path().join("en-punctuation"))
        .env("MG_ASR_FA_PUNCT_DIR", temp.path().join("fa-punctuation"))
        .env("MG_ASR_FA_PUNCT_WORKER", worker_arg)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let output = cmd.output().expect("run extended doctor child");
        assert!(
            output.status.success(),
            "extended doctor child failed (worker_present={worker_present}):\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn standalone_doctor_headless_reports_missing_desktop_without_secrets() {
    const CHILD_ENV: &str = "MG_ASR_DOCTOR_HEADLESS_CHILD";

    if std::env::var_os(CHILD_ENV).is_some() {
        let raw = standalone_doctor_json(false);
        assert_no_secret_or_transcript(&raw);
        let v: Value = serde_json::from_str(&raw).expect("valid doctor JSON");
        assert_doctor_shape(&v);
        assert_eq!(v["dbus_running"], json!(false));
        assert_eq!(v["daemon"]["status"], json!("standalone"));
        assert_eq!(v["portal"]["available"], json!(false));
        assert_eq!(v["portal"]["status"], json!("headless"));
        assert_eq!(v["capabilities"]["display"], json!(false));
        assert_eq!(v["capabilities"]["clipboard"], json!(false));
        assert_eq!(v["capabilities"]["global_shortcuts"], json!(false));
        assert_eq!(v["capabilities"]["auto_paste"], json!(false));
        assert_eq!(v["capabilities"]["audio_capture"], json!(false));
        assert!(v["models"]["available"].is_boolean());
        assert!(v["models"]["asr_model_present"].is_boolean());
        assert!(v["models"]["vad_model_present"].is_boolean());
        assert_eq!(v["postproc"]["english_pack_available"], json!(false));
        assert_eq!(v["postproc"]["persian_pack_present"], json!(false));
        assert_eq!(v["autostart"]["installed"], json!(false));
        assert_eq!(v["systemd"]["unit_installed"], json!(false));
        assert_eq!(v["systemd"]["enabled"], json!(false));
        let warnings = v["warnings"]
            .as_array()
            .expect("warnings array")
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        assert!(warnings.contains("missing graphical display"), "{warnings}");
        assert!(
            warnings.contains("portal shortcuts unavailable; bind `mg-asr toggle` manually"),
            "{warnings}"
        );
        return;
    }

    let temp = tempfile::Builder::new()
        .prefix("mg-asr-doctor-headless-")
        .tempdir_in("/tmp/opencode")
        .unwrap_or_else(|_| tempfile::tempdir().expect("temp dir"));
    let output = Command::new(std::env::current_exe().expect("current test exe"))
        .args([
            "--exact",
            "standalone_doctor_headless_reports_missing_desktop_without_secrets",
            "--nocapture",
        ])
        .env(CHILD_ENV, "1")
        .env("HOME", temp.path())
        .env("PATH", temp.path().join("empty-bin"))
        .env("XDG_CONFIG_HOME", temp.path().join("xdg-config"))
        .env("XDG_STATE_HOME", temp.path().join("xdg-state"))
        .env("XDG_DATA_HOME", temp.path().join("xdg-data"))
        .env("MG_ASR_MODEL_DIR", temp.path().join("no-models"))
        .env("MG_ASR_EN_PUNCT_DIR", temp.path().join("no-en-punctuation"))
        .env("MG_ASR_FA_PUNCT_DIR", temp.path().join("no-fa-punctuation"))
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env_remove("DBUS_STARTER_ADDRESS")
        .env_remove("DBUS_STARTER_BUS_TYPE")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DISPLAY")
        .env_remove("XDG_SESSION_TYPE")
        .env_remove("XDG_CURRENT_DESKTOP")
        .env_remove("MG_ASR_FA_PUNCT_WORKER")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run headless doctor child");
    assert!(
        output.status.success(),
        "headless doctor child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

struct FakeShortcutHooks;

impl ShortcutHooks for FakeShortcutHooks {
    fn backend_name(&self) -> String {
        "portal".to_owned()
    }

    fn bindings(&self) -> Vec<Value> {
        vec![json!({
            "action": "toggle",
            "requested": "Ctrl+Alt+Space",
            "actual": "CTRL+ALT+SPACE (portal)",
            "backend": "portal"
        })]
    }

    fn available(&self) -> bool {
        true
    }
}

#[test]
fn daemon_service_doctor_reports_running_status_bindings_and_no_secrets() {
    let temp = tempfile::Builder::new()
        .prefix("mg-asr-doctor-service-")
        .tempdir_in("/tmp/opencode")
        .unwrap_or_else(|_| tempfile::tempdir().expect("temp dir"));
    let config_path = temp.path().join("xdg-config/mg-asr/config.toml");
    fs::create_dir_all(config_path.parent().unwrap()).unwrap();
    fs::write(
        &config_path,
        format!("version = 1\n[providers.test]\napi_key = \"{SECRET_SENTINEL}\"\n"),
    )
    .unwrap();

    let service = DaemonService::new(DaemonOptions {
        hidden: true,
        config_path: Some(config_path),
        shortcut_hooks: Some(std::sync::Arc::new(FakeShortcutHooks)),
        handle_signals: false,
        prewarm_runtime: false,
        register_host_app: false,
        enable_shortcuts: false,
        ..DaemonOptions::default()
    });
    let raw = service.doctor_json();
    assert_no_secret_or_transcript(&raw);
    let v: Value = serde_json::from_str(&raw).expect("doctor JSON");
    assert_doctor_shape(&v);
    assert_eq!(v["dbus_running"], json!(true));
    assert_eq!(v["daemon"]["running"], json!(true));
    assert_eq!(v["daemon"]["status"], json!("running"));
    assert_eq!(v["shortcut_bindings"][0]["action"], json!("toggle"));
    assert_eq!(
        v["shortcut_bindings"][0]["actual"],
        json!("CTRL+ALT+SPACE (portal)")
    );
    service.shutdown();
}
