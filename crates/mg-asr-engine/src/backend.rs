use mg_asr_core::{AsrEvent, Language};

use crate::error::EngineError;

/// Per-session recognition settings. Locked while a session is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionOptions {
    pub language: Language,
    pub threads: u16,
    pub beam: u8,
    pub low_cpu: bool,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            language: Language::En,
            threads: 4,
            beam: 4,
            low_cpu: false,
        }
    }
}

/// Recognition path used by a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineMode {
    Stream,
    File,
}

/// One recognition engine instance owned by a single worker thread.
///
/// Implementations must create a fresh session on `start_*` and release all
/// session state on `finish_*` and `cancel`. Audio is 16 kHz mono `f32` in `[-1, 1]`.
pub trait AsrBackend: Send {
    fn start_stream(&mut self, options: &SessionOptions) -> Result<(), EngineError>;
    fn push_stream(&mut self, pcm: &[f32]) -> Result<Vec<AsrEvent>, EngineError>;
    fn finish_stream(&mut self) -> Result<Vec<AsrEvent>, EngineError>;
    fn start_file(&mut self, options: &SessionOptions) -> Result<(), EngineError>;
    fn push_file(&mut self, pcm: &[f32]) -> Result<Vec<AsrEvent>, EngineError>;
    fn finish_file(&mut self) -> Result<Vec<AsrEvent>, EngineError>;
    fn cancel(&mut self);
}
