//! Shared contracts for mg-asr (language, transcript reducer, settings, paths, export schema, client traits).

pub mod client;
pub mod clipboard;
pub mod config;
pub mod export;
pub mod input;
pub mod language;
pub mod logging;
pub mod paths;
pub mod session;
pub mod settings;
pub mod transcript;

pub use client::{ClientError, TuiClient};
pub use clipboard::ClipboardSink;
pub use config::{
    CONFIG_VERSION, Config, ConfigError, DeliveryConfig, GeneralConfig, InputConfig,
    ProviderConfig, ShortcutConfig, default_threads, load_config, load_config_from,
    load_config_with_warnings, parse_config_str, physical_core_count, resolve_threads_for,
    save_config, save_config_atomic,
};
pub use export::{
    EXPORT_VERSION, ExportDocument, ExportPostprocessing, ExportRaw, ExportSegment, ExportSource,
    default_save_path, write_text_atomic,
};
pub use input::{InputDevice, InputKind, InputSource};
pub use language::Language;
pub use logging::{
    debug_transcripts_enabled, emit_debug_transcript, log_debug_transcript_if_enabled,
    redact_sensitive_text, set_debug_transcripts,
};
pub use paths::{config_path, config_path_from, ensure_state_dir, state_dir, state_dir_from};
pub use session::{
    DeliveryIntent, EngineSettings, RuntimeCommand, RuntimeError, RuntimeEvent, SegmentView,
    SessionPhase, SessionSnapshot, StartRequest,
};
pub use settings::PostprocSettings;
pub use transcript::{AsrEvent, FinalizedSegment, Transcript, TranscriptDelta, Word, join_words};
