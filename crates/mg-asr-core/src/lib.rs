//! Shared contracts for mg-asr (language, transcript reducer, settings, paths, export schema, client traits).

pub mod client;
pub mod clipboard;
pub mod export;
pub mod input;
pub mod language;
pub mod paths;
pub mod session;
pub mod settings;
pub mod transcript;

pub use client::{ClientError, TuiClient};
pub use clipboard::ClipboardSink;
pub use export::{
    EXPORT_VERSION, ExportDocument, ExportPostprocessing, ExportRaw, ExportSegment, ExportSource,
    default_save_path, write_text_atomic,
};
pub use input::{InputDevice, InputKind, InputSource};
pub use language::Language;
pub use session::{
    DeliveryIntent, EngineSettings, RuntimeCommand, RuntimeError, RuntimeEvent, SegmentView,
    SessionPhase, SessionSnapshot, StartRequest,
};
pub use settings::PostprocSettings;
pub use transcript::{AsrEvent, FinalizedSegment, Transcript, TranscriptDelta, Word, join_words};
