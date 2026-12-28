use serde::{Deserialize, Serialize};

/// Recognition language of a session or finalized segment.
///
/// One TinyASR language is used per session; changing language starts a fresh session.
/// Serializes as `"en"` or `"fa"` in TOML/JSON contracts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    /// English (`"en"`).
    #[default]
    En,
    /// Persian (`"fa"`).
    Fa,
}
