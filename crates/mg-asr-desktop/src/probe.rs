//! Shared, desktop-independent-safe helpers for the Phase 0 desktop capability probes.
//!
//! All functions here avoid panicking on external failures. Restore tokens are
//! treated as sensitive capability credentials: they are never logged, serialized
//! into probe JSON reports, or formatted by `Debug`, and are stored with mode
//! `0600` inside a `0700` state directory via atomic rename.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ashpd::AppID;
use ashpd::desktop::PersistMode;
use ashpd::desktop::ResponseError;
use ashpd::desktop::Session;
use ashpd::desktop::SessionPortal;
use ashpd::desktop::remote_desktop::{DeviceType, KeyState, RemoteDesktop};
use ashpd::{PortalError, enumflags2::BitFlags};
use serde::Serialize;

/// Portal/D-Bus application ID for mg-asr (must match the `.desktop` basename).
pub const APP_ID: &str = "org.mgasr.MgAsr";

/// Persistent restore mode (`persist_mode=2`, until explicitly revoked).
pub const PERSIST_MODE: PersistMode = PersistMode::ExplicitlyRevoked;

/// Maximum accepted restore token size in bytes (guards against huge files).
pub const MAX_TOKEN_BYTES: u64 = 4096;

/// RemoteDesktop `DeviceType::Keyboard` flag (keyboard-only session).
pub fn keyboard_only_devices() -> BitFlags<DeviceType> {
    BitFlags::from(DeviceType::Keyboard)
}

/// GlobalShortcuts action IDs requested together in a single `BindShortcuts`.
pub const SHORTCUT_ACTION_IDS: [&str; 3] = ["toggle", "toggle-en", "toggle-fa"];

/// Preferred triggers (hints only; portal-returned triggers are authoritative).
pub const PREFERRED_TRIGGERS: [&str; 3] = ["CTRL+ALT+SPACE", "CTRL+ALT+E", "CTRL+ALT+P"];

/// Human-readable descriptions for the three GlobalShortcuts actions.
pub const SHORTCUT_DESCRIPTIONS: [&str; 3] = [
    "Toggle mg-asr dictation",
    "Start or stop English dictation",
    "Start or stop Persian dictation",
];

// X11 keysyms (used by `NotifyKeyboardKeysym`).
const XK_CONTROL_L: i32 = 0xFFE3;
const XK_V: i32 = 0x0076;
// Linux evdev keycodes (used by `NotifyKeyboardKeycode`): KEY_LEFTCTRL=29, KEY_V=47.
const KEY_LEFTCTRL: i32 = 29;
const KEY_V: i32 = 47;

/// Ordered Ctrl+V press/release events using `NotifyKeyboardKeysym` values.
pub const fn ctrl_v_keysym_sequence() -> [(i32, KeyState); 4] {
    [
        (XK_CONTROL_L, KeyState::Pressed),
        (XK_V, KeyState::Pressed),
        (XK_V, KeyState::Released),
        (XK_CONTROL_L, KeyState::Released),
    ]
}

/// Ordered Ctrl+V press/release events using Linux evdev `NotifyKeyboardKeycode` values.
pub const fn ctrl_v_keycode_sequence() -> [(i32, KeyState); 4] {
    [
        (KEY_LEFTCTRL, KeyState::Pressed),
        (KEY_V, KeyState::Pressed),
        (KEY_V, KeyState::Released),
        (KEY_LEFTCTRL, KeyState::Released),
    ]
}

/// Environment facts recorded in each probe report (never dumps full env).
#[derive(Debug, Clone, Serialize)]
pub struct EnvSnapshot {
    pub xdg_current_desktop: Option<String>,
    pub xdg_session_type: Option<String>,
    pub wayland_display: Option<String>,
    pub display: Option<String>,
    pub dbus_session_bus_address_set: bool,
    pub desktop_file_present: bool,
    pub desktop_file_paths_found: Vec<String>,
}

impl EnvSnapshot {
    pub fn capture() -> Self {
        let mut found = Vec::new();
        for dir in desktop_data_dirs() {
            let path = dir.join("applications").join(format!("{APP_ID}.desktop"));
            if path.is_file() {
                found.push(path.display().to_string());
            }
        }
        Self {
            xdg_current_desktop: non_empty_env("XDG_CURRENT_DESKTOP"),
            xdg_session_type: non_empty_env("XDG_SESSION_TYPE"),
            wayland_display: non_empty_env("WAYLAND_DISPLAY"),
            display: non_empty_env("DISPLAY"),
            dbus_session_bus_address_set: non_empty_env("DBUS_SESSION_BUS_ADDRESS").is_some(),
            desktop_file_present: !found.is_empty(),
            desktop_file_paths_found: found,
        }
    }
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

fn desktop_data_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(xdg_data) = non_empty_env("XDG_DATA_HOME").map(PathBuf::from) {
        dirs.push(xdg_data);
    } else if let Some(home) = non_empty_env("HOME").map(PathBuf::from) {
        dirs.push(home.join(".local/share"));
    }
    if let Some(dirs_env) = non_empty_env("XDG_DATA_DIRS") {
        for d in dirs_env.split(':').filter(|s| !s.is_empty()) {
            dirs.push(PathBuf::from(d));
        }
    } else {
        dirs.push(PathBuf::from("/usr/local/share"));
        dirs.push(PathBuf::from("/usr/share"));
    }
    dirs
}

/// Current wall-clock time in milliseconds since the Unix epoch.
pub fn unix_timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Serialize a portal `Session` to its D-Bus object path string.
///
/// `Session::path` is crate-private in ashpd 0.12.3, but `Session` implements
/// `Serialize` with signature `o` (a JSON string under `serde_json`).
pub fn session_object_path<T: SessionPortal>(session: &Session<'_, T>) -> Option<String> {
    serde_json::to_value(session)
        .ok()?
        .as_str()
        .map(ToOwned::to_owned)
}

/// Register host app ID `org.mgasr.MgAsr` on ashpd's shared session-bus connection.
///
/// Must be called before constructing any ashpd portal proxy or calling any
/// portal method so `org.freedesktop.host.portal.Registry` sees this connection
/// registered with `org.mgasr.MgAsr`.
pub async fn register_host_app_id(timeout_dur: Duration) -> Result<(), (&'static str, String)> {
    let app_id =
        AppID::try_from(APP_ID).map_err(|e| ("error", format!("invalid app id {APP_ID}: {e}")))?;
    match tokio::time::timeout(timeout_dur, ashpd::register_host_app(app_id)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err((classify_ashpd_error(&e), e.to_string())),
        Err(_) => Err((
            "timeout",
            format!(
                "timed out after {}s registering host app {APP_ID} via org.freedesktop.host.portal.Registry",
                timeout_dur.as_secs()
            ),
        )),
    }
}

/// Read the `version` u32 property of a portal proxy's interface.
///
/// Returns `None` if the property cannot be read within `timeout_dur` rather than
/// guessing a version, so probes never misdiagnose a transient read failure.
pub async fn portal_interface_version(
    proxy: &zbus::Proxy<'_>,
    timeout_dur: Duration,
) -> Option<u32> {
    match tokio::time::timeout(timeout_dur, proxy.get_property::<u32>("version")).await {
        Ok(Ok(v)) => Some(v),
        _ => None,
    }
}

/// Close a portal session with a bounded timeout so dialogs never linger.
pub async fn close_session_best_effort<T: SessionPortal>(
    session: &Session<'_, T>,
    timeout_dur: Duration,
) -> bool {
    matches!(
        tokio::time::timeout(timeout_dur, session.close()).await,
        Ok(Ok(()))
    )
}

/// Classify an `ashpd::Error` into a short, stable status string for probe reports.
pub fn classify_ashpd_error(err: &ashpd::Error) -> &'static str {
    match err {
        ashpd::Error::Response(ResponseError::Cancelled)
        | ashpd::Error::Portal(PortalError::Cancelled(_))
        | ashpd::Error::Portal(PortalError::NotAllowed(_)) => "denied_or_cancelled",
        ashpd::Error::RequiresVersion(_, _) | ashpd::Error::PortalNotFound(_) => "unsupported",
        ashpd::Error::Zbus(zbus::Error::InterfaceNotFound) => "unsupported",
        ashpd::Error::Zbus(zbus::Error::InputOutput(_))
        | ashpd::Error::Zbus(zbus::Error::Handshake(_))
        | ashpd::Error::Zbus(zbus::Error::Address(_)) => "portal_unavailable",
        ashpd::Error::Zbus(zbus::Error::MethodError(name, _, _)) => match name.as_str() {
            "org.freedesktop.DBus.Error.UnknownInterface"
            | "org.freedesktop.DBus.Error.UnknownMethod"
            | "org.freedesktop.DBus.Error.UnknownObject"
            | "org.freedesktop.DBus.Error.NotSupported" => "unsupported",
            "org.freedesktop.DBus.Error.ServiceUnknown"
            | "org.freedesktop.DBus.Error.NameHasNoOwner"
            | "org.freedesktop.DBus.Error.NoReply"
            | "org.freedesktop.DBus.Error.NoServer" => "portal_unavailable",
            "org.freedesktop.DBus.Error.AccessDenied"
            | "org.freedesktop.portal.Error.NotAllowed"
            | "org.freedesktop.portal.Error.Cancelled" => "denied_or_cancelled",
            "org.freedesktop.DBus.Error.TimedOut" | "org.freedesktop.DBus.Error.Timeout" => {
                "timeout"
            }
            _ => "portal_error",
        },
        ashpd::Error::Zbus(zbus::Error::FDO(fdo_err)) => match fdo_err.as_ref() {
            zbus::fdo::Error::UnknownInterface(_)
            | zbus::fdo::Error::UnknownMethod(_)
            | zbus::fdo::Error::UnknownObject(_)
            | zbus::fdo::Error::NotSupported(_) => "unsupported",
            zbus::fdo::Error::ServiceUnknown(_)
            | zbus::fdo::Error::NameHasNoOwner(_)
            | zbus::fdo::Error::NoServer(_) => "portal_unavailable",
            zbus::fdo::Error::AccessDenied(_) | zbus::fdo::Error::AuthFailed(_) => {
                "denied_or_cancelled"
            }
            zbus::fdo::Error::TimedOut(_)
            | zbus::fdo::Error::Timeout(_)
            | zbus::fdo::Error::NoReply(_) => "timeout",
            _ => "portal_error",
        },
        _ => "portal_error",
    }
}

/// A sensitive RemoteDesktop restore token whose `Debug` output is redacted.
#[derive(Clone, PartialEq, Eq)]
pub struct RestoreToken(String);

impl RestoreToken {
    /// Wrap a non-empty token string with no control characters, rejecting junk.
    pub fn new(s: &str) -> Option<Self> {
        if valid_token_text(s) {
            Some(Self(s.to_owned()))
        } else {
            None
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for RestoreToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RestoreToken(<redacted>)")
    }
}

impl AsRef<str> for RestoreToken {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

fn valid_token_text(s: &str) -> bool {
    !s.is_empty() && s.len() <= MAX_TOKEN_BYTES as usize && !s.chars().any(char::is_control)
}

/// Outcome of reading a stored restore token from disk.
#[derive(Debug)]
pub enum TokenLoadOutcome {
    Loaded(RestoreToken),
    Missing,
    /// Token content was unusable (empty, control chars, oversized, symlink);
    /// caller must do at most one fresh consent flow and never loop prompts.
    InvalidIgnored(&'static str),
}

/// Resolve the default token file path from XDG state home (or HOME fallback).
pub fn default_token_path_from(
    state_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<PathBuf> {
    let base = match state_home.filter(|s| !s.is_empty()) {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from(home.filter(|s| !s.is_empty())?).join(".local/state"),
    };
    Some(base.join("mg-asr").join("remote-desktop-restore-token"))
}

/// Resolve the default token file path for this process environment.
pub fn default_token_path() -> Option<PathBuf> {
    default_token_path_from(
        std::env::var_os("XDG_STATE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

/// Load a restore token without following symlinks or reading huge files.
pub fn load_restore_token(path: &Path) -> io::Result<TokenLoadOutcome> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(TokenLoadOutcome::Missing),
        Err(e) => return Err(e),
    };
    if meta.file_type().is_symlink() {
        return Ok(TokenLoadOutcome::InvalidIgnored("token path is a symlink"));
    }
    if !meta.is_file() {
        return Ok(TokenLoadOutcome::InvalidIgnored(
            "token path is not a regular file",
        ));
    }

    let file = File::open(path)?;
    let mut buf = Vec::new();
    file.take(MAX_TOKEN_BYTES + 1).read_to_end(&mut buf)?;
    let raw = match String::from_utf8(buf) {
        Ok(s) => s,
        Err(_) => return Ok(TokenLoadOutcome::InvalidIgnored("token is not valid UTF-8")),
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Ok(TokenLoadOutcome::InvalidIgnored(
            "token is empty or contains control characters",
        ));
    }
    match RestoreToken::new(trimmed) {
        Some(tok) => Ok(TokenLoadOutcome::Loaded(tok)),
        None => Ok(TokenLoadOutcome::InvalidIgnored(
            "token exceeds maximum size",
        )),
    }
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Atomically persist `token` at `path` with file mode `0600` and directory `0700`.
///
/// Writes a fresh temp file in the same directory, fsyncs it, and renames it over
/// `path`, then sets mode `0600` and reads back the resulting permission bits.
/// Use [`verify_saved_token`] for full mode + content read-back verification.
pub fn save_restore_token(path: &Path, token: &RestoreToken) -> io::Result<u32> {
    if !valid_token_text(token.as_str()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to save empty, oversized, or control-containing token",
        ));
    }
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("token path {} has no parent directory", path.display()),
        )
    })?;
    let dir_existed = parent.is_dir();
    let is_mg_asr_dir = parent.file_name() == Some(OsStr::new("mg-asr"));
    if !dir_existed {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(parent)?;
    }
    if !dir_existed || is_mg_asr_dir {
        // Only chmod directories we just created or our own `mg-asr` state dir;
        // never chmod an existing custom shared parent such as `/tmp`.
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }

    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("restore-token");
    let tmp_name = format!(
        ".{file_name}.tmp.{}.{}.{}",
        std::process::id(),
        unix_timestamp_ms(),
        seq
    );
    let tmp_path = parent.join(tmp_name);

    let write_result = (|| -> io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp_path)?;
        f.set_permissions(fs::Permissions::from_mode(0o600))?;
        f.write_all(token.as_str().as_bytes())?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp_path, path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        // Persist the directory entry so an abrupt power loss cannot resurrect the
        // pre-rotation token or lose the rename.
        if let Ok(dir_file) = File::open(parent) {
            let _ = dir_file.sync_all();
        }
        Ok(())
    })();

    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    let mode = fs::metadata(path)?.permissions().mode() & 0o777;
    Ok(mode)
}

/// Verify a token file was written correctly: mode `0600` and exact read-back match.
pub fn verify_saved_token(path: &Path, expected: &RestoreToken, mode: u32) -> bool {
    if mode != 0o600 {
        return false;
    }
    matches!(load_restore_token(path), Ok(TokenLoadOutcome::Loaded(t)) if &t == expected)
}

/// Send Ctrl+V once over a started keyboard-only RemoteDesktop session.
///
/// Tries `NotifyKeyboardKeysym` first (plan preference), and falls back once to
/// `NotifyKeyboardKeycode` (Linux evdev codes 29/47) if keysym injection is
/// rejected. On partial failure, best-effort releases LeftCtrl so the physical
/// keyboard modifier state cannot remain stuck. Returns `"keysym"` or `"keycode"`.
pub async fn send_ctrl_v<'a>(
    rd: &RemoteDesktop<'a>,
    session: &Session<'a, RemoteDesktop<'a>>,
    call_timeout: Duration,
) -> Result<&'static str, String> {
    let keysym_err =
        match run_keyseq_keysym(rd, session, &ctrl_v_keysym_sequence(), call_timeout).await {
            Ok(()) => return Ok("keysym"),
            Err(e) => e,
        };
    // Ensure any pressed modifier is released before trying the fallback path.
    let _ = timeout_call(
        rd.notify_keyboard_keysym(session, XK_CONTROL_L, KeyState::Released),
        Duration::from_secs(3),
    )
    .await;

    let keycode_err =
        match run_keyseq_keycode(rd, session, &ctrl_v_keycode_sequence(), call_timeout).await {
            Ok(()) => return Ok("keycode"),
            Err(e) => e,
        };
    let _ = timeout_call(
        rd.notify_keyboard_keycode(session, KEY_LEFTCTRL, KeyState::Released),
        Duration::from_secs(3),
    )
    .await;

    Err(format!(
        "NotifyKeyboardKeysym failed ({keysym_err}); fallback NotifyKeyboardKeycode also failed ({keycode_err})"
    ))
}

async fn run_keyseq_keysym<'a>(
    rd: &RemoteDesktop<'a>,
    session: &Session<'a, RemoteDesktop<'a>>,
    seq: &[(i32, KeyState)],
    call_timeout: Duration,
) -> Result<(), String> {
    for (keysym, state) in seq {
        let op = rd.notify_keyboard_keysym(session, *keysym, *state);
        timeout_call(op, call_timeout)
            .await
            .map_err(|e| format!("NotifyKeyboardKeysym(keysym={keysym}) failed: {e}"))?;
    }
    Ok(())
}

async fn run_keyseq_keycode<'a>(
    rd: &RemoteDesktop<'a>,
    session: &Session<'a, RemoteDesktop<'a>>,
    seq: &[(i32, KeyState)],
    call_timeout: Duration,
) -> Result<(), String> {
    for (keycode, state) in seq {
        let op = rd.notify_keyboard_keycode(session, *keycode, *state);
        timeout_call(op, call_timeout)
            .await
            .map_err(|e| format!("NotifyKeyboardKeycode(keycode={keycode}) failed: {e}"))?;
    }
    Ok(())
}

async fn timeout_call<F>(fut: F, dur: Duration) -> Result<(), String>
where
    F: std::future::Future<Output = ashpd::Result<()>>,
{
    match tokio::time::timeout(dur, fut).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(format!("{} ({e})", classify_ashpd_error(&e))),
        Err(_) => Err(format!("timed out after {}s", dur.as_secs())),
    }
}

/// Write a single compact JSON report line to stdout, then exit with `code`.
pub fn emit_report_and_exit<T: Serialize>(report: &T, pass: bool) -> ! {
    match serde_json::to_string(report) {
        Ok(line) => println!("{line}"),
        Err(e) => eprintln!("failed to serialize probe JSON report: {e}"),
    }
    let _ = std::io::stdout().flush();
    if pass {
        std::process::exit(0);
    } else {
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    fn test_dir(name: &str) -> PathBuf {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "mg-asr-probe-test-{name}-{}-{seq}",
            std::process::id()
        ))
    }

    #[test]
    fn shortcut_actions_match_contract() {
        assert_eq!(SHORTCUT_ACTION_IDS, ["toggle", "toggle-en", "toggle-fa"]);
        assert_eq!(PREFERRED_TRIGGERS.len(), 3);
        assert_eq!(SHORTCUT_DESCRIPTIONS.len(), 3);
        assert_eq!(APP_ID, "org.mgasr.MgAsr");
    }

    #[test]
    fn persist_mode_is_two() {
        assert_eq!(PERSIST_MODE as u32, 2);
        assert_eq!(
            keyboard_only_devices(),
            BitFlags::from(ashpd::desktop::remote_desktop::DeviceType::Keyboard)
        );
        assert!(
            keyboard_only_devices().contains(ashpd::desktop::remote_desktop::DeviceType::Keyboard)
        );
    }

    #[test]
    fn ctrl_v_sequences_press_and_release_exactly_once() {
        assert_eq!(
            ctrl_v_keysym_sequence(),
            [
                (0xFFE3, KeyState::Pressed),
                (0x0076, KeyState::Pressed),
                (0x0076, KeyState::Released),
                (0xFFE3, KeyState::Released),
            ]
        );
        assert_eq!(
            ctrl_v_keycode_sequence(),
            [
                (29, KeyState::Pressed),
                (47, KeyState::Pressed),
                (47, KeyState::Released),
                (29, KeyState::Released),
            ]
        );
    }

    #[test]
    fn default_token_path_prefers_xdg_state_home() {
        let p = default_token_path_from(
            Some(OsStr::new("/tmp/xdg-state")),
            Some(OsStr::new("/home/u")),
        );
        assert_eq!(
            p,
            Some(PathBuf::from(
                "/tmp/xdg-state/mg-asr/remote-desktop-restore-token"
            ))
        );
        let p2 = default_token_path_from(None, Some(OsStr::new("/home/u")));
        assert_eq!(
            p2,
            Some(PathBuf::from(
                "/home/u/.local/state/mg-asr/remote-desktop-restore-token"
            ))
        );
        assert_eq!(default_token_path_from(None, None), None);
    }

    #[test]
    fn token_roundtrip_modes_redaction_and_atomic_rotation() {
        let dir = test_dir("roundtrip");
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("mg-asr").join("token");

        let t1 = RestoreToken("first-secret-token-abc".to_owned());
        let mode1 = save_restore_token(&path, &t1).expect("save token 1");
        assert_eq!(mode1, 0o600);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(path.parent().unwrap()).unwrap().mode() & 0o777,
            0o700
        );
        assert!(verify_saved_token(&path, &t1, mode1));

        let t2 = RestoreToken("second-rotated-token-xyz".to_owned());
        let mode2 = save_restore_token(&path, &t2).expect("rotate token 2");
        assert_eq!(mode2, 0o600);
        match load_restore_token(&path).expect("load rotated") {
            TokenLoadOutcome::Loaded(loaded) => assert_eq!(loaded, t2),
            other => panic!("expected rotated token, got {other:?}"),
        }

        // Redaction: token value never appears in Debug output.
        let dbg = format!("{t2:?}");
        assert_eq!(dbg, "RestoreToken(<redacted>)");
        assert!(!dbg.contains("second-rotated-token"));

        // Atomic rename leaves no temp files behind.
        let entries: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["token".to_owned()]);

        // Existing dir with loose permissions is tightened without widening.
        fs::set_permissions(path.parent().unwrap(), fs::Permissions::from_mode(0o755)).unwrap();
        let t3 = RestoreToken("third-token".to_owned());
        save_restore_token(&path, &t3).expect("save token 3");
        assert_eq!(
            fs::metadata(path.parent().unwrap()).unwrap().mode() & 0o777,
            0o700
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn corrupt_or_symlink_tokens_are_ignored_without_error() {
        let dir = test_dir("corrupt");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("token");

        assert!(matches!(
            load_restore_token(&path).unwrap(),
            TokenLoadOutcome::Missing
        ));

        for bad in ["", "   \n", "abc\ndef", "nul\0byte"] {
            fs::write(&path, bad.as_bytes()).unwrap();
            assert!(matches!(
                load_restore_token(&path).unwrap(),
                TokenLoadOutcome::InvalidIgnored(_)
            ));
        }

        fs::write(&path, "x".repeat(5000)).unwrap();
        assert!(matches!(
            load_restore_token(&path).unwrap(),
            TokenLoadOutcome::InvalidIgnored(_)
        ));

        // Oversized file is not read into memory in full.
        let good = RestoreToken("valid.token-123".to_owned());
        save_restore_token(&path, &good).unwrap();
        let link = dir.join("link-token");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(matches!(
            load_restore_token(&link).unwrap(),
            TokenLoadOutcome::InvalidIgnored(_)
        ));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn error_classification_maps_common_portal_cases() {
        assert_eq!(
            classify_ashpd_error(&ashpd::Error::Response(ResponseError::Cancelled)),
            "denied_or_cancelled"
        );
        assert_eq!(
            classify_ashpd_error(&ashpd::Error::Portal(PortalError::NotAllowed("no".into()))),
            "denied_or_cancelled"
        );
        assert_eq!(
            classify_ashpd_error(&ashpd::Error::RequiresVersion(2, 1)),
            "unsupported"
        );
        assert_eq!(
            classify_ashpd_error(&ashpd::Error::Zbus(zbus::Error::InterfaceNotFound)),
            "unsupported"
        );
        assert_eq!(
            classify_ashpd_error(&ashpd::Error::Zbus(zbus::Error::Address("bad".into()))),
            "portal_unavailable"
        );
        assert_eq!(
            classify_ashpd_error(&ashpd::Error::Zbus(zbus::Error::FDO(Box::new(
                zbus::fdo::Error::ServiceUnknown("no portal".into())
            )))),
            "portal_unavailable"
        );
    }
}
