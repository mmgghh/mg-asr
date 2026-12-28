use serde::{Deserialize, Serialize};

/// Post-processing stage toggles shared by config, requests, and snapshots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PostprocSettings {
    pub enabled: bool,
    pub normalize: bool,
    pub english_punctuation: bool,
    pub persian_punctuation: bool,
}

impl Default for PostprocSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            normalize: true,
            english_punctuation: true,
            persian_punctuation: false,
        }
    }
}
