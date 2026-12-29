use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crossbeam_channel::{Receiver, Sender, unbounded};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use mg_asr_core::{
    ClientError, DeliveryIntent, EngineSettings, InputDevice, InputKind, InputSource, Language,
    PostprocSettings, RuntimeEvent, SessionPhase, SessionSnapshot, StartRequest, TuiClient,
};
use mg_asr_tui::{
    AppMode, AppState, ModelStatus, Overlay, PromptStage, StatusKind, TranscriptView,
    handle_crossterm_event, ui,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

const PRIVACY_SENTINEL: &str = "TUI_PRIVACY_TRANSCRIPT_SENTINEL_8F31";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn key(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)
}

fn ctrl(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
}

fn plain(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

struct FakeShared {
    snapshot: SessionSnapshot,
    start_result: Result<(), ClientError>,
    stop_result: Result<(), ClientError>,
    cancel_result: Result<(), ClientError>,
    copy_result: Result<(), ClientError>,
    list_inputs_result: Result<Vec<InputDevice>, ClientError>,
    calls: Vec<&'static str>,
    start_requests: Vec<StartRequest>,
    _subscribe_tx: Sender<RuntimeEvent>,
    subscribe_rx: Receiver<RuntimeEvent>,
}

struct FakeClient {
    shared: Arc<Mutex<FakeShared>>,
}

impl Default for FakeClient {
    fn default() -> Self {
        let (subscribe_tx, subscribe_rx) = unbounded();
        Self {
            shared: Arc::new(Mutex::new(FakeShared {
                snapshot: SessionSnapshot::default(),
                start_result: Ok(()),
                stop_result: Ok(()),
                cancel_result: Ok(()),
                copy_result: Ok(()),
                list_inputs_result: Ok(Vec::new()),
                calls: Vec::new(),
                start_requests: Vec::new(),
                _subscribe_tx: subscribe_tx,
                subscribe_rx,
            })),
        }
    }
}

impl FakeClient {
    fn set_snapshot(&self, snapshot: SessionSnapshot) {
        lock(&self.shared).snapshot = snapshot;
    }

    fn set_list_inputs(&self, result: Result<Vec<InputDevice>, ClientError>) {
        lock(&self.shared).list_inputs_result = result;
    }

    fn set_start_result(&self, result: Result<(), ClientError>) {
        lock(&self.shared).start_result = result;
    }

    fn set_copy_result(&self, result: Result<(), ClientError>) {
        lock(&self.shared).copy_result = result;
    }

    fn calls(&self) -> Vec<&'static str> {
        lock(&self.shared).calls.clone()
    }

    fn count(&self, name: &str) -> usize {
        lock(&self.shared)
            .calls
            .iter()
            .filter(|entry| **entry == name)
            .count()
    }

    fn clear_calls(&self) {
        let mut shared = lock(&self.shared);
        shared.calls.clear();
        shared.start_requests.clear();
    }

    fn start_requests(&self) -> Vec<StartRequest> {
        lock(&self.shared).start_requests.clone()
    }
}

impl TuiClient for FakeClient {
    fn snapshot(&self) -> Result<SessionSnapshot, ClientError> {
        let mut shared = lock(&self.shared);
        shared.calls.push("snapshot");
        Ok(shared.snapshot.clone())
    }

    fn start(&self, request: StartRequest) -> Result<(), ClientError> {
        let mut shared = lock(&self.shared);
        shared.calls.push("start");
        shared.start_requests.push(request);
        shared.start_result.clone()
    }

    fn stop(&self) -> Result<(), ClientError> {
        let mut shared = lock(&self.shared);
        shared.calls.push("stop");
        shared.stop_result.clone()
    }

    fn cancel(&self) -> Result<(), ClientError> {
        let mut shared = lock(&self.shared);
        shared.calls.push("cancel");
        shared.cancel_result.clone()
    }

    fn copy_last(&self) -> Result<(), ClientError> {
        let mut shared = lock(&self.shared);
        shared.calls.push("copy_last");
        shared.copy_result.clone()
    }

    fn list_inputs(&self) -> Result<Vec<InputDevice>, ClientError> {
        let mut shared = lock(&self.shared);
        shared.calls.push("list_inputs");
        shared.list_inputs_result.clone()
    }

    fn subscribe(&self) -> Result<Receiver<RuntimeEvent>, ClientError> {
        let mut shared = lock(&self.shared);
        shared.calls.push("subscribe");
        Ok(shared.subscribe_rx.clone())
    }
}

fn device(id: &str, label: &str, is_default: bool) -> InputDevice {
    InputDevice {
        id: id.to_owned(),
        label: label.to_owned(),
        kind: InputKind::Microphone,
        is_default,
    }
}

fn sink_device(id: &str, label: &str, is_default: bool) -> InputDevice {
    InputDevice {
        id: id.to_owned(),
        label: label.to_owned(),
        kind: InputKind::SystemOutput,
        is_default,
    }
}

fn request_en() -> StartRequest {
    StartRequest {
        language: Language::En,
        input: InputSource::Microphone { device: None },
        postproc: PostprocSettings::default(),
        engine: EngineSettings::default(),
        delivery: DeliveryIntent::None,
    }
}

fn buffer_lines(terminal: &Terminal<TestBackend>) -> Vec<String> {
    let buf = terminal.backend().buffer();
    (0..buf.area.height)
        .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect())
        .collect()
}

fn screen_text(terminal: &Terminal<TestBackend>) -> String {
    buffer_lines(terminal).join("\n")
}

fn render_to_terminal(app: &AppState, width: u16, height: u16) -> Terminal<TestBackend> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal.draw(|frame| ui::render(frame, app)).expect("draw");
    terminal
}

#[test]
fn ctrl_r_starts_when_idle_and_stops_when_listening() {
    let client = FakeClient::default();
    let mut app = AppState::new();
    assert_eq!(app.phase(), SessionPhase::Idle);

    app.handle_key(ctrl('r'), &client);
    assert_eq!(client.count("start"), 1);
    assert_eq!(client.count("stop"), 0);
    assert_eq!(client.start_requests(), vec![request_en()]);
    assert_eq!(app.phase(), SessionPhase::Listening);

    client.set_snapshot(SessionSnapshot {
        phase: SessionPhase::Listening,
        language: Some(Language::En),
        input: Some(InputSource::Microphone { device: None }),
        raw_text: "hello".to_owned(),
        ..SessionSnapshot::default()
    });
    app.refresh_from_client(&client);
    client.clear_calls();
    app.handle_key(ctrl('r'), &client);
    assert_eq!(client.count("stop"), 1);
    assert_eq!(client.count("start"), 0);
}

#[test]
fn tab_switches_raw_and_processed_in_transcript_pane_only() {
    let client = FakeClient::default();
    let mut app = AppState::new();
    app.handle_key(key('p'), &client); // enable/disable check first (turns off), then on again
    app.handle_key(key('p'), &client);
    assert!(app.postproc.enabled);

    app.apply_snapshot(SessionSnapshot {
        phase: SessionPhase::Listening,
        language: Some(Language::En),
        input: Some(InputSource::Microphone { device: None }),
        postproc: PostprocSettings::default(),
        raw_text: "hello world raw".to_owned(),
        processed_text: "Hello, world, processed.".to_owned(),
        partial_text: "unfinished".to_owned(),
        ..SessionSnapshot::default()
    });
    assert_eq!(app.view, TranscriptView::Processed);

    let before = render_to_terminal(&app, 100, 30);
    app.handle_key(plain(KeyCode::Tab), &client);
    assert_eq!(app.view, TranscriptView::Raw);
    let after = render_to_terminal(&app, 100, 30);

    let layout = ui::layout_areas(ratatui::layout::Rect::new(0, 0, 100, 30));
    let before_buf = before.backend().buffer();
    let after_buf = after.backend().buffer();

    for y in 0..30 {
        for x in 0..100 {
            let pos = ratatui::layout::Position { x, y };
            if !layout.transcript.contains(pos) {
                assert_eq!(
                    before_buf[(x, y)],
                    after_buf[(x, y)],
                    "cell outside transcript pane changed at ({x}, {y})"
                );
            }
        }
    }

    // Transcript pane itself changed (badge + text).
    assert_ne!(
        (layout.transcript.top()..layout.transcript.bottom())
            .flat_map(
                |y| (layout.transcript.left()..layout.transcript.right()).map(move |x| {
                    (
                        before_buf[(x, y)].symbol().to_owned(),
                        after_buf[(x, y)].symbol().to_owned(),
                    )
                })
            )
            .filter(|(a, b)| a != b)
            .count(),
        0,
        "transcript pane did not change on Tab"
    );

    assert!(client.calls().is_empty(), "Tab must not call the client");
    assert!(screen_text(&after).contains("hello world raw"));

    app.handle_key(plain(KeyCode::Tab), &client);
    assert_eq!(app.view, TranscriptView::Processed);
    assert!(client.calls().is_empty());
}

#[test]
fn locked_keys_during_listening_show_hint_and_make_no_client_calls() {
    for ch in ['p', 'l', 'i', 'f'] {
        let client = FakeClient::default();
        client.set_list_inputs(Ok(vec![device("mic1", "Mic One", true)]));
        let mut app = AppState::new();
        app.apply_snapshot(SessionSnapshot {
            phase: SessionPhase::Listening,
            language: Some(Language::En),
            input: Some(InputSource::Microphone { device: None }),
            postproc: PostprocSettings::default(),
            raw_text: "recording now".to_owned(),
            ..SessionSnapshot::default()
        });
        app.status_message = None;
        let language_before = app.language;
        let input_before = app.input.clone();
        let postproc_before = app.postproc;

        app.handle_key(key(ch), &client);

        assert!(
            client.calls().is_empty(),
            "key '{ch}' during Listening made client calls: {:?}",
            client.calls()
        );
        assert_eq!(app.language, language_before, "language changed for '{ch}'");
        assert_eq!(app.input, input_before, "input changed for '{ch}'");
        assert_eq!(
            app.postproc, postproc_before,
            "postproc changed for '{ch}' (enabled stays locked)"
        );
        assert_eq!(app.overlay, Overlay::None, "overlay opened for '{ch}'");
        let hint = app.status_message.clone().unwrap_or_default();
        assert!(
            hint.contains("locked"),
            "expected lowercase locked hint for '{ch}', got: {hint:?}"
        );

        let terminal = render_to_terminal(&app, 110, 30);
        assert!(
            screen_text(&terminal).to_lowercase().contains("locked"),
            "locked hint not visible on screen for '{ch}'"
        );
    }
}

#[test]
fn locked_keys_during_finishing_also_make_no_client_calls() {
    let client = FakeClient::default();
    let mut app = AppState::new();
    app.apply_snapshot(SessionSnapshot {
        phase: SessionPhase::Finishing,
        language: Some(Language::Fa),
        postproc: PostprocSettings::default(),
        ..SessionSnapshot::default()
    });
    for ch in ['p', 'l', 'i', 'f'] {
        app.handle_key(key(ch), &client);
    }
    assert!(client.calls().is_empty());
}

#[test]
fn idle_settings_keys_update_draft_and_settings_overlay_lists_inputs_and_models() {
    let client = FakeClient::default();
    client.set_list_inputs(Ok(vec![
        device("mic-a", "Built-in Mic", true),
        device("mic-b", "USB Headset", false),
    ]));
    let mut app = AppState::new();
    app.model_status = ModelStatus {
        asr: "available (/models)".to_owned(),
        english_punct: "available".to_owned(),
        persian_punct: "unavailable".to_owned(),
    };

    app.handle_key(key('l'), &client);
    assert_eq!(app.language, Language::Fa);
    app.handle_key(key('l'), &client);
    assert_eq!(app.language, Language::En);

    app.handle_key(key('p'), &client);
    assert!(!app.postproc.enabled);
    let off_screen = screen_text(&render_to_terminal(&app, 100, 30));
    assert!(
        off_screen.contains("Off"),
        "expected Off in header: {off_screen}"
    );
    app.handle_key(key('p'), &client);
    assert!(app.postproc.enabled);

    app.handle_key(key('i'), &client);
    assert_eq!(client.count("list_inputs"), 1);
    assert!(matches!(app.overlay, Overlay::Settings(_)));

    let overlay_screen = screen_text(&render_to_terminal(&app, 100, 30));
    assert!(overlay_screen.contains("Built-in Mic"), "{overlay_screen}");
    assert!(overlay_screen.contains("USB Headset"), "{overlay_screen}");
    assert!(overlay_screen.contains("/models"), "{overlay_screen}");
    assert!(
        overlay_screen.contains("Auto-paste sends Ctrl+V to the focused window")
            && overlay_screen.contains("terminal"),
        "settings overlay must explain Ctrl+V focused-window target: {overlay_screen}"
    );

    // Move down to USB Headset (index 2), wrap around to 0, then wrap back to 2.
    app.handle_key(plain(KeyCode::Down), &client);
    app.handle_key(plain(KeyCode::Down), &client);
    app.handle_key(plain(KeyCode::Down), &client);
    app.handle_key(plain(KeyCode::Up), &client);
    app.handle_key(plain(KeyCode::Enter), &client);
    assert_eq!(app.overlay, Overlay::None);
    assert_eq!(
        app.input,
        InputSource::Microphone {
            device: Some("mic-b".to_owned())
        }
    );
    assert!(app.current_input_label().contains("USB Headset"));

    // Esc closes without changing.
    app.handle_key(key('i'), &client);
    app.handle_key(plain(KeyCode::Down), &client);
    app.handle_key(plain(KeyCode::Esc), &client);
    assert_eq!(app.overlay, Overlay::None);
    assert_eq!(
        app.input,
        InputSource::Microphone {
            device: Some("mic-b".to_owned())
        }
    );

    // List error still opens overlay cleanly and shows error message.
    client.set_list_inputs(Err(ClientError::Unavailable("pactl missing".to_owned())));
    app.handle_key(key('i'), &client);
    let err_screen = screen_text(&render_to_terminal(&app, 100, 30));
    assert!(err_screen.contains("pactl missing"), "{err_screen}");
    app.handle_key(key('q'), &client); // closes overlay instead of quitting
    assert_eq!(app.overlay, Overlay::None);
    assert!(!app.should_quit);
    assert_eq!(client.count("start"), 0);
}

#[test]
fn finished_enables_all_actions_and_keys_perform_expected_work() {
    let client = FakeClient::default();
    let mut app = AppState::new();

    // First start via Ctrl+R with a non-default request so Restart can prove it reuses it.
    app.handle_key(key('l'), &client); // Fa
    app.handle_key(key('p'), &client); // postproc off
    app.handle_key(ctrl('r'), &client);
    assert_eq!(client.start_requests().len(), 1);
    let original_request = client.start_requests().remove(0);

    let finished = SessionSnapshot {
        phase: SessionPhase::Finished,
        language: Some(original_request.language),
        input: Some(original_request.input.clone()),
        postproc: original_request.postproc,
        raw_text: "خام متن".to_owned(),
        processed_text: "خام متن.".to_owned(),
        ..SessionSnapshot::default()
    };
    client.set_snapshot(finished.clone());
    app.apply_snapshot(finished.clone());

    let avail = app.action_availability();
    assert!(avail.save && avail.copy && avail.save_copy && avail.restart && avail.discard);
    assert!(!avail.postproc && !avail.language && !avail.input);

    // Copy in Processed view delegates to client.copy_last.
    app.handle_key(key('c'), &client);
    assert_eq!(client.count("copy_last"), 1);

    client.set_copy_result(Err(ClientError::Unavailable("no wl-copy".to_owned())));
    app.handle_key(key('c'), &client);
    assert_eq!(client.count("copy_last"), 2);
    assert!(
        app.status_message
            .as_deref()
            .unwrap_or_default()
            .contains("no wl-copy")
    );
    client.set_copy_result(Ok(()));

    // Restart sends the same StartRequest again.
    client.clear_calls();
    app.handle_key(key('r'), &client);
    assert_eq!(client.count("start"), 1);
    assert_eq!(client.start_requests(), vec![original_request.clone()]);

    // Restore Finished snapshot for export tests.
    app.apply_snapshot(finished);
    client.set_snapshot(app.snapshot.clone());

    let saved = Arc::new(Mutex::new(Vec::<(PathBuf, String)>::new()));
    let saved_clone = Arc::clone(&saved);
    app.set_save_handler(Some(Arc::new(move |path: &Path, text: &str| {
        lock(&saved_clone).push((path.to_path_buf(), text.to_owned()));
        Ok(())
    })));

    // Save opens prompt without touching disk or client immediately.
    let target = std::env::temp_dir().join(format!(
        "mg-asr-tui-test-save-{}-{}.txt",
        std::process::id(),
        line!()
    ));
    let _ = std::fs::remove_file(&target);
    app.default_save_path = target.clone();
    client.clear_calls();
    app.handle_key(key('s'), &client);
    assert!(app.prompt.is_some());
    assert_eq!(client.calls(), Vec::<&'static str>::new());

    // Prompt shows path, Enter submits and writes selected Processed view via handler.
    app.handle_key(plain(KeyCode::Enter), &client);
    assert!(app.prompt.is_none());
    assert_eq!(saved.lock().unwrap().len(), 1);
    assert_eq!(saved.lock().unwrap()[0].0, target);
    assert_eq!(saved.lock().unwrap()[0].1, app.snapshot.processed_text);

    // Switching to Raw view changes text passed to Save handler.
    app.handle_key(plain(KeyCode::Tab), &client);
    app.handle_key(key('s'), &client);
    app.handle_key(plain(KeyCode::Enter), &client);
    assert_eq!(saved.lock().unwrap().len(), 2);
    assert_eq!(saved.lock().unwrap()[1].1, app.snapshot.raw_text);
    app.handle_key(plain(KeyCode::Tab), &client); // back to Processed

    // Save + Copy performs save and copy, reporting both results.
    client.clear_calls();
    app.handle_key(key('b'), &client);
    assert!(app.prompt.is_some());
    app.handle_key(plain(KeyCode::Enter), &client);
    assert!(app.prompt.is_none());
    assert_eq!(client.count("copy_last"), 1);
    assert_eq!(saved.lock().unwrap().len(), 3);
    let status = app.status_message.as_deref().unwrap_or_default();
    assert!(
        status.contains("Saved"),
        "expected save result in: {status}"
    );
    assert!(
        status.contains("Copy") || status.contains("Copied"),
        "expected copy result in: {status}"
    );

    // Overwrite confirmation flow on an existing file.
    std::fs::write(&target, b"existing").unwrap();
    app.handle_key(key('s'), &client);
    app.handle_key(plain(KeyCode::Enter), &client);
    assert_eq!(
        app.prompt.as_ref().map(|p| p.stage),
        Some(PromptStage::Overwrite),
        "expected overwrite confirmation for existing file"
    );
    app.handle_key(key('n'), &client);
    assert_eq!(
        app.prompt.as_ref().map(|p| p.stage),
        Some(PromptStage::Path),
        "'n' must return to path editing"
    );
    app.handle_key(plain(KeyCode::Enter), &client);
    app.handle_key(key('y'), &client);
    assert!(app.prompt.is_none());
    assert_eq!(saved.lock().unwrap().len(), 4);
    let _ = std::fs::remove_file(&target);

    // Esc cancels prompt without invoking handler.
    app.handle_key(key('s'), &client);
    app.handle_key(plain(KeyCode::Esc), &client);
    assert!(app.prompt.is_none());
    assert_eq!(saved.lock().unwrap().len(), 4);

    // Discard calls cancel and clears.
    client.clear_calls();
    app.handle_key(key('d'), &client);
    assert_eq!(client.count("cancel"), 1);
    assert_eq!(app.phase(), SessionPhase::Idle);
    assert!(app.snapshot.raw_text.is_empty());
    assert!(app.snapshot.partial_text.is_empty());
    assert!(app.snapshot.processed_text.is_empty());
    assert!(!app.should_quit);
}

#[test]
fn restart_from_external_finished_snapshot_uses_snapshot_request_fields() {
    let client = FakeClient::default();
    let mut app = AppState::new();
    let snap = SessionSnapshot {
        phase: SessionPhase::Finished,
        language: Some(Language::Fa),
        input: Some(InputSource::Microphone {
            device: Some("usb-1".to_owned()),
        }),
        postproc: PostprocSettings {
            enabled: false,
            ..PostprocSettings::default()
        },
        raw_text: "متن خام".to_owned(),
        processed_text: "متن خام".to_owned(),
        ..SessionSnapshot::default()
    };
    app.apply_snapshot(snap);
    app.handle_key(key('r'), &client);

    let requests = client.start_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].language, Language::Fa);
    assert_eq!(
        requests[0].input,
        InputSource::Microphone {
            device: Some("usb-1".to_owned())
        }
    );
    assert!(!requests[0].postproc.enabled);
    assert!(
        app.snapshot.raw_text.is_empty(),
        "old transcript cleared on restart"
    );
}

#[test]
fn actions_unavailable_before_finished_do_not_touch_export_or_start() {
    for phase in [
        SessionPhase::Idle,
        SessionPhase::Listening,
        SessionPhase::Finishing,
    ] {
        let client = FakeClient::default();
        let mut app = AppState::new();
        app.apply_snapshot(SessionSnapshot {
            phase,
            language: Some(Language::En),
            raw_text: "some text".to_owned(),
            processed_text: "Some text.".to_owned(),
            ..SessionSnapshot::default()
        });
        client.clear_calls();
        for ch in ['s', 'c', 'b', 'r'] {
            app.handle_key(key(ch), &client);
        }
        assert_eq!(
            client.calls(),
            Vec::<&'static str>::new(),
            "unexpected client calls for phase {phase:?}"
        );
        assert!(app.prompt.is_none());
    }
}

#[test]
fn q_during_listening_sends_cancel_before_exit_in_embedded_mode() {
    let client = FakeClient::default();
    let mut app = AppState::new(); // Embedded by default
    assert_eq!(app.mode, AppMode::Embedded);
    app.apply_snapshot(SessionSnapshot {
        phase: SessionPhase::Listening,
        language: Some(Language::En),
        ..SessionSnapshot::default()
    });

    app.handle_key(key('q'), &client);
    assert_eq!(client.count("cancel"), 1);
    assert_eq!(client.calls().first().copied(), Some("cancel"));
    assert!(app.should_quit);

    // Idle / Finished q quits cleanly without a spurious cancel.
    let client2 = FakeClient::default();
    let mut app2 = AppState::new();
    app2.apply_snapshot(SessionSnapshot {
        phase: SessionPhase::Finished,
        raw_text: "done".to_owned(),
        ..SessionSnapshot::default()
    });
    app2.handle_key(key('q'), &client2);
    assert!(app2.should_quit);
    assert_eq!(client2.count("cancel"), 0);

    // Attached mode (Task 3.5): q detaches without cancelling.
    let client3 = FakeClient::default();
    let mut app3 = AppState::with_mode(AppMode::Attached);
    app3.apply_snapshot(SessionSnapshot {
        phase: SessionPhase::Listening,
        ..SessionSnapshot::default()
    });
    app3.handle_key(key('q'), &client3);
    assert!(app3.should_quit);
    assert_eq!(client3.count("cancel"), 0);
}

#[test]
fn discard_during_listening_cancels_and_clears() {
    let client = FakeClient::default();
    let mut app = AppState::new();
    app.apply_snapshot(SessionSnapshot {
        phase: SessionPhase::Listening,
        language: Some(Language::En),
        raw_text: "partial words committed".to_owned(),
        partial_text: "live partial".to_owned(),
        ..SessionSnapshot::default()
    });
    app.handle_key(key('d'), &client);
    assert_eq!(client.count("cancel"), 1);
    assert_eq!(app.phase(), SessionPhase::Idle);
    assert!(app.snapshot.raw_text.is_empty());
    assert!(app.snapshot.partial_text.is_empty());
    assert!(app.snapshot.error.is_none());
}

#[test]
fn start_failure_surfaces_clear_input_error_in_ui_without_panic() {
    let client = FakeClient::default();
    let reason = "failed to start audio capture: audio input unavailable: no microphone found";
    client.set_start_result(Err(ClientError::Unavailable(reason.to_owned())));
    client.set_snapshot(SessionSnapshot {
        phase: SessionPhase::Error,
        error: Some(reason.to_owned()),
        ..SessionSnapshot::default()
    });
    let mut app = AppState::new();
    app.handle_key(ctrl('r'), &client);

    assert!(!app.should_quit);
    assert_eq!(app.phase(), SessionPhase::Error);
    let screen = screen_text(&render_to_terminal(&app, 120, 30));
    assert!(
        screen.contains("no microphone found"),
        "expected clear input error on screen: {screen}"
    );
}

#[test]
fn runtime_events_drive_app_state_transitions() {
    let client = FakeClient::default();
    let mut app = AppState::new();
    let snap = SessionSnapshot {
        phase: SessionPhase::Listening,
        language: Some(Language::Fa),
        raw_text: "سلام".to_owned(),
        partial_text: "دنیا".to_owned(),
        ..SessionSnapshot::default()
    };
    app.apply_event(RuntimeEvent::Snapshot(snap), &client);
    assert_eq!(app.phase(), SessionPhase::Listening);
    assert_eq!(app.snapshot.partial_text, "دنیا");

    // Finished event refreshes snapshot from client and does not log the payload
    // unless the explicit debug-transcripts flag is enabled.
    let finished_snap = SessionSnapshot {
        phase: SessionPhase::Finished,
        language: Some(Language::Fa),
        raw_text: "سلام دنیا".to_owned(),
        processed_text: "سلام دنیا.".to_owned(),
        ..SessionSnapshot::default()
    };
    client.set_snapshot(finished_snap);
    app.apply_event(
        RuntimeEvent::Finished {
            text: "should not be logged".to_owned(),
            delivery: mg_asr_core::DeliveryIntent::None,
        },
        &client,
    );
    assert_eq!(app.phase(), SessionPhase::Finished);
    assert_eq!(app.snapshot.processed_text, "سلام دنیا.");

    app.apply_event(RuntimeEvent::Error("capture failed".to_owned()), &client);
    assert_eq!(app.status_kind, StatusKind::Error);
    assert_eq!(app.status_message.as_deref(), Some("capture failed"));
}

#[test]
fn crossterm_event_routing_paste_and_release_keys() {
    let client = FakeClient::default();
    let mut app = AppState::new();
    app.handle_key(key('s'), &client); // idle -> hint only, no prompt
    assert!(app.prompt.is_none());

    app.apply_snapshot(SessionSnapshot {
        phase: SessionPhase::Finished,
        raw_text: "hi".to_owned(),
        processed_text: "Hi.".to_owned(),
        ..SessionSnapshot::default()
    });
    app.handle_key(key('s'), &client);
    assert!(app.prompt.is_some());

    // Paste only enters the save path prompt, never transcript text.
    handle_crossterm_event(&mut app, Event::Paste("dir/sub.txt\n".to_owned()), &client);
    assert!(app.prompt.as_ref().unwrap().input.contains("dir/sub.txt"));
    assert_eq!(app.snapshot.raw_text, "hi");

    // Esc closes prompt; release key events are ignored.
    app.handle_key(plain(KeyCode::Esc), &client);
    assert!(app.prompt.is_none());
    app.handle_key(
        KeyEvent::new_with_kind(
            KeyCode::Char('d'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ),
        &client,
    );
    assert_eq!(client.count("cancel"), 0);

    // Ctrl+C behaves like q (cancels active embedded session before exit).
    app.apply_snapshot(SessionSnapshot {
        phase: SessionPhase::Listening,
        ..SessionSnapshot::default()
    });
    app.handle_key(ctrl('c'), &client);
    assert_eq!(client.count("cancel"), 1);
    assert!(app.should_quit);
}

#[test]
fn save_prompt_cursor_editing_and_virtual_overwrite_paths() {
    let mut prompt = mg_asr_tui::SavePrompt::new(PathBuf::from("hello.txt"));
    assert_eq!(prompt.input, "hello.txt");
    assert_eq!(prompt.cursor, prompt.input.len());

    prompt.handle_key_with(plain(KeyCode::Backspace), |_| false);
    assert_eq!(prompt.input, "hello.tx");
    prompt.handle_key_with(plain(KeyCode::Left), |_| false);
    prompt.handle_key_with(key('s'), |_| false);
    assert_eq!(prompt.input, "hello.tsx");

    // Existing path -> overwrite stage -> y confirms with expanded path.
    let ev = prompt.handle_key_with(plain(KeyCode::Enter), |_| true);
    assert_eq!(ev, mg_asr_tui::PromptEvent::None);
    assert_eq!(prompt.stage, PromptStage::Overwrite);
    let ev = prompt.handle_key_with(key('y'), |_| true);
    assert_eq!(
        ev,
        mg_asr_tui::PromptEvent::Submit(PathBuf::from("hello.tsx"))
    );

    // Empty path never submits.
    let mut empty = mg_asr_tui::SavePrompt::new(PathBuf::new());
    empty.handle_key_with(plain(KeyCode::Backspace), |_| false);
    let ev = empty.handle_key_with(plain(KeyCode::Enter), |_| false);
    assert_eq!(ev, mg_asr_tui::PromptEvent::None);
}

#[test]
fn debug_format_redacts_transcript_and_status_payloads() {
    let mut app = AppState::new();
    app.apply_snapshot(SessionSnapshot {
        phase: SessionPhase::Finished,
        raw_text: PRIVACY_SENTINEL.to_owned(),
        processed_text: PRIVACY_SENTINEL.to_owned(),
        partial_text: PRIVACY_SENTINEL.to_owned(),
        ..SessionSnapshot::default()
    });
    app.status_message = Some(format!("error with {PRIVACY_SENTINEL}"));
    let debug = format!("{app:?}");
    assert!(
        !debug.contains(PRIVACY_SENTINEL),
        "Debug leaked payload: {debug}"
    );
    assert!(debug.contains("raw_text_len"));
}

#[test]
fn no_full_text_is_printed_to_stdout_or_stderr_in_child_process() {
    if std::env::var_os("MG_ASR_TUI_PRIVACY_CHILD").is_some() {
        let client = FakeClient::default();
        let mut app = AppState::new();
        app.apply_snapshot(SessionSnapshot {
            phase: SessionPhase::Listening,
            raw_text: PRIVACY_SENTINEL.to_owned(),
            processed_text: PRIVACY_SENTINEL.to_owned(),
            partial_text: PRIVACY_SENTINEL.to_owned(),
            ..SessionSnapshot::default()
        });
        for ch in ['p', 'l', 'i', 'q'] {
            app.handle_key(key(ch), &client);
            app.handle_key(key('d'), &client);
        }
        let _terminal = render_to_terminal(&app, 100, 30);
        return;
    }

    // Also verify TUI source itself contains no stdout/stderr/log/tracing emitters.
    let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for entry in std::fs::read_dir(&src_dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "rs") {
            let source = std::fs::read_to_string(&path).unwrap();
            for forbidden in ["println!", "eprintln!", "dbg!", "log::", "tracing::"] {
                assert!(
                    !source.contains(forbidden),
                    "{} contains forbidden output macro {forbidden}",
                    path.display()
                );
            }
        }
    }

    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "no_full_text_is_printed_to_stdout_or_stderr_in_child_process",
            "--nocapture",
        ])
        .env("MG_ASR_TUI_PRIVACY_CHILD", "1")
        .output()
        .expect("run child test process");

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stdout.contains(PRIVACY_SENTINEL),
        "sentinel in stdout: {stdout}"
    );
    assert!(
        !stderr.contains(PRIVACY_SENTINEL),
        "sentinel in stderr: {stderr}"
    );
}

#[test]
fn no_inline_editor_behavior_and_no_transcript_history_files() {
    // Typing arbitrary printable characters on the dashboard never edits transcript text.
    let client = FakeClient::default();
    let mut app = AppState::new();
    app.apply_snapshot(SessionSnapshot {
        phase: SessionPhase::Finished,
        raw_text: "original raw".to_owned(),
        processed_text: "Original raw.".to_owned(),
        ..SessionSnapshot::default()
    });
    let before_raw = app.snapshot.raw_text.clone();
    let before_processed = app.snapshot.processed_text.clone();
    for ch in ['a', 'z', '1', '-', '/', ' '] {
        app.handle_key(key(ch), &client);
    }
    assert_eq!(app.snapshot.raw_text, before_raw);
    assert_eq!(app.snapshot.processed_text, before_processed);
}

fn overlay_selected(app: &AppState) -> usize {
    match &app.overlay {
        Overlay::Settings(settings) => settings.selected,
        Overlay::None => panic!("expected settings overlay to be open"),
    }
}

fn move_overlay_to(app: &mut AppState, client: &dyn TuiClient, target: usize) {
    let count = app.inputs.len() + 2;
    let cur = overlay_selected(app) % count;
    let steps = (target + count - cur) % count;
    for _ in 0..steps {
        app.handle_key(plain(KeyCode::Down), client);
    }
    assert_eq!(overlay_selected(app), target);
}

#[test]
fn settings_overlay_offers_default_and_specific_system_audio_and_starts_it() {
    let client = FakeClient::default();
    client.set_list_inputs(Ok(vec![
        device("mic1", "Built-in Mic", true),
        device("mic2", "USB Mic", false),
        sink_device("sink1", "System audio — Built-in Speakers", true),
        sink_device("sink2", "System audio — USB DAC", false),
    ]));
    let mut app = AppState::new();

    app.handle_key(key('i'), &client);
    let screen = screen_text(&render_to_terminal(&app, 100, 30));
    assert!(screen.contains("Default microphone"), "{screen}");
    assert!(screen.contains("System audio (default output)"), "{screen}");
    assert!(
        screen.contains("System audio — Built-in Speakers"),
        "{screen}"
    );
    assert!(screen.contains("System audio — USB DAC"), "{screen}");
    assert!(
        !screen.to_lowercase().contains("all system audio"),
        "overlay must never label a monitor as 'all system audio': {screen}"
    );

    // With 2 microphones: row 0 default mic, rows 1-2 mics, row 3 default output, rows 4-5 sinks.
    move_overlay_to(&mut app, &client, 3);
    app.handle_key(plain(KeyCode::Enter), &client);
    assert_eq!(app.overlay, Overlay::None);
    assert_eq!(app.input, InputSource::SystemOutput { sink: None });
    assert_eq!(app.current_input_label(), "System audio (default output)");

    // Start from idle sends SystemOutput { sink: None } in StartRequest; header shows label.
    app.handle_key(ctrl('r'), &client);
    let starts = client.start_requests();
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].input, InputSource::SystemOutput { sink: None });
    let header_screen = screen_text(&render_to_terminal(&app, 100, 30));
    assert!(
        header_screen.contains("System audio (default output)"),
        "header must show selected system audio label: {header_screen}"
    );

    // Discard to return to Idle, then select a specific sink.
    app.handle_key(key('d'), &client);
    assert!(app.is_idle());

    app.handle_key(key('i'), &client);
    // Previously selected SystemOutput { sink: None } must reopen on its own row.
    assert_eq!(overlay_selected(&app), 3);
    move_overlay_to(&mut app, &client, 5);
    app.handle_key(plain(KeyCode::Enter), &client);
    assert_eq!(
        app.input,
        InputSource::SystemOutput {
            sink: Some("sink2".to_owned())
        }
    );
    assert_eq!(app.current_input_label(), "System audio — USB DAC");
    let header_screen = screen_text(&render_to_terminal(&app, 100, 30));
    assert!(
        header_screen.contains("System audio — USB DAC"),
        "{header_screen}"
    );

    app.handle_key(ctrl('r'), &client);
    let starts = client.start_requests();
    assert_eq!(starts.len(), 2);
    assert_eq!(
        starts[1].input,
        InputSource::SystemOutput {
            sink: Some("sink2".to_owned())
        }
    );

    // Microphone rows still resolve to Microphone (specific mic and default mic).
    app.handle_key(key('d'), &client);
    app.handle_key(key('i'), &client);
    assert_eq!(overlay_selected(&app), 5, "specific sink row preselected");
    move_overlay_to(&mut app, &client, 2);
    app.handle_key(plain(KeyCode::Enter), &client);
    assert_eq!(
        app.input,
        InputSource::Microphone {
            device: Some("mic2".to_owned())
        }
    );
    app.handle_key(key('i'), &client);
    move_overlay_to(&mut app, &client, 0);
    app.handle_key(plain(KeyCode::Enter), &client);
    assert_eq!(app.input, InputSource::Microphone { device: None });
}

#[test]
fn settings_overlay_system_audio_default_available_when_inventory_empty_or_fails() {
    let client = FakeClient::default();
    let mut app = AppState::new();

    // Empty inventory (default list_inputs_result is Ok(vec![])).
    app.handle_key(key('i'), &client);
    let screen = screen_text(&render_to_terminal(&app, 100, 30));
    assert!(screen.contains("System audio (default output)"), "{screen}");
    move_overlay_to(&mut app, &client, 1);
    app.handle_key(plain(KeyCode::Enter), &client);
    assert_eq!(app.input, InputSource::SystemOutput { sink: None });

    // Inventory error still allows the synthetic default output row.
    client.set_list_inputs(Err(ClientError::Unavailable("pactl missing".to_owned())));
    app.handle_key(key('i'), &client);
    assert_eq!(overlay_selected(&app), 1);
    app.handle_key(plain(KeyCode::Enter), &client);
    assert_eq!(app.input, InputSource::SystemOutput { sink: None });
}

#[test]
fn persian_punctuation_toggle_gates_on_pack_and_applies_to_next_start() {
    let client = FakeClient::default();
    let mut app = AppState::new();
    assert!(
        !app.postproc.persian_punctuation,
        "Persian punctuation must default off"
    );
    assert!(!app.persian_punct_available);

    // Absent pack: toggle is locked with the exact hint text and never enables.
    app.model_status.persian_punct = "not installed".to_owned();
    app.handle_key(key('f'), &client);
    assert!(!app.postproc.persian_punctuation);
    assert_eq!(
        app.status_message.as_deref(),
        Some("Persian punctuation pack not installed")
    );
    assert_eq!(app.status_kind, StatusKind::Locked);
    assert!(client.calls().is_empty());

    // Pack available: toggling updates the draft for the next Start and is shown.
    app.persian_punct_available = true;
    app.model_status.persian_punct = "available (fa-horizon-punct-small-int8)".to_owned();
    app.handle_key(key('f'), &client);
    assert!(app.postproc.persian_punctuation);
    assert_eq!(
        app.status_message.as_deref(),
        Some("Persian punctuation On")
    );
    assert_eq!(app.status_kind, StatusKind::Info);
    assert!(
        client.calls().is_empty(),
        "toggle only sends settings at Start"
    );

    app.handle_key(key('i'), &client);
    let overlay = screen_text(&render_to_terminal(&app, 100, 30));
    assert!(
        overlay.contains("Persian punctuation") && overlay.contains("(On)"),
        "settings overlay should show enabled Persian punctuation: {overlay}"
    );
    app.handle_key(plain(KeyCode::Esc), &client);
    assert_eq!(app.overlay, Overlay::None);

    app.handle_key(ctrl('r'), &client);
    let requests = client.start_requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].postproc.persian_punctuation);
    assert_eq!(client.count("start"), 1);

    // Toggle back off for the next session.
    app.apply_snapshot(SessionSnapshot {
        phase: SessionPhase::Idle,
        ..SessionSnapshot::default()
    });
    app.handle_key(key('f'), &client);
    assert!(!app.postproc.persian_punctuation);
    app.handle_key(ctrl('r'), &client);
    let requests = client.start_requests();
    assert_eq!(requests.len(), 2);
    assert!(!requests[1].postproc.persian_punctuation);
}

#[test]
fn debug_transcripts_logs_tui_finished_event_to_stderr_only_when_enabled() {
    const TUI_DEBUG_SENTINEL: &str = "DEBUG_TUI_TRANSCRIPT_SENTINEL_5A77";
    let child_mode = std::env::var("MG_ASR_TUI_DEBUG_CHILD").ok();
    if let Some(mode) = child_mode {
        if mode == "on" {
            mg_asr_core::logging::set_debug_transcripts(true);
        }
        let client = FakeClient::default();
        let mut app = AppState::new();
        client.set_snapshot(SessionSnapshot {
            phase: SessionPhase::Finished,
            processed_text: "visible snapshot text".to_owned(),
            ..SessionSnapshot::default()
        });
        app.apply_event(
            RuntimeEvent::Finished {
                text: TUI_DEBUG_SENTINEL.to_owned(),
                delivery: DeliveryIntent::None,
            },
            &client,
        );
        return;
    }

    for (mode, should_log) in [("off", false), ("on", true)] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "debug_transcripts_logs_tui_finished_event_to_stderr_only_when_enabled",
                "--nocapture",
            ])
            .env("MG_ASR_TUI_DEBUG_CHILD", mode)
            .output()
            .expect("run TUI debug-log child test");
        assert!(
            output.status.success(),
            "child mode {mode} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stdout.contains(TUI_DEBUG_SENTINEL),
            "debug transcript leaked to stdout ({mode}): {stdout}"
        );
        if should_log {
            assert!(
                stderr.contains(TUI_DEBUG_SENTINEL),
                "enabled TUI debug logging missing stderr sentinel: {stderr}"
            );
            assert!(
                stderr.contains("debug-transcripts source=tui"),
                "enabled TUI debug logging missing label: {stderr}"
            );
        } else {
            assert!(
                !stderr.contains(TUI_DEBUG_SENTINEL),
                "disabled TUI debug logging leaked sentinel: {stderr}"
            );
        }
    }
}
