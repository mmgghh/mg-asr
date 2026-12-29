use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Arc;

use mg_asr_core::{FinalizedSegment, Language, PostprocSettings, join_words};

use crate::error::PostError;
use crate::guard::words_equivalent;
use crate::normalize::normalize;
use crate::punctuation::english::EnglishPunctuator;

const NORMALIZE_STAGE: &str = "normalize";
const FALLBACK_WORD_SEQUENCE_CHANGED: &str = "word_sequence_changed";
const FALLBACK_PUNCTUATOR_FAILED: &str = "punctuator_failed";
const FALLBACK_EN_PUNCTUATOR_UNAVAILABLE: &str = "en_punctuator_unavailable";

/// Insert-only punctuation adapter.
///
/// Implementations must not block indefinitely and should return
/// [`PostError::PunctuatorFailed`] on model/backend failures. The pipeline also
/// isolates panics and validates the word sequence of every output.
pub trait Punctuator: Send + Sync {
    fn id(&self) -> &'static str;
    fn punctuate(&self, text: &str) -> Result<String, PostError>;
}

/// A finalized segment with immutable `raw` text and derived display `text`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessedSegment {
    pub index: usize,
    pub raw: String,
    pub text: String,
    pub stages: Vec<String>,
    pub pending: bool,
    pub fallback: Option<String>,
}

/// Post-processing pipeline wiring deterministic normalization and optional
/// guarded English (synchronous) and Persian (asynchronous overlay) punctuation.
pub struct PostprocPipeline {
    settings: PostprocSettings,
    english: Option<Arc<dyn Punctuator>>,
    persian: Option<Arc<dyn Punctuator>>,
}

impl PostprocPipeline {
    pub fn new(
        settings: PostprocSettings,
        english: Option<Arc<dyn Punctuator>>,
        persian: Option<Arc<dyn Punctuator>>,
    ) -> Self {
        Self {
            settings,
            english,
            persian,
        }
    }

    /// Builds a pipeline that loads the English punctuation model once from
    /// `english_model_dir` (with `threads` CPU threads).
    ///
    /// If `english_model_dir` is `None` or the model pack is missing/unloadable,
    /// the pipeline keeps `english` as `None` so `process_fast` still returns
    /// normalized text with `fallback = Some("en_punctuator_unavailable")`
    /// instead of failing transcription.
    pub fn with_loaded_english(
        settings: PostprocSettings,
        english_model_dir: Option<&Path>,
        threads: u16,
        persian: Option<Arc<dyn Punctuator>>,
    ) -> Self {
        let english: Option<Arc<dyn Punctuator>> = english_model_dir
            .and_then(|dir| EnglishPunctuator::load(dir, threads).ok())
            .map(|p| Arc::new(p) as Arc<dyn Punctuator>);
        Self::new(settings, english, persian)
    }

    /// Runs the synchronous fast path. Never runs Persian punctuation and never
    /// panics on punctuator errors or panics.
    pub fn process_fast(&self, segment: &FinalizedSegment) -> ProcessedSegment {
        let raw = join_words(segment.language, &segment.words);
        if !self.settings.enabled {
            return ProcessedSegment {
                index: segment.index,
                text: raw.clone(),
                raw,
                stages: Vec::new(),
                pending: false,
                fallback: None,
            };
        }

        let mut stages = Vec::new();
        let mut text = if self.settings.normalize {
            stages.push(NORMALIZE_STAGE.to_string());
            normalize(segment.language, &raw)
        } else {
            raw.clone()
        };
        let mut fallback = None;

        if segment.language == Language::En && self.settings.english_punctuation {
            match &self.english {
                Some(punct) => {
                    let base = text.clone();
                    let outcome = catch_unwind(AssertUnwindSafe(|| punct.punctuate(&base)));
                    match outcome {
                        Ok(Ok(candidate)) if words_equivalent(&base, &candidate) => {
                            text = candidate;
                            stages.push(punct.id().to_string());
                        }
                        Ok(Ok(_)) => {
                            fallback = Some(FALLBACK_WORD_SEQUENCE_CHANGED.to_string());
                        }
                        Ok(Err(_)) | Err(_) => {
                            fallback = Some(FALLBACK_PUNCTUATOR_FAILED.to_string());
                        }
                    }
                }
                None => {
                    fallback = Some(FALLBACK_EN_PUNCTUATOR_UNAVAILABLE.to_string());
                }
            }
        }

        let pending = segment.language == Language::Fa
            && self.settings.persian_punctuation
            && self.persian.is_some();

        ProcessedSegment {
            index: segment.index,
            raw,
            text,
            stages,
            pending,
            fallback,
        }
    }

    /// Applies the optional asynchronous Persian punctuation overlay on top of
    /// a fast-path `base` segment, keeping `base` text if the model fails or
    /// changes the word sequence.
    pub fn apply_persian_overlay(
        &self,
        segment: &FinalizedSegment,
        base: &ProcessedSegment,
    ) -> ProcessedSegment {
        if !self.settings.enabled
            || !self.settings.persian_punctuation
            || segment.language != Language::Fa
        {
            return base.clone();
        }
        let Some(punct) = &self.persian else {
            return base.clone();
        };

        let mut out = base.clone();
        out.pending = false;

        let outcome = catch_unwind(AssertUnwindSafe(|| punct.punctuate(&base.text)));
        match outcome {
            Ok(Ok(candidate)) if words_equivalent(&base.text, &candidate) => {
                out.text = candidate;
                out.stages.push(punct.id().to_string());
                out.fallback = None;
            }
            Ok(Ok(_)) => {
                out.fallback = Some(FALLBACK_WORD_SEQUENCE_CHANGED.to_string());
            }
            Ok(Err(_)) | Err(_) => {
                out.fallback = Some(FALLBACK_PUNCTUATOR_FAILED.to_string());
            }
        }

        out
    }
}
