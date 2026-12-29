//! Isolated ONNX runner for the optional Persian punctuation pack.
//!
//! `mg-asr-post` links `sherpa-onnx`, while the Persian ModernBERT pack uses
//! `ort`. Both crates statically bundle their own ONNX Runtime with conflicting
//! C++ symbols, so the Persian model runs in this separate Rust worker binary
//! (`mg-asr-fa-punct`) rather than in the main process. The worker also gives
//! per-segment timeout/crash isolation for free.

use std::path::Path;
use std::sync::{Mutex, PoisonError};

pub mod bench;

use mg_asr_punct_core::PostError;
use mg_asr_punct_core::model_pack;
use mg_asr_punct_core::persian::{
    MAX_WINDOW_WORDS, OVERLAP_WORDS, punctuate_windows, word_marks_from_tokens,
};

/// `cls_token_id` and `sep_token_id` from `config.json` are both `1` (`<eos>`).
const CLS_SEP_ID: i64 = 1;

/// Fallback label table used when a pack manifest records no `[labels]`.
const DEFAULT_LABELS: [Option<&str>; 6] =
    [None, Some("."), Some(","), Some("?"), Some("-"), Some(":")];

type ModelOutput = (Vec<(usize, usize)>, Vec<usize>);

/// Loaded Persian ModernBERT token-classification model.
pub struct PersianModel {
    tokenizer: tokenizers::Tokenizer,
    session: Mutex<ort::session::Session>,
    /// Label index -> mark string (`None` = no mark; dash dropped at render time).
    labels: Vec<Option<String>>,
    num_labels: usize,
}

impl PersianModel {
    /// Validate the pack and load its tokenizer and ONNX session once (CPU
    /// execution provider). `threads` is capped at 2 for background work.
    pub fn load(model_dir: &Path, threads: u16) -> Result<Self, PostError> {
        Self::load_with_intra_threads(model_dir, threads.clamp(1, 2) as usize)
    }

    /// Load for the punctuation benchmark, honoring the requested thread count
    /// (isolated benchmark process; production worker stays capped at 2).
    pub fn load_for_bench(model_dir: &Path, threads: usize) -> Result<Self, PostError> {
        if threads == 0 {
            return Err(PostError::ModelLoad(
                "benchmark threads must be >= 1".to_owned(),
            ));
        }
        Self::load_with_intra_threads(model_dir, threads)
    }

    fn load_with_intra_threads(model_dir: &Path, intra_threads: usize) -> Result<Self, PostError> {
        let pack = model_pack::validate_pack(model_dir)?;
        let mut labels = model_pack::labels_from_json_or_manifest(model_dir, &pack)?;
        if labels.is_empty() {
            labels = DEFAULT_LABELS
                .iter()
                .map(|m| m.map(str::to_owned))
                .collect();
        }
        let num_labels = labels.len();
        if num_labels < 2 {
            return Err(PostError::ModelLoad(
                "Persian punctuation labels table is empty or invalid".to_owned(),
            ));
        }

        let tokenizer_path = model_dir.join(model_pack::TOKENIZER_FILE_NAME);
        let model_path = model_dir.join(model_pack::MODEL_FILE_NAME);
        let tokenizer = tokenizers::Tokenizer::from_file(&tokenizer_path).map_err(|err| {
            PostError::ModelLoad(format!(
                "failed to load tokenizer.json {}: {err}",
                tokenizer_path.display()
            ))
        })?;

        let session = ort::session::Session::builder()
            .map_err(|err| PostError::ModelLoad(format!("ort session builder: {err}")))?
            .with_intra_threads(intra_threads)
            .map_err(|err| {
                PostError::ModelLoad(format!(
                    "set ONNX intra-op threads to {intra_threads}: {err}"
                ))
            })?
            .commit_from_file(&model_path)
            .map_err(|err| {
                PostError::ModelLoad(format!(
                    "failed to load model.onnx {}: {err}",
                    model_path.display()
                ))
            })?;

        Ok(Self {
            tokenizer,
            session: Mutex::new(session),
            labels,
            num_labels,
        })
    }

    /// Insert punctuation into normalized Persian text. Never changes word
    /// text or ZWNJ; the output is guarded with `words_equivalent`.
    pub fn punctuate(&self, text: &str) -> Result<String, PostError> {
        if text.trim().is_empty() {
            return Ok(String::new());
        }
        let labels = &self.labels;
        punctuate_windows(text, MAX_WINDOW_WORDS, OVERLAP_WORDS, |words| {
            let joined = words.join(" ");
            let (offsets, token_labels) = self.run_model(&joined)?;
            word_marks_from_tokens(&joined, &offsets, &token_labels, labels)
        })
    }

    fn run_model(&self, text: &str) -> Result<ModelOutput, PostError> {
        let encoding = self
            .tokenizer
            .encode(text, false)
            .map_err(|err| PostError::PunctuatorFailed(format!("tokenize failed: {err}")))?;
        let ids = encoding.get_ids();
        let offsets = encoding.get_offsets();
        let token_count = ids.len().min(offsets.len());

        let seq = token_count + 2;
        let mut input_ids = Vec::with_capacity(seq);
        input_ids.push(CLS_SEP_ID);
        input_ids.extend(ids[..token_count].iter().map(|&id| id as i64));
        input_ids.push(CLS_SEP_ID);
        let attention_mask = vec![1_i64; seq];

        let input_ids_t = ort::value::Tensor::<i64>::from_array(([1usize, seq], input_ids))
            .map_err(|err| PostError::PunctuatorFailed(format!("build input_ids tensor: {err}")))?;
        let attention_mask_t =
            ort::value::Tensor::<i64>::from_array(([1usize, seq], attention_mask)).map_err(
                |err| PostError::PunctuatorFailed(format!("build attention_mask tensor: {err}")),
            )?;

        let mut session = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        let outputs = session
            .run(ort::inputs![
                "input_ids" => input_ids_t,
                "attention_mask" => attention_mask_t,
            ])
            .map_err(|err| PostError::PunctuatorFailed(format!("ort run failed: {err}")))?;

        let (shape, logits) = outputs["logits"]
            .try_extract_tensor::<f32>()
            .map_err(|err| PostError::PunctuatorFailed(format!("extract logits: {err}")))?;
        let num_labels = self.num_labels;
        if logits.len() != seq * num_labels {
            return Err(PostError::PunctuatorFailed(format!(
                "unexpected logits length {} for shape {shape:?} (expected {})",
                logits.len(),
                seq * num_labels
            )));
        }

        let mut token_labels = vec![0usize; token_count];
        for (k, slot) in token_labels.iter_mut().enumerate() {
            let base = (k + 1) * num_labels;
            let mut best = 0usize;
            let mut best_score = f32::MIN;
            for label in 0..num_labels {
                let score = logits[base + label];
                if score > best_score {
                    best_score = score;
                    best = label;
                }
            }
            *slot = best;
        }

        Ok((offsets[..token_count].to_vec(), token_labels))
    }
}
