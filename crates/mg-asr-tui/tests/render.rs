use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use mg_asr_core::{
    ClientError, InputDevice, InputKind, InputSource, Language, PostprocSettings, SessionPhase,
    SessionSnapshot, StartRequest,
};
use mg_asr_tui::{
    AppState, ModelStatus, TranscriptView,
    ui::{self, UiLayout},
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;

struct NullClient;

impl mg_asr_core::TuiClient for NullClient {
    fn snapshot(&self) -> Result<SessionSnapshot, ClientError> {
        Ok(SessionSnapshot::default())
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
        Ok(())
    }
    fn list_inputs(&self) -> Result<Vec<InputDevice>, ClientError> {
        Ok(Vec::new())
    }
    fn subscribe(
        &self,
    ) -> Result<crossbeam_channel::Receiver<mg_asr_core::RuntimeEvent>, ClientError> {
        Ok(crossbeam_channel::unbounded().1)
    }
}

fn area_lines(buffer: &Buffer, area: Rect) -> Vec<String> {
    (area.top()..area.bottom())
        .map(|y| {
            (area.left()..area.right())
                .map(|x| buffer[(x, y)].symbol())
                .collect()
        })
        .collect()
}

fn area_text(buffer: &Buffer, area: Rect) -> String {
    area_lines(buffer, area).join("\n")
}

/// Concatenated symbols per visual row inside `area`, with trailing layout blanks trimmed per row.
fn visual_rows_text(buffer: &Buffer, area: Rect) -> String {
    let mut out = String::new();
    for y in area.top()..area.bottom() {
        let mut row = String::new();
        for x in area.left()..area.right() {
            row.push_str(buffer[(x, y)].symbol());
        }
        let trimmed = row.trim_end_matches(' ');
        if !trimmed.trim().is_empty() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(trimmed);
        }
    }
    out
}

/// All non-whitespace characters inside `area` in row-major cell order.
fn non_whitespace_chars(buffer: &Buffer, area: Rect) -> String {
    let mut out = String::new();
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            for ch in buffer[(x, y)].symbol().chars() {
                if !ch.is_whitespace() {
                    out.push(ch);
                }
            }
        }
    }
    out
}

fn transcript_inner(area: Rect) -> Rect {
    Rect::new(
        area.x.saturating_add(1),
        area.y.saturating_add(1),
        area.width.saturating_sub(2),
        area.height.saturating_sub(2),
    )
}

fn render(app: &AppState, width: u16, height: u16) -> Terminal<TestBackend> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal.draw(|frame| ui::render(frame, app)).expect("draw");
    terminal
}

#[test]
fn header_shows_phase_language_input_label_and_postproc_on_off() {
    let mut app = AppState::new();
    for (phase, expected) in [
        (SessionPhase::Idle, "Idle"),
        (SessionPhase::Listening, "Listening"),
        (SessionPhase::Finishing, "Finishing"),
        (SessionPhase::Finished, "Finished"),
        (SessionPhase::Error, "Error"),
    ] {
        app.apply_snapshot(SessionSnapshot {
            phase,
            language: Some(Language::En),
            input: Some(InputSource::Microphone { device: None }),
            postproc: PostprocSettings::default(),
            error: (phase == SessionPhase::Error).then(|| "capture source disappeared".to_owned()),
            ..SessionSnapshot::default()
        });
        let terminal = render(&app, 110, 32);
        let layout = ui::layout_areas(Rect::new(0, 0, 110, 32));
        let header = area_text(terminal.backend().buffer(), layout.header);
        assert!(
            header.contains(expected),
            "missing phase {expected} in: {header}"
        );
        assert!(
            header.contains("English") || header.contains("en"),
            "missing lang: {header}"
        );
        assert!(
            header.contains("Default microphone"),
            "missing input label: {header}"
        );
        assert!(header.contains("On"), "missing postproc On: {header}");
    }

    // Specific selected input uses its InputDevice label from cached inventory; postproc Off.
    app.inputs.push(InputDevice {
        id: "usb-mic".to_owned(),
        label: "Studio USB Microphone".to_owned(),
        kind: InputKind::Microphone,
        is_default: false,
    });
    app.language = Language::Fa;
    app.input = InputSource::Microphone {
        device: Some("usb-mic".to_owned()),
    };
    app.postproc.enabled = false;
    app.apply_snapshot(SessionSnapshot {
        phase: SessionPhase::Idle,
        postproc: PostprocSettings {
            enabled: false,
            ..PostprocSettings::default()
        },
        ..SessionSnapshot::default()
    });

    let terminal = render(&app, 110, 32);
    let layout = ui::layout_areas(Rect::new(0, 0, 110, 32));
    let header = area_text(terminal.backend().buffer(), layout.header);
    assert!(
        header.contains("Fa") || header.contains("fa") || header.contains("Persian"),
        "missing fa: {header}"
    );
    assert!(
        header.contains("Studio USB Microphone"),
        "missing input label: {header}"
    );
    assert!(header.contains("Off"), "missing postproc Off: {header}");
}

#[test]
fn listening_partial_is_dimmed_and_committed_is_not() {
    for (view, committed_text) in [
        (TranscriptView::Raw, "committed sentence"),
        (TranscriptView::Processed, "Committed sentence."),
    ] {
        let mut app = AppState::new();
        app.view = view;
        app.apply_snapshot(SessionSnapshot {
            phase: SessionPhase::Listening,
            language: Some(Language::En),
            raw_text: "committed sentence".to_owned(),
            processed_text: "Committed sentence.".to_owned(),
            partial_text: "dim partial words".to_owned(),
            ..SessionSnapshot::default()
        });

        let terminal = render(&app, 80, 24);
        let buf = terminal.backend().buffer();
        let layout = ui::layout_areas(Rect::new(0, 0, 80, 24));
        let inner = transcript_inner(layout.transcript);

        let mut committed_row = None;
        let mut partial_row = None;
        for y in inner.top()..inner.bottom() {
            let line: String = (inner.left()..inner.right())
                .map(|x| buf[(x, y)].symbol())
                .collect();
            if line.contains(committed_text) {
                committed_row = Some((y, line.clone()));
            }
            if line.contains("dim partial words") {
                partial_row = Some((y, line));
            }
        }

        let (cy, cline) = committed_row.expect("committed text visible in pane");
        let (py, pline) = partial_row.expect("partial text visible in pane");

        let cx_start = u16::try_from(cline.find(committed_text).unwrap()).unwrap();
        for offset in 0..u16::try_from(committed_text.len()).unwrap() {
            let cell = &buf[(inner.left() + cx_start + offset, cy)];
            assert!(
                !cell.modifier.contains(Modifier::DIM),
                "committed char at offset {offset} must not be dim"
            );
        }

        let px_start = u16::try_from(pline.find("dim partial words").unwrap()).unwrap();
        for offset in 0..u16::try_from("dim partial words".len()).unwrap() {
            let cell = &buf[(inner.left() + px_start + offset, py)];
            assert!(
                cell.modifier.contains(Modifier::DIM),
                "partial char at offset {offset} must be dim"
            );
        }
    }
}

#[test]
fn transcript_pane_badge_switches_between_raw_and_processed_only() {
    let mut app = AppState::new();
    app.apply_snapshot(SessionSnapshot {
        phase: SessionPhase::Finished,
        language: Some(Language::En),
        raw_text: "raw lowercase without punctuation".to_owned(),
        processed_text: "Raw lowercase, with punctuation.".to_owned(),
        ..SessionSnapshot::default()
    });

    let processed_term = render(&app, 90, 24);
    let layout = ui::layout_areas(Rect::new(0, 0, 90, 24));
    let processed_pane = area_text(processed_term.backend().buffer(), layout.transcript);
    assert!(
        processed_pane.contains("Processed"),
        "badge: {processed_pane}"
    );
    assert!(
        !processed_pane.contains("Polish"),
        "no Polish badge in v1.0: {processed_pane}"
    );
    assert!(
        processed_pane.contains("Raw lowercase, with punctuation."),
        "processed text: {processed_pane}"
    );

    let client = NullClient;
    app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &client);
    assert_eq!(app.view, TranscriptView::Raw);
    let raw_term = render(&app, 90, 24);
    let raw_pane = area_text(raw_term.backend().buffer(), layout.transcript);
    assert!(raw_pane.contains("Raw"), "badge: {raw_pane}");
    assert!(
        raw_pane.contains("raw lowercase without punctuation"),
        "raw text: {raw_pane}"
    );

    // Non-transcript panes identical.
    for (name, area) in [
        ("header", layout.header),
        ("status", layout.status),
        ("footer", layout.footer),
    ] {
        assert_eq!(
            area_text(processed_term.backend().buffer(), area),
            area_text(raw_term.backend().buffer(), area),
            "{name} changed on Tab"
        );
    }
}

#[test]
fn ten_thousand_char_transcript_wraps_and_clips_without_panic() {
    let mut long_text = String::new();
    for i in 0..320 {
        if i % 10 == 0 {
            long_text.push_str(&"supercalifragilisticexpialidociouslongword".repeat(5));
            long_text.push(' ');
        } else if i % 7 == 0 {
            long_text.push_str("سلام دنیا متن طولانی برای آزمون پیچش ");
        } else {
            long_text.push_str(&format!("word{i} "));
        }
    }
    long_text.push_str(&"z".repeat(2_000));
    assert!(long_text.chars().count() >= 10_000);

    for (w, h) in [(100, 30), (80, 24), (40, 15), (22, 10), (3, 3), (1, 1)] {
        for view in [TranscriptView::Raw, TranscriptView::Processed] {
            let mut app = AppState::new();
            app.view = view;
            app.apply_snapshot(SessionSnapshot {
                phase: SessionPhase::Finished,
                language: Some(Language::En),
                raw_text: long_text.clone(),
                processed_text: long_text.clone(),
                ..SessionSnapshot::default()
            });

            let client = NullClient;
            app.handle_key(
                KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
                &client,
            );
            app.handle_key(
                KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
                &client,
            );
            let mut terminal = render(&app, w, h);
            assert!(terminal.backend().buffer().area.width <= w);

            app.handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE), &client);
            app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &client);
            terminal
                .draw(|frame| ui::render(frame, &app))
                .expect("redraw");

            let layout = ui::layout_areas(Rect::new(0, 0, w, h));
            // Every buffer cell index remains valid and inside its area; transcript pane borders intact.
            let buf = terminal.backend().buffer();
            for y in layout.transcript.top()..layout.transcript.bottom() {
                for x in layout.transcript.left()..layout.transcript.right() {
                    assert!(!buf[(x, y)].symbol().is_empty());
                }
            }
        }
    }

    // Wrapped lines fill multiple rows of transcript pane rather than overflowing.
    let mut app = AppState::new();
    app.apply_snapshot(SessionSnapshot {
        phase: SessionPhase::Finished,
        raw_text: "alpha beta gamma ".repeat(800),
        processed_text: "alpha beta gamma ".repeat(800),
        ..SessionSnapshot::default()
    });
    let terminal = render(&app, 80, 30);
    let layout: UiLayout = ui::layout_areas(Rect::new(0, 0, 80, 30));
    let inner = transcript_inner(layout.transcript);
    let rendered = area_text(terminal.backend().buffer(), inner);
    assert!(
        rendered.matches("alpha").count() > 5,
        "expected wrapped content rows"
    );
}

#[test]
fn persian_text_renders_preserving_logical_characters() {
    let persian =
        "سلام دنیا، این یک متن فارسی است. می\u{200c}خواهم کتاب بخوانم و بنویسم؟ بله، حتماً!";
    let expected_non_ws: String = persian.chars().filter(|c| !c.is_whitespace()).collect();

    for width in [90, 50, 32] {
        for view in [TranscriptView::Raw, TranscriptView::Processed] {
            let mut app = AppState::new();
            app.view = view;
            app.language = Language::Fa;
            app.apply_snapshot(SessionSnapshot {
                phase: SessionPhase::Finished,
                language: Some(Language::Fa),
                raw_text: persian.to_owned(),
                processed_text: persian.to_owned(),
                ..SessionSnapshot::default()
            });

            let terminal = render(&app, width, 30);
            let layout = ui::layout_areas(Rect::new(0, 0, width, 30));
            let inner = transcript_inner(layout.transcript);
            let got_non_ws = non_whitespace_chars(terminal.backend().buffer(), inner);
            assert_eq!(
                got_non_ws, expected_non_ws,
                "logical Persian chars changed at width {width}, view {view:?}"
            );

            let words = visual_rows_text(terminal.backend().buffer(), inner);
            assert!(
                words.contains("سلام"),
                "expected intact first word in: {words}"
            );
        }
    }
}

#[test]
fn hostile_control_characters_are_neutralized_and_wrapped_inside_pane() {
    let hostile = format!(
        "-lead\u{1b}[2J\u{1b}]0;pwned\u{7}\nsecond\tline\u{0}\n\n{}\nend",
        "x".repeat(400)
    );
    let mut app = AppState::new();
    app.apply_snapshot(SessionSnapshot {
        phase: SessionPhase::Finished,
        raw_text: hostile.clone(),
        processed_text: hostile,
        ..SessionSnapshot::default()
    });

    let terminal = render(&app, 70, 25);
    let buf = terminal.backend().buffer();
    let layout = ui::layout_areas(Rect::new(0, 0, 70, 25));
    let inner = transcript_inner(layout.transcript);
    for y in inner.top()..inner.bottom() {
        for x in inner.left()..inner.right() {
            let sym = buf[(x, y)].symbol();
            assert!(!sym.contains('\u{1b}'), "escape byte written to cell");
            assert!(!sym.contains('\u{0}'), "NUL byte written to cell");
        }
    }
    let text = area_text(buf, inner);
    assert!(text.contains("second") && text.contains("line") && text.contains("end"));
}

#[test]
fn modal_prompts_render_hints_and_preserve_background() {
    let mut app = AppState::new();
    app.model_status = ModelStatus {
        asr: "available (/opt/models)".to_owned(),
        english_punct: "available".to_owned(),
        persian_punct: "not installed".to_owned(),
    };
    app.apply_snapshot(SessionSnapshot {
        phase: SessionPhase::Finished,
        language: Some(Language::En),
        raw_text: "background transcript".to_owned(),
        processed_text: "Background transcript.".to_owned(),
        ..SessionSnapshot::default()
    });

    // Settings overlay (list_inputs comes from the TuiClient)
    struct OverlayClient;
    impl mg_asr_core::TuiClient for OverlayClient {
        fn snapshot(&self) -> Result<SessionSnapshot, ClientError> {
            Ok(SessionSnapshot::default())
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
            Ok(())
        }
        fn list_inputs(&self) -> Result<Vec<InputDevice>, ClientError> {
            Ok(vec![InputDevice {
                id: "m1".to_owned(),
                label: "Overlay Mic".to_owned(),
                kind: InputKind::Microphone,
                is_default: false,
            }])
        }
        fn subscribe(
            &self,
        ) -> Result<crossbeam_channel::Receiver<mg_asr_core::RuntimeEvent>, ClientError> {
            Ok(crossbeam_channel::unbounded().1)
        }
    }
    let overlay_client = OverlayClient;
    app.apply_snapshot(SessionSnapshot {
        phase: SessionPhase::Idle,
        ..SessionSnapshot::default()
    });
    app.handle_key(
        KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE),
        &overlay_client,
    );
    app.handle_key(
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        &overlay_client,
    );
    // Re-open to assert screen and close cleanly.
    app.handle_key(
        KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE),
        &overlay_client,
    );
    let overlay_term = render(&app, 100, 30);
    let screen = area_text(overlay_term.backend().buffer(), Rect::new(0, 0, 100, 30));
    assert!(screen.contains("Overlay Mic"), "{screen}");
    assert!(screen.contains("/opt/models"), "{screen}");
    assert!(screen.contains("Enter"), "{screen}");
    app.handle_key(
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        &overlay_client,
    );
    let client = NullClient;

    // Save path prompt
    app.apply_snapshot(SessionSnapshot {
        phase: SessionPhase::Finished,
        raw_text: "background transcript".to_owned(),
        processed_text: "Background transcript.".to_owned(),
        ..SessionSnapshot::default()
    });
    app.handle_key(
        KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
        &client,
    );
    assert!(app.prompt.is_some());
    let prompt_term = render(&app, 100, 30);
    let prompt_screen = area_text(prompt_term.backend().buffer(), Rect::new(0, 0, 100, 30));
    assert!(prompt_screen.contains("Save"), "{prompt_screen}");
    assert!(prompt_screen.contains("Esc"), "{prompt_screen}");
    assert!(prompt_screen.contains("background") || prompt_screen.contains("Background"));
}

#[test]
fn postproc_off_keeps_raw_and_processed_identical_and_error_status_visible() {
    let mut app = AppState::new();
    app.postproc = PostprocSettings {
        enabled: false,
        ..PostprocSettings::default()
    };
    app.apply_snapshot(SessionSnapshot {
        phase: SessionPhase::Error,
        language: Some(Language::En),
        postproc: PostprocSettings {
            enabled: false,
            ..PostprocSettings::default()
        },
        raw_text: "plain raw output".to_owned(),
        processed_text: "plain raw output".to_owned(),
        error: Some("audio source lost: usb disconnected".to_owned()),
        ..SessionSnapshot::default()
    });

    let client = NullClient;
    let raw_term = render(&app, 100, 30);
    app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &client);
    let proc_term = render(&app, 100, 30);
    let layout: UiLayout = ui::layout_areas(Rect::new(0, 0, 100, 30));

    let raw_inner = visual_rows_text(
        raw_term.backend().buffer(),
        transcript_inner(layout.transcript),
    );
    let proc_inner = visual_rows_text(
        proc_term.backend().buffer(),
        transcript_inner(layout.transcript),
    );
    assert_eq!(raw_inner, proc_inner);
    assert!(area_text(proc_term.backend().buffer(), layout.status).contains("usb disconnected"));
}
