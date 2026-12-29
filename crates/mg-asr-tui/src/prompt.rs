//! Save-path prompt and overwrite confirmation state (no file I/O performed here).

use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

/// Stage of the save prompt dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptStage {
    /// Editing the destination path.
    Path,
    /// Asking whether to overwrite an already existing file.
    Overwrite,
}

/// Outcome of feeding one key event into a [`SavePrompt`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptEvent {
    /// Dialog remains open with no completed submission.
    None,
    /// User cancelled the dialog (`Esc` on path stage).
    Cancelled,
    /// User confirmed a path (and overwrite, if the file already existed).
    Submit(PathBuf),
}

/// Modal save-path editor with cursor movement and overwrite confirmation.
///
/// Pure UI state: never opens, creates, or writes files itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavePrompt {
    pub input: String,
    /// Byte index into `input`, always on a UTF-8 character boundary.
    pub cursor: usize,
    pub stage: PromptStage,
    pub target: Option<PathBuf>,
}

impl SavePrompt {
    /// Create a prompt prefilled with `default_path`.
    pub fn new(default_path: PathBuf) -> Self {
        let input = default_path.to_string_lossy().into_owned();
        let cursor = input.len();
        Self {
            input,
            cursor,
            stage: PromptStage::Path,
            target: None,
        }
    }

    /// Handle a key event using the real filesystem for existence checks.
    pub fn handle_key(&mut self, key: KeyEvent) -> PromptEvent {
        self.handle_key_with(key, Path::exists)
    }

    /// Handle a key event with an injectable path-existence predicate (for tests).
    pub fn handle_key_with<F>(&mut self, key: KeyEvent, path_exists: F) -> PromptEvent
    where
        F: Fn(&Path) -> bool,
    {
        if key.kind == KeyEventKind::Release {
            return PromptEvent::None;
        }

        match self.stage {
            PromptStage::Path => match key.code {
                KeyCode::Esc => PromptEvent::Cancelled,
                KeyCode::Enter => {
                    let trimmed = self.input.trim();
                    if trimmed.is_empty() {
                        return PromptEvent::None;
                    }
                    let path = expand_home(trimmed);
                    if path_exists(&path) {
                        self.target = Some(path);
                        self.stage = PromptStage::Overwrite;
                        PromptEvent::None
                    } else {
                        PromptEvent::Submit(path)
                    }
                }
                KeyCode::Backspace => {
                    self.backspace();
                    PromptEvent::None
                }
                KeyCode::Delete => {
                    self.delete();
                    PromptEvent::None
                }
                KeyCode::Left => {
                    self.move_left();
                    PromptEvent::None
                }
                KeyCode::Right => {
                    self.move_right();
                    PromptEvent::None
                }
                KeyCode::Home => {
                    self.cursor = 0;
                    PromptEvent::None
                }
                KeyCode::End => {
                    self.cursor = self.input.len();
                    PromptEvent::None
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.input.clear();
                    self.cursor = 0;
                    PromptEvent::None
                }
                KeyCode::Char(ch)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    self.insert_char(ch);
                    PromptEvent::None
                }
                _ => PromptEvent::None,
            },
            PromptStage::Overwrite => match key.code {
                KeyCode::Enter | KeyCode::Char('y' | 'Y') => {
                    let path = self
                        .target
                        .clone()
                        .unwrap_or_else(|| expand_home(self.input.trim()));
                    PromptEvent::Submit(path)
                }
                KeyCode::Esc | KeyCode::Backspace | KeyCode::Char('n' | 'N') => {
                    self.stage = PromptStage::Path;
                    self.target = None;
                    PromptEvent::None
                }
                _ => PromptEvent::None,
            },
        }
    }

    /// Insert non-control characters from pasted text at the cursor.
    pub fn insert_text(&mut self, text: &str) {
        let clean: String = text.chars().filter(|c| !c.is_control()).collect();
        if clean.is_empty() {
            return;
        }
        self.input.insert_str(self.cursor, &clean);
        self.cursor += clean.len();
    }

    fn insert_char(&mut self, ch: char) {
        if ch.is_control() {
            return;
        }
        self.input.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
    }

    fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let prev = self.prev_boundary();
        self.input.replace_range(prev..self.cursor, "");
        self.cursor = prev;
    }

    fn delete(&mut self) {
        if self.cursor >= self.input.len() {
            return;
        }
        let next = self.next_boundary();
        self.input.replace_range(self.cursor..next, "");
    }

    fn move_left(&mut self) {
        self.cursor = self.prev_boundary();
    }

    fn move_right(&mut self) {
        self.cursor = self.next_boundary();
    }

    fn prev_boundary(&self) -> usize {
        self.input[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(idx, _)| idx)
    }

    fn next_boundary(&self) -> usize {
        if self.cursor >= self.input.len() {
            return self.cursor;
        }
        self.input[self.cursor..]
            .chars()
            .next()
            .map_or(self.cursor, |ch| self.cursor + ch.len_utf8())
    }
}

fn expand_home(raw: &str) -> PathBuf {
    let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) else {
        return PathBuf::from(raw);
    };
    if raw == "~" {
        PathBuf::from(home)
    } else if let Some(rest) = raw.strip_prefix("~/") {
        PathBuf::from(home).join(rest)
    } else {
        PathBuf::from(raw)
    }
}

/// Default save target prefilled in the prompt.
///
/// Task 2.4 replaces call sites with `mg_asr_core::export::default_save_path()`
/// (Documents/HOME with timestamp and collision avoidance).
pub fn default_save_path() -> PathBuf {
    match std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        Some(home) => PathBuf::from(home).join("mg-asr-transcript.txt"),
        None => PathBuf::from("mg-asr-transcript.txt"),
    }
}
