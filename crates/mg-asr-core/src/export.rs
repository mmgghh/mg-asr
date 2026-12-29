//! Versioned text/JSON export schema shared by CLI, TUI save, and later layers.
//!
//! Schema version 1 shape:
//! `{version, language, source:{kind,path}, postprocessing:{enabled,stages}, raw:{words:[...],text}, segments:[{index,raw,processed,stages,fallback}], text}`.
//! Raw words and timestamps are immutable; processed fields are derived and never overwrite them.

use serde::{Deserialize, Serialize};

use crate::{Language, Word};

/// Current export JSON schema version.
pub const EXPORT_VERSION: u32 = 1;

/// Complete version 1 transcript export document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportDocument {
    pub version: u32,
    pub language: Language,
    pub source: ExportSource,
    pub postprocessing: ExportPostprocessing,
    pub raw: ExportRaw,
    pub segments: Vec<ExportSegment>,
    pub text: String,
}

/// Origin of the exported transcript (`kind` is `"file"` for `mg-asr file`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportSource {
    pub kind: String,
    pub path: String,
}

/// Whether post-processing was enabled and which stage IDs actually ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportPostprocessing {
    pub enabled: bool,
    pub stages: Vec<String>,
}

/// Immutable raw layer: original committed words (with timestamps and `join`) and joined text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportRaw {
    pub words: Vec<Word>,
    pub text: String,
}

/// One finalized segment with immutable `raw` and derived `processed` text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportSegment {
    pub index: usize,
    pub raw: String,
    pub processed: String,
    pub stages: Vec<String>,
    pub fallback: Option<String>,
}
