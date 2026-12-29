//! Deterministic text normalization, insert-only punctuation adapters, and rewrite guards.

pub mod normalize;
pub mod pipeline;
pub mod punctuation;

pub use mg_asr_punct_core::{PostError, words_equivalent};
pub use mg_asr_punct_core::{error, guard, model_pack};

pub use normalize::normalize;
pub use pipeline::{PostprocPipeline, ProcessedSegment, Punctuator};
pub use punctuation::english;
pub use punctuation::english::{EnglishPunctuator, tidy_english};
pub use punctuation::persian;
pub use punctuation::persian::{
    MAX_WINDOW_WORDS, OVERLAP_WORDS, PERSIAN_PUNCTUATOR_ID, PersianPunctuator, punctuate_windows,
    reassemble, render_mark, split_word_spans, word_marks_from_tokens,
};
