//! `Doctor` capability report construction (all 14 required keys, plus `last_delivery`).
//!
//! Centralized from `service.rs` so both `DaemonService::doctor_json` (live daemon
//! state) and `standalone_doctor_json` (no daemon / no D-Bus) share one schema and
//! privacy policy: no transcript text, no secrets, and never a full environment dump.
//!
//! Required keys: `session_type`, `desktop`, `dbus_running`, `shortcut_backend`,
//! `shortcut_bindings`, `clipboard_backend`, `paste_backend`, `audio_server`,
//! `input_backend`, `model_dir`, `models`, `postproc`, `capabilities`, `warnings`.

use std::env;
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use mg_asr_core::{
    Config, DeliveryIntent, config_path, load_config_from, paths::resolve_model_dir,
};
use serde_json::{Value, json};

use crate::clipboard::{SystemClipboard, find_on_path};
use crate::delivery::{DeliveryStatusInfo, PasteCapability, probe_paste_capability};
use crate::service::{
    DefaultShortcutHooks, DeliveryHooks, ShortcutHooks, english_punct_dir, persian_punct_dir,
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
    let model_dir = resolve_model_dir();
    let models_available = model_dir.is_some();
    let english_pack_available = english_punct_dir().is_some();
    // `persian_punct_dir` also requires the worker binary; loading is lazy.
    let persian_pack_available = persian_punct_dir().is_some();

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
        warnings.push("global shortcuts backend is unavailable or not initialized".to_owned());
    }
    if !models_available {
        warnings.push(
            "ASR model files (en-fa.tzf, silero_vad.onnx) were not found in model search paths"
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
        "model_dir": model_dir.as_ref().map(|p| p.display().to_string()),
        "models": {
            "available": models_available,
            "engine_loaded": ctx.engine_loaded,
        },
        "postproc": {
            "enabled": ctx.config.postproc.enabled,
            "normalize": ctx.config.postproc.normalize,
            "english_punctuation": ctx.config.postproc.english_punctuation,
            "persian_punctuation": ctx.config.postproc.persian_punctuation,
            "english_pack_available": english_pack_available,
            "english_loaded": ctx.english_loaded,
            "persian_pack_available": persian_pack_available,
            "persian_loaded": ctx.persian_loaded,
        },
        "capabilities": {
            "dbus": ctx.dbus_running,
            "display": has_display,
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
    let shortcut_hooks = DefaultShortcutHooks;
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
