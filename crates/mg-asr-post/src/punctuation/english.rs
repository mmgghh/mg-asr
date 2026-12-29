//! English insert-only punctuation and casing overlay backed by `sherpa-onnx`.

use std::fmt;
use std::path::Path;

use sherpa_onnx::{OnlinePunctuation, OnlinePunctuationConfig, OnlinePunctuationModelConfig};

use crate::error::PostError;
use crate::guard::words_equivalent;
use crate::pipeline::Punctuator;

/// Punctuator identifier recorded in `ProcessedSegment::stages`.
pub const ENGLISH_PUNCTUATOR_ID: &str = "en-sherpa-edge-punct-int8";

const MODEL_FILE_NAME: &str = "model.int8.onnx";
const BPE_FILE_NAME: &str = "bpe.vocab";

/// English punctuation/casing overlay using `sherpa_onnx::OnlinePunctuation`.
///
/// The ONNX model and BPE vocabulary are loaded once in [`Self::load`] and kept
/// warm for the lifetime of this value; `punctuate` never reloads model files.
pub struct EnglishPunctuator {
    inner: OnlinePunctuation,
}

impl fmt::Debug for EnglishPunctuator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnglishPunctuator").finish_non_exhaustive()
    }
}

impl EnglishPunctuator {
    /// Loads `model.int8.onnx` and `bpe.vocab` from `model_dir` once, using CPU
    /// execution and `threads` intra-op threads.
    ///
    /// Missing, empty, unreadable, non-UTF-8-path, or corrupt model files return
    /// [`PostError::ModelLoad`]. Error messages describe only file/config
    /// failures and never contain transcript text.
    pub fn load(model_dir: &Path, threads: u16) -> Result<Self, PostError> {
        let model_path = model_dir.join(MODEL_FILE_NAME);
        let bpe_path = model_dir.join(BPE_FILE_NAME);
        check_model_file(&model_path, MODEL_FILE_NAME)?;
        check_model_file(&bpe_path, BPE_FILE_NAME)?;

        let model_str = model_path.to_str().ok_or_else(|| {
            PostError::ModelLoad(format!("{MODEL_FILE_NAME} path is not valid UTF-8"))
        })?;
        let bpe_str = bpe_path.to_str().ok_or_else(|| {
            PostError::ModelLoad(format!("{BPE_FILE_NAME} path is not valid UTF-8"))
        })?;

        let config = OnlinePunctuationConfig {
            model: OnlinePunctuationModelConfig {
                cnn_bilstm: Some(model_str.to_owned()),
                bpe_vocab: Some(bpe_str.to_owned()),
                num_threads: i32::from(threads),
                debug: false,
                provider: Some("cpu".to_owned()),
            },
        };

        let inner = OnlinePunctuation::create(&config).ok_or_else(|| {
            PostError::ModelLoad(format!(
                "sherpa-onnx OnlinePunctuation initialization failed in {}",
                model_dir.display()
            ))
        })?;

        Ok(Self { inner })
    }

    /// Returns `true` when both required model pack files exist as non-empty
    /// regular files in `model_dir` (does not load the model).
    pub fn is_available(model_dir: &Path) -> bool {
        is_non_empty_file(&model_dir.join(MODEL_FILE_NAME))
            && is_non_empty_file(&model_dir.join(BPE_FILE_NAME))
    }
}

impl Punctuator for EnglishPunctuator {
    fn id(&self) -> &'static str {
        ENGLISH_PUNCTUATOR_ID
    }

    fn punctuate(&self, text: &str) -> Result<String, PostError> {
        if text.trim().is_empty() {
            return Ok(String::new());
        }

        let raw = self.inner.add_punctuation(text).ok_or_else(|| {
            PostError::PunctuatorFailed("add_punctuation returned no output".to_owned())
        })?;
        let tidied = tidy_english(&raw);

        if !words_equivalent(text, &tidied) {
            return Err(PostError::PunctuatorFailed(
                "punctuated output failed the word-equivalence guard".to_owned(),
            ));
        }

        Ok(tidied)
    }
}

fn is_non_empty_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() > 0)
}

fn check_model_file(path: &Path, label: &str) -> Result<(), PostError> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() && meta.len() > 0 => Ok(()),
        Ok(meta) if !meta.is_file() => Err(PostError::ModelLoad(format!(
            "{label} is not a regular file: {}",
            path.display()
        ))),
        Ok(_) => Err(PostError::ModelLoad(format!(
            "{label} file is empty: {}",
            path.display()
        ))),
        Err(err) => Err(PostError::ModelLoad(format!(
            "cannot access {label} {}: {err}",
            path.display()
        ))),
    }
}

fn is_tight_punctuation(c: char) -> bool {
    matches!(c, '.' | ',' | '!' | '?' | ':' | ';')
}

fn is_sentence_terminator(c: char) -> bool {
    matches!(c, '.' | '!' | '?')
}

fn is_closing_quote_or_bracket(c: char) -> bool {
    matches!(c, '"' | '\'' | '\u{2019}' | ')' | ']' | '}')
}

/// Uppercases the first alphabetic character of a sentence-initial token unless
/// the token already carries uppercase/mixed-case lettering after it (so model
/// casing such as `PDF`, `NASA`, `OpenAI`, or `iPhone` is preserved).
fn capitalize_sentence_start(token: &str) -> String {
    let Some((idx, first)) = token.char_indices().find(|(_, c)| c.is_alphabetic()) else {
        return token.to_owned();
    };
    let after_start = idx + first.len_utf8();
    if token[after_start..].chars().any(char::is_uppercase) {
        return token.to_owned();
    }

    let mut out = String::with_capacity(token.len());
    out.push_str(&token[..idx]);
    out.extend(first.to_uppercase());
    out.push_str(&token[after_start..]);
    out
}

/// Applies deterministic post-model rules to English text:
///
/// - collapses whitespace runs and trims leading/trailing whitespace;
/// - removes spaces before `.,!?;:`;
/// - capitalizes the first letter of the segment and of words following `.`/`?`/`!`,
///   preserving acronyms and model-supplied casing;
/// - ensures terminal `.`/`?`/`!` (appending `.` when absent, replacing a trailing
///   comma/colon/semicolon with `.`).
///
/// No word is added, deleted, or reordered, and non-sentence-initial casing is
/// left exactly as supplied by the model/input.
pub fn tidy_english(text: &str) -> String {
    // Pass 1: whitespace collapse and removal of space before tight punctuation.
    let mut spaced = String::with_capacity(text.len());
    let mut pending_space = false;
    for c in text.chars() {
        if c.is_whitespace() {
            if !spaced.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space && !spaced.is_empty() && !is_tight_punctuation(c) {
            spaced.push(' ');
        }
        spaced.push(c);
        pending_space = false;
    }

    if spaced.is_empty() {
        return String::new();
    }

    // Pass 2: sentence-start casing on whitespace-separated tokens.
    let mut tokens = Vec::new();
    let mut sentence_start = true;
    for token in spaced.split(' ') {
        let cased = if sentence_start {
            capitalize_sentence_start(token)
        } else {
            token.to_owned()
        };

        let core = cased.trim_end_matches(is_closing_quote_or_bracket);
        let ends_sentence = core.chars().next_back().is_some_and(is_sentence_terminator);
        let has_alnum = cased.chars().any(char::is_alphanumeric);
        if has_alnum || ends_sentence {
            sentence_start = ends_sentence;
        }

        tokens.push(cased);
    }

    let joined = tokens.join(" ");
    let core_len = joined.trim_end_matches(is_closing_quote_or_bracket).len();
    let (core, closing) = joined.split_at(core_len);
    let mut out = core.to_owned();
    match out.chars().next_back() {
        Some('.' | '?' | '!' | '…') => {}
        Some(',' | ':' | ';') => {
            out.pop();
            out.push('.');
        }
        _ => out.push('.'),
    }
    out.push_str(closing);
    out
}
