use std::fmt;

/// Errors produced by post-processing models and adapters.
///
/// Error messages describe only the failure cause and must never include
/// transcript text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostError {
    /// A post-processing model, tokenizer, or manifest could not be loaded.
    ModelLoad(String),
    /// A punctuator failed to produce output (backend error, invalid output, or timeout).
    PunctuatorFailed(String),
}

impl fmt::Display for PostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ModelLoad(message) => {
                write!(f, "failed to load post-processing model: {message}")
            }
            Self::PunctuatorFailed(message) => write!(f, "punctuation failed: {message}"),
        }
    }
}

impl std::error::Error for PostError {}
