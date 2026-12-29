//! Shared contracts for mg-asr (language, transcript reducer, settings, paths, export schema, client traits).

pub mod export;
pub mod input;
pub mod language;
pub mod paths;
pub mod settings;
pub mod transcript;

pub use export::{
    EXPORT_VERSION, ExportDocument, ExportPostprocessing, ExportRaw, ExportSegment, ExportSource,
};
pub use input::{InputDevice, InputKind, InputSource};
pub use language::Language;
pub use settings::PostprocSettings;
pub use transcript::{AsrEvent, FinalizedSegment, Transcript, TranscriptDelta, Word, join_words};
