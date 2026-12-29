//! Ratatui terminal UI drawing and pure UI state transitions.
//!
//! Depends only on `mg-asr-core` contracts (`TuiClient`, snapshots, settings,
//! inputs) — never on D-Bus, audio capture, engines, or post-processing internals.

pub mod app;
pub mod event;
pub mod prompt;
pub mod ui;

pub use app::{
    ActionAvailability, AppMode, AppState, CopyHandler, ModelStatus, Overlay, SaveHandler,
    SettingsOverlay, StatusKind, TranscriptView, default_save_handler,
};
pub use event::{TICK_INTERVAL, handle_crossterm_event, run};
pub use prompt::{PromptEvent, PromptStage, SavePrompt, default_save_path};
pub use ui::{UiLayout, layout_areas, render};
