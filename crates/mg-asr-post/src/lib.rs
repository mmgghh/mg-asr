//! Deterministic text normalization, insert-only punctuation adapters, and rewrite guards.

pub mod error;
pub mod guard;
pub mod normalize;
pub mod pipeline;
pub mod punctuation;

pub use error::PostError;
pub use guard::words_equivalent;
pub use normalize::normalize;
pub use pipeline::{PostprocPipeline, ProcessedSegment, Punctuator};
pub use punctuation::english;
pub use punctuation::english::{EnglishPunctuator, tidy_english};
