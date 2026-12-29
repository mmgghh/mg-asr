//! Ratatui rendering of the dashboard and modal dialogs.
//!
//! Rendering is read-only over `AppState`: it never calls clients and never writes
//! transcript text to stdout/stderr (it only draws into ratatui's in-memory buffer).

use std::borrow::Cow;

use mg_asr_core::SessionPhase;
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};

use crate::app::{
    AppState, Overlay, StatusKind, TranscriptView, language_name, on_off, phase_name,
};
use crate::prompt::PromptStage;

/// Main non-overlapping vertical regions of the dashboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiLayout {
    pub header: Rect,
    /// Outer rectangle of the transcript pane (includes borders and view badge).
    pub transcript: Rect,
    pub status: Rect,
    pub footer: Rect,
}

/// Compute dashboard regions for a terminal `area` (safe for any area size).
pub fn layout_areas(area: Rect) -> UiLayout {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // header (2 text lines + bottom rule)
            Constraint::Min(1),    // transcript pane
            Constraint::Length(2), // status + error line
            Constraint::Length(2), // key hints footer
        ])
        .split(area);
    UiLayout {
        header: chunks[0],
        transcript: chunks[1],
        status: chunks[2],
        footer: chunks[3],
    }
}

/// Draw the complete UI frame from `AppState`.
pub fn render(frame: &mut Frame<'_>, app: &AppState) {
    let area = frame.area();
    let layout = layout_areas(area);

    render_header(frame, layout.header, app);
    render_transcript(frame, layout.transcript, app);
    render_status(layout.status, frame, app);
    render_footer(frame, layout.footer, app);

    if matches!(app.overlay, Overlay::Settings(_)) {
        render_settings_overlay(frame, area, app);
    }
    if app.prompt.is_some() {
        render_save_prompt(frame, area, app);
    }
}

fn render_header(frame: &mut Frame<'_>, header: Rect, app: &AppState) {
    if header.height == 0 {
        return;
    }
    let phase = phase_name(app.phase());
    let lang = language_name(app.effective_language());
    let postproc = on_off(app.effective_postproc().enabled);
    let input_label = app.current_input_label();
    let mode = match app.mode {
        crate::app::AppMode::Embedded => "embedded",
        crate::app::AppMode::Attached => "attached",
    };

    let line1 = Line::from(vec![
        Span::styled("mg-asr", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(" | "),
        Span::styled(format!("Phase: {phase}"), phase_style(app.phase())),
        Span::raw(" | "),
        Span::raw(format!("Language: {lang}")),
        Span::raw(" | "),
        Span::raw(format!("Post-processing: {postproc}")),
    ]);
    let line2 = Line::from(vec![Span::raw(format!(
        "Input: {input_label} (mode: {mode})"
    ))]);

    let paragraph =
        Paragraph::new(vec![line1, line2]).block(Block::default().borders(Borders::BOTTOM));
    frame.render_widget(paragraph, header);
}

fn render_transcript(frame: &mut Frame<'_>, rect: Rect, app: &AppState) {
    let badge = format!(" Transcript [{}] ", app.view.label());
    let block = Block::bordered().title(Span::styled(
        badge,
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    ));
    let lines = transcript_lines(app);
    let paragraph = Paragraph::new(lines)
        .block(block)
        .wrap(Wrap { trim: true })
        .scroll((app.scroll, 0));
    frame.render_widget(paragraph, rect);
}

fn transcript_lines(app: &AppState) -> Vec<Line<'static>> {
    let (committed_src, partial_src) = match app.view {
        TranscriptView::Raw => (&app.snapshot.raw_text, &app.snapshot.partial_text),
        TranscriptView::Processed => (&app.snapshot.processed_text, &app.snapshot.partial_text),
    };

    if committed_src.is_empty() && partial_src.is_empty() {
        let hint = match app.phase() {
            SessionPhase::Idle => {
                "Press Ctrl+R to start dictation; l language, i input, p post-processing."
            }
            SessionPhase::Listening => "Listening... speak now.",
            SessionPhase::Finishing => "Finishing recognition...",
            SessionPhase::Finished => "Session finished with no speech text.",
            SessionPhase::Error => "Session failed; see error below. Press d to discard.",
        };
        return vec![Line::from(Span::styled(
            hint.to_owned(),
            Style::default().fg(Color::DarkGray),
        ))];
    }

    let committed = clean_for_display(committed_src);
    let partial = clean_for_display(partial_src);

    let committed_style = Style::default();
    let partial_style = Style::default().add_modifier(Modifier::DIM);

    let need_space = !committed.is_empty()
        && !committed
            .chars()
            .next_back()
            .is_some_and(char::is_whitespace)
        && !partial.is_empty()
        && !partial.chars().next().is_some_and(char::is_whitespace);

    let mut segments: Vec<(Cow<'_, str>, Style)> = Vec::with_capacity(3);
    if !committed.is_empty() {
        segments.push((committed, committed_style));
    }
    if !partial.is_empty() {
        if need_space {
            segments.push((Cow::Borrowed(" "), committed_style));
        }
        segments.push((partial, partial_style));
    }

    segments_to_lines(&segments)
}

fn segments_to_lines(segments: &[(Cow<'_, str>, Style)]) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut current: Vec<Span<'static>> = Vec::new();
    for (text, style) in segments {
        for (idx, part) in text.split('\n').enumerate() {
            if idx > 0 {
                lines.push(Line::from(std::mem::take(&mut current)));
            }
            if !part.is_empty() {
                current.push(Span::styled(part.to_owned(), *style));
            }
        }
    }
    if !current.is_empty() {
        lines.push(Line::from(current));
    }
    if lines.is_empty() {
        lines.push(Line::default());
    }
    lines
}

/// Replace C0/C1 control characters (except `\n`) so terminal escape sequences or NUL bytes
/// embedded in recognized/pasted text can never be emitted to the terminal. Leaves all
/// Persian formatting characters (ZWNJ/ZWJ/directional marks) untouched.
fn clean_for_display(text: &str) -> Cow<'_, str> {
    if !text.chars().any(|c| c.is_control()) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\n' => out.push('\n'),
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    Cow::Owned(out)
}

fn render_status(rect: Rect, frame: &mut Frame<'_>, app: &AppState) {
    if rect.height == 0 {
        return;
    }
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Length(1)])
        .split(rect);

    let (msg, msg_style) = match &app.status_message {
        Some(text) => (
            clean_for_display(text).into_owned(),
            status_style(app.status_kind),
        ),
        None => (
            "Ready — Ctrl+R start/stop, Tab view, p/l/i settings (idle), s/c/b save/copy"
                .to_owned(),
            Style::default().fg(Color::DarkGray),
        ),
    };
    if let Some(row) = rows.first().filter(|r| r.height > 0) {
        frame.render_widget(Paragraph::new(Line::raw(msg)).style(msg_style), *row);
    }

    if let Some(row) = rows.get(1).filter(|r| r.height > 0)
        && let Some(error) = &app.snapshot.error
    {
        let clean = clean_for_display(error);
        frame.render_widget(
            Paragraph::new(Line::raw(format!("Error: {clean}")))
                .style(Style::default().fg(Color::Red)),
            *row,
        );
    }
}

fn render_footer(frame: &mut Frame<'_>, rect: Rect, app: &AppState) {
    if rect.height == 0 {
        return;
    }
    let avail = app.action_availability();
    let mut row1_spans: Vec<Span<'static>> = Vec::new();

    if app.prompt.is_some() {
        let text = match app.prompt.as_ref().map(|p| p.stage) {
            Some(PromptStage::Overwrite) => {
                "Overwrite existing file?  y/Enter: overwrite   n/Esc: edit path"
            }
            _ => "Save prompt:  type path   Enter: confirm   Esc: cancel",
        };
        row1_spans.push(Span::styled(
            text.to_owned(),
            Style::default().fg(Color::Yellow),
        ));
    } else if matches!(app.overlay, Overlay::Settings(_)) {
        row1_spans.push(Span::styled(
            "Settings:  Up/Down or j/k select   Enter choose   u refresh   Esc/i close".to_owned(),
            Style::default().fg(Color::Yellow),
        ));
    } else {
        let on = Style::default().fg(Color::Green);
        let off = Style::default().fg(Color::DarkGray);
        let key_style = |enabled: bool| if enabled { on } else { off };

        row1_spans.push(Span::styled(
            "Ctrl+R".to_owned(),
            key_style(avail.start_stop),
        ));
        let toggle_word = match app.phase() {
            SessionPhase::Listening => ": stop",
            SessionPhase::Finishing => ": busy",
            _ => ": start",
        };
        row1_spans.push(Span::raw(toggle_word.to_owned()));
        row1_spans.push(Span::raw("   "));

        for (label, enabled) in [
            ("s: Save", avail.save),
            ("c: Copy", avail.copy),
            ("b: Save+Copy", avail.save_copy),
            ("r: Restart", avail.restart),
            ("d: Discard", avail.discard),
        ] {
            row1_spans.push(Span::styled(label.to_owned(), key_style(enabled)));
            row1_spans.push(Span::raw("   "));
        }
        row1_spans.push(Span::styled("q: Quit".to_owned(), on));

        // Insert settings hints on the left for Idle so l/i/p/f are discoverable.
        if app.is_idle() {
            let mut prefix = vec![
                Span::styled("l: lang", key_style(avail.language)),
                Span::raw("  "),
                Span::styled("i: input", key_style(avail.input)),
                Span::raw("  "),
                Span::styled("p: postproc", key_style(avail.postproc)),
                Span::raw("  "),
                Span::styled("f: fa punct", key_style(app.persian_punct_available)),
                Span::raw(" | "),
            ];
            prefix.append(&mut row1_spans);
            row1_spans = prefix;
        }
    }

    let row2 = Line::styled(
        "Tab: Raw/Processed   PgUp/PgDn: scroll   Home: top   Ctrl+C: quit".to_owned(),
        Style::default().fg(Color::Gray),
    );

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Length(1)])
        .split(rect);
    if let Some(first) = rows.first().filter(|r| r.height > 0) {
        frame.render_widget(Paragraph::new(Line::from(row1_spans)), *first);
    }
    if let Some(second) = rows.get(1).filter(|r| r.height > 0) {
        frame.render_widget(Paragraph::new(row2), *second);
    }
}

fn render_settings_overlay(frame: &mut Frame<'_>, area: Rect, app: &AppState) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let outer_w = area.width.min(78);
    let outer_h = area.height.min(24);
    let modal = centered_rect(area, outer_w, outer_h);
    frame.render_widget(Clear, modal);

    let block = Block::bordered().title(" Settings — inputs & models ");
    let inner = block.inner(modal);
    let inner_h = usize::from(inner.height);

    let lang = language_name(app.effective_language());
    let postproc = on_off(app.effective_postproc().enabled);
    let persian_label = if app.persian_punct_available {
        format!(
            "{} ({})",
            app.model_status.persian_punct,
            on_off(app.effective_postproc().persian_punctuation)
        )
    } else {
        app.model_status.persian_punct.clone()
    };

    let mut lines: Vec<Line<'static>> = vec![
        Line::from(format!("Language: {lang}    Post-processing: {postproc}")),
        Line::from(Span::styled(
            "Model availability:".to_owned(),
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from(format!("  ASR models: {}", app.model_status.asr)),
        Line::from(format!(
            "  English punctuation: {}",
            app.model_status.english_punct
        )),
        Line::from(format!("  Persian punctuation: {persian_label}")),
        Line::default(),
        Line::styled(
            "Auto-paste sends Ctrl+V to the focused window (including a terminal).".to_owned(),
            Style::default().fg(Color::DarkGray),
        ),
        Line::from(Span::styled(
            "Select input (Up/Down or j/k, Enter choose, u refresh):".to_owned(),
            Style::default().add_modifier(Modifier::BOLD),
        )),
    ];
    if let Some(err) = &app.inputs_error {
        lines.push(Line::styled(
            format!("Input list error: {}", clean_for_display(err)),
            Style::default().fg(Color::Red),
        ));
    } else if app.inputs.is_empty() {
        lines.push(Line::styled(
            "No devices reported (defaults still selectable).".to_owned(),
            Style::default().fg(Color::DarkGray),
        ));
    }

    let rows_model = app.input_rows();
    let total_rows = rows_model.len();
    let remaining = inner_h.saturating_sub(lines.len());
    let visible_count = remaining.min(total_rows);

    if visible_count > 0 && total_rows > 0 {
        let selected = match &app.overlay {
            Overlay::Settings(s) => s.selected.min(total_rows - 1),
            Overlay::None => 0,
        };
        let max_start = total_rows - visible_count;
        let start = selected.saturating_sub(visible_count / 2).min(max_start);
        for (row, row_model) in rows_model
            .iter()
            .enumerate()
            .take(start + visible_count)
            .skip(start)
        {
            let is_selected = row == selected;
            let label = match row_model {
                crate::app::InputRow::DefaultMicrophone => {
                    "Default microphone (server default)".to_owned()
                }
                crate::app::InputRow::DefaultSystemOutput => {
                    "System audio (default output)".to_owned()
                }
                crate::app::InputRow::Device(idx) => {
                    let dev = &app.inputs[*idx];
                    let clean_label = clean_for_display(&dev.label);
                    if dev.is_default {
                        format!("{clean_label} (default)")
                    } else {
                        clean_label.into_owned()
                    }
                }
            };
            let prefix = if is_selected { "> " } else { "  " };
            let style = if is_selected {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            lines.push(Line::styled(format!("{prefix}{label}"), style));
        }
    }

    let paragraph = Paragraph::new(lines).block(block);
    frame.render_widget(paragraph, modal);
}

fn render_save_prompt(frame: &mut Frame<'_>, area: Rect, app: &AppState) {
    let Some(prompt) = &app.prompt else {
        return;
    };
    if area.width == 0 || area.height == 0 {
        return;
    }
    let outer_w = area.width.min(72);
    let outer_h = area.height.min(7);
    let modal = centered_rect(area, outer_w, outer_h);
    frame.render_widget(Clear, modal);

    match prompt.stage {
        PromptStage::Path => {
            let block = Block::bordered().title(" Save transcript — path ");
            let inner = block.inner(modal);
            let input = clean_for_display(&prompt.input);

            // Character-boundary safe cursor offset within `input` (prompt.cursor is byte index).
            let safe_cursor = prompt.cursor.min(input.len());
            let char_cursor = input[..safe_cursor].chars().count();
            let total_chars = input.chars().count();
            let view_w = usize::from(inner.width.max(1));
            let start_col = char_cursor
                .saturating_sub(view_w.saturating_sub(1))
                .min(total_chars);
            let visible: String = input.chars().skip(start_col).take(view_w).collect();

            let lines = vec![
                Line::from("Enter destination path:"),
                Line::styled(visible, Style::default().add_modifier(Modifier::BOLD)),
                Line::styled(
                    "Enter: save   Esc: cancel".to_owned(),
                    Style::default().fg(Color::Gray),
                ),
            ];
            frame.render_widget(Paragraph::new(lines).block(block), modal);

            if inner.width > 0 && inner.height >= 2 {
                let cursor_x = inner.x
                    + u16::try_from(char_cursor.saturating_sub(start_col))
                        .unwrap_or(u16::MAX)
                        .min(inner.width - 1);
                let cursor_y = inner.y + 1;
                frame.set_cursor_position(Position::new(cursor_x, cursor_y));
            }
        }
        PromptStage::Overwrite => {
            let block = Block::bordered().title(" Confirm overwrite ");
            let target = prompt
                .target
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| prompt.input.clone());
            let lines = vec![
                Line::raw(format!("Already exists: {}", clean_for_display(&target))),
                Line::styled(
                    "Overwrite?  y/Enter: overwrite   n/Esc: edit path".to_owned(),
                    Style::default().fg(Color::Yellow),
                ),
            ];
            let paragraph = Paragraph::new(lines).block(block).wrap(Wrap { trim: true });
            frame.render_widget(paragraph, modal);
        }
    }
}

fn centered_rect(area: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(area.width);
    let h = height.min(area.height);
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 2;
    Rect::new(x, y, w, h)
}

fn status_style(kind: StatusKind) -> Style {
    match kind {
        StatusKind::Info => Style::default().fg(Color::White),
        StatusKind::Locked => Style::default().fg(Color::Yellow),
        StatusKind::Success => Style::default().fg(Color::Green),
        StatusKind::Error => Style::default().fg(Color::Red),
    }
}

fn phase_style(phase: SessionPhase) -> Style {
    use SessionPhase;
    let color = match phase {
        SessionPhase::Idle => Color::Gray,
        SessionPhase::Listening => Color::Green,
        SessionPhase::Finishing => Color::Yellow,
        SessionPhase::Finished => Color::Cyan,
        SessionPhase::Error => Color::Red,
    };
    Style::default().fg(color).add_modifier(Modifier::BOLD)
}
