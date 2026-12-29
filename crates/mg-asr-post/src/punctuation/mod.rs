//! Insert-only punctuation adapters.

pub mod english;
pub mod persian;

pub use english::{ENGLISH_PUNCTUATOR_ID, EnglishPunctuator, tidy_english};
pub use persian::{
    MAX_WINDOW_WORDS, OVERLAP_WORDS, PERSIAN_PUNCTUATOR_ID, PersianPunctuator, punctuate_windows,
    reassemble, render_mark, split_word_spans, word_marks_from_tokens,
};
