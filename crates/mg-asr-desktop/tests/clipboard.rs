//! Clipboard backend tests using fake `wl-copy`, `xclip`, and `xdotool` fixtures (Task 2.4).

#![cfg(unix)]

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mg_asr_desktop::clipboard::{
    ClipboardBackendKind, ClipboardError, DEFAULT_CLIPBOARD_TIMEOUT, SystemClipboard, find_on_path,
    system_clipboard, xdg_session_type,
};

const SENTINEL: &str = "MG_ASR_CLIP_SENTINEL_7F3A9C_SECRET_WORDS";

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);
// Serializes tests that mutate PATH, XDG_SESSION_TYPE, or FAKE_* variables.
static TEST_LOCK: Mutex<()> = Mutex::new(());

fn lock_tests() -> MutexGuard<'static, ()> {
    TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        for _ in 0..100 {
            let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "mg-asr-clip-test-{tag}-{}-{id}-{nanos}",
                std::process::id()
            ));
            match fs::create_dir(&path) {
                Ok(()) => {
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
                        .expect("set temp dir permissions");
                    return Self { path };
                }
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("failed to create temp dir {}: {err}", path.display()),
            }
        }
        panic!("failed to create a unique temp dir after retries");
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct EnvGuard {
    previous: Vec<(&'static str, Option<OsString>)>,
}

impl EnvGuard {
    fn set(pairs: &[(&'static str, &OsStr)]) -> Self {
        let mut previous = Vec::with_capacity(pairs.len());
        for (key, value) in pairs {
            previous.push((*key, std::env::var_os(key)));
            // SAFETY: every test in this binary holds `TEST_LOCK` for the entire
            // lifetime of `EnvGuard` and spawns no concurrent env-reading threads.
            unsafe { std::env::set_var(key, value) };
        }
        Self { previous }
    }

    fn remove(keys: &[&'static str]) -> Self {
        let mut previous = Vec::with_capacity(keys.len());
        for key in keys {
            previous.push((*key, std::env::var_os(key)));
            // SAFETY: protected by TEST_LOCK; see above.
            unsafe { std::env::remove_var(key) };
        }
        Self { previous }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: protected by TEST_LOCK held by the declaring test; see above.
        unsafe {
            for (key, value) in self.previous.iter().rev() {
                match value {
                    Some(prev) => std::env::set_var(key, prev),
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

fn install_fixture(bin_dir: &Path, fixture_name: &str, as_name: &str) -> PathBuf {
    fs::create_dir_all(bin_dir).unwrap();
    let dst = bin_dir.join(as_name);
    fs::copy(fixture(fixture_name), &dst).expect("copy fixture script");
    fs::set_permissions(&dst, fs::Permissions::from_mode(0o755)).expect("chmod fixture script");
    dst
}

struct FixtureRig {
    _env: EnvGuard,
    _dir: TempDir,
    bin_dir: PathBuf,
    state: PathBuf,
    argv_log: PathBuf,
    pid_log: PathBuf,
    // Dropped LAST (struct fields drop in declaration order) so environment is
    // restored before another test can acquire TEST_LOCK.
    _lock: MutexGuard<'static, ()>,
}

impl FixtureRig {
    fn new(tag: &str, session_type: &str, tools: &[(&str, &str)]) -> Self {
        let lock = lock_tests();
        let dir = TempDir::new(tag);
        let bin_dir = dir.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        for (fixture_name, as_name) in tools {
            install_fixture(&bin_dir, fixture_name, as_name);
        }
        let state = dir.path().join("selection.bin");
        let argv_log = dir.path().join("argv.log");
        let pid_log = dir.path().join("pids.log");
        let path_os = OsString::from(&bin_dir);
        let mut env = EnvGuard::set(&[
            ("PATH", &path_os),
            ("XDG_SESSION_TYPE", OsStr::new(session_type)),
            ("FAKE_CLIPBOARD_STATE", state.as_os_str()),
            ("FAKE_CLIPBOARD_ARGV_LOG", argv_log.as_os_str()),
            ("FAKE_CLIPBOARD_PID_LOG", pid_log.as_os_str()),
            ("FAKE_WL_COPY_MODE", OsStr::new("normal")),
            ("FAKE_XCLIP_MODE", OsStr::new("normal")),
            ("FAKE_XCLIP_OUT_MODE", OsStr::new("normal")),
            ("FAKE_CLIPBOARD_MODE", OsStr::new("normal")),
        ]);
        // Also clear FAKE_EXIT_CODE / FAKE_READ_STDIN overrides from outer environment.
        for key in ["FAKE_EXIT_CODE", "FAKE_READ_STDIN", "FAKE_XDOTOOL_MODE"] {
            env.previous.push((key, std::env::var_os(key)));
            // SAFETY: TEST_LOCK held by this rig.
            unsafe { std::env::remove_var(key) };
        }
        Self {
            _env: env,
            _dir: dir,
            bin_dir,
            state,
            argv_log,
            pid_log,
            _lock: lock,
        }
    }

    fn set_mode(&self, key: &'static str, value: &str) {
        // SAFETY: TEST_LOCK is held by self._lock for the lifetime of self.
        unsafe { std::env::set_var(key, value) };
    }

    fn argv_text(&self) -> String {
        fs::read_to_string(&self.argv_log).unwrap_or_default()
    }

    fn pids_by_kind(&self, kind: &str) -> Vec<u32> {
        let text = fs::read_to_string(&self.pid_log).unwrap_or_default();
        let prefix = format!("{kind}:");
        let mut out = Vec::new();
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix(&prefix)
                && let Ok(pid) = rest.trim().parse::<u32>()
                && !out.contains(&pid)
            {
                out.push(pid);
            }
        }
        out
    }

    /// Kill any leftover test-spawned processes still alive (cleanup only, after assertions).
    fn cleanup_processes(&self) {
        for kind in ["main", "in", "out", "bg", "xdotool"] {
            for pid in self.pids_by_kind(kind) {
                unsafe extern "C" {
                    fn kill(pid: i32, sig: i32) -> i32;
                }
                // SAFETY: sending SIGKILL to PIDs recorded by our own fake scripts.
                unsafe {
                    let _ = kill(pid as i32, 9);
                }
            }
        }
    }
}

impl Drop for FixtureRig {
    fn drop(&mut self) {
        self.cleanup_processes();
    }
}

fn proc_state(pid: u32) -> Option<char> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Format: pid (comm) state ... — comm may contain spaces/parens; state is after last ')'.
    let after = stat.rsplit_once(") ")?.1;
    after.chars().next()
}

fn is_running(pid: u32) -> bool {
    matches!(proc_state(pid), Some(state) if state != 'Z' && state != 'X')
}

fn is_dead_or_gone(pid: u32) -> bool {
    !is_running(pid)
}

fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if cond() {
            return true;
        }
        if Instant::now() >= deadline {
            return cond();
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn megabyte_hostile_text() -> String {
    let mut s = String::from("-leading-argument\n--paste-once\n\x1b[2J\tNUL:\0\nسلام\u{200c}دنیا");
    while s.len() < 1024 * 1024 {
        s.push_str(
            "sentence with words, punctuation! and newlines\nline 2\r\nسلام دنیا\u{200c}نگهدارش\n",
        );
    }
    s
}

#[test]
fn wayland_detection_and_sentinel_round_trip_through_wl_copy_stdin() {
    let rig = FixtureRig::new(
        "wayland-sentinel",
        "wayland",
        &[("fake-wl-copy", "wl-copy"), ("fake-xclip", "xclip")],
    );
    assert_eq!(xdg_session_type().as_deref(), Some("wayland"));

    let clip = SystemClipboard::detect().expect("wayland clipboard detected");
    assert_eq!(clip.backend(), ClipboardBackendKind::Wayland);
    assert_eq!(
        clip.helper_path().file_name().and_then(OsStr::to_str),
        Some("wl-copy")
    );
    assert_eq!(clip.timeout(), DEFAULT_CLIPBOARD_TIMEOUT);
    assert_eq!(DEFAULT_CLIPBOARD_TIMEOUT, Duration::from_secs(2));

    clip.copy_text(SENTINEL).expect("wl-copy copy succeeds");
    assert_eq!(fs::read_to_string(&rig.state).unwrap(), SENTINEL);

    // Also via ClipboardSink trait object.
    let sink = system_clipboard().expect("system_clipboard returns sink");
    sink.copy("-via-trait-sink\nsecond line").unwrap();
    assert_eq!(
        fs::read_to_string(&rig.state).unwrap(),
        "-via-trait-sink\nsecond line"
    );

    let argv = rig.argv_text();
    assert!(!argv.is_empty(), "wl-copy was invoked");
    for line in argv.lines() {
        assert_eq!(
            line, "wl-copy:0",
            "wl-copy must receive NO arguments (text strictly on stdin): {line}"
        );
    }
    assert!(!argv.contains(SENTINEL));
}

#[test]
fn x11_detection_round_trip_confirms_via_xclip_o() {
    let rig = FixtureRig::new(
        "x11-sentinel",
        "x11",
        &[("fake-wl-copy", "wl-copy"), ("fake-xclip", "xclip")],
    );
    let clip = SystemClipboard::detect().expect("x11 clipboard detected");
    assert_eq!(clip.backend(), ClipboardBackendKind::X11);
    assert_eq!(
        clip.helper_path().file_name().and_then(OsStr::to_str),
        Some("xclip")
    );

    clip.copy_text(SENTINEL).expect("xclip copy confirmed");
    assert_eq!(fs::read_to_string(&rig.state).unwrap(), SENTINEL);

    let argv = rig.argv_text();
    assert!(
        argv.contains("xclip:3 |-selection| |clipboard| |-i|"),
        "xclip -i invoked with exact selection flags: {argv}"
    );
    assert!(
        argv.contains("xclip:3 |-selection| |clipboard| |-o|"),
        "xclip -o confirmation was invoked: {argv}"
    );
    assert!(!argv.contains(SENTINEL), "transcript never in argv: {argv}");
}

#[test]
fn leading_dash_text_is_stdin_only_for_both_backends() {
    let rig = FixtureRig::new(
        "leading-dash",
        "wayland",
        &[("fake-wl-copy", "wl-copy"), ("fake-xclip", "xclip")],
    );
    let text = format!("-i\n-o\n-selection\nprimary\n-l\n--foreground\n--help\n{SENTINEL}");

    let wl = SystemClipboard::detect().unwrap();
    wl.copy_text(&text).expect("wayland leading dash copy");
    assert_eq!(fs::read(&rig.state).unwrap(), text.as_bytes());

    // Switch XDG_SESSION_TYPE to x11 using same PATH fakes (via rig helper so env guard tracks it).
    rig.set_mode("XDG_SESSION_TYPE", "x11");
    let x11 = SystemClipboard::detect().unwrap();
    x11.copy_text(&text).expect("x11 leading dash copy");
    assert_eq!(fs::read(&rig.state).unwrap(), text.as_bytes());

    let argv = rig.argv_text();
    assert!(!argv.contains(SENTINEL));
    assert!(!argv.contains("--help") && !argv.contains("--foreground"));
    for line in argv.lines() {
        assert!(
            line.starts_with("wl-copy:") || line.starts_with("xclip:"),
            "unexpected log line: {line}"
        );
    }
}

#[test]
fn one_mib_newlines_and_control_chars_do_not_hang_or_leak_to_argv() {
    let rig = FixtureRig::new(
        "one-mib",
        "wayland",
        &[("fake-wl-copy", "wl-copy"), ("fake-xclip", "xclip")],
    );
    let text = megabyte_hostile_text();

    let wl = SystemClipboard::detect().unwrap();
    let t0 = Instant::now();
    wl.copy_text(&text).expect("wayland 1 MiB copy");
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "wayland 1 MiB too slow: {:?}",
        t0.elapsed()
    );
    assert_eq!(fs::read(&rig.state).unwrap(), text.as_bytes());

    rig.set_mode("XDG_SESSION_TYPE", "x11");
    let x11 = SystemClipboard::detect().unwrap();
    let t1 = Instant::now();
    x11.copy_text(&text).expect("x11 1 MiB copy");
    assert!(
        t1.elapsed() < Duration::from_secs(2),
        "x11 1 MiB too slow: {:?}",
        t1.elapsed()
    );
    assert_eq!(fs::read(&rig.state).unwrap(), text.as_bytes());

    let argv = rig.argv_text();
    assert!(
        argv.len() < 4096,
        "argv log should only contain tiny flag logs: {} bytes",
        argv.len()
    );
    assert!(!argv.contains("sentence with words"));
    assert!(!argv.contains(SENTINEL));
}

#[test]
fn missing_tools_yield_clear_unavailable_and_non_executable_not_found() {
    // 1. Tools missing on PATH for both wayland and x11.
    {
        let rig = FixtureRig::new("missing-wayland", "wayland", &[]);
        match system_clipboard() {
            Err(err) => {
                assert!(matches!(err, ClipboardError::Unavailable(_)), "got {err:?}");
                assert!(err.is_unavailable());
                assert!(err.to_string().contains("wl-copy"), "clear message: {err}");
            }
            Ok(_) => panic!("expected Unavailable when wl-copy missing"),
        }
        rig.set_mode("XDG_SESSION_TYPE", "x11");
        match SystemClipboard::detect() {
            Err(err) => {
                assert!(matches!(err, ClipboardError::Unavailable(_)), "got {err:?}");
                assert!(err.to_string().contains("xclip"), "clear message: {err}");
            }
            Ok(clip) => panic!(
                "expected Unavailable when xclip missing, got {clip:?} (PATH={:?})",
                std::env::var_os("PATH")
            ),
        }
    }

    // 2. XDG_SESSION_TYPE tty / empty / unset -> Unavailable even when tools exist.
    for session in ["tty", "", "x11ish"] {
        let _rig = FixtureRig::new(
            "unsupported-session",
            session,
            &[("fake-wl-copy", "wl-copy"), ("fake-xclip", "xclip")],
        );
        assert!(matches!(
            system_clipboard(),
            Err(ClipboardError::Unavailable(_))
        ));
    }
    {
        let _rig = FixtureRig::new(
            "unset-session",
            "wayland",
            &[("fake-wl-copy", "wl-copy"), ("fake-xclip", "xclip")],
        );
        let _env = EnvGuard::remove(&["XDG_SESSION_TYPE"]);
        assert_eq!(xdg_session_type(), None);
        assert!(matches!(
            system_clipboard(),
            Err(ClipboardError::Unavailable(_))
        ));
    }

    // 3. Non-executable file named wl-copy is not selected.
    let rig = FixtureRig::new("nonexec", "wayland", &[]);
    let fake_nonexec = rig.bin_dir.join("wl-copy");
    fs::write(&fake_nonexec, b"#!/bin/sh\n").unwrap();
    fs::set_permissions(&fake_nonexec, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(find_on_path("wl-copy"), None);
    assert!(matches!(
        SystemClipboard::detect(),
        Err(ClipboardError::Unavailable(_))
    ));
}

#[test]
fn wayland_hung_helper_times_out_is_killed_and_never_leaks_text() {
    let rig = FixtureRig::new("wayland-hang", "wayland", &[("fake-wl-copy", "wl-copy")]);
    rig.set_mode("FAKE_WL_COPY_MODE", "hang");
    let clip = SystemClipboard::detect()
        .unwrap()
        .with_timeout(Duration::from_millis(400));

    let t0 = Instant::now();
    let err = clip
        .copy_text(&format!("{SENTINEL} {}", "x".repeat(512 * 1024)))
        .expect_err("hung helper must time out");
    let elapsed = t0.elapsed();
    assert!(
        matches!(err, ClipboardError::Timeout(_))
            || err.to_string().to_lowercase().contains("timed out"),
        "expected timeout error, got {err:?}"
    );
    assert!(
        elapsed >= Duration::from_millis(350) && elapsed < Duration::from_secs(3),
        "unexpected timeout wall time: {elapsed:?}"
    );
    assert!(
        !err.to_string().contains(SENTINEL),
        "timeout leaked text: {err}"
    );
    assert!(!format!("{err:?}").contains(SENTINEL), "debug leaked text");

    let pids = rig.pids_by_kind("main");
    assert!(!pids.is_empty(), "fake logged its PID");
    for pid in pids {
        assert!(
            wait_until(Duration::from_secs(2), || is_dead_or_gone(pid)),
            "hung helper PID {pid} is still alive after timeout"
        );
    }
}

#[test]
fn default_two_second_timeout_enforced_on_real_default_constructor() {
    let rig = FixtureRig::new("default-timeout", "wayland", &[("fake-wl-copy", "wl-copy")]);
    rig.set_mode("FAKE_WL_COPY_MODE", "hang-after-read");
    let clip = SystemClipboard::detect().unwrap();
    assert_eq!(clip.timeout(), Duration::from_secs(2));

    let t0 = Instant::now();
    let err = clip.copy_text("small but hangs after reading").unwrap_err();
    let elapsed = t0.elapsed();
    assert!(matches!(err, ClipboardError::Timeout(_)), "got {err:?}");
    assert!(
        elapsed >= Duration::from_millis(1800) && elapsed < Duration::from_secs(4),
        "default 2s timeout not respected: {elapsed:?}"
    );
    for pid in rig.pids_by_kind("main") {
        assert!(wait_until(Duration::from_secs(2), || is_dead_or_gone(pid)));
    }
}

#[test]
fn x11_hung_helper_and_hung_o_confirmation_are_killed_and_time_out() {
    // Case A: both -i and -o hang (scoped so rig drops before next FixtureRig lock).
    {
        let rig = FixtureRig::new("x11-hang-both", "x11", &[("fake-xclip", "xclip")]);
        rig.set_mode("FAKE_XCLIP_MODE", "hang");
        let clip = SystemClipboard::detect()
            .unwrap()
            .with_timeout(Duration::from_millis(600));
        let t0 = Instant::now();
        let err = clip
            .copy_text(SENTINEL)
            .expect_err("x11 hung helper must time out");
        assert!(
            t0.elapsed() < Duration::from_secs(3),
            "hung too long: {:?}",
            t0.elapsed()
        );
        assert!(matches!(err, ClipboardError::Timeout(_)), "got {err:?}");
        assert!(!err.to_string().contains(SENTINEL));
        for pid in rig.pids_by_kind("in") {
            assert!(wait_until(Duration::from_secs(2), || is_dead_or_gone(pid)));
        }
    }

    // Case B: -i writes state and exits 0, but `-o` hangs -> still bounded timeout.
    let rig2 = FixtureRig::new("x11-hang-o", "x11", &[("fake-xclip", "xclip")]);
    rig2.set_mode("FAKE_XCLIP_OUT_MODE", "hang");
    let clip2 = SystemClipboard::detect()
        .unwrap()
        .with_timeout(Duration::from_millis(700));
    let t1 = Instant::now();
    let err2 = clip2
        .copy_text(SENTINEL)
        .expect_err("hung -o must cause timeout");
    assert!(
        t1.elapsed() < Duration::from_secs(3),
        "hung -o not bounded: {:?}",
        t1.elapsed()
    );
    assert!(matches!(err2, ClipboardError::Timeout(_)), "got {err2:?}");
    assert!(!err2.to_string().contains(SENTINEL));
    for pid in rig2
        .pids_by_kind("in")
        .into_iter()
        .chain(rig2.pids_by_kind("out"))
    {
        assert!(
            wait_until(Duration::from_secs(2), || is_dead_or_gone(pid)),
            "PID {pid} still alive after X11 timeout"
        );
    }
}

#[test]
fn helper_nonzero_exit_and_stderr_echo_never_leak_transcript_text() {
    for (tool_name, session) in [("wl-copy", "wayland"), ("xclip", "x11")] {
        for mode in ["echo-stderr", "fail"] {
            let rig = FixtureRig::new(
                "exit-fail",
                session,
                &[(fixture_name_for(tool_name), tool_name)],
            );
            rig.set_mode("FAKE_WL_COPY_MODE", mode);
            rig.set_mode("FAKE_XCLIP_MODE", mode);
            rig.set_mode("FAKE_EXIT_CODE", "3");
            let clip = SystemClipboard::detect()
                .unwrap()
                .with_timeout(Duration::from_secs(2));
            let err = clip
                .copy_text(&format!("-{SENTINEL}\n{}", "payload ".repeat(20_000)))
                .expect_err("failing helper must return Err");
            assert!(
                matches!(err, ClipboardError::Failed(_)),
                "expected Failed, got {err:?}"
            );
            assert!(!err.to_string().contains(SENTINEL));
            assert!(!format!("{err:?}").contains(SENTINEL));
            assert!(
                !err.to_string().contains("payload"),
                "payload leaked in error"
            );
            assert!(
                err.to_string().contains('3'),
                "exit code reported for diagnostics: {err}"
            );
        }
    }
}

fn fixture_name_for(tool: &str) -> &'static str {
    match tool {
        "wl-copy" => "fake-wl-copy",
        "xclip" => "fake-xclip",
        _ => unreachable!(),
    }
}

#[test]
fn x11_unconfirmed_ownership_mismatch_is_not_reported_as_success() {
    let rig = FixtureRig::new("x11-mismatch", "x11", &[("fake-xclip", "xclip")]);
    // -i stores text normally, but -o returns different content.
    fs::write(&rig.state, b"stale other clipboard content").unwrap();
    rig.set_mode("FAKE_XCLIP_OUT_MODE", "empty");

    let clip = SystemClipboard::detect()
        .unwrap()
        .with_timeout(Duration::from_millis(400));
    let err = clip
        .copy_text(SENTINEL)
        .expect_err("mismatched -o must not succeed");
    assert!(matches!(err, ClipboardError::Timeout(_)), "got {err:?}");
    assert!(!err.to_string().contains(SENTINEL));
}

#[test]
fn successful_helpers_that_keep_running_to_serve_selection_are_not_killed() {
    // Wayland background-owner model: direct child exits 0, background holder lives on.
    {
        let rig = FixtureRig::new("wl-bg-owner", "wayland", &[("fake-wl-copy", "wl-copy")]);
        rig.set_mode("FAKE_WL_COPY_MODE", "spawn-owner");
        let clip = SystemClipboard::detect().unwrap();
        clip.copy_text(SENTINEL).expect("wayland spawn-owner copy");
        let bg_pids = rig.pids_by_kind("bg");
        assert_eq!(bg_pids.len(), 1, "expected one background clipboard owner");
        assert!(
            is_running(bg_pids[0]),
            "successful clipboard background owner was killed: {}",
            bg_pids[0]
        );
    }

    // X11 foreground-owner model: `-i` stays in foreground; `-o` confirms ownership; must not kill `-i`.
    {
        let rig = FixtureRig::new("x11-fg-owner", "x11", &[("fake-xclip", "xclip")]);
        rig.set_mode("FAKE_XCLIP_MODE", "foreground-owner");
        let clip = SystemClipboard::detect().unwrap();
        let t0 = Instant::now();
        clip.copy_text(SENTINEL)
            .expect("x11 foreground-owner copy via -o confirm");
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "should confirm promptly, took {:?}",
            t0.elapsed()
        );
        let in_pids = rig.pids_by_kind("in");
        assert_eq!(in_pids.len(), 1);
        assert!(
            is_running(in_pids[0]),
            "successful foreground xclip helper was killed!"
        );
    }

    // X11 background-owner model: `-i` exits 0 after spawning background owner; group must not be killed.
    {
        let rig = FixtureRig::new("x11-bg-owner", "x11", &[("fake-xclip", "xclip")]);
        rig.set_mode("FAKE_XCLIP_MODE", "spawn-owner");
        let clip = SystemClipboard::detect().unwrap();
        clip.copy_text(SENTINEL).expect("x11 spawn-owner copy");
        for pid in rig.pids_by_kind("bg") {
            assert!(is_running(pid), "xclip background owner must keep running");
        }
    }
}

#[test]
fn clipboard_copy_never_invokes_xdotool_or_types_keystrokes() {
    let rig = FixtureRig::new(
        "no-xdotool",
        "wayland",
        &[
            ("fake-wl-copy", "wl-copy"),
            ("fake-xclip", "xclip"),
            ("fake-xdotool", "xdotool"),
        ],
    );
    let xdotool_log = rig.bin_dir.parent().unwrap().join("xdotool.log");
    rig.set_mode("FAKE_XDOTOOL_ARGV_LOG", xdotool_log.to_str().unwrap());
    let xdotool_path = xdotool_log.to_str().unwrap().to_owned();
    // SAFETY: TEST_LOCK held by rig._lock.
    unsafe { std::env::set_var("FAKE_XDOTOOL_ARGV_LOG", &xdotool_path) };

    let wl = SystemClipboard::detect().unwrap();
    wl.copy_text("clipboard only, never typed").unwrap();

    rig.set_mode("XDG_SESSION_TYPE", "x11");
    let x11 = SystemClipboard::detect().unwrap();
    x11.copy_text("clipboard only, never typed").unwrap();

    let xdotool_invocations = fs::read_to_string(&xdotool_log).unwrap_or_default();
    assert!(
        xdotool_invocations.trim().is_empty(),
        "xdotool must never be invoked for clipboard-only copy: {xdotool_invocations}"
    );
    assert!(!rig.argv_text().contains("xdotool:"));
}

#[test]
fn for_session_selection_uses_xdg_session_type_explicitly() {
    let _rig = FixtureRig::new(
        "for-session",
        "wayland",
        &[("fake-wl-copy", "wl-copy"), ("fake-xclip", "xclip")],
    );
    let wl = SystemClipboard::for_session(Some("wayland"), Duration::from_secs(2)).unwrap();
    assert_eq!(wl.backend(), ClipboardBackendKind::Wayland);
    let x11 = SystemClipboard::for_session(Some("x11"), Duration::from_secs(2)).unwrap();
    assert_eq!(x11.backend(), ClipboardBackendKind::X11);
    assert!(SystemClipboard::for_session(Some("tty"), Duration::from_secs(2)).is_err());
    assert!(SystemClipboard::for_session(None, Duration::from_secs(2)).is_err());
    assert!(system_clipboard().is_ok()); // env is wayland with wl-copy on PATH

    // Send + Sync object safety for use across TUI/session/daemon boundaries.
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<SystemClipboard>();
    assert_send_sync::<ClipboardError>();
}
