//! Pure UI state (`AppState`) and keyboard/prompt/overlay transitions.
//!
//! `AppState` knows only `mg-asr-core` contracts (`TuiClient`, snapshots, input
//! devices). It never touches terminals, audio devices, or engines directly and
//! never writes to standard output/error or any log itself; opt-in
//! `--debug-transcripts` logging for finished transcript events is delegated to
//! `mg_asr_core::logging` (stderr only). Its `Debug` implementation is redacted
//! so transcript text and status payloads never appear in diagnostics.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use mg_asr_core::paths::{model_dir_candidates, resolve_model_dir};
use mg_asr_core::{
    DeliveryIntent, EngineSettings, InputDevice, InputKind, InputSource, Language,
    PostprocSettings, RuntimeEvent, SessionPhase, SessionSnapshot, StartRequest, TuiClient,
};

use crate::prompt::{PromptEvent, SavePrompt, default_save_path};

/// Save callback: `(destination path, selected view text) -> result`.
/// Defaults to `mg_asr_core::write_text_atomic`; tests or callers may override.
pub type SaveHandler = Arc<dyn Fn(&Path, &str) -> Result<(), String> + Send + Sync>;
/// Copy callback: `(selected view text) -> result`, overriding `TuiClient::copy_last`.
pub type CopyHandler = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

/// How `q` / `Ctrl+C` quit behaves relative to an active session (R11).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AppMode {
    /// Standalone embedded TUI: quitting while a session is active cancels it first.
    #[default]
    Embedded,
    /// Attached D-Bus TUI (Task 3.5): quitting only detaches; `d` cancels.
    Attached,
}

/// Transcript display layer selected with `Tab`.
///
/// `Polish` is reserved for v1.1 (Task 5.5); v1.0 toggles between `Processed`
/// (default) and `Raw`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TranscriptView {
    Raw,
    #[default]
    Processed,
}

impl TranscriptView {
    pub fn label(self) -> &'static str {
        match self {
            Self::Raw => "Raw",
            Self::Processed => "Processed",
        }
    }

    pub fn toggled(self) -> Self {
        match self {
            Self::Raw => Self::Processed,
            Self::Processed => Self::Raw,
        }
    }
}

/// Severity/style class of the status line message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StatusKind {
    #[default]
    Info,
    Locked,
    Success,
    Error,
}

/// Modal overlay shown over the dashboard.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Overlay {
    #[default]
    None,
    Settings(SettingsOverlay),
}

/// Settings overlay selection state.
///
/// Rows follow `AppState::input_rows`: default microphone, listed microphones,
/// synthetic `System audio (default output)`, then specific listed sinks.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SettingsOverlay {
    pub selected: usize,
}

/// One selectable row in the input settings overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InputRow {
    DefaultMicrophone,
    Device(usize),
    DefaultSystemOutput,
}

/// Model/pack availability strings shown in the settings overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelStatus {
    pub asr: String,
    pub english_punct: String,
    pub persian_punct: String,
}

impl Default for ModelStatus {
    fn default() -> Self {
        let asr = match resolve_model_dir() {
            Some(dir) => format!("available ({})", dir.display()),
            None => "missing (set MG_ASR_MODEL_DIR)".to_owned(),
        };
        let english_detected = model_dir_candidates()
            .iter()
            .any(|dir| dir.join("en-punctuation").join("model.int8.onnx").is_file());
        let persian_detected = model_dir_candidates().iter().any(|dir| {
            let pack = dir.join("fa-punctuation");
            pack.join("model.onnx").is_file() && pack.join("tokenizer.json").is_file()
        });
        Self {
            asr,
            english_punct: if english_detected {
                "available (pack files found)".to_owned()
            } else {
                "not detected".to_owned()
            },
            persian_punct: if persian_detected {
                "available (pack files found)".to_owned()
            } else {
                "not installed".to_owned()
            },
        }
    }
}

/// Which actions are currently enabled, used both by input handling and footer styling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionAvailability {
    pub start_stop: bool,
    pub view_toggle: bool,
    pub postproc: bool,
    pub language: bool,
    pub input: bool,
    pub save: bool,
    pub copy: bool,
    pub save_copy: bool,
    pub restart: bool,
    pub discard: bool,
}

/// Complete dashboard state and pure transition methods.
pub struct AppState {
    pub mode: AppMode,
    pub snapshot: SessionSnapshot,
    pub view: TranscriptView,
    pub should_quit: bool,
    pub scroll: u16,

    // Next-session draft settings, editable only while Idle and locked while active.
    pub language: Language,
    pub input: InputSource,
    pub postproc: PostprocSettings,
    pub engine: EngineSettings,
    pub last_start_request: Option<StartRequest>,

    // Best-effort input inventory cache for labels and settings overlay.
    pub inputs: Vec<InputDevice>,
    pub inputs_error: Option<String>,

    // Modal state.
    pub overlay: Overlay,
    pub prompt: Option<SavePrompt>,
    pub save_then_copy: bool,
    pub default_save_path: PathBuf,

    // Non-transcript status/hint line.
    pub status_message: Option<String>,
    pub status_kind: StatusKind,
    pub model_status: ModelStatus,

    /// Whether the optional Persian punctuation pack is available on the host.
    /// Gates the Persian punctuation toggle; when false the toggle reports
    /// "Persian punctuation pack not installed" and never enables the stage.
    pub persian_punct_available: bool,

    save_handler: Option<SaveHandler>,
    copy_handler: Option<CopyHandler>,
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

impl AppState {
    pub fn new() -> Self {
        Self {
            mode: AppMode::default(),
            snapshot: SessionSnapshot::default(),
            view: TranscriptView::default(),
            should_quit: false,
            scroll: 0,
            language: Language::default(),
            input: InputSource::Microphone { device: None },
            postproc: PostprocSettings::default(),
            engine: EngineSettings::default(),
            last_start_request: None,
            inputs: Vec::new(),
            inputs_error: None,
            overlay: Overlay::None,
            prompt: None,
            save_then_copy: false,
            default_save_path: default_save_path(),
            status_message: None,
            status_kind: StatusKind::default(),
            model_status: ModelStatus::default(),
            persian_punct_available: false,
            save_handler: Some(default_save_handler()),
            copy_handler: None,
        }
    }

    pub fn with_mode(mode: AppMode) -> Self {
        Self {
            mode,
            ..Self::new()
        }
    }

    /// Create `AppState` seeded with an initial snapshot from `client` (best-effort).
    pub fn with_client(client: &dyn TuiClient, mode: AppMode) -> Self {
        let mut app = Self::with_mode(mode);
        app.refresh_from_client(client);
        app
    }

    pub fn set_save_handler(&mut self, handler: Option<SaveHandler>) {
        self.save_handler = handler;
    }

    pub fn set_copy_handler(&mut self, handler: Option<CopyHandler>) {
        self.copy_handler = handler;
    }

    pub fn set_status(&mut self, kind: StatusKind, message: impl Into<String>) {
        let raw = message.into();
        let clean: String = raw
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect();
        self.status_kind = kind;
        self.status_message = Some(clean);
    }

    pub fn phase(&self) -> SessionPhase {
        self.snapshot.phase
    }

    /// Whether capture/engine session is currently active (`Listening` or `Finishing`).
    pub fn is_session_active(&self) -> bool {
        matches!(
            self.phase(),
            SessionPhase::Listening | SessionPhase::Finishing
        )
    }

    pub fn is_idle(&self) -> bool {
        self.phase() == SessionPhase::Idle
    }

    pub fn action_availability(&self) -> ActionAvailability {
        let phase = self.phase();
        let finished = phase == SessionPhase::Finished;
        ActionAvailability {
            start_stop: phase != SessionPhase::Finishing,
            view_toggle: true,
            postproc: phase == SessionPhase::Idle,
            language: phase == SessionPhase::Idle,
            input: phase == SessionPhase::Idle,
            save: finished,
            copy: finished,
            save_copy: finished,
            restart: matches!(phase, SessionPhase::Finished | SessionPhase::Error),
            discard: true,
        }
    }

    /// Text corresponding to the selected view (used by Save, Copy, and export actions).
    pub fn selected_view_text(&self) -> String {
        match self.view {
            TranscriptView::Raw => self.snapshot.raw_text.clone(),
            TranscriptView::Processed => self.snapshot.processed_text.clone(),
        }
    }

    pub fn effective_language(&self) -> Language {
        if self.is_idle() {
            self.language
        } else {
            self.snapshot.language.unwrap_or(self.language)
        }
    }

    pub fn effective_input(&self) -> InputSource {
        if self.is_idle() {
            self.input.clone()
        } else {
            self.snapshot
                .input
                .clone()
                .unwrap_or_else(|| self.input.clone())
        }
    }

    pub fn effective_postproc(&self) -> PostprocSettings {
        if self.is_idle() {
            self.postproc
        } else {
            self.snapshot.postproc
        }
    }

    pub fn current_input_label(&self) -> String {
        self.input_label_for(&self.effective_input())
    }

    pub fn input_label_for(&self, source: &InputSource) -> String {
        match source {
            InputSource::Microphone { device: None } => {
                match self
                    .inputs
                    .iter()
                    .find(|d| d.kind == InputKind::Microphone && d.is_default)
                {
                    Some(dev) => format!("Default microphone ({})", dev.label),
                    None => "Default microphone".to_owned(),
                }
            }
            InputSource::Microphone { device: Some(id) } => self
                .inputs
                .iter()
                .find(|d| d.kind == InputKind::Microphone && &d.id == id)
                .map_or_else(|| id.clone(), |d| d.label.clone()),
            InputSource::SystemOutput { sink: None } => "System audio (default output)".to_owned(),
            InputSource::SystemOutput { sink: Some(id) } => self
                .inputs
                .iter()
                .find(|d| d.kind == InputKind::SystemOutput && &d.id == id)
                .map_or_else(|| id.clone(), |d| d.label.clone()),
        }
    }

    /// Apply a snapshot update from runtime/client without changing draft settings.
    pub fn apply_snapshot(&mut self, snapshot: SessionSnapshot) {
        let prev_phase = self.phase();
        if snapshot.phase == SessionPhase::Listening && prev_phase != SessionPhase::Listening {
            self.scroll = 0;
        }
        self.snapshot = snapshot;
    }

    /// Apply a `RuntimeEvent` from `TuiClient::subscribe`.
    ///
    /// Never logs or formats the `Finished` text payload by default; only the
    /// explicit global `--debug-transcripts` logger may emit it to stderr via
    /// `mg_asr_core::logging`. Refreshes snapshot from client.
    pub fn apply_event(&mut self, event: RuntimeEvent, client: &dyn TuiClient) {
        match event {
            RuntimeEvent::Snapshot(snapshot) => self.apply_snapshot(snapshot),
            RuntimeEvent::Finished { text, .. } => {
                mg_asr_core::logging::log_debug_transcript_if_enabled("tui", &text);
                self.refresh_from_client(client);
            }
            RuntimeEvent::Error(message) => {
                self.refresh_from_client(client);
                self.set_status(StatusKind::Error, message);
            }
        }
    }

    /// Pull the latest snapshot from the client. Errors never clobber transcript state.
    pub fn refresh_from_client(&mut self, client: &dyn TuiClient) {
        match client.snapshot() {
            Ok(snapshot) => self.apply_snapshot(snapshot),
            Err(err) => {
                if self.status_message.is_none() {
                    self.set_status(StatusKind::Error, format!("Snapshot unavailable: {err}"));
                }
            }
        }
    }

    /// Handle one crossterm key press/repeat (`Release` events are ignored).
    pub fn handle_key(&mut self, key: KeyEvent, client: &dyn TuiClient) {
        if key.kind == KeyEventKind::Release {
            return;
        }

        if self.prompt.is_some() {
            self.handle_prompt_key(key, client);
            return;
        }

        if matches!(self.overlay, Overlay::Settings(_)) {
            self.handle_overlay_key(key, client);
            return;
        }

        if key.code == KeyCode::Char('r') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.handle_start_stop(client);
            return;
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.request_quit(client);
            return;
        }

        // `Tab` only switches transcript view and scroll position inside the pane.
        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab)
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            self.view = self.view.toggled();
            self.scroll = 0;
            return;
        }

        match key.code {
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.handle_plain_char(ch, client);
            }
            KeyCode::Up => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::Down => self.scroll = self.scroll.saturating_add(1),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(10),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_add(10),
            KeyCode::Home => self.scroll = 0,
            _ => {}
        }
    }

    /// Handle pasted text: allowed only into the save-path prompt (never inline editing).
    pub fn handle_paste(&mut self, text: &str) {
        if let Some(prompt) = self.prompt.as_mut() {
            prompt.insert_text(text);
        }
    }

    pub(crate) fn quit_on_input_closed(&mut self, client: &dyn TuiClient) {
        if self.mode == AppMode::Embedded && self.is_session_active() {
            let _ = client.cancel();
        }
        self.should_quit = true;
    }

    fn handle_prompt_key(&mut self, key: KeyEvent, client: &dyn TuiClient) {
        let event = match self.prompt.as_mut() {
            Some(prompt) => prompt.handle_key(key),
            None => return,
        };
        match event {
            PromptEvent::None => {}
            PromptEvent::Cancelled => {
                self.prompt = None;
                self.save_then_copy = false;
                self.set_status(StatusKind::Info, "Save cancelled");
            }
            PromptEvent::Submit(path) => {
                let also_copy = self.save_then_copy;
                self.save_then_copy = false;
                self.prompt = None;
                self.complete_save(client, &path, also_copy);
            }
        }
    }

    fn handle_overlay_key(&mut self, key: KeyEvent, client: &dyn TuiClient) {
        let plain_char = match key.code {
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                Some(ch.to_ascii_lowercase())
            }
            _ => None,
        };

        match key.code {
            KeyCode::Esc => self.overlay = Overlay::None,
            _ if plain_char == Some('q') || plain_char == Some('i') => {
                self.overlay = Overlay::None;
            }
            KeyCode::Down => self.move_overlay_selection(1),
            KeyCode::Up => self.move_overlay_selection(-1),
            _ if plain_char == Some('j') => self.move_overlay_selection(1),
            _ if plain_char == Some('k') => self.move_overlay_selection(-1),
            KeyCode::Enter => self.confirm_overlay_input(),
            _ if plain_char == Some('u') => {
                self.reload_inputs(client);
                self.clamp_overlay_selection();
                self.set_status(StatusKind::Info, "Input list refreshed");
            }
            _ if plain_char == Some('l') => {
                self.toggle_language();
            }
            _ if plain_char == Some('p') => {
                self.toggle_postproc();
            }
            _ if plain_char == Some('f') => {
                self.toggle_persian_punctuation();
            }
            _ => {}
        }
    }

    fn handle_plain_char(&mut self, ch: char, client: &dyn TuiClient) {
        match ch.to_ascii_lowercase() {
            'q' => self.request_quit(client),
            'p' => self.toggle_postproc(),
            'f' => self.toggle_persian_punctuation(),
            'l' => self.toggle_language(),
            'i' => {
                if self.is_idle() {
                    self.open_settings_overlay(client);
                } else {
                    self.locked_hint("input");
                }
            }
            's' => {
                if self.action_availability().save {
                    self.open_save_prompt(false);
                } else {
                    self.set_status(
                        StatusKind::Info,
                        "Save is available after the session finishes",
                    );
                }
            }
            'c' => {
                if self.action_availability().copy {
                    self.perform_copy(client);
                } else {
                    self.set_status(
                        StatusKind::Info,
                        "Copy is available after the session finishes",
                    );
                }
            }
            'b' => {
                if self.action_availability().save_copy {
                    self.open_save_prompt(true);
                } else {
                    self.set_status(
                        StatusKind::Info,
                        "Save + Copy is available after the session finishes",
                    );
                }
            }
            'r' => {
                if self.action_availability().restart {
                    self.restart(client);
                } else {
                    self.set_status(
                        StatusKind::Info,
                        "Restart is enabled after Finished (or Error); use Ctrl+R to start",
                    );
                }
            }
            'd' => self.discard(client),
            _ => {}
        }
    }

    fn toggle_language(&mut self) {
        if !self.is_idle() {
            self.locked_hint("language");
            return;
        }
        self.language = match self.language {
            Language::En => Language::Fa,
            Language::Fa => Language::En,
        };
        let label = language_name(self.language);
        self.set_status(StatusKind::Info, format!("Language set to {label}"));
    }

    fn toggle_postproc(&mut self) {
        if !self.is_idle() {
            self.locked_hint("post-processing");
            return;
        }
        self.postproc.enabled = !self.postproc.enabled;
        let state = on_off(self.postproc.enabled);
        self.set_status(StatusKind::Info, format!("Post-processing {state}"));
    }

    /// Toggle optional Persian punctuation (idle only, and only when the pack is
    /// available). Absent pack locks the toggle with the exact hint text.
    fn toggle_persian_punctuation(&mut self) {
        if !self.is_idle() {
            self.locked_hint("post-processing");
            return;
        }
        if !self.persian_punct_available {
            self.set_status(StatusKind::Locked, "Persian punctuation pack not installed");
            return;
        }
        self.postproc.persian_punctuation = !self.postproc.persian_punctuation;
        let state = on_off(self.postproc.persian_punctuation);
        self.set_status(StatusKind::Info, format!("Persian punctuation {state}"));
    }

    fn locked_hint(&mut self, setting: &str) {
        let phase_word = match self.phase() {
            SessionPhase::Listening => "listening",
            SessionPhase::Finishing => "finishing",
            SessionPhase::Finished => "finished (discard with d to edit)",
            SessionPhase::Error => "error (discard with d to edit)",
            SessionPhase::Idle => "idle",
        };
        self.set_status(
            StatusKind::Locked,
            format!("Settings locked: {setting} is locked while session is {phase_word}"),
        );
    }

    fn handle_start_stop(&mut self, client: &dyn TuiClient) {
        match self.phase() {
            SessionPhase::Listening => match client.stop() {
                Ok(()) => {
                    self.refresh_from_client(client);
                    self.set_status(StatusKind::Info, "Stopping session...");
                }
                Err(err) => self.set_status(StatusKind::Error, format!("Stop failed: {err}")),
            },
            SessionPhase::Finishing => {
                self.set_status(StatusKind::Info, "Session is finishing, please wait...");
            }
            SessionPhase::Idle | SessionPhase::Finished | SessionPhase::Error => {
                let request = StartRequest {
                    language: self.language,
                    input: self.input.clone(),
                    postproc: self.postproc,
                    engine: self.engine,
                    // TUI uses explicit Save/Copy; embedded runtime only emits delivery intents.
                    delivery: DeliveryIntent::None,
                };
                self.submit_start(client, request, "Listening");
            }
        }
    }

    fn restart(&mut self, client: &dyn TuiClient) {
        let mut request = self.last_start_request.clone().unwrap_or(StartRequest {
            language: self.effective_language(),
            input: self.effective_input(),
            postproc: self.effective_postproc(),
            engine: self.engine,
            delivery: DeliveryIntent::None,
        });
        if let Some(language) = self.snapshot.language {
            request.language = language;
        }
        if let Some(input) = &self.snapshot.input {
            request.input = input.clone();
        }
        request.postproc = self.snapshot.postproc;
        self.submit_start(client, request, "Restarted session");
    }

    fn submit_start(&mut self, client: &dyn TuiClient, request: StartRequest, ok_status: &str) {
        match client.start(request.clone()) {
            Ok(()) => {
                self.last_start_request = Some(request.clone());
                self.scroll = 0;
                self.prompt = None;
                self.save_then_copy = false;
                self.overlay = Overlay::None;
                // Optimistically show clean Listening state; controller snapshots follow via subscribe.
                self.snapshot = SessionSnapshot {
                    phase: SessionPhase::Listening,
                    language: Some(request.language),
                    input: Some(request.input),
                    postproc: request.postproc,
                    ..SessionSnapshot::default()
                };
                self.set_status(StatusKind::Info, ok_status);
            }
            Err(err) => {
                self.refresh_from_client(client);
                self.set_status(StatusKind::Error, format!("Start failed: {err}"));
            }
        }
    }

    fn discard(&mut self, client: &dyn TuiClient) {
        let result = client.cancel();
        self.snapshot = SessionSnapshot {
            phase: SessionPhase::Idle,
            postproc: self.postproc,
            ..SessionSnapshot::default()
        };
        self.last_start_request = None;
        self.scroll = 0;
        self.prompt = None;
        self.save_then_copy = false;
        self.overlay = Overlay::None;

        match result {
            Ok(()) => self.set_status(StatusKind::Info, "Session discarded"),
            Err(err) => self.set_status(StatusKind::Error, format!("Discard failed: {err}")),
        }
    }

    fn request_quit(&mut self, client: &dyn TuiClient) {
        if self.mode == AppMode::Embedded && self.is_session_active() {
            // Cancel BEFORE flipping should_quit so quit never races capture teardown.
            let _ = client.cancel();
        }
        self.should_quit = true;
    }

    fn open_save_prompt(&mut self, save_then_copy: bool) {
        self.prompt = Some(SavePrompt::new(self.default_save_path.clone()));
        self.save_then_copy = save_then_copy;
    }

    fn copy_outcome(&self, client: &dyn TuiClient) -> Result<(), String> {
        match &self.copy_handler {
            Some(handler) => handler(&self.selected_view_text()),
            None => client.copy_last().map_err(|err| err.to_string()),
        }
    }

    fn perform_copy(&mut self, client: &dyn TuiClient) {
        match self.copy_outcome(client) {
            Ok(()) => self.set_status(StatusKind::Success, "Copied to clipboard"),
            Err(message) => {
                let safe = self.redact_transcript_in_status(&message);
                self.set_status(StatusKind::Error, format!("Copy failed: {safe}"));
            }
        }
    }

    fn complete_save(&mut self, client: &dyn TuiClient, path: &Path, also_copy: bool) {
        let text = self.selected_view_text();
        let save_result = match &self.save_handler {
            Some(handler) => handler(path, &text)
                .map(|()| format!("Saved to {}", path.display()))
                .map_err(|err| {
                    let safe = self.redact_transcript_in_status(&err);
                    format!("Save failed: {safe}")
                }),
            None => Err("Save failed: save handler not configured".to_owned()),
        };

        if also_copy {
            let copy_result: Result<String, String> = self
                .copy_outcome(client)
                .map(|()| "Copied to clipboard".to_owned())
                .map_err(|err| {
                    let safe = self.redact_transcript_in_status(&err);
                    format!("Copy failed: {safe}")
                });
            let both_ok = save_result.is_ok() && copy_result.is_ok();
            let (save_part, copy_part) = (save_result.as_ref(), copy_result.as_ref());
            let save_text = match save_part {
                Ok(msg) | Err(msg) => msg.as_str(),
            };
            let copy_text = match copy_part {
                Ok(msg) | Err(msg) => msg.as_str(),
            };
            self.set_status(
                if both_ok {
                    StatusKind::Success
                } else {
                    StatusKind::Error
                },
                format!("{save_text} | {copy_text}"),
            );
            return;
        }

        match save_result {
            Ok(message) => self.set_status(StatusKind::Success, message),
            Err(message) => self.set_status(StatusKind::Error, message),
        }
    }

    /// Defense-in-depth: handlers normally return only non-transcript diagnostics,
    /// but if an error string echoes substantial transcript text, strip it before
    /// placing it in the status line. Short substrings (<8 chars) are ignored so
    /// ordinary words in diagnostics are never mangled.
    fn redact_transcript_in_status(&self, message: &str) -> String {
        let mut out = message.to_owned();
        for needle in [
            self.snapshot.raw_text.trim(),
            self.snapshot.processed_text.trim(),
            self.snapshot.partial_text.trim(),
        ] {
            if needle.chars().count() >= 8 && out.contains(needle) {
                out = out.replace(needle, "<redacted>");
            }
        }
        out
    }

    fn reload_inputs(&mut self, client: &dyn TuiClient) {
        match client.list_inputs() {
            Ok(devices) => {
                self.inputs = devices;
                self.inputs_error = None;
            }
            Err(err) => {
                self.inputs.clear();
                self.inputs_error = Some(err.to_string());
            }
        }
    }

    pub(crate) fn input_rows(&self) -> Vec<InputRow> {
        let mut rows = Vec::with_capacity(self.inputs.len() + 2);
        rows.push(InputRow::DefaultMicrophone);
        for (idx, dev) in self.inputs.iter().enumerate() {
            if dev.kind == InputKind::Microphone {
                rows.push(InputRow::Device(idx));
            }
        }
        rows.push(InputRow::DefaultSystemOutput);
        for (idx, dev) in self.inputs.iter().enumerate() {
            if dev.kind == InputKind::SystemOutput {
                rows.push(InputRow::Device(idx));
            }
        }
        rows
    }

    fn settings_row_count(&self) -> usize {
        self.inputs.len() + 2
    }

    fn open_settings_overlay(&mut self, client: &dyn TuiClient) {
        self.reload_inputs(client);
        let rows = self.input_rows();
        let selected = match &self.input {
            InputSource::Microphone { device: None } => rows
                .iter()
                .position(|r| matches!(r, InputRow::DefaultMicrophone))
                .unwrap_or(0),
            InputSource::Microphone { device: Some(id) } => rows
                .iter()
                .position(|r| match r {
                    InputRow::Device(idx) => {
                        let dev = &self.inputs[*idx];
                        dev.kind == InputKind::Microphone && &dev.id == id
                    }
                    _ => false,
                })
                .unwrap_or(0),
            InputSource::SystemOutput { sink: None } => rows
                .iter()
                .position(|r| matches!(r, InputRow::DefaultSystemOutput))
                .unwrap_or(0),
            InputSource::SystemOutput { sink: Some(id) } => rows
                .iter()
                .position(|r| match r {
                    InputRow::Device(idx) => {
                        let dev = &self.inputs[*idx];
                        dev.kind == InputKind::SystemOutput && &dev.id == id
                    }
                    _ => false,
                })
                .or_else(|| {
                    rows.iter()
                        .position(|r| matches!(r, InputRow::DefaultSystemOutput))
                })
                .unwrap_or(0),
        };
        self.overlay = Overlay::Settings(SettingsOverlay { selected });
        self.set_status(
            StatusKind::Info,
            "Input selector open (Enter chooses, Esc closes)",
        );
    }

    fn move_overlay_selection(&mut self, delta: isize) {
        let len = self.settings_row_count() as isize;
        if let Overlay::Settings(settings) = &mut self.overlay {
            let next = (settings.selected as isize + delta).rem_euclid(len.max(1));
            settings.selected = next as usize;
        }
    }

    fn clamp_overlay_selection(&mut self) {
        let count = self.settings_row_count();
        if let Overlay::Settings(settings) = &mut self.overlay
            && settings.selected >= count
        {
            settings.selected = count.saturating_sub(1);
        }
    }

    fn overlay_input_for_row(&self, row: usize) -> InputSource {
        match self.input_rows().get(row) {
            Some(InputRow::DefaultMicrophone) | None => InputSource::Microphone { device: None },
            Some(InputRow::DefaultSystemOutput) => InputSource::SystemOutput { sink: None },
            Some(InputRow::Device(idx)) => match self.inputs.get(*idx) {
                Some(dev) => match dev.kind {
                    InputKind::Microphone => InputSource::Microphone {
                        device: Some(dev.id.clone()),
                    },
                    InputKind::SystemOutput => InputSource::SystemOutput {
                        sink: Some(dev.id.clone()),
                    },
                },
                None => InputSource::Microphone { device: None },
            },
        }
    }

    fn confirm_overlay_input(&mut self) {
        let selected = match &self.overlay {
            Overlay::Settings(settings) => settings.selected,
            Overlay::None => return,
        };
        self.input = self.overlay_input_for_row(selected);
        self.overlay = Overlay::None;
        let label = self.current_input_label();
        self.set_status(StatusKind::Success, format!("Input: {label}"));
    }
}

impl fmt::Debug for AppState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppState")
            .field("mode", &self.mode)
            .field("phase", &self.phase())
            .field("view", &self.view)
            .field("should_quit", &self.should_quit)
            .field("scroll", &self.scroll)
            .field("language", &self.language)
            .field("input", &self.input)
            .field("postproc", &self.postproc)
            .field("overlay", &self.overlay)
            .field("prompt_open", &self.prompt.is_some())
            .field("status_kind", &self.status_kind)
            .field("raw_text_len", &self.snapshot.raw_text.len())
            .field("partial_text_len", &self.snapshot.partial_text.len())
            .field("processed_text_len", &self.snapshot.processed_text.len())
            .finish()
    }
}

pub(crate) fn language_name(language: Language) -> &'static str {
    match language {
        Language::En => "English (en)",
        Language::Fa => "Persian (fa)",
    }
}

pub(crate) fn on_off(enabled: bool) -> &'static str {
    if enabled { "On" } else { "Off" }
}

pub(crate) fn phase_name(phase: SessionPhase) -> &'static str {
    match phase {
        SessionPhase::Idle => "Idle",
        SessionPhase::Listening => "Listening",
        SessionPhase::Finishing => "Finishing",
        SessionPhase::Finished => "Finished",
        SessionPhase::Error => "Error",
    }
}

/// Default Save handler wired to `mg_asr_core::write_text_atomic` (errors carry
/// only paths/OS messages, never transcript text).
pub fn default_save_handler() -> SaveHandler {
    Arc::new(|path: &Path, text: &str| {
        mg_asr_core::export::write_text_atomic(path, text).map_err(|err| err.to_string())
    })
}
