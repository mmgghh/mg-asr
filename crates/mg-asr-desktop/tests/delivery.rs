//! Delivery manager, X11/Wayland auto-paste backends, restore-token store, and
//! daemon delivery hook tests (Task 3.4).
//!
//! Deterministic by default: uses fake `ClipboardSink`, `PasteBackend`,
//! `WaylandPortal`, and fake `xclip`/`xdotool` scripts on a private `PATH`.
//! Never touches a real compositor, portal, or X11 server. Transcript sentinel
//! strings must never appear in argv logs, errors, Doctor JSON, or `Debug`.

#![cfg(unix)]

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use ashpd::desktop::remote_desktop::KeyState;
use mg_asr_audio::{AudioError, AudioEvent};
use mg_asr_core::{AsrEvent, ClipboardSink, DeliveryIntent, InputSource, SessionPhase, Word};
use mg_asr_desktop::clipboard::SystemClipboard;
use mg_asr_desktop::delivery::tokens::{TOKEN_FILE_NAME, TokenLoadOutcome};
use mg_asr_desktop::delivery::wayland::{
    PortalFuture, StartedSession, WaylandPortal, WaylandPortalError, WaylandSession,
    WaylandTimeouts,
};
use mg_asr_desktop::delivery::x11::X11PasteBackend;
use mg_asr_desktop::delivery::{
    DeliveryManager, DeliveryManagerHooks, DeliveryNotice, DeliveryNotifier, DeliveryOutcome,
    PasteBackend, PasteError, RestoreTokenStore, WaylandPasteBackend,
};
use mg_asr_desktop::service::{DaemonOptions, DaemonService, DeliveryHooks};
use mg_asr_engine::{AsrBackend, EngineError, EngineHandle, SessionOptions};
use mg_asr_session::{CaptureControl, CaptureFactory};
use tempfile::TempDir;

const TIMEOUT: Duration = Duration::from_secs(5);
const SENTINEL: &str = "MG_ASR_DELIVERY_SENTINEL_9B41D7_SECRET";
const SERVICE_WORD: &str = "sentinelword";

static TEST_LOCK: Mutex<()> = Mutex::new(());

fn lock_tests() -> MutexGuard<'static, ()> {
    TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

struct EnvGuard {
    previous: Vec<(&'static str, Option<OsString>)>,
}

impl EnvGuard {
    fn set(pairs: &[(&'static str, &OsStr)]) -> Self {
        let mut previous = Vec::with_capacity(pairs.len());
        for (key, value) in pairs {
            previous.push((*key, std::env::var_os(key)));
            // SAFETY: serialized by TEST_LOCK; restored on Drop before lock release.
            unsafe { std::env::set_var(key, value) };
        }
        Self { previous }
    }

    fn set_var(&self, key: &'static str, value: &OsStr) {
        // SAFETY: caller holds TEST_LOCK via owning rig.
        unsafe { std::env::set_var(key, value) };
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: TEST_LOCK still held by rig field drop order.
        unsafe {
            for (key, value) in self.previous.iter().rev() {
                match value {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

fn write_executable(path: &Path, body: &str) {
    fs::write(path, body).expect("write fake executable");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod fake executable");
}

fn install_fixture(bin_dir: &Path, fixture_name: &str, as_name: &str) {
    fs::create_dir_all(bin_dir).unwrap();
    fs::copy(fixture(fixture_name), bin_dir.join(as_name)).expect("copy fixture script");
    fs::set_permissions(bin_dir.join(as_name), fs::Permissions::from_mode(0o755)).unwrap();
}

struct X11Rig {
    temp: TempDir,
    bin_dir: PathBuf,
    state: PathBuf,
    argv_log: PathBuf,
    pid_log: PathBuf,
    env: EnvGuard,
    // Last field so env is restored before TEST_LOCK is released.
    _lock: MutexGuard<'static, ()>,
}

impl X11Rig {
    fn new(session_type: &str) -> Self {
        let _guard = lock_tests();
        let temp = tempfile::tempdir().expect("tempdir");
        let bin_dir = temp.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        install_fixture(&bin_dir, "fake-xclip", "xclip");
        install_fixture(&bin_dir, "fake-xdotool", "xdotool");
        install_fixture(&bin_dir, "fake-wl-copy", "wl-copy");
        let state = temp.path().join("selection.bin");
        let argv_log = temp.path().join("argv.log");
        let pid_log = temp.path().join("pids.log");
        let mut env = EnvGuard::set(&[
            ("PATH", bin_dir.as_os_str()),
            ("XDG_SESSION_TYPE", OsStr::new(session_type)),
            ("FAKE_CLIPBOARD_STATE", state.as_os_str()),
            ("FAKE_CLIPBOARD_ARGV_LOG", argv_log.as_os_str()),
            ("FAKE_CLIPBOARD_PID_LOG", pid_log.as_os_str()),
            ("FAKE_XCLIP_MODE", OsStr::new("normal")),
            ("FAKE_XCLIP_OUT_MODE", OsStr::new("normal")),
            ("FAKE_WL_COPY_MODE", OsStr::new("normal")),
            ("FAKE_XDOTOOL_MODE", OsStr::new("normal")),
            ("DISPLAY", OsStr::new(":99")),
        ]);
        for key in [
            "FAKE_EXIT_CODE",
            "FAKE_READ_STDIN",
            "FAKE_CLIPBOARD_MODE",
            "FAKE_XDOTOOL_ARGV_LOG",
            "FAKE_XCLIP_OUT_STALE_FILE",
        ] {
            env.previous.push((key, std::env::var_os(key)));
            // SAFETY: TEST_LOCK held.
            unsafe { std::env::remove_var(key) };
        }
        Self {
            temp,
            bin_dir,
            state,
            argv_log,
            pid_log,
            env,
            _lock: _guard,
        }
    }

    fn set_env(&self, key: &'static str, value: &str) {
        self.env.set_var(key, OsStr::new(value));
    }

    fn argv_text(&self) -> String {
        fs::read_to_string(&self.argv_log).unwrap_or_default()
    }

    fn xdotool_lines(&self) -> Vec<String> {
        self.argv_text()
            .lines()
            .filter(|l| l.starts_with("xdotool:"))
            .map(str::to_owned)
            .collect()
    }

    fn xclip_in_count(&self) -> usize {
        self.argv_text()
            .lines()
            .filter(|l| l.starts_with("xclip:") && l.contains("|-i|"))
            .count()
    }

    fn clipboard_text(&self) -> String {
        fs::read_to_string(&self.state).unwrap_or_default()
    }

    fn assert_no_transcript_in_argv(&self) {
        let argv = self.argv_text();
        assert!(!argv.contains(SENTINEL), "transcript leaked into argv log");
        assert!(
            !argv.contains("SHOULD_NOT_BE_AN_ARG"),
            "transcript fragment leaked into argv: {argv}"
        );
        for line in argv.lines() {
            for token in line.split_whitespace() {
                if let Some(arg) = token.strip_prefix('|').and_then(|s| s.strip_suffix('|')) {
                    assert!(
                        matches!(
                            arg,
                            "-selection"
                                | "clipboard"
                                | "-i"
                                | "-o"
                                | "key"
                                | "--clearmodifiers"
                                | "ctrl+v"
                        ),
                        "unexpected non-fixed arg in argv log (possible transcript leak)"
                    );
                }
            }
        }
    }
}

impl Drop for X11Rig {
    fn drop(&mut self) {
        // Kill any leftover fake helper processes from hang tests (best effort).
        let pids = fs::read_to_string(&self.pid_log).unwrap_or_default();
        for line in pids.lines() {
            if let Some((_, pid_s)) = line.split_once(':')
                && let Ok(pid) = pid_s.trim().parse::<i32>()
                && pid > 1
            {
                unsafe extern "C" {
                    fn kill(pid: i32, sig: i32) -> i32;
                }
                // SAFETY: SIGKILL only to PIDs logged by our fake helpers.
                unsafe {
                    let _ = kill(pid, 9);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Fakes for ClipboardSink, PasteBackend, notifier, WaylandPortal
// ---------------------------------------------------------------------------

struct FakeClipboard {
    copied: Mutex<Vec<String>>,
    fail_with: Mutex<Option<String>>,
    events: Arc<Mutex<Vec<&'static str>>>,
}

impl FakeClipboard {
    fn new(events: Arc<Mutex<Vec<&'static str>>>) -> Self {
        Self {
            copied: Mutex::new(Vec::new()),
            fail_with: Mutex::new(None),
            events,
        }
    }

    fn copied_len(&self) -> usize {
        lock(&self.copied).len()
    }

    fn last_copied(&self) -> Option<String> {
        lock(&self.copied).last().cloned()
    }
}

impl ClipboardSink for FakeClipboard {
    fn copy(&self, text: &str) -> Result<(), String> {
        lock(&self.events).push("copy");
        if let Some(err) = lock(&self.fail_with).clone() {
            return Err(err);
        }
        lock(&self.copied).push(text.to_owned());
        Ok(())
    }
}

/// Hostile clipboard sink that echoes transcript fragments in its error string,
/// used to verify `CopyLast` returns only a sanitized bounded diagnostic.
struct EchoFailingClipboard;

impl ClipboardSink for EchoFailingClipboard {
    fn copy(&self, text: &str) -> Result<(), String> {
        let prefix: String = text.chars().take(8).collect();
        let suffix: String = {
            let reversed: Vec<char> = text.chars().rev().take(8).collect();
            reversed.into_iter().rev().collect()
        };
        Err(format!(
            "clipboard helper echoed prefix={prefix} full={text} suffix={suffix}"
        ))
    }
}

struct CountingPaste {
    calls: Arc<AtomicUsize>,
    events: Arc<Mutex<Vec<&'static str>>>,
    result: Result<(), PasteError>,
}

impl PasteBackend for CountingPaste {
    fn paste(&mut self) -> Result<(), PasteError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        lock(&self.events).push("paste");
        self.result.clone()
    }

    fn prepare(&mut self, _expected_text: &str) {
        lock(&self.events).push("prepare");
    }

    fn name(&self) -> &str {
        "fake-paste"
    }
}

#[derive(Default)]
struct RecordingNotifier {
    notices: Mutex<Vec<DeliveryNotice>>,
}

impl DeliveryNotifier for RecordingNotifier {
    fn notify_delivery(&self, notice: &DeliveryNotice) {
        lock(&self.notices).push(notice.clone());
    }
}

enum StepPlan<T> {
    Value(T),
    Hang,
}

type SelectHook = Arc<dyn Fn(Option<String>) -> Option<WaylandPortalError> + Send + Sync>;

struct FakePortalState {
    events: Vec<&'static str>,
    register_plans: VecDeque<StepPlan<Result<(), WaylandPortalError>>>,
    create_plans: VecDeque<StepPlan<Result<WaylandSession, WaylandPortalError>>>,
    select_plans: VecDeque<StepPlan<Result<(), WaylandPortalError>>>,
    start_plans: VecDeque<StepPlan<Result<StartedSession, WaylandPortalError>>>,
    default_select_hook: Option<SelectHook>,
    select_calls: Vec<(Option<String>, u32)>,
    start_count: usize,
    keysym_events: Vec<(i32, KeyState)>,
    keycode_events: Vec<(i32, KeyState)>,
    closed_paths: Vec<String>,
    next_session: usize,
    keysym_fail_keys: Vec<i32>,
    keycode_fail: bool,
}

struct FakeWaylandPortal {
    state: Mutex<FakePortalState>,
}

impl FakeWaylandPortal {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(FakePortalState {
                events: Vec::new(),
                register_plans: VecDeque::new(),
                create_plans: VecDeque::new(),
                select_plans: VecDeque::new(),
                start_plans: VecDeque::new(),
                default_select_hook: None,
                select_calls: Vec::new(),
                start_count: 0,
                keysym_events: Vec::new(),
                keycode_events: Vec::new(),
                closed_paths: Vec::new(),
                next_session: 0,
                keysym_fail_keys: Vec::new(),
                keycode_fail: false,
            }),
        })
    }

    fn start_count(&self) -> usize {
        lock(&self.state).start_count
    }

    fn select_call_count(&self) -> usize {
        lock(&self.state).select_calls.len()
    }

    fn fresh_consent_selects(&self) -> usize {
        lock(&self.state)
            .select_calls
            .iter()
            .filter(|(tok, _)| tok.is_none())
            .count()
    }

    fn v_press_count(&self) -> usize {
        let s = lock(&self.state);
        let keysym_v = s
            .keysym_events
            .iter()
            .filter(|(k, st)| *k == 0x0076 && *st == KeyState::Pressed)
            .count();
        let keycode_v = s
            .keycode_events
            .iter()
            .filter(|(k, st)| *k == 47 && *st == KeyState::Pressed)
            .count();
        keysym_v + keycode_v
    }

    fn persist_modes(&self) -> Vec<u32> {
        lock(&self.state)
            .select_calls
            .iter()
            .map(|(_, mode)| *mode)
            .collect()
    }
}

impl WaylandPortal for FakeWaylandPortal {
    fn register_host_app<'a>(
        &'a self,
        _timeout: Duration,
    ) -> PortalFuture<'a, Result<(), WaylandPortalError>> {
        Box::pin(async move {
            let plan = {
                let mut s = lock(&self.state);
                s.events.push("register");
                s.register_plans.pop_front()
            };
            match plan.unwrap_or(StepPlan::Value(Ok(()))) {
                StepPlan::Value(r) => r,
                StepPlan::Hang => std::future::pending().await,
            }
        })
    }

    fn create_session<'a>(
        &'a self,
    ) -> PortalFuture<'a, Result<WaylandSession, WaylandPortalError>> {
        Box::pin(async move {
            let (plan, generated) = {
                let mut s = lock(&self.state);
                s.events.push("create");
                s.next_session += 1;
                let path = format!(
                    "/org/freedesktop/portal/desktop/session/test_{}",
                    s.next_session
                );
                (s.create_plans.pop_front(), path)
            };
            match plan {
                Some(StepPlan::Value(r)) => r,
                Some(StepPlan::Hang) => std::future::pending().await,
                None => Ok(WaylandSession { path: generated }),
            }
        })
    }

    fn select_keyboard_devices<'a>(
        &'a self,
        _session: &'a WaylandSession,
        restore_token: Option<&'a str>,
        persist_mode: u32,
    ) -> PortalFuture<'a, Result<(), WaylandPortalError>> {
        Box::pin(async move {
            let (plan, hook_err) = {
                let mut s = lock(&self.state);
                s.events.push("select");
                s.select_calls
                    .push((restore_token.map(str::to_owned), persist_mode));
                let plan = s.select_plans.pop_front();
                let hook_err = if plan.is_none() {
                    s.default_select_hook
                        .as_ref()
                        .and_then(|h| h(restore_token.map(str::to_owned)))
                } else {
                    None
                };
                (plan, hook_err)
            };
            if let Some(err) = hook_err {
                return Err(err);
            }
            match plan.unwrap_or(StepPlan::Value(Ok(()))) {
                StepPlan::Value(r) => r,
                StepPlan::Hang => std::future::pending().await,
            }
        })
    }

    fn start_session<'a>(
        &'a self,
        _session: &'a WaylandSession,
    ) -> PortalFuture<'a, Result<StartedSession, WaylandPortalError>> {
        Box::pin(async move {
            let plan = {
                let mut s = lock(&self.state);
                s.events.push("start");
                s.start_count += 1;
                s.start_plans.pop_front()
            };
            match plan {
                Some(StepPlan::Value(r)) => r,
                Some(StepPlan::Hang) => std::future::pending().await,
                None => {
                    let idx = {
                        let s = lock(&self.state);
                        s.start_count
                    };
                    Ok(StartedSession {
                        keyboard_granted: true,
                        restore_token: Some(format!("rotated-token-{idx}")),
                    })
                }
            }
        })
    }

    fn notify_keysym<'a>(
        &'a self,
        _session: &'a WaylandSession,
        keysym: i32,
        state: KeyState,
    ) -> PortalFuture<'a, Result<(), WaylandPortalError>> {
        Box::pin(async move {
            let fail = {
                let mut s = lock(&self.state);
                s.events.push("keysym");
                s.keysym_events.push((keysym, state));
                s.keysym_fail_keys.contains(&keysym)
            };
            if fail {
                Err(WaylandPortalError::other("keysym injection rejected"))
            } else {
                Ok(())
            }
        })
    }

    fn notify_keycode<'a>(
        &'a self,
        _session: &'a WaylandSession,
        keycode: i32,
        state: KeyState,
    ) -> PortalFuture<'a, Result<(), WaylandPortalError>> {
        Box::pin(async move {
            let fail = {
                let mut s = lock(&self.state);
                s.events.push("keycode");
                s.keycode_events.push((keycode, state));
                s.keycode_fail
            };
            if fail {
                Err(WaylandPortalError::other("keycode injection rejected"))
            } else {
                Ok(())
            }
        })
    }

    fn close_session<'a>(&'a self, session: WaylandSession) -> PortalFuture<'a, ()> {
        Box::pin(async move {
            let mut s = lock(&self.state);
            s.events.push("close");
            s.closed_paths.push(session.path);
        })
    }
}

fn fast_wayland_timeouts() -> WaylandTimeouts {
    WaylandTimeouts {
        register: Duration::from_millis(500),
        call: Duration::from_millis(400),
        prompt: Duration::from_millis(600),
        close: Duration::from_millis(100),
    }
}

fn wayland_manager(
    portal: Arc<dyn WaylandPortal>,
    store: RestoreTokenStore,
    clipboard: Arc<dyn ClipboardSink>,
) -> DeliveryManager {
    let backend =
        WaylandPasteBackend::with_portal_and_timeouts(portal, store, fast_wayland_timeouts());
    DeliveryManager::new(clipboard, Some(Box::new(backend)))
}

// ---------------------------------------------------------------------------
// DeliveryManager / DeliveryIntent / PasteError tests
// ---------------------------------------------------------------------------

#[test]
fn clipboard_intent_never_invokes_paste() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let clip = Arc::new(FakeClipboard::new(events.clone()));
    let paste_calls = Arc::new(AtomicUsize::new(0));
    let mut dm = DeliveryManager::new(
        clip.clone(),
        Some(Box::new(CountingPaste {
            calls: paste_calls.clone(),
            events,
            result: Ok(()),
        })),
    );

    assert_eq!(
        dm.deliver(SENTINEL, DeliveryIntent::Clipboard),
        DeliveryOutcome::Copied
    );
    assert_eq!(clip.last_copied().as_deref(), Some(SENTINEL));
    assert_eq!(
        paste_calls.load(Ordering::SeqCst),
        0,
        "Clipboard never pastes"
    );

    // Even a failing paste backend must never be touched by Clipboard intent.
    let fail_calls = Arc::new(AtomicUsize::new(0));
    let mut dm2 = DeliveryManager::new(
        clip,
        Some(Box::new(CountingPaste {
            calls: fail_calls.clone(),
            events: Arc::new(Mutex::new(Vec::new())),
            result: Err(PasteError::failed("boom")),
        })),
    );
    assert_eq!(
        dm2.deliver(SENTINEL, DeliveryIntent::Clipboard),
        DeliveryOutcome::Copied
    );
    assert_eq!(fail_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn delivery_intent_none_has_no_copy_or_paste_side_effects() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let clip = Arc::new(FakeClipboard::new(events.clone()));
    let paste_calls = Arc::new(AtomicUsize::new(0));
    let mut dm = DeliveryManager::new(
        clip.clone(),
        Some(Box::new(CountingPaste {
            calls: paste_calls.clone(),
            events: events.clone(),
            result: Ok(()),
        })),
    );

    let outcome = dm.deliver(SENTINEL, DeliveryIntent::None);
    assert_eq!(clip.copied_len(), 0, "None must not copy to clipboard");
    assert_eq!(paste_calls.load(Ordering::SeqCst), 0, "None must not paste");
    assert!(
        lock(&events).is_empty(),
        "None must not call clipboard at all"
    );
    // Fixed 4-variant enum has no Skipped variant; None is non-error no-op.
    assert!(!matches!(
        outcome,
        DeliveryOutcome::CopyFailed(_) | DeliveryOutcome::CopiedPasteFailed(_)
    ));

    // Hooks must also record non-delivery for None without claiming it copied.
    let hooks = DeliveryManagerHooks::with_backend_info(
        DeliveryManager::new(clip.clone(), None),
        "unavailable",
        false,
    );
    hooks.on_finished(SENTINEL, DeliveryIntent::None);
    assert_eq!(clip.copied_len(), 0);
    if let Some(status) = hooks.last_delivery_status() {
        assert!(!status.copied_to_clipboard && !status.pasted);
    }
}

#[test]
fn auto_paste_copies_first_then_pastes_exactly_once() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let clip = Arc::new(FakeClipboard::new(events.clone()));
    let paste_calls = Arc::new(AtomicUsize::new(0));
    let mut dm = DeliveryManager::new(
        clip.clone(),
        Some(Box::new(CountingPaste {
            calls: paste_calls.clone(),
            events: events.clone(),
            result: Ok(()),
        })),
    );

    assert_eq!(
        dm.deliver(SENTINEL, DeliveryIntent::ClipboardAndPaste),
        DeliveryOutcome::CopiedAndPasted
    );
    assert_eq!(clip.last_copied().as_deref(), Some(SENTINEL));
    assert_eq!(paste_calls.load(Ordering::SeqCst), 1);
    assert_eq!(&*lock(&events), &["copy", "prepare", "paste"]);

    // Paste timeout error keeps clipboard copy and reports CopiedPasteFailed.
    let mut dm2 = DeliveryManager::new(
        clip.clone(),
        Some(Box::new(CountingPaste {
            calls: Arc::new(AtomicUsize::new(0)),
            events: Arc::new(Mutex::new(Vec::new())),
            result: Err(PasteError::timeout("portal timed out")),
        })),
    );
    match dm2.deliver(SENTINEL, DeliveryIntent::ClipboardAndPaste) {
        DeliveryOutcome::CopiedPasteFailed(msg) => {
            assert!(!msg.contains(SENTINEL));
        }
        other => panic!("expected CopiedPasteFailed, got {other:?}"),
    }
    assert_eq!(clip.last_copied().as_deref(), Some(SENTINEL));
}

#[test]
fn failed_clipboard_copy_means_paste_is_never_attempted_and_error_is_redacted() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let clip = Arc::new(FakeClipboard::new(events.clone()));
    // Hostile clipboard error echoing transcript text: DeliveryManager must redact it.
    *lock(&clip.fail_with) = Some(format!("helper failed while writing {SENTINEL}"));
    let paste_calls = Arc::new(AtomicUsize::new(0));
    let mut dm = DeliveryManager::new(
        clip,
        Some(Box::new(CountingPaste {
            calls: paste_calls.clone(),
            events: events.clone(),
            result: Ok(()),
        })),
    );

    for intent in [DeliveryIntent::Clipboard, DeliveryIntent::ClipboardAndPaste] {
        match dm.deliver(SENTINEL, intent) {
            DeliveryOutcome::CopyFailed(msg) => {
                assert!(!msg.contains(SENTINEL), "CopyFailed leaked text: {msg}");
                assert!(!msg.is_empty());
            }
            other => panic!("expected CopyFailed, got {other:?}"),
        }
    }
    assert_eq!(paste_calls.load(Ordering::SeqCst), 0);
    assert_eq!(&*lock(&events), &["copy", "copy"]);
}

#[test]
fn missing_paste_backend_copies_clipboard_and_reports_paste_failure() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let clip = Arc::new(FakeClipboard::new(events));
    let mut dm = DeliveryManager::new(clip.clone(), None);
    match dm.deliver(SENTINEL, DeliveryIntent::ClipboardAndPaste) {
        DeliveryOutcome::CopiedPasteFailed(msg) => assert!(!msg.contains(SENTINEL)),
        other => panic!("expected CopiedPasteFailed, got {other:?}"),
    }
    assert_eq!(clip.last_copied().as_deref(), Some(SENTINEL));
}

// ---------------------------------------------------------------------------
// X11 clipboard + xdotool backend tests with fake helpers on PATH
// ---------------------------------------------------------------------------

#[test]
fn x11_delivery_copies_then_pastes_once_with_safe_argv() {
    let rig = X11Rig::new("x11");
    let clip = SystemClipboard::detect().expect("detect xclip fake");
    let backend = X11PasteBackend::new();
    let mut dm = DeliveryManager::new(Arc::new(clip), Some(Box::new(backend)));

    let hostile = format!("-n --help -e $(echo SHOULD_NOT_BE_AN_ARG) {SENTINEL}\nline2\t\u{0}");
    assert_eq!(
        dm.deliver(&hostile, DeliveryIntent::ClipboardAndPaste),
        DeliveryOutcome::CopiedAndPasted
    );
    assert_eq!(rig.clipboard_text().as_bytes(), hostile.as_bytes());
    let xd = rig.xdotool_lines();
    assert_eq!(xd.len(), 1, "xdotool must run exactly once: {xd:?}");
    assert_eq!(
        xd[0],
        "xdotool:3 |key| |--clearmodifiers| |ctrl+v|".to_owned()
    );
    rig.assert_no_transcript_in_argv();

    // Clipboard-only on X11 never calls xdotool.
    assert_eq!(
        dm.deliver(&hostile, DeliveryIntent::Clipboard),
        DeliveryOutcome::Copied
    );
    assert_eq!(rig.xdotool_lines().len(), 1);
    rig.assert_no_transcript_in_argv();
}

#[test]
fn x11_large_and_leading_dash_text_safe_and_paste_failure_keeps_clipboard() {
    let rig = X11Rig::new("x11");
    let clip = SystemClipboard::detect().expect("detect xclip fake");
    let mut dm = DeliveryManager::new(Arc::new(clip), Some(Box::new(X11PasteBackend::new())));

    let large = format!(
        "-leading-dash --clearmodifiers SHOULD_NOT_BE_AN_ARG {}",
        "سلام world 🎉\n".repeat(60_000)
    );
    assert_eq!(
        dm.deliver(&large, DeliveryIntent::ClipboardAndPaste),
        DeliveryOutcome::CopiedAndPasted
    );
    assert_eq!(rig.clipboard_text().as_bytes(), large.as_bytes());
    assert_eq!(rig.xdotool_lines().len(), 1);
    rig.assert_no_transcript_in_argv();

    // xdotool non-zero exit -> CopiedPasteFailed; clipboard copy remains.
    rig.set_env("FAKE_XDOTOOL_MODE", "fail");
    let text2 = format!("{SENTINEL} second-paste");
    match dm.deliver(&text2, DeliveryIntent::ClipboardAndPaste) {
        DeliveryOutcome::CopiedPasteFailed(msg) => {
            assert!(!msg.contains(SENTINEL), "error leaked text: {msg}");
            assert!(msg.len() < 1024);
        }
        other => panic!("expected CopiedPasteFailed, got {other:?}"),
    }
    assert_eq!(rig.clipboard_text(), text2, "clipboard copy must remain");
    assert_eq!(
        rig.xdotool_lines().len(),
        2,
        "xdotool was invoked and failed"
    );
}

#[test]
fn x11_timed_out_clipboard_copy_never_attempts_paste() {
    let rig = X11Rig::new("x11");
    rig.set_env("FAKE_XCLIP_MODE", "hang");
    let clip = SystemClipboard::for_session(Some("x11"), Duration::from_millis(200))
        .expect("system clipboard with short timeout");
    let mut dm = DeliveryManager::new(Arc::new(clip), Some(Box::new(X11PasteBackend::new())));

    let start = Instant::now();
    let outcome = dm.deliver(SENTINEL, DeliveryIntent::ClipboardAndPaste);
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "clipboard hang not bounded"
    );
    assert!(
        matches!(outcome, DeliveryOutcome::CopyFailed(_)),
        "expected CopyFailed, got {outcome:?}"
    );
    if let DeliveryOutcome::CopyFailed(msg) = &outcome {
        assert!(!msg.contains(SENTINEL));
    }
    assert!(
        rig.xdotool_lines().is_empty(),
        "paste must not run after copy timeout"
    );
}

#[test]
fn x11_confirmation_waits_for_matching_clipboard_and_retries() {
    let rig = X11Rig::new("x11");
    // Custom xclip wrapper: -i stores stdin; -o serves stale text for the first 2 reads,
    // then serves the real selection file. Counts -o invocations in counter file.
    let counter = rig.temp.path().join("out-count");
    let custom_xclip = rig.bin_dir.join("xclip");
    let script = format!(
        r#"#!/bin/sh
PATH="/usr/bin:/bin"
printf 'xclip:%s' "$#" >> "{log}"
for a in "$@"; do printf ' |%s|' "$a" >> "{log}"; done
printf '\n' >> "{log}"
is_out=0
for a in "$@"; do case "$a" in -o|-out) is_out=1 ;; esac; done
if [ "$is_out" -eq 1 ]; then
    n=0
    [ -f "{counter}" ] && n=$(cat "{counter}")
    n=$((n + 1))
    printf '%s' "$n" > "{counter}"
    if [ "$n" -le 2 ]; then
        printf 'STALE_SELECTION'
        exit 0
    fi
    cat "{state}" 2>/dev/null || exit 1
    exit 0
fi
cat > "{state}"
exit 0
"#,
        log = rig.argv_log.display(),
        counter = counter.display(),
        state = rig.state.display(),
    );
    write_executable(&custom_xclip, &script);

    fs::write(&rig.state, SENTINEL.as_bytes()).unwrap();
    let mut backend = X11PasteBackend::with_paths(&custom_xclip, rig.bin_dir.join("xdotool"))
        .with_confirm_timeout(Duration::from_secs(2));
    backend.set_expected_text(SENTINEL);

    assert!(
        backend.paste().is_ok(),
        "confirmation should retry until match"
    );
    let reads: usize = fs::read_to_string(&counter)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        reads >= 3,
        "expected at least 3 -o probes (stale then match), got {reads}"
    );
    assert_eq!(rig.xdotool_lines().len(), 1);
    rig.assert_no_transcript_in_argv();
}

#[test]
fn x11_confirmation_mismatch_or_hang_never_runs_xdotool() {
    // Case 1: clipboard copy succeeds (first 2 -o reads match), then selection is lost /
    // changes before paste (subsequent -o returns OTHER_TEXT) -> backend times out,
    // returns CopiedPasteFailed, never runs xdotool, and clipboard state file remains text.
    {
        let rig = X11Rig::new("x11");
        let custom_xclip = rig.bin_dir.join("xclip");
        let counter = rig.temp.path().join("out-count");
        let script = format!(
            r#"#!/bin/sh
PATH="/usr/bin:/bin"
printf 'xclip:%s' "$#" >> "$FAKE_CLIPBOARD_ARGV_LOG"
for a in "$@"; do printf ' |%s|' "$a" >> "$FAKE_CLIPBOARD_ARGV_LOG"; done
printf '\n' >> "$FAKE_CLIPBOARD_ARGV_LOG"
is_out=0
for a in "$@"; do case "$a" in -o|-out) is_out=1 ;; esac; done
if [ "$is_out" -eq 1 ]; then
    n=0
    [ -f "{counter}" ] && n=$(cat "{counter}")
    n=$((n + 1))
    printf '%s' "$n" > "{counter}"
    if [ "$n" -le 1 ]; then
        cat "$FAKE_CLIPBOARD_STATE" 2>/dev/null
        exit 0
    fi
    printf 'OTHER_TEXT'
    exit 0
fi
cat > "$FAKE_CLIPBOARD_STATE"
exit 0
"#,
            counter = counter.display()
        );
        write_executable(&custom_xclip, &script);
        let clip = SystemClipboard::detect().expect("detect custom xclip");
        let backend = X11PasteBackend::new().with_confirm_timeout(Duration::from_millis(120));
        let mut dm = DeliveryManager::new(Arc::new(clip), Some(Box::new(backend)));
        let text = format!("{SENTINEL} mismatch");
        let start = Instant::now();
        let outcome = dm.deliver(&text, DeliveryIntent::ClipboardAndPaste);
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(
            matches!(outcome, DeliveryOutcome::CopiedPasteFailed(_)),
            "expected CopiedPasteFailed, got {outcome:?}"
        );
        assert_eq!(rig.clipboard_text(), text, "clipboard copy remains");
        assert!(
            rig.xdotool_lines().is_empty(),
            "xdotool must not run when mismatch"
        );
        rig.assert_no_transcript_in_argv();
    }

    // Case 2: -o hangs -> bounded kill, xdotool never invoked.
    {
        let rig = X11Rig::new("x11");
        rig.set_env("FAKE_XCLIP_OUT_MODE", "hang");
        let clip = SystemClipboard::for_session(Some("x11"), Duration::from_millis(200))
            .expect("detect xclip");
        let mut dm = DeliveryManager::new(
            Arc::new(clip),
            Some(Box::new(
                X11PasteBackend::new().with_confirm_timeout(Duration::from_millis(150)),
            )),
        );
        let outcome = dm.deliver(SENTINEL, DeliveryIntent::ClipboardAndPaste);
        assert!(matches!(outcome, DeliveryOutcome::CopyFailed(_)));
        assert!(rig.xdotool_lines().is_empty());

        // Direct backend with hung -o: also bounded and never calls xdotool.
        let mut direct = X11PasteBackend::new().with_confirm_timeout(Duration::from_millis(150));
        direct.set_expected_text("expected-xyz");
        let start = Instant::now();
        let res = direct.paste();
        assert!(res.is_err());
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "hung xclip -o was not bounded"
        );
        assert!(rig.xdotool_lines().is_empty());
    }
}

#[test]
fn x11_xdotool_hang_is_bounded_and_missing_xdotool_reports_paste_failure() {
    let rig = X11Rig::new("x11");
    let clip = SystemClipboard::detect().unwrap();
    let mut dm = DeliveryManager::new(
        Arc::new(clip),
        Some(Box::new(
            X11PasteBackend::new().with_paste_timeout(Duration::from_millis(150)),
        )),
    );
    rig.set_env("FAKE_XDOTOOL_MODE", "hang");
    let start = Instant::now();
    let outcome = dm.deliver(SENTINEL, DeliveryIntent::ClipboardAndPaste);
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "hung xdotool not bounded"
    );
    assert!(matches!(outcome, DeliveryOutcome::CopiedPasteFailed(_)));
    assert_eq!(rig.clipboard_text(), SENTINEL);

    // Missing xdotool on PATH -> fast CopiedPasteFailed with useful non-transcript reason.
    let empty_bin = rig.temp.path().join("empty-bin");
    fs::create_dir_all(&empty_bin).unwrap();
    fs::copy(fixture("fake-xclip"), empty_bin.join("xclip")).unwrap();
    fs::set_permissions(empty_bin.join("xclip"), fs::Permissions::from_mode(0o755)).unwrap();
    rig.env.set_var("PATH", empty_bin.as_os_str());
    let clip2 = SystemClipboard::detect().unwrap();
    let mut dm2 = DeliveryManager::new(Arc::new(clip2), Some(Box::new(X11PasteBackend::new())));
    let start = Instant::now();
    match dm2.deliver(SENTINEL, DeliveryIntent::ClipboardAndPaste) {
        DeliveryOutcome::CopiedPasteFailed(msg) => {
            assert!(!msg.contains(SENTINEL));
            assert!(
                msg.to_lowercase().contains("xdotool"),
                "msg should mention xdotool: {msg}"
            );
        }
        other => panic!("expected CopiedPasteFailed, got {other:?}"),
    }
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(rig.clipboard_text(), SENTINEL);
}

// ---------------------------------------------------------------------------
// RestoreTokenStore tests
// ---------------------------------------------------------------------------

#[test]
fn restore_token_store_path_modes_and_atomic_rotation() {
    let _guard = lock_tests();
    let temp = tempfile::tempdir().unwrap();
    let xdg_state = temp.path().join("xdg-state");
    let env = EnvGuard::set(&[("XDG_STATE_HOME", xdg_state.as_os_str())]);

    let store = RestoreTokenStore::new();
    assert_eq!(
        store.path(),
        xdg_state.join("mg-asr").join("remote-desktop.token")
    );
    assert_eq!(
        store.path().file_name().unwrap(),
        OsStr::new(TOKEN_FILE_NAME)
    );
    assert_eq!(TOKEN_FILE_NAME, "remote-desktop.token");
    assert!(matches!(store.load().unwrap(), TokenLoadOutcome::Missing));

    store.save("first-token-abc123").unwrap();
    let meta = fs::metadata(store.path()).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    assert_eq!(
        fs::metadata(store.path().parent().unwrap()).unwrap().mode() & 0o777,
        0o700
    );
    match store.load().unwrap() {
        TokenLoadOutcome::Loaded(tok) => {
            assert_eq!(tok.as_str(), "first-token-abc123");
            let dbg = format!("{tok:?}");
            assert!(
                !dbg.contains("first-token-abc123"),
                "Debug leaked token: {dbg}"
            );
        }
        other => panic!("expected Loaded, got {other:?}"),
    }

    // Simulate loose existing mode; rotation must atomically replace and enforce 0600.
    fs::set_permissions(store.path(), fs::Permissions::from_mode(0o644)).unwrap();
    store.rotate("second-token-def456").unwrap();
    assert_eq!(
        fs::metadata(store.path()).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        store.load_token().map(|t| t.as_str().to_owned()).as_deref(),
        Some("second-token-def456")
    );
    let entries: Vec<_> = fs::read_dir(store.path().parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["remote-desktop.token".to_owned()]);

    // Invalid token saves are rejected without destroying the existing token, and
    // error messages never include token content.
    for bad in ["", "   ", "line1\nline2", "nul\0byte", &"x".repeat(5000)] {
        let err = store.save(bad).expect_err("invalid token must be rejected");
        if !bad.is_empty() && bad.trim().len() > 10 {
            assert!(!err.to_string().contains(bad));
        }
    }
    assert_eq!(
        store.load_token().map(|t| t.as_str().to_owned()).as_deref(),
        Some("second-token-def456")
    );

    drop(env);
    drop(_guard);
}

#[test]
fn restore_token_store_rejects_corrupt_oversize_and_symlinks_safely() {
    let _guard = lock_tests();
    let temp = tempfile::tempdir().unwrap();
    let store = RestoreTokenStore::in_dir(temp.path().join("mg-asr"));
    fs::create_dir_all(store.path().parent().unwrap()).unwrap();

    for bad_bytes in [
        b"".to_vec(),
        b"   \n".to_vec(),
        b"abc\ndef".to_vec(),
        b"nul\0byte".to_vec(),
        vec![0xff, 0xfe, 0xfd],
        b"x".repeat(5000),
    ] {
        fs::write(store.path(), &bad_bytes).unwrap();
        assert!(
            matches!(store.load().unwrap(), TokenLoadOutcome::InvalidIgnored(_)),
            "bad token bytes must be InvalidIgnored"
        );
        assert!(store.load_token().is_none());
    }

    // Symlink at token path is never followed on load, and atomically replaced on save.
    let victim = temp.path().join("victim-secret.txt");
    fs::write(&victim, "victim-token-content").unwrap();
    fs::remove_file(store.path()).unwrap();
    std::os::unix::fs::symlink(&victim, store.path()).unwrap();

    assert!(matches!(
        store.load().unwrap(),
        TokenLoadOutcome::InvalidIgnored(_)
    ));
    assert!(store.load_token().is_none());

    store.save("fresh-safe-token-999").unwrap();
    assert!(
        !fs::symlink_metadata(store.path())
            .unwrap()
            .file_type()
            .is_symlink(),
        "save must replace symlink with regular file"
    );
    assert_eq!(
        fs::read_to_string(&victim).unwrap(),
        "victim-token-content",
        "save must never write through symlink to victim file"
    );
    assert_eq!(
        fs::metadata(store.path()).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

// ---------------------------------------------------------------------------
// Wayland portal backend tests (fake adapter)
// ---------------------------------------------------------------------------

#[test]
fn wayland_session_flow_rotation_keysym_and_reuse() {
    let _guard = lock_tests();
    let temp = tempfile::tempdir().unwrap();
    let store = RestoreTokenStore::in_dir(temp.path());
    let portal = FakeWaylandPortal::new();
    let events = Arc::new(Mutex::new(Vec::new()));
    let clip = Arc::new(FakeClipboard::new(events));
    let mut dm = wayland_manager(portal.clone(), store.clone(), clip.clone());

    // 1. First use: consent, persist_mode=2, keyboard-only, token saved 0600, keysym Ctrl+V once.
    assert_eq!(
        dm.deliver(SENTINEL, DeliveryIntent::ClipboardAndPaste),
        DeliveryOutcome::CopiedAndPasted
    );
    {
        let s = lock(&portal.state);
        assert_eq!(
            s.events.first().copied(),
            Some("register"),
            "register_host_app must run first"
        );
        assert!(
            s.events.iter().position(|e| *e == "register")
                < s.events.iter().position(|e| *e == "create")
        );
        assert_eq!(s.select_calls.len(), 1);
        assert_eq!(s.select_calls[0], (None, 2));
        assert_eq!(s.start_count, 1);
        assert_eq!(
            s.keysym_events,
            vec![
                (0xFFE3, KeyState::Pressed),
                (0x0076, KeyState::Pressed),
                (0x0076, KeyState::Released),
                (0xFFE3, KeyState::Released),
            ]
        );
        assert!(s.keycode_events.is_empty());
    }
    assert_eq!(clip.last_copied().as_deref(), Some(SENTINEL));
    assert_eq!(
        fs::metadata(store.path()).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        store.load_token().map(|t| t.as_str().to_owned()).as_deref(),
        Some("rotated-token-1")
    );

    // 2. Second paste: live keyboard session is reused without another Start consent;
    // Ctrl+V still sent once per delivery (total 2 V presses for 2 deliveries).
    assert_eq!(
        dm.deliver("second text", DeliveryIntent::ClipboardAndPaste),
        DeliveryOutcome::CopiedAndPasted
    );
    assert_eq!(
        portal.start_count(),
        1,
        "must not re-prompt while session is live"
    );
    assert_eq!(portal.v_press_count(), 2, "Ctrl+V sent once per delivery");
    assert_eq!(
        fs::metadata(store.path()).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn wayland_keysym_rejection_falls_back_to_keycode_once() {
    let _guard = lock_tests();
    let temp = tempfile::tempdir().unwrap();
    let store = RestoreTokenStore::in_dir(temp.path());
    let portal = FakeWaylandPortal::new();
    {
        let mut s = lock(&portal.state);
        s.keysym_fail_keys = vec![0x0076];
    }
    let clip = Arc::new(FakeClipboard::new(Arc::new(Mutex::new(Vec::new()))));
    let mut dm = wayland_manager(portal.clone(), store, clip);
    assert_eq!(
        dm.deliver(SENTINEL, DeliveryIntent::ClipboardAndPaste),
        DeliveryOutcome::CopiedAndPasted
    );
    {
        let s = lock(&portal.state);
        assert_eq!(
            s.keycode_events,
            vec![
                (29, KeyState::Pressed),
                (47, KeyState::Pressed),
                (47, KeyState::Released),
                (29, KeyState::Released),
            ]
        );
    }
    assert_eq!(
        portal.v_press_count(),
        2,
        "failed V press + one keycode V press, no keycode fallback loop"
    );
}

#[test]
fn wayland_corrupt_token_triggers_one_fresh_consent_not_loop() {
    let _guard = lock_tests();
    let temp = tempfile::tempdir().unwrap();

    // Scenario A: corrupt bytes on disk -> ignored -> exactly ONE fresh consent request.
    for (idx, bad) in [
        b"corrupt\0token\n".to_vec(),
        b"".to_vec(),
        b"x".repeat(10_000),
        vec![0xff, 0xfe],
    ]
    .into_iter()
    .enumerate()
    {
        let store = RestoreTokenStore::in_dir(temp.path().join(format!("case-{idx}")));
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        fs::write(store.path(), &bad).unwrap();
        let portal = FakeWaylandPortal::new();
        let clip = Arc::new(FakeClipboard::new(Arc::new(Mutex::new(Vec::new()))));
        let mut dm = wayland_manager(portal.clone(), store.clone(), clip.clone());

        assert_eq!(
            dm.deliver(SENTINEL, DeliveryIntent::ClipboardAndPaste),
            DeliveryOutcome::CopiedAndPasted
        );
        assert_eq!(portal.start_count(), 1, "corrupt token must do ONE Start");
        assert_eq!(
            portal.fresh_consent_selects(),
            1,
            "exactly one fresh consent"
        );
        assert_eq!(portal.v_press_count(), 1);
        assert_eq!(
            fs::metadata(store.path()).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(
            store.load_token().is_some(),
            "corrupt token replaced by valid rotated token"
        );
        assert_eq!(clip.last_copied().as_deref(), Some(SENTINEL));
    }

    // Scenario B: symlink token -> ignored safely; one fresh consent; victim untouched.
    {
        let dir = temp.path().join("symlink-case");
        let store = RestoreTokenStore::in_dir(&dir);
        fs::create_dir_all(&dir).unwrap();
        let victim = temp.path().join("victim");
        fs::write(&victim, "token-in-victim").unwrap();
        std::os::unix::fs::symlink(&victim, store.path()).unwrap();

        let portal = FakeWaylandPortal::new();
        let clip = Arc::new(FakeClipboard::new(Arc::new(Mutex::new(Vec::new()))));
        let mut dm = wayland_manager(portal.clone(), store.clone(), clip);
        assert_eq!(
            dm.deliver(SENTINEL, DeliveryIntent::ClipboardAndPaste),
            DeliveryOutcome::CopiedAndPasted
        );
        assert_eq!(portal.fresh_consent_selects(), 1);
        assert_eq!(portal.start_count(), 1);
        assert_eq!(fs::read_to_string(&victim).unwrap(), "token-in-victim");
        assert!(
            !fs::symlink_metadata(store.path())
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    // Scenario C: corrupt token + fresh consent also denied -> ONE fresh consent total, no loop.
    {
        let store = RestoreTokenStore::in_dir(temp.path().join("corrupt-denied"));
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        fs::write(store.path(), b"not-a-token\0").unwrap();
        let portal = FakeWaylandPortal::new();
        lock(&portal.state)
            .start_plans
            .push_back(StepPlan::Value(Err(WaylandPortalError::denied(
                "user denied",
            ))));
        let clip = Arc::new(FakeClipboard::new(Arc::new(Mutex::new(Vec::new()))));
        let mut dm = wayland_manager(portal.clone(), store, clip.clone());
        assert!(matches!(
            dm.deliver(SENTINEL, DeliveryIntent::ClipboardAndPaste),
            DeliveryOutcome::CopiedPasteFailed(_)
        ));
        assert_eq!(portal.start_count(), 1, "must never loop prompts on denial");
        assert_eq!(portal.fresh_consent_selects(), 1);
        assert_eq!(portal.v_press_count(), 0);
        assert_eq!(clip.last_copied().as_deref(), Some(SENTINEL));
    }
}

#[test]
fn wayland_old_or_invalid_token_triggers_one_fresh_consent_not_loop() {
    let _guard = lock_tests();
    let temp = tempfile::tempdir().unwrap();

    // Subcase 1: old token rejected at SelectDevices -> one fresh consent -> success.
    {
        let store = RestoreTokenStore::in_dir(temp.path().join("old-select"));
        store.save("stale-restore-token-1").unwrap();
        let portal = FakeWaylandPortal::new();
        lock(&portal.state).default_select_hook = Some(Arc::new(|tok: Option<String>| {
            if tok.as_deref() == Some("stale-restore-token-1") {
                Some(WaylandPortalError::invalid_token("restore token expired"))
            } else {
                None
            }
        }));
        let clip = Arc::new(FakeClipboard::new(Arc::new(Mutex::new(Vec::new()))));
        let mut dm = wayland_manager(portal.clone(), store.clone(), clip.clone());

        assert_eq!(
            dm.deliver(SENTINEL, DeliveryIntent::ClipboardAndPaste),
            DeliveryOutcome::CopiedAndPasted
        );
        assert_eq!(
            portal.fresh_consent_selects(),
            1,
            "exactly ONE fresh consent request for stale token"
        );
        assert_eq!(
            portal.select_call_count(),
            2,
            "bounded 2 attempts, never a loop"
        );
        assert_eq!(
            portal.start_count(),
            1,
            "old token rejected non-interactively at select; only fresh Start prompts"
        );
        assert_eq!(portal.v_press_count(), 1, "Ctrl+V delivered once");
        assert_eq!(
            store.load_token().map(|t| t.as_str().to_owned()).as_deref(),
            Some("rotated-token-1")
        );
        assert_eq!(clip.last_copied().as_deref(), Some(SENTINEL));
        assert_eq!(
            portal.persist_modes(),
            vec![2, 2],
            "persist_mode=2 on both attempts"
        );
    }

    // Subcase 2: old token rejected at Start with InvalidToken -> one fresh consent -> success.
    {
        let store = RestoreTokenStore::in_dir(temp.path().join("old-start"));
        store.save("stale-restore-token-2").unwrap();
        let portal = FakeWaylandPortal::new();
        lock(&portal.state)
            .start_plans
            .push_back(StepPlan::Value(Err(WaylandPortalError::invalid_token(
                "invalid restore_token",
            ))));
        let clip = Arc::new(FakeClipboard::new(Arc::new(Mutex::new(Vec::new()))));
        let mut dm = wayland_manager(portal.clone(), store.clone(), clip);
        assert_eq!(
            dm.deliver(SENTINEL, DeliveryIntent::ClipboardAndPaste),
            DeliveryOutcome::CopiedAndPasted
        );
        assert_eq!(portal.fresh_consent_selects(), 1);
        assert_eq!(portal.start_count(), 2);
        assert_eq!(portal.v_press_count(), 1);
    }

    // Subcase 3: stale token fails at select, fresh consent denied -> ONE fresh consent, no loop.
    {
        let store = RestoreTokenStore::in_dir(temp.path().join("old-then-denied"));
        store.save("stale-restore-token-3").unwrap();
        let portal = FakeWaylandPortal::new();
        {
            let mut s = lock(&portal.state);
            s.default_select_hook = Some(Arc::new(|tok: Option<String>| {
                if tok.is_some() {
                    Some(WaylandPortalError::invalid_token("expired"))
                } else {
                    None
                }
            }));
            s.start_plans
                .push_back(StepPlan::Value(Err(WaylandPortalError::denied(
                    "denied fresh consent",
                ))));
        }
        let clip = Arc::new(FakeClipboard::new(Arc::new(Mutex::new(Vec::new()))));
        let mut dm = wayland_manager(portal.clone(), store, clip.clone());
        assert!(matches!(
            dm.deliver(SENTINEL, DeliveryIntent::ClipboardAndPaste),
            DeliveryOutcome::CopiedPasteFailed(_)
        ));
        assert_eq!(
            portal.fresh_consent_selects(),
            1,
            "one fresh consent, no loop"
        );
        assert_eq!(portal.start_count(), 1);
        assert_eq!(portal.select_call_count(), 2);
        assert_eq!(portal.v_press_count(), 0);
        assert_eq!(clip.last_copied().as_deref(), Some(SENTINEL));
    }

    // Subcase 4: old token fails at start (non-denial) and fresh consent also fails at start ->
    // strictly bounded to 2 Starts total, never a loop.
    {
        let store = RestoreTokenStore::in_dir(temp.path().join("bounded-two"));
        store.save("stale-restore-token-4").unwrap();
        let portal = FakeWaylandPortal::new();
        {
            let mut s = lock(&portal.state);
            s.start_plans
                .push_back(StepPlan::Value(Err(WaylandPortalError::invalid_token(
                    "bad restore token",
                ))));
            s.start_plans
                .push_back(StepPlan::Value(Err(WaylandPortalError::denied(
                    "user denied fresh",
                ))));
        }
        let clip = Arc::new(FakeClipboard::new(Arc::new(Mutex::new(Vec::new()))));
        let mut dm = wayland_manager(portal.clone(), store, clip.clone());
        assert!(matches!(
            dm.deliver(SENTINEL, DeliveryIntent::ClipboardAndPaste),
            DeliveryOutcome::CopiedPasteFailed(_)
        ));
        assert_eq!(
            portal.start_count(),
            2,
            "at most 2 Start calls, never a loop"
        );
        assert_eq!(portal.fresh_consent_selects(), 1);
        assert_eq!(portal.v_press_count(), 0);
        assert_eq!(clip.last_copied().as_deref(), Some(SENTINEL));
    }
}

#[test]
fn wayland_denial_keeps_clipboard_and_never_sends_keys() {
    let _guard = lock_tests();
    let temp = tempfile::tempdir().unwrap();
    let store = RestoreTokenStore::in_dir(temp.path());
    let portal = FakeWaylandPortal::new();
    lock(&portal.state)
        .start_plans
        .push_back(StepPlan::Value(Err(WaylandPortalError::denied(
            "consent denied",
        ))));
    let clip = Arc::new(FakeClipboard::new(Arc::new(Mutex::new(Vec::new()))));
    let mut dm = wayland_manager(portal.clone(), store.clone(), clip.clone());

    match dm.deliver(SENTINEL, DeliveryIntent::ClipboardAndPaste) {
        DeliveryOutcome::CopiedPasteFailed(msg) => assert!(!msg.contains(SENTINEL)),
        other => panic!("expected CopiedPasteFailed, got {other:?}"),
    }
    assert_eq!(
        clip.last_copied().as_deref(),
        Some(SENTINEL),
        "clipboard keeps text"
    );
    assert_eq!(portal.start_count(), 1, "no re-prompt after denial");
    assert_eq!(
        portal.v_press_count(),
        0,
        "never send Ctrl+V without consent"
    );
    assert!(lock(&portal.state).keysym_events.is_empty());
    assert!(lock(&portal.state).keycode_events.is_empty());
    assert!(
        !lock(&portal.state).closed_paths.is_empty(),
        "failed consent session closed best effort"
    );
    assert!(!store.path().exists(), "no token persisted on denial");
}

#[test]
fn wayland_portal_timeout_and_unavailable_return_copied_paste_failed() {
    let _guard = lock_tests();

    // Timeout on Start (user never responds to dialog).
    {
        let temp = tempfile::tempdir().unwrap();
        let store = RestoreTokenStore::in_dir(temp.path());
        let portal = FakeWaylandPortal::new();
        lock(&portal.state).start_plans.push_back(StepPlan::Hang);
        let clip = Arc::new(FakeClipboard::new(Arc::new(Mutex::new(Vec::new()))));
        let backend = WaylandPasteBackend::with_portal_and_timeouts(
            portal.clone(),
            store,
            WaylandTimeouts {
                register: Duration::from_millis(100),
                call: Duration::from_millis(80),
                prompt: Duration::from_millis(100),
                close: Duration::from_millis(50),
            },
        );
        let mut dm = DeliveryManager::new(clip.clone(), Some(Box::new(backend)));
        let start = Instant::now();
        let outcome = dm.deliver(SENTINEL, DeliveryIntent::ClipboardAndPaste);
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "Start timeout not bounded"
        );
        assert!(matches!(outcome, DeliveryOutcome::CopiedPasteFailed(_)));
        assert_eq!(clip.last_copied().as_deref(), Some(SENTINEL));
        assert_eq!(portal.start_count(), 1);
        assert_eq!(portal.v_press_count(), 0);
    }

    // Timeout on CreateSession (portal hung).
    {
        let temp = tempfile::tempdir().unwrap();
        let store = RestoreTokenStore::in_dir(temp.path());
        let portal = FakeWaylandPortal::new();
        lock(&portal.state).create_plans.push_back(StepPlan::Hang);
        let clip = Arc::new(FakeClipboard::new(Arc::new(Mutex::new(Vec::new()))));
        let backend = WaylandPasteBackend::with_portal_and_timeouts(
            portal.clone(),
            store,
            WaylandTimeouts {
                register: Duration::from_millis(100),
                call: Duration::from_millis(80),
                prompt: Duration::from_millis(100),
                close: Duration::from_millis(50),
            },
        );
        let mut dm = DeliveryManager::new(clip.clone(), Some(Box::new(backend)));
        let start = Instant::now();
        let outcome = dm.deliver(SENTINEL, DeliveryIntent::ClipboardAndPaste);
        assert!(start.elapsed() < Duration::from_secs(3));
        assert!(matches!(outcome, DeliveryOutcome::CopiedPasteFailed(_)));
        assert_eq!(clip.last_copied().as_deref(), Some(SENTINEL));
        assert_eq!(portal.select_call_count(), 0);
        assert_eq!(portal.start_count(), 0);
    }

    // Portal unavailable error -> no retries, clipboard preserved.
    {
        let temp = tempfile::tempdir().unwrap();
        let store = RestoreTokenStore::in_dir(temp.path());
        let portal = FakeWaylandPortal::new();
        lock(&portal.state)
            .create_plans
            .push_back(StepPlan::Value(Err(WaylandPortalError::unavailable(
                "org.freedesktop.portal.Desktop service unknown",
            ))));
        let clip = Arc::new(FakeClipboard::new(Arc::new(Mutex::new(Vec::new()))));
        let mut dm = wayland_manager(portal.clone(), store, clip.clone());
        assert!(matches!(
            dm.deliver(SENTINEL, DeliveryIntent::ClipboardAndPaste),
            DeliveryOutcome::CopiedPasteFailed(_)
        ));
        assert_eq!(clip.last_copied().as_deref(), Some(SENTINEL));
        assert_eq!(portal.start_count(), 0);
    }

    // Both keysym and keycode injection rejected -> bounded failure, clipboard intact.
    {
        let temp = tempfile::tempdir().unwrap();
        let store = RestoreTokenStore::in_dir(temp.path());
        let portal = FakeWaylandPortal::new();
        lock(&portal.state).keycode_fail = true;
        lock(&portal.state).keysym_fail_keys = vec![0xFFE3, 0x0076];
        let clip = Arc::new(FakeClipboard::new(Arc::new(Mutex::new(Vec::new()))));
        let mut dm = wayland_manager(portal.clone(), store, clip.clone());
        assert!(matches!(
            dm.deliver(SENTINEL, DeliveryIntent::ClipboardAndPaste),
            DeliveryOutcome::CopiedPasteFailed(_)
        ));
        assert_eq!(clip.last_copied().as_deref(), Some(SENTINEL));
    }
}

#[test]
fn wayland_clipboard_only_skips_portal_and_notifier_is_text_free() {
    let _guard = lock_tests();
    let temp = tempfile::tempdir().unwrap();
    let store = RestoreTokenStore::in_dir(temp.path());
    let portal = FakeWaylandPortal::new();
    let clip = Arc::new(FakeClipboard::new(Arc::new(Mutex::new(Vec::new()))));
    let mut dm = wayland_manager(portal.clone(), store.clone(), clip.clone());

    assert_eq!(
        dm.deliver(SENTINEL, DeliveryIntent::Clipboard),
        DeliveryOutcome::Copied
    );
    assert_eq!(portal.start_count(), 0);
    assert_eq!(portal.v_press_count(), 0);
    assert_eq!(clip.last_copied().as_deref(), Some(SENTINEL));

    // Hooks notifier receives only text-free summaries on denial and on success.
    let deny_portal = FakeWaylandPortal::new();
    lock(&deny_portal.state)
        .start_plans
        .push_back(StepPlan::Value(Err(WaylandPortalError::denied("no"))));
    let notifier = Arc::new(RecordingNotifier::default());
    let hooks = DeliveryManagerHooks::with_backend_info(
        wayland_manager(
            deny_portal.clone(),
            RestoreTokenStore::in_dir(temp.path().join("h-deny")),
            clip.clone(),
        ),
        "remotedesktop-portal",
        true,
    )
    .with_notifier(notifier.clone());
    hooks.on_finished(SENTINEL, DeliveryIntent::ClipboardAndPaste);
    hooks.on_finished(SENTINEL, DeliveryIntent::ClipboardAndPaste);

    let ok_portal = FakeWaylandPortal::new();
    let hooks_ok = DeliveryManagerHooks::with_backend_info(
        wayland_manager(
            ok_portal,
            RestoreTokenStore::in_dir(temp.path().join("h-ok")),
            clip.clone(),
        ),
        "remotedesktop-portal",
        true,
    )
    .with_notifier(notifier.clone());
    hooks_ok.on_finished(SENTINEL, DeliveryIntent::ClipboardAndPaste);

    let notices = lock(&notifier.notices);
    assert_eq!(
        notices.len(),
        3,
        "one text-free notice per attempted delivery"
    );
    for n in notices.iter() {
        assert!(!n.body.contains(SENTINEL) && !n.title.contains(SENTINEL));
        assert!(!n.title.is_empty() && !n.body.is_empty());
    }
}

// ---------------------------------------------------------------------------
// Daemon service integration: Finished intent, CopyLast clipboard-only, default wiring
// ---------------------------------------------------------------------------

struct FakeBackend {
    word: String,
}

impl AsrBackend for FakeBackend {
    fn start_stream(&mut self, _options: &SessionOptions) -> Result<(), EngineError> {
        Ok(())
    }

    fn push_stream(&mut self, _pcm: &[f32]) -> Result<Vec<AsrEvent>, EngineError> {
        Ok(Vec::new())
    }

    fn finish_stream(&mut self) -> Result<Vec<AsrEvent>, EngineError> {
        Ok(vec![AsrEvent::Commit {
            words: vec![Word {
                text: self.word.clone(),
                start_ms: 0,
                end_ms: 200,
                join: false,
            }],
        }])
    }

    fn start_file(&mut self, _options: &SessionOptions) -> Result<(), EngineError> {
        Ok(())
    }

    fn push_file(&mut self, _pcm: &[f32]) -> Result<Vec<AsrEvent>, EngineError> {
        Ok(Vec::new())
    }

    fn finish_file(&mut self) -> Result<Vec<AsrEvent>, EngineError> {
        Ok(Vec::new())
    }

    fn cancel(&mut self) {}
}

struct FakeCaptureControl {
    _tx: crossbeam_channel::Sender<AudioEvent>,
}
impl CaptureControl for FakeCaptureControl {
    fn stop(self: Box<Self>) {}
}

struct FakeCaptureFactory;
impl CaptureFactory for FakeCaptureFactory {
    fn spawn(
        &self,
        _source: InputSource,
    ) -> Result<
        (
            Box<dyn CaptureControl>,
            crossbeam_channel::Receiver<AudioEvent>,
        ),
        AudioError,
    > {
        let (tx, rx) = crossbeam_channel::unbounded();
        Ok((Box::new(FakeCaptureControl { _tx: tx }), rx))
    }
}

fn base_service_options(temp: &Path) -> DaemonOptions {
    let engine = EngineHandle::spawn(Box::new(FakeBackend {
        word: SERVICE_WORD.to_owned(),
    }));
    DaemonOptions {
        hidden: true,
        config_path: Some(temp.join("cfg").join("config.toml")),
        engine: Some(engine),
        capture_factory: Some(Arc::new(FakeCaptureFactory)),
        postproc_resources: Some(mg_asr_session::PostprocResources::new(None, None)),
        handle_signals: false,
        prewarm_runtime: false,
        register_host_app: false,
        enable_shortcuts: false,
        ..DaemonOptions::default()
    }
}

fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    loop {
        if cond() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "condition not met within {timeout:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn run_shortcut_like_session(service: &DaemonService) {
    service.toggle("en").expect("toggle start");
    wait_until(TIMEOUT, || {
        service.get_snapshot().phase == SessionPhase::Listening
    });
    service.toggle("en").expect("toggle stop");
    wait_until(TIMEOUT, || {
        service.get_snapshot().phase == SessionPhase::Finished
    });
}

#[test]
fn daemon_service_hooks_honor_finished_intent_outcome_and_copy_last() {
    let temp = tempfile::tempdir().unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let clip = Arc::new(FakeClipboard::new(events));
    let paste_calls = Arc::new(AtomicUsize::new(0));
    let hooks = Arc::new(DeliveryManagerHooks::with_backend_info(
        DeliveryManager::new(
            clip.clone(),
            Some(Box::new(CountingPaste {
                calls: paste_calls.clone(),
                events: Arc::new(Mutex::new(Vec::new())),
                result: Ok(()),
            })),
        ),
        "fake-paste",
        true,
    ));

    let mut opts = base_service_options(temp.path());
    opts.clipboard = Some(clip.clone());
    opts.delivery_hooks = Some(hooks.clone() as Arc<dyn DeliveryHooks>);
    let service = DaemonService::new(opts);

    // auto_paste=false -> toggle session Finished has DeliveryIntent::Clipboard.
    run_shortcut_like_session(&service);
    wait_until(TIMEOUT, || clip.copied_len() == 1);
    assert_eq!(paste_calls.load(Ordering::SeqCst), 0);
    let s1 = hooks.last_delivery_status().expect("status after Finished");
    assert_eq!(s1.outcome, "copied");
    assert!(s1.copied_to_clipboard && !s1.pasted);

    // CopyLast always clipboard-only even after a session.
    service.copy_last().expect("CopyLast after Finished");
    assert_eq!(clip.copied_len(), 2);
    assert_eq!(
        paste_calls.load(Ordering::SeqCst),
        0,
        "CopyLast must never paste"
    );
    let s_copy = service
        .last_delivery_status()
        .expect("service last delivery status");
    assert_eq!(s_copy.outcome, "copied");

    // Enable auto_paste -> toggle session Finished has ClipboardAndPaste.
    service.set_auto_paste(true).unwrap();
    run_shortcut_like_session(&service);
    wait_until(TIMEOUT, || paste_calls.load(Ordering::SeqCst) == 1);
    let s2 = hooks.last_delivery_status().expect("status after paste");
    assert_eq!(s2.outcome, "copied_and_pasted");
    assert!(s2.copied_to_clipboard && s2.pasted);
    assert!(!format!("{s2:?}").contains(SERVICE_WORD));

    // CopyLast after an auto-pasted session still does NOT paste again.
    service.copy_last().expect("CopyLast 2");
    assert_eq!(clip.copied_len(), 4);
    assert_eq!(
        paste_calls.load(Ordering::SeqCst),
        1,
        "CopyLast never pastes"
    );

    // Doctor JSON exposes text-free delivery status and never leaks transcript.
    let doctor = service.doctor_json();
    assert!(doctor.contains("last_delivery"), "{doctor}");
    assert!(
        !doctor.contains(SERVICE_WORD),
        "doctor leaked transcript: {doctor}"
    );

    service.shutdown();
}

#[test]
fn daemon_service_copy_last_redacts_clipboard_sink_error_fragments() {
    let temp = tempfile::tempdir().unwrap();
    let mut opts = base_service_options(temp.path());
    opts.clipboard = Some(Arc::new(EchoFailingClipboard));
    let service = DaemonService::new(opts);

    run_shortcut_like_session(&service);
    let err = service
        .copy_last()
        .expect_err("hostile clipboard sink must fail CopyLast");
    assert!(
        !err.contains(SERVICE_WORD) && !err.contains("sentinel") && !err.contains("inelword"),
        "CopyLast error leaked transcript fragments: {err}"
    );
    assert!(
        !err.trim().is_empty(),
        "CopyLast must return a bounded diagnostic"
    );
    let status = service
        .last_delivery_status()
        .expect("last delivery status after CopyLast failure");
    assert!(
        !format!("{status:?}").contains(SERVICE_WORD),
        "delivery status leaked transcript: {status:?}"
    );
    let doctor = service.doctor_json();
    assert!(
        !doctor.contains(SERVICE_WORD) && !doctor.contains("inelword"),
        "doctor leaked transcript fragments: {doctor}"
    );
    service.shutdown();
}

#[test]
fn daemon_service_default_delivery_hooks_deliver_on_x11() {
    let rig = X11Rig::new("x11");
    let mut opts = base_service_options(rig.temp.path());
    // Leave clipboard and delivery_hooks as None to test daemon default auto-wiring.
    opts.clipboard = None;
    opts.delivery_hooks = None;
    let service = DaemonService::new(opts);

    let doctor: serde_json::Value =
        serde_json::from_str(&service.doctor_json()).expect("doctor json");
    assert_eq!(doctor["paste_backend"], serde_json::json!("xdotool"));
    assert_eq!(doctor["capabilities"]["clipboard"], serde_json::json!(true));
    assert_eq!(doctor["capabilities"]["paste"], serde_json::json!(true));

    // auto_paste=false -> clipboard copied via fake xclip, no xdotool.
    run_shortcut_like_session(&service);
    wait_until(TIMEOUT, || rig.clipboard_text().contains(SERVICE_WORD));
    assert_eq!(rig.xdotool_lines().len(), 0);

    // auto_paste=true -> clipboard + one Ctrl+V via fake xdotool.
    service.set_auto_paste(true).unwrap();
    run_shortcut_like_session(&service);
    wait_until(TIMEOUT, || rig.xdotool_lines().len() == 1);
    wait_until(TIMEOUT, || {
        service
            .last_delivery_status()
            .is_some_and(|s| s.outcome == "copied_and_pasted")
    });
    let in_before_copy_last = rig.xclip_in_count();
    service.copy_last().expect("CopyLast on default hooks");
    assert_eq!(
        rig.xdotool_lines().len(),
        1,
        "CopyLast never invokes xdotool"
    );
    assert!(
        rig.xclip_in_count() > in_before_copy_last,
        "CopyLast copies via clipboard"
    );

    let doctor2 = service.doctor_json();
    assert!(!doctor2.contains(SERVICE_WORD), "doctor leaked transcript");
    rig.assert_no_transcript_in_argv();
    service.shutdown();
}
