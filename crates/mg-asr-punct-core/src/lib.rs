//! Pure post-processing support types and helpers shared by `mg-asr-post` and
//! the out-of-process Persian punctuation worker.
//!
//! Keeping these modules free of `sherpa-onnx` and `ort` lets the worker binary
//! link the optional Persian ONNX Runtime without duplicating the English
//! punctuation runtime in the same process.

pub mod error;
pub mod guard;
pub mod model_pack;
pub mod persian;

pub use error::PostError;
pub use guard::words_equivalent;
pub use persian::{
    MAX_WINDOW_WORDS, OVERLAP_WORDS, PERSIAN_PUNCTUATOR_ID, punctuate_windows, reassemble,
    render_mark, split_word_spans, word_marks_from_tokens,
};
