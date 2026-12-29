//! Shared session request, snapshot, command, event, and error contracts.
//!
//! These types cross the D-Bus JSON boundary in Phase 3 and the embedded channel
//! boundary in Phase 2. They never carry raw PCM, model handles, or device labels;
//! TUI/daemon resolves display labels from `input` via `list_inputs`.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::{InputSource, Language, PostprocSettings};

/// Per-session ASR engine settings taken from the `Start` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EngineSettings {
    /// Worker threads; `None` selects the engine default (4).
    pub threads: Option<u16>,
    /// Beam width (default 4).
    pub beam: u8,
    /// Low-CPU decoding mode (default false).
    pub low_cpu: bool,
}

impl Default for EngineSettings {
    fn default() -> Self {
        Self {
            threads: None,
            beam: 4,
            low_cpu: false,
        }
    }
}

/// How finalized text is delivered after a session finishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryIntent {
    /// Do not deliver anywhere (caller reads snapshot/export only).
    None,
    /// Copy finalized text to the clipboard (default).
    #[default]
    Clipboard,
    /// Copy to clipboard and attempt opt-in auto-paste (clipboard fallback kept).
    ClipboardAndPaste,
}

/// Immutable settings for one listening session, locked until it ends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartRequest {
    pub language: Language,
    pub input: InputSource,
    #[serde(default)]
    pub postproc: PostprocSettings,
    #[serde(default)]
    pub engine: EngineSettings,
    #[serde(default)]
    pub delivery: DeliveryIntent,
}

/// Lifecycle phase of the session runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SessionPhase {
    /// No active or retained session (initial state or after `Cancel`).
    #[default]
    Idle,
    /// Capture and recognition are running.
    Listening,
    /// Capture stopped; engine is draining queued audio and finishing.
    Finishing,
    /// Recognition completed; final text is available for delivery/export.
    Finished,
    /// Session failed visibly; `error` holds a non-transcript diagnostic.
    Error,
}

/// Derived display view of one finalized segment.
///
/// `raw` is immutable joined segment text. Raw-first snapshots use `processed ==
/// raw` with empty `stages`/`fallback` and `pending == false` before the fast
/// post-processing pass runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentView {
    pub index: usize,
    pub raw: String,
    pub processed: String,
    pub stages: Vec<String>,
    pub pending: bool,
    pub fallback: Option<String>,
}

/// Point-in-time session state for TUI/daemon snapshots.
///
/// Field conventions:
/// - `raw_text` is committed raw words only (`Transcript::committed_text`); live
///   partial words are in `partial_text` so UIs never render them twice.
/// - `processed_text` joins non-empty segment `processed` texts, falling back to
///   `raw_text` when no processed text exists yet.
/// - `language`, `input`, and `postproc` reflect the active or most recently
///   finished/failed session's `StartRequest`, and are reset on `Idle`/`Cancel`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SessionSnapshot {
    pub phase: SessionPhase,
    pub language: Option<Language>,
    pub input: Option<InputSource>,
    pub postproc: PostprocSettings,
    pub raw_text: String,
    pub partial_text: String,
    pub processed_text: String,
    pub segments: Vec<SegmentView>,
    pub error: Option<String>,
    pub elapsed_ms: u64,
}

/// Commands accepted by the session runtime controller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeCommand {
    Start(StartRequest),
    Stop,
    Cancel,
    Shutdown,
}

/// Events emitted by the session runtime controller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeEvent {
    Snapshot(SessionSnapshot),
    Finished {
        text: String,
        delivery: DeliveryIntent,
    },
    Error(String),
}

/// Synchronous result of `RuntimeHandle::command`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeError {
    /// A session is already `Listening` or `Finishing`; request was not applied.
    Busy,
    /// Audio capture failed to start (message is a non-transcript diagnostic).
    Capture(String),
    /// Engine failed to start or finish synchronously.
    Engine(String),
    /// Controller command channel closed (runtime exited).
    ChannelClosed,
    /// Controller did not acknowledge the command before the timeout.
    Timeout,
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => write!(f, "a session is already active"),
            Self::Capture(message) => write!(f, "failed to start audio capture: {message}"),
            Self::Engine(message) => write!(f, "ASR engine error: {message}"),
            Self::ChannelClosed => write!(f, "session runtime channel closed"),
            Self::Timeout => write!(f, "session runtime did not respond in time"),
        }
    }
}

impl std::error::Error for RuntimeError {}
