//! TUI Save, Copy, and Save + Copy action wiring tests (Task 2.4).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, UNIX_EPOCH};

use crossbeam_channel::{Receiver, Sender, unbounded};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use mg_asr_core::{
    ClientError, InputDevice, Language, RuntimeEvent, SessionPhase, SessionSnapshot, StartRequest,
    TuiClient,
};
use mg_asr_tui::{AppState, PromptStage, StatusKind, TranscriptView, ui};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

const RAW_SENTINEL: &str = "raw view transcript words alpha beta gamma";
const PROC_SENTINEL: &str = "Processed view transcript words, alpha beta.";

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        for _ in 0..100 {
            let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "mg-asr-tui-export-{tag}-{}-{id}",
                std::process::id()
            ));
            if fs::create_dir(&path).is_ok() {
                let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o700));
                return Self(path);
            }
        }
        panic!("could not create temp dir");
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn key(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)
}

fn plain(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
}

struct FakeClient {
    snapshot: SessionSnapshot,
    copy_last_calls: usize,
    _tx: Sender<RuntimeEvent>,
    rx: Receiver<RuntimeEvent>,
}

impl FakeClient {
    fn new(snapshot: SessionSnapshot) -> Self {
        let (tx, rx) = unbounded();
        Self {
            snapshot,
            copy_last_calls: 0,
            _tx: tx,
            rx,
        }
    }
}

impl TuiClient for FakeClient {
    fn snapshot(&self) -> Result<SessionSnapshot, ClientError> {
        Ok(self.snapshot.clone())
    }

    fn start(&self, _request: StartRequest) -> Result<(), ClientError> {
        Ok(())
    }

    fn stop(&self) -> Result<(), ClientError> {
        Ok(())
    }

    fn cancel(&self) -> Result<(), ClientError> {
        Ok(())
    }

    fn copy_last(&self) -> Result<(), ClientError> {
        // Interior mutability not needed: tests with explicit copy_handler never hit this,
        // and default fallback test uses a dedicated Cell-based client below.
        Ok(())
    }

    fn list_inputs(&self) -> Result<Vec<InputDevice>, ClientError> {
        Ok(Vec::new())
    }

    fn subscribe(&self) -> Result<Receiver<RuntimeEvent>, ClientError> {
        Ok(self.rx.clone())
    }
}

struct CountingCopyClient {
    calls: std::cell::Cell<usize>,
}

impl TuiClient for CountingCopyClient {
    fn snapshot(&self) -> Result<SessionSnapshot, ClientError> {
        Ok(SessionSnapshot::default())
    }
    fn start(&self, _: StartRequest) -> Result<(), ClientError> {
        Ok(())
    }
    fn stop(&self) -> Result<(), ClientError> {
        Ok(())
    }
    fn cancel(&self) -> Result<(), ClientError> {
        Ok(())
    }
    fn copy_last(&self) -> Result<(), ClientError> {
        self.calls.set(self.calls.get() + 1);
        Ok(())
    }
    fn list_inputs(&self) -> Result<Vec<InputDevice>, ClientError> {
        Ok(Vec::new())
    }
    fn subscribe(&self) -> Result<Receiver<RuntimeEvent>, ClientError> {
        Ok(unbounded().1)
    }
}

fn finished_snapshot(raw: &str, processed: &str) -> SessionSnapshot {
    SessionSnapshot {
        phase: SessionPhase::Finished,
        language: Some(Language::En),
        raw_text: raw.to_owned(),
        processed_text: processed.to_owned(),
        ..SessionSnapshot::default()
    }
}

fn recording_copy_handler(
    log: &Arc<Mutex<Vec<String>>>,
    fail_with: Option<&str>,
) -> mg_asr_tui::CopyHandler {
    let log = Arc::clone(log);
    let fail = fail_with.map(str::to_owned);
    Arc::new(move |text: &str| {
        if let Some(err) = &fail {
            return Err(err.clone());
        }
        lock(&log).push(text.to_owned());
        Ok(())
    })
}

fn list_all_files_recursive(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                out.extend(list_all_files_recursive(&p));
            } else {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

fn screen_text(app: &AppState, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal.draw(|frame| ui::render(frame, app)).expect("draw");
    let buf = terminal.backend().buffer();
    (0..buf.area.height)
        .map(|y| {
            (0..buf.area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn app_default_save_path_and_default_save_handler_use_core_atomic_export() {
    // Without touching HOME, AppState's default_save_path uses core's timestamped pattern.
    let app = AppState::new();
    let name = app.default_save_path.file_name().unwrap().to_str().unwrap();
    assert!(
        name.starts_with("mg-asr-") && name.ends_with(".txt"),
        "{name}"
    );
    assert_ne!(name, "mg-asr-transcript.txt");
    let stamp = &name["mg-asr-".len()..name.len() - ".txt".len()];
    assert_eq!(stamp.len(), 15, "expected YYYYMMDD-HHMMSS stamp: {name}");

    // AppState default save handler writes via write_text_atomic even without explicit set_save_handler.
    let dir = TempDir::new("default-handler");
    let mut app = AppState::new();
    let client = FakeClient::new(finished_snapshot(RAW_SENTINEL, PROC_SENTINEL));
    app.apply_snapshot(finished_snapshot(RAW_SENTINEL, PROC_SENTINEL));

    let target = dir.path().join("chosen.txt");
    app.default_save_path = target.clone();
    app.handle_key(key('s'), &client);
    assert!(app.prompt.is_some());
    assert!(!target.exists(), "opening prompt never writes a file");
    app.handle_key(plain(KeyCode::Enter), &client);
    assert!(app.prompt.is_none());
    assert_eq!(fs::read_to_string(&target).unwrap(), PROC_SENTINEL);
    assert_eq!(app.status_kind, StatusKind::Success);
    assert!(
        app.status_message
            .as_deref()
            .unwrap_or("")
            .contains("Saved"),
        "status: {:?}",
        app.status_message
    );
    assert_eq!(client.copy_last_calls, 0);
}

#[test]
fn save_prompt_prefills_documents_or_home_default_without_env_mutation() {
    let home_dir = TempDir::new("home-docs");
    let home = home_dir.path();
    let now = UNIX_EPOCH + Duration::from_secs(1_704_067_200);

    let fallback = mg_asr_core::export::default_save_path_for(Some(home), now);
    assert_eq!(fallback.parent(), Some(home));

    fs::create_dir(home.join("Documents")).unwrap();
    let docs_default = mg_asr_core::export::default_save_path_for(Some(home), now);
    assert_eq!(
        docs_default.parent(),
        Some(home.join("Documents").as_path())
    );

    let client = FakeClient::new(finished_snapshot(RAW_SENTINEL, PROC_SENTINEL));
    let mut app = AppState::new();
    app.apply_snapshot(finished_snapshot(RAW_SENTINEL, PROC_SENTINEL));
    app.default_save_path = docs_default.clone();
    app.handle_key(key('s'), &client);
    assert_eq!(
        app.prompt.as_ref().map(|p| p.input.as_str()),
        Some(docs_default.to_string_lossy().as_ref())
    );
}

#[test]
fn copy_exports_selected_view_processed_default_and_raw_after_tab() {
    let client = FakeClient::new(finished_snapshot(RAW_SENTINEL, PROC_SENTINEL));
    let mut app = AppState::new();
    app.apply_snapshot(finished_snapshot(RAW_SENTINEL, PROC_SENTINEL));
    assert_eq!(app.view, TranscriptView::Processed);

    let copied = Arc::new(Mutex::new(Vec::new()));
    app.set_copy_handler(Some(recording_copy_handler(&copied, None)));

    app.handle_key(key('c'), &client);
    assert_eq!(lock(&copied).as_slice(), &[PROC_SENTINEL.to_owned()]);
    assert_eq!(app.status_kind, StatusKind::Success);

    app.handle_key(plain(KeyCode::Tab), &client);
    assert_eq!(app.view, TranscriptView::Raw);
    app.handle_key(key('c'), &client);
    assert_eq!(
        lock(&copied).as_slice(),
        &[PROC_SENTINEL.to_owned(), RAW_SENTINEL.to_owned()]
    );

    app.handle_key(plain(KeyCode::Tab), &client);
    assert_eq!(app.view, TranscriptView::Processed);

    // Without an explicit copy handler, fallback uses client.copy_last().
    let counter = CountingCopyClient {
        calls: std::cell::Cell::new(0),
    };
    app.set_copy_handler(None);
    app.handle_key(key('c'), &counter);
    assert_eq!(counter.calls.get(), 1);
}

#[test]
fn save_prompt_prefill_custom_path_and_overwrite_prompt_gate_overwrite() {
    let dir = TempDir::new("overwrite");
    let target = dir.path().join("existing.txt");
    fs::write(&target, b"KEEP ORIGINAL CONTENT").unwrap();

    let client = FakeClient::new(finished_snapshot(RAW_SENTINEL, PROC_SENTINEL));
    let mut app = AppState::new();
    app.apply_snapshot(finished_snapshot(RAW_SENTINEL, PROC_SENTINEL));
    app.default_save_path = target.clone();

    // Open prompt prefilled with target; Enter on existing file prompts before overwrite.
    app.handle_key(key('s'), &client);
    let prompt = app.prompt.as_ref().expect("prompt open");
    assert_eq!(prompt.input, target.to_string_lossy());
    assert_eq!(prompt.stage, PromptStage::Path);
    assert_eq!(prompt.cursor, prompt.input.len());

    app.handle_key(plain(KeyCode::Enter), &client);
    assert_eq!(
        app.prompt.as_ref().map(|p| p.stage),
        Some(PromptStage::Overwrite)
    );
    assert_eq!(
        fs::read(&target).unwrap(),
        b"KEEP ORIGINAL CONTENT",
        "must not overwrite before confirmation"
    );

    // 'n' returns to path editing without writing.
    app.handle_key(key('n'), &client);
    assert_eq!(
        app.prompt.as_ref().map(|p| p.stage),
        Some(PromptStage::Path)
    );
    assert_eq!(fs::read(&target).unwrap(), b"KEEP ORIGINAL CONTENT");

    // Esc from path cancels cleanly without writing.
    app.handle_key(plain(KeyCode::Esc), &client);
    assert!(app.prompt.is_none());
    assert_eq!(fs::read(&target).unwrap(), b"KEEP ORIGINAL CONTENT");

    // Custom path typed after Ctrl+U; new file writes immediately without overwrite prompt.
    let new_target = dir.path().join("typed-name.txt");
    app.handle_key(key('s'), &client);
    app.handle_key(ctrl('u'), &client);
    for ch in new_target.to_string_lossy().chars() {
        app.handle_key(key(ch), &client);
    }
    app.handle_key(plain(KeyCode::Enter), &client);
    assert!(app.prompt.is_none());
    assert_eq!(fs::read_to_string(&new_target).unwrap(), PROC_SENTINEL);
    assert_eq!(fs::read(&target).unwrap(), b"KEEP ORIGINAL CONTENT");

    // Confirm overwrite with 'y' after Enter -> existing stage.
    app.handle_key(key('s'), &client);
    app.handle_key(plain(KeyCode::Enter), &client);
    assert_eq!(
        app.prompt.as_ref().map(|p| p.stage),
        Some(PromptStage::Overwrite)
    );
    app.handle_key(key('y'), &client);
    assert!(app.prompt.is_none());
    assert_eq!(fs::read_to_string(&target).unwrap(), PROC_SENTINEL);

    // Raw view save writes exact raw layer, not processed.
    app.handle_key(plain(KeyCode::Tab), &client);
    app.handle_key(key('s'), &client);
    app.handle_key(plain(KeyCode::Enter), &client);
    assert_eq!(
        app.prompt.as_ref().map(|p| p.stage),
        Some(PromptStage::Overwrite)
    );
    app.handle_key(plain(KeyCode::Enter), &client); // Enter confirms overwrite too
    assert_eq!(fs::read_to_string(&target).unwrap(), RAW_SENTINEL);

    // Only explicit files exist; no hidden history files created anywhere in dir.
    let mut expected_files = vec![new_target, target];
    expected_files.sort();
    assert_eq!(list_all_files_recursive(dir.path()), expected_files);
}

#[test]
fn save_plus_copy_performs_both_and_reports_each_result() {
    let dir = TempDir::new("save-plus-copy");

    // 1. Both succeed.
    {
        let client = FakeClient::new(finished_snapshot(RAW_SENTINEL, PROC_SENTINEL));
        let mut app = AppState::new();
        app.apply_snapshot(finished_snapshot(RAW_SENTINEL, PROC_SENTINEL));
        let target = dir.path().join("both-ok.txt");
        app.default_save_path = target.clone();
        let copied = Arc::new(Mutex::new(Vec::new()));
        app.set_copy_handler(Some(recording_copy_handler(&copied, None)));

        app.handle_key(key('b'), &client);
        assert!(app.prompt.is_some());
        assert!(app.save_then_copy);
        assert!(!target.exists(), "no file written until prompt confirmed");

        app.handle_key(plain(KeyCode::Enter), &client);
        assert!(app.prompt.is_none());
        assert!(!app.save_then_copy);
        assert_eq!(fs::read_to_string(&target).unwrap(), PROC_SENTINEL);
        assert_eq!(lock(&copied).as_slice(), &[PROC_SENTINEL.to_owned()]);
        assert_eq!(app.status_kind, StatusKind::Success);
        let status = app.status_message.as_deref().unwrap_or("");
        assert!(status.contains("Saved"), "save part in status: {status}");
        assert!(status.contains("Copied"), "copy part in status: {status}");
    }

    // 2. Save fails (missing parent dir) but Copy still runs and both results are reported.
    {
        let client = FakeClient::new(finished_snapshot(RAW_SENTINEL, PROC_SENTINEL));
        let mut app = AppState::new();
        app.apply_snapshot(finished_snapshot(RAW_SENTINEL, PROC_SENTINEL));
        let bad_target = dir.path().join("missing-parent").join("nope.txt");
        app.default_save_path = bad_target;
        let copied = Arc::new(Mutex::new(Vec::new()));
        app.set_copy_handler(Some(recording_copy_handler(&copied, None)));

        app.handle_key(key('b'), &client);
        app.handle_key(plain(KeyCode::Enter), &client);

        assert_eq!(lock(&copied).as_slice(), &[PROC_SENTINEL.to_owned()]);
        assert_eq!(app.status_kind, StatusKind::Error);
        let status = app.status_message.as_deref().unwrap_or("");
        assert!(
            status.contains("Save failed") || status.contains("does not exist"),
            "{status}"
        );
        assert!(
            status.contains("Copied"),
            "copy still reported on save failure: {status}"
        );
        assert!(!status.contains(RAW_SENTINEL) && !status.contains(PROC_SENTINEL));
        assert!(!dir.path().join("missing-parent").exists());
    }

    // 3. Copy fails (clipboard unavailable) but Save still writes and both results are reported.
    {
        let client = FakeClient::new(finished_snapshot(RAW_SENTINEL, PROC_SENTINEL));
        let mut app = AppState::new();
        app.apply_snapshot(finished_snapshot(RAW_SENTINEL, PROC_SENTINEL));
        let target = dir.path().join("saved-copy-failed.txt");
        app.default_save_path = target.clone();
        app.set_copy_handler(Some(recording_copy_handler(
            &Arc::new(Mutex::new(Vec::new())),
            Some("clipboard unavailable: wl-copy not found on PATH"),
        )));

        app.handle_key(key('b'), &client);
        app.handle_key(plain(KeyCode::Enter), &client);

        assert_eq!(fs::read_to_string(&target).unwrap(), PROC_SENTINEL);
        assert_eq!(app.status_kind, StatusKind::Error);
        let status = app.status_message.as_deref().unwrap_or("");
        assert!(status.contains("Saved"), "save success reported: {status}");
        assert!(
            status.contains("Copy failed") && status.contains("unavailable"),
            "copy failure reported clearly: {status}"
        );
        assert!(!status.contains(PROC_SENTINEL));
    }
}

#[test]
fn copy_and_save_errors_in_status_never_leak_transcript_or_terminal_garbage() {
    let hostile_transcript = format!(
        "TOP_SECRET_SENTINEL_55AA\u{1b}[31mRED\nnul:\0\n{}",
        "word ".repeat(20)
    );
    let client = FakeClient::new(finished_snapshot(
        &hostile_transcript,
        &format!("{hostile_transcript} processed"),
    ));
    let mut app = AppState::new();
    app.apply_snapshot(finished_snapshot(
        &hostile_transcript,
        &format!("{hostile_transcript} processed"),
    ));

    // Handler error string accidentally includes transcript -> AppState redacts it from status.
    app.set_copy_handler(Some(Arc::new(move |_| {
        Err(format!("helper failed: {hostile_transcript}"))
    })));
    app.handle_key(key('c'), &client);
    assert_eq!(app.status_kind, StatusKind::Error);
    let status = app.status_message.clone().unwrap_or_default();
    assert!(
        !status.contains("TOP_SECRET_SENTINEL_55AA") && !status.contains("word word"),
        "status leaked transcript: {status}"
    );
    // Transcript pane intentionally displays transcript; status pane must not leak it.
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).expect("terminal");
    terminal
        .draw(|frame| ui::render(frame, &app))
        .expect("draw");
    let buf = terminal.backend().buffer();
    let status_area = ui::layout_areas(ratatui::layout::Rect::new(0, 0, 100, 30)).status;
    let mut status_area_text = String::new();
    for y in status_area.top()..status_area.bottom() {
        for x in status_area.left()..status_area.right() {
            status_area_text.push_str(buf[(x, y)].symbol());
        }
    }
    assert!(
        !status_area_text.contains("TOP_SECRET_SENTINEL_55AA"),
        "status pane leaked transcript: {status_area_text}"
    );
    let screen = screen_text(&app, 100, 30);
    assert!(
        !screen.contains('\u{1b}'),
        "escape byte emitted to screen cells"
    );
    assert!(!screen.contains('\0'), "NUL byte emitted to screen cells");

    // Default save handler failing on missing directory produces clear error without transcript.
    let dir = TempDir::new("save-err-clean");
    app.default_save_path = dir.path().join("missing").join("out.txt");
    app.handle_key(key('s'), &client);
    app.handle_key(plain(KeyCode::Enter), &client);
    assert_eq!(app.status_kind, StatusKind::Error);
    let status = app.status_message.clone().unwrap_or_default();
    assert!(
        status.contains("Save failed") && status.contains("does not exist"),
        "{status}"
    );
    assert!(!status.contains("TOP_SECRET_SENTINEL_55AA"));
    assert!(!dir.path().join("missing").exists());
}

#[test]
fn unavailable_clipboard_reports_clear_status_and_tui_keeps_working() {
    let client = FakeClient::new(finished_snapshot(RAW_SENTINEL, PROC_SENTINEL));
    let mut app = AppState::new();
    app.apply_snapshot(finished_snapshot(RAW_SENTINEL, PROC_SENTINEL));
    app.set_copy_handler(Some(Arc::new(|_| {
        Err("clipboard unavailable: XDG_SESSION_TYPE is unset or unsupported".to_owned())
    })));

    app.handle_key(key('c'), &client);
    assert_eq!(app.status_kind, StatusKind::Error);
    assert!(
        app.status_message
            .as_deref()
            .unwrap_or("")
            .contains("unavailable"),
        "status: {:?}",
        app.status_message
    );
    assert!(!app.should_quit);
    assert!(app.prompt.is_none());

    // Save still works while clipboard is unavailable.
    let dir = TempDir::new("clip-unavail-save");
    let target = dir.path().join("still-saves.txt");
    app.default_save_path = target.clone();
    app.handle_key(key('s'), &client);
    app.handle_key(plain(KeyCode::Enter), &client);
    assert_eq!(fs::read_to_string(&target).unwrap(), PROC_SENTINEL);
    assert_eq!(app.status_kind, StatusKind::Success);

    // Tab and Discard still function.
    app.handle_key(plain(KeyCode::Tab), &client);
    assert_eq!(app.view, TranscriptView::Raw);
    app.handle_key(key('d'), &client);
    assert_eq!(app.phase(), SessionPhase::Idle);
    assert!(app.snapshot.raw_text.is_empty());
}

#[test]
fn one_mib_hostile_transcript_copies_and_saves_exact_text_via_tui_actions() {
    let mut text = String::from("-hostile leading flag\n\t\x1b[0m\0\nسلام\u{200c}دنیا\n");
    while text.len() < 1024 * 1024 {
        text.push_str("alpha beta gamma delta, Persian متن فارسی و نیم\u{200c}فاصله\n");
    }
    let raw = format!("-raw-{text}");
    let client = FakeClient::new(finished_snapshot(&raw, &text));
    let mut app = AppState::new();
    app.apply_snapshot(finished_snapshot(&raw, &text));

    let dir = TempDir::new("mib-tui");
    let target = dir.path().join("megabyte.txt");
    app.default_save_path = target.clone();

    // Copy via real ClipboardSink-style closure writing into a recording buffer (exact text).
    let copied_bytes = Arc::new(Mutex::new(Vec::<u8>::new()));
    let cb = Arc::clone(&copied_bytes);
    app.set_copy_handler(Some(Arc::new(move |t: &str| {
        lock(&cb).extend_from_slice(t.as_bytes());
        Ok(())
    })));

    app.handle_key(key('c'), &client);
    assert_eq!(lock(&copied_bytes).as_slice(), text.as_bytes());

    app.handle_key(key('s'), &client);
    app.handle_key(plain(KeyCode::Enter), &client);
    assert_eq!(fs::read(&target).unwrap(), text.as_bytes());

    // Raw view Copy and Save.
    lock(&copied_bytes).clear();
    app.handle_key(plain(KeyCode::Tab), &client);
    app.handle_key(key('c'), &client);
    assert_eq!(lock(&copied_bytes).as_slice(), raw.as_bytes());

    app.handle_key(key('s'), &client);
    app.handle_key(plain(KeyCode::Enter), &client);
    assert_eq!(
        app.prompt.as_ref().map(|p| p.stage),
        Some(PromptStage::Overwrite)
    );
    app.handle_key(key('y'), &client);
    assert_eq!(fs::read(&target).unwrap(), raw.as_bytes());

    // Exactly one chosen output file; no temp or hidden history files remain.
    assert_eq!(list_all_files_recursive(dir.path()), vec![target]);
}
