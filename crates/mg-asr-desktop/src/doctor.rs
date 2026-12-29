//! `Doctor` capability report construction (all 14 required keys, plus
//! `last_delivery`, `portal`, `daemon`, `autostart`, and `systemd`).
//!
//! Centralized from `service.rs` so both `DaemonService::doctor_json` (live daemon
//! state) and `standalone_doctor_json` (no daemon / no D-Bus) share one schema and
//! privacy policy: no transcript text, no secrets (API keys or restore tokens),
//! and never a full environment dump.
//!
//! Required keys: `session_type`, `desktop`, `dbus_running`, `shortcut_backend`,
//! `shortcut_bindings`, `clipboard_backend`, `paste_backend`, `audio_server`,
//! `input_backend`, `model_dir`, `models`, `postproc`, `capabilities`, `warnings`.

use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use mg_asr_core::paths::{MODEL_ASR_FILE, MODEL_VAD_FILE};
use mg_asr_core::{
    Config, DeliveryIntent, config_path, load_config_from, paths::resolve_model_dir,
};
use serde_json::{Value, json};

use crate::clipboard::{SystemClipboard, find_on_path};
use crate::delivery::{DeliveryStatusInfo, PasteCapability, probe_paste_capability};
use crate::service::{
    DefaultShortcutHooks, DeliveryHooks, ShortcutHooks, english_punct_dir, persian_pack_dir,
    persian_punct_dir, persian_worker_available,
};

/// The 14 required `Doctor` JSON keys (per plan Task 3.5 / Task 3.2).
pub const REQUIRED_DOCTOR_KEYS: [&str; 14] = [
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

const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PROBE_TIMEOUT: Duration = Duration::from_millis(300);
/// At most one detached portal probe may be in flight; if a pathological bus
/// hangs the blocking connection setup past our timeout, repeated Doctor calls
/// report timeout instead of accumulating leaked threads.
static PORTAL_PROBE_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

fn non_empty_env(key: &str) -> Option<String> {
    env::var(key)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

/// Lightweight `DeliveryHooks` for `standalone_doctor_json` that reports static
/// session paste capability without spawning workers or touching portals.
struct StaticPasteHooks {
    capability: PasteCapability,
}

impl DeliveryHooks for StaticPasteHooks {
    fn on_finished(&self, _text: &str, _intent: DeliveryIntent) {}

    fn paste_backend_name(&self) -> String {
        self.capability.backend_name.clone()
    }

    fn paste_available(&self) -> bool {
        self.capability.available
    }
}

fn probe_audio_server() -> String {
    if find_on_path("pactl").is_none() {
        return "unavailable".to_owned();
    }
    let mut child = match Command::new("pactl")
        .arg("info")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return "unavailable".to_owned(),
    };
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return "unavailable".to_owned();
                }
                let mut text = String::new();
                if let Some(mut out) = child.stdout.take() {
                    let _ = (&mut out).take(16 * 1024).read_to_string(&mut text);
                }
                let lower = text.to_lowercase();
                if lower.contains("pipewire") {
                    return "pipewire".to_owned();
                }
                if lower.contains("pulse") {
                    return "pulseaudio".to_owned();
                }
                return "unknown".to_owned();
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return "timeout".to_owned();
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return "unavailable".to_owned(),
        }
    }
}

fn detect_input_backend() -> String {
    let pw = find_on_path("pw-record").is_some() && find_on_path("pactl").is_some();
    if pw {
        return "pw-record".to_owned();
    }
    if find_on_path("parecord").is_some() {
        return "parecord".to_owned();
    }
    "unavailable".to_owned()
}

/// Probe whether the XDG desktop portal service is reachable/activatable on the
/// session bus. Uses only bounded DBus-daemon queries (never opens a portal
/// session or triggers a portal prompt) and never spawns anything headless.
fn probe_portal(has_display: bool) -> (&'static str, bool) {
    if !has_display {
        return ("headless", false);
    }
    if PORTAL_PROBE_IN_FLIGHT
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return ("timeout", false);
    }
    // Run the bounded DBus-daemon query on a dedicated thread so `Doctor` never
    // panics or blocks if called from inside the daemon's Tokio runtime or a
    // misbehaving bus connection hangs during handshake.
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("mg-asr-doctor-portal".to_owned())
        .spawn(move || {
            let result = probe_portal_blocking();
            PORTAL_PROBE_IN_FLIGHT.store(false, Ordering::SeqCst);
            let _ = tx.send(result);
        });
    if spawned.is_err() {
        PORTAL_PROBE_IN_FLIGHT.store(false, Ordering::SeqCst);
        return ("unavailable", false);
    }
    rx.recv_timeout(PORTAL_PROBE_TIMEOUT + Duration::from_millis(400))
        .unwrap_or(("timeout", false))
}

fn probe_portal_blocking() -> (&'static str, bool) {
    let builder = match zbus::blocking::connection::Builder::session() {
        Ok(builder) => builder.method_timeout(PORTAL_PROBE_TIMEOUT),
        Err(_) => return ("unavailable", false),
    };
    let conn = match builder.build() {
        Ok(conn) => conn,
        Err(_) => return ("unavailable", false),
    };
    let proxy = match zbus::blocking::Proxy::new(
        &conn,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    ) {
        Ok(proxy) => proxy,
        Err(_) => return ("unavailable", false),
    };
    match proxy.call::<_, _, bool>("NameHasOwner", &(PORTAL_DEST,)) {
        Ok(true) => ("running", true),
        Ok(false) => {
            let activatable = proxy
                .call::<_, _, Vec<String>>("ListActivatableNames", &())
                .ok()
                .is_some_and(|names| names.iter().any(|name| name == PORTAL_DEST));
            if activatable {
                ("activatable", true)
            } else {
                ("unavailable", false)
            }
        }
        Err(_) => ("unavailable", false),
    }
}

fn xdg_config_base() -> Option<PathBuf> {
    non_empty_env("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| non_empty_env("HOME").map(|home| PathBuf::from(home).join(".config")))
}

fn first_existing_file(paths: &[PathBuf]) -> Option<PathBuf> {
    paths.iter().find(|path| path.is_file()).cloned()
}

fn probe_autostart() -> (bool, Option<String>) {
    let mut paths = Vec::new();
    if let Some(config_home) = xdg_config_base() {
        paths.push(config_home.join("autostart/mg-asr-daemon.desktop"));
    }
    paths.push(PathBuf::from("/etc/xdg/autostart/mg-asr-daemon.desktop"));
    match first_existing_file(&paths) {
        Some(path) => (true, Some(path.display().to_string())),
        None => (false, None),
    }
}

fn probe_systemd() -> (bool, Option<String>, bool) {
    let mut unit_paths = Vec::new();
    let mut wants_paths = Vec::new();
    if let Some(config_home) = xdg_config_base() {
        unit_paths.push(config_home.join("systemd/user/mg-asr.service"));
        wants_paths
            .push(config_home.join("systemd/user/graphical-session.target.wants/mg-asr.service"));
        wants_paths.push(config_home.join("systemd/user/default.target.wants/mg-asr.service"));
    }
    unit_paths.push(PathBuf::from("/usr/lib/systemd/user/mg-asr.service"));
    unit_paths.push(PathBuf::from("/etc/systemd/user/mg-asr.service"));
    wants_paths.push(PathBuf::from(
        "/etc/systemd/user/graphical-session.target.wants/mg-asr.service",
    ));
    wants_paths.push(PathBuf::from(
        "/etc/systemd/user/default.target.wants/mg-asr.service",
    ));

    let unit = first_existing_file(&unit_paths);
    let enabled = wants_paths
        .iter()
        .any(|path| fs::symlink_metadata(path).is_ok());
    (
        unit.is_some(),
        unit.map(|path| path.display().to_string()),
        enabled,
    )
}

fn model_file_present(model_dir: Option<&Path>, file: &str) -> bool {
    model_dir.is_some_and(|dir| dir.join(file).is_file())
}

pub(crate) struct DoctorContext<'a> {
    pub(crate) config: Config,
    pub(crate) clipboard_backend: String,
    pub(crate) clipboard_available: bool,
    pub(crate) shortcut_hooks: &'a dyn ShortcutHooks,
    pub(crate) delivery_hooks: &'a dyn DeliveryHooks,
    pub(crate) last_delivery: Option<DeliveryStatusInfo>,
    pub(crate) english_loaded: bool,
    /// The optional Persian punctuator resource was constructed after pack
    /// validation. The ONNX worker process itself starts lazily on first use.
    pub(crate) persian_loaded: bool,
    pub(crate) engine_loaded: bool,
    pub(crate) dbus_running: bool,
}

pub(crate) fn build_doctor_json(ctx: &DoctorContext<'_>) -> String {
    let session_type = non_empty_env("XDG_SESSION_TYPE");
    let desktop = non_empty_env("XDG_CURRENT_DESKTOP");
    let has_display =
        non_empty_env("WAYLAND_DISPLAY").is_some() || non_empty_env("DISPLAY").is_some();

    let clipboard_usable = has_display && ctx.clipboard_available;
    let clipboard_backend = if clipboard_usable {
        ctx.clipboard_backend.clone()
    } else {
        "unavailable".to_owned()
    };
    let shortcut_usable = has_display && ctx.shortcut_hooks.available();
    let paste_usable = has_display && ctx.delivery_hooks.paste_available();
    let input_backend = detect_input_backend();
    let audio_server = probe_audio_server();
    let (portal_status, portal_available) = probe_portal(has_display);
    let (autostart_installed, autostart_path) = probe_autostart();
    let (systemd_unit_installed, systemd_unit_path, systemd_enabled) = probe_systemd();
    let model_dir = resolve_model_dir();
    let models_available = model_dir.is_some();
    let asr_model_present = model_file_present(model_dir.as_deref(), MODEL_ASR_FILE);
    let vad_model_present = model_file_present(model_dir.as_deref(), MODEL_VAD_FILE);
    let english_pack_available = english_punct_dir().is_some();
    let persian_pack_present = persian_pack_dir().is_some();
    let persian_worker_available = persian_worker_available();
    // `persian_punct_dir` requires both the pack layout and the worker binary;
    // loading remains lazy (no model hash, no worker spawn).
    let persian_pack_available =
        persian_pack_present && persian_worker_available && persian_punct_dir().is_some();

    let mut warnings: Vec<String> = Vec::new();
    if !has_display {
        warnings.push(
            "missing graphical display (WAYLAND_DISPLAY and DISPLAY are unset): desktop capabilities (global shortcuts, clipboard, auto-paste) are missing and unavailable"
                .to_owned(),
        );
    }
    let session_type_valid = session_type
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("wayland") || s.eq_ignore_ascii_case("x11"));
    if !session_type_valid {
        warnings.push(
            "session_type is unset or not wayland/x11: desktop clipboard/shortcut capabilities may be missing"
                .to_owned(),
        );
    }
    if !clipboard_usable {
        warnings.push(
            "clipboard delivery helper is unavailable for this session (CopyLast and automatic copy report unavailable)"
                .to_owned(),
        );
    }
    if !shortcut_usable {
        warnings.push("portal shortcuts unavailable; bind `mg-asr toggle` manually".to_owned());
    }
    if input_backend == "unavailable" || audio_server == "unavailable" {
        warnings.push(
            "audio server capture tools are unavailable (need pactl plus pw-record or parecord): microphone and system audio capture are unavailable"
                .to_owned(),
        );
    }
    if !models_available {
        warnings.push(
            "ASR model files (en-fa.tzf, silero_vad.onnx) were not found in model search paths"
                .to_owned(),
        );
    }
    if ctx.config.postproc.enabled
        && ctx.config.postproc.english_punctuation
        && !english_pack_available
    {
        warnings.push(
            "English punctuation is enabled, but the English punctuation pack is unavailable; normalized text is retained"
                .to_owned(),
        );
    }
    if persian_pack_present && !persian_worker_available {
        warnings.push(
            "Persian punctuation pack files were found, but the isolated mg-asr-fa-punct worker binary is unavailable; Persian punctuation is disabled"
                .to_owned(),
        );
    }
    if ctx.config.postproc.persian_punctuation && !persian_pack_available {
        warnings.push(
            "Persian punctuation is enabled, but the optional Persian punctuation pack is unavailable; Persian punctuation is skipped"
                .to_owned(),
        );
    }
    if ctx.config.delivery.auto_paste && !paste_usable {
        warnings.push(
            "auto_paste is enabled, but auto-paste backend is unavailable in this session; delivery falls back to clipboard for manual Ctrl+V"
                .to_owned(),
        );
    }
    if let Some(last) = &ctx.last_delivery {
        match last.outcome {
            "copied_paste_failed" => warnings.push(
                "last auto-paste failed; text remains on the clipboard for manual Ctrl+V"
                    .to_owned(),
            ),
            "copy_failed" => warnings.push(
                "last clipboard copy failed; use explicit Copy/Export in mg-asr TUI".to_owned(),
            ),
            _ => {}
        }
    }
    for w in ctx.shortcut_hooks.warnings() {
        if !w.trim().is_empty() && !warnings.contains(&w) {
            warnings.push(w);
        }
    }

    let value = json!({
        "session_type": session_type,
        "desktop": desktop,
        "dbus_running": ctx.dbus_running,
        "daemon": {
            "running": ctx.dbus_running,
            "status": if ctx.dbus_running { "running" } else { "standalone" },
        },
        "portal": {
            "available": portal_available,
            "status": portal_status,
        },
        "shortcut_backend": if has_display {
            ctx.shortcut_hooks.backend_name()
        } else {
            "unavailable".to_owned()
        },
        "shortcut_bindings": ctx.shortcut_hooks.bindings(),
        "clipboard_backend": clipboard_backend,
        "paste_backend": ctx.delivery_hooks.paste_backend_name(),
        "last_delivery": ctx.last_delivery,
        "audio_server": audio_server,
        "input_backend": input_backend,
        "autostart": {
            "installed": autostart_installed,
            "path": autostart_path,
        },
        "systemd": {
            "unit_installed": systemd_unit_installed,
            "unit_path": systemd_unit_path,
            "enabled": systemd_enabled,
        },
        "model_dir": model_dir.as_ref().map(|p| p.display().to_string()),
        "models": {
            "available": models_available,
            "engine_loaded": ctx.engine_loaded,
            "asr_model_present": asr_model_present,
            "vad_model_present": vad_model_present,
        },
        "postproc": {
            "enabled": ctx.config.postproc.enabled,
            "normalize": ctx.config.postproc.normalize,
            "english_punctuation": ctx.config.postproc.english_punctuation,
            "persian_punctuation": ctx.config.postproc.persian_punctuation,
            "english_pack_available": english_pack_available,
            "english_loaded": ctx.english_loaded,
            "persian_pack_present": persian_pack_present,
            "persian_worker_available": persian_worker_available,
            "persian_pack_available": persian_pack_available,
            "persian_loaded": ctx.persian_loaded,
            "persian_worker_lazy": true,
        },
        "capabilities": {
            "dbus": ctx.dbus_running,
            "daemon": ctx.dbus_running,
            "display": has_display,
            "portal": portal_available,
            "clipboard": clipboard_usable,
            "global_shortcuts": shortcut_usable,
            "shortcuts": shortcut_usable,
            "paste": paste_usable,
            "auto_paste": paste_usable,
            "audio_capture": input_backend != "unavailable",
            "models": models_available,
            "postproc_english": english_pack_available,
            "postproc_persian": persian_pack_available,
        },
        "warnings": warnings,
    });
    value.to_string()
}

/// Local `Doctor` report for `mg-asr doctor` when no running daemon answers on D-Bus.
/// Never loads models, spawns capture, or touches portals. Uses only explicit
/// non-secret environment keys (never dumps the full environment).
pub fn standalone_doctor_json(dbus_running: bool) -> String {
    let config = load_config_from(&config_path())
        .map(|(c, _)| c)
        .unwrap_or_default();
    let (clipboard_backend, clipboard_available) = match SystemClipboard::detect() {
        Ok(sys) => (sys.backend().tool_name().to_owned(), true),
        Err(_) => ("unavailable".to_owned(), false),
    };
    let shortcut_hooks = DefaultShortcutHooks::new(&config.shortcuts);
    let delivery_hooks = StaticPasteHooks {
        capability: probe_paste_capability(),
    };
    build_doctor_json(&DoctorContext {
        config,
        clipboard_backend,
        clipboard_available,
        shortcut_hooks: &shortcut_hooks,
        delivery_hooks: &delivery_hooks,
        last_delivery: None,
        english_loaded: false,
        persian_loaded: false,
        engine_loaded: false,
        dbus_running,
    })
}

/// Value form of [`standalone_doctor_json`] for callers composing JSON output.
pub fn standalone_doctor_value(dbus_running: bool) -> Value {
    serde_json::from_str(&standalone_doctor_json(dbus_running))
        .unwrap_or_else(|_| json!({ "dbus_running": dbus_running }))
}
