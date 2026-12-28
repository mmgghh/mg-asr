//! Post-processing punctuation benchmark.
//!
//! Measures warm-inference latency (p50/p95), model load and first-use timing,
//! and resident set size for the two post-processing punctuation candidates:
//!
//! * `punct_bench en  --model-dir <dir> --text-file <file> [--threads N] [--runs N]`
//!   — `sherpa-onnx` `OnlinePunctuation` (Edge-Punct-Casing CNN-BiLSTM int8),
//!   files `model.int8.onnx` + `bpe.vocab`, 8-word and 75-word inputs.
//! * `punct_bench fa  --model-dir <dir> --text-file <file> [--runs N] [--threads 2,4]`
//!   — Horizon-Labs `punctuation-restoration-small` int8 (ModernBERT token
//!   classification) via `ort` + `tokenizers`, files `model.onnx` +
//!   `tokenizer.json`, 30-word and 100-word inputs at 2 and 4 threads.
//!   Pass one `--threads` value to measure one isolated session's RSS.
//!
//! Each successful run prints exactly one line of JSON to stdout. Transcript
//! text is never printed; only timing, size, and count metrics are emitted.

use std::path::{Path, PathBuf};
use std::time::Instant;

use clap::{Args, Parser, Subcommand};
use serde::Serialize;

#[derive(Parser)]
#[command(
    name = "punct_bench",
    version,
    about = "Punctuation post-processing benchmark"
)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// English sherpa-onnx OnlinePunctuation (int8).
    En(EnArgs),
    /// Persian Horizon-Labs ModernBERT token classification (int8).
    Fa(FaArgs),
}

#[derive(Args)]
struct EnArgs {
    /// Model directory containing `model.int8.onnx` and `bpe.vocab`.
    #[arg(long)]
    model_dir: PathBuf,

    /// UTF-8 text file; the first 8 and first 75 whitespace-separated words
    /// are used for the two measurements.
    #[arg(long)]
    text_file: PathBuf,

    /// ONNX Runtime intra-op threads (gate default: 2).
    #[arg(long, default_value_t = 2)]
    threads: i32,

    /// Number of timed iterations per input after warmup.
    #[arg(long, default_value_t = 20)]
    runs: u32,
}

#[derive(Args)]
struct FaArgs {
    /// Model directory containing `model.onnx` and `tokenizer.json`.
    #[arg(long)]
    model_dir: PathBuf,

    /// UTF-8 text file; the first 30 and first 100 whitespace-separated words
    /// are used for the two measurements.
    #[arg(long)]
    text_file: PathBuf,

    /// Number of timed iterations per input (measured at 2 and 4 threads by
    /// default).
    #[arg(long, default_value_t = 20)]
    runs: u32,

    /// Comma-separated ONNX Runtime intra-op thread counts to benchmark.
    /// Defaults to `2,4`; pass one value for an isolated single-session RSS
    /// measurement without constructing both sessions in one process.
    #[arg(long, value_delimiter = ',')]
    threads: Vec<usize>,
}

/// Warmup iterations before timing.
const WARMUP: u32 = 3;

/// CLI id2label mapping for the Horizon-Labs model (from `config.json`):
/// 0 = no mark, 1 = `.`, 2 = `,`, 3 = `?`, 4 = `-`, 5 = `:`.
const FA_NUM_LABELS: usize = 6;
/// `cls_token_id` and `sep_token_id` from `config.json` are both 1 (`<eos>`).
const FA_CLS_SEP_ID: i64 = 1;

#[derive(Serialize)]
struct EnReport {
    language: &'static str,
    model: &'static str,
    threads: i32,
    runs: u32,
    warmup: u32,
    load_ms: u64,
    first_ms: u64,
    rss_kib: u64,
    peak_rss_kib: u64,
    p50_ms_8w: f64,
    p95_ms_8w: f64,
    p50_ms_75w: f64,
    p95_ms_75w: f64,
    inserted_marks_75w: usize,
}

#[derive(Serialize)]
struct FaThreadReport {
    threads: usize,
    load_ms: u64,
    rss_kib: u64,
    peak_rss_kib: u64,
    p50_ms_30w: f64,
    p95_ms_30w: f64,
    p50_ms_100w: f64,
    p95_ms_100w: f64,
    inserted_marks_100w: usize,
}

#[derive(Serialize)]
struct FaReport {
    language: &'static str,
    model: &'static str,
    runs: u32,
    warmup: u32,
    results: Vec<FaThreadReport>,
}

fn main() -> Result<(), String> {
    let cli = Cli::parse();
    let result = match cli.command {
        Cmd::En(args) => run_en(&args).and_then(|r| {
            serde_json::to_string(&r).map_err(|e| format!("serialize en report: {e}"))
        }),
        Cmd::Fa(args) => run_fa(&args).and_then(|r| {
            serde_json::to_string(&r).map_err(|e| format!("serialize fa report: {e}"))
        }),
    }?;
    println!("{result}");
    Ok(())
}

fn read_text(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("failed to read {}: {e}", path.display()))
}

/// First `n` whitespace-separated words of `text`, joined with single spaces.
fn first_words(text: &str, n: usize) -> String {
    text.split_whitespace()
        .take(n)
        .collect::<Vec<_>>()
        .join(" ")
}

/// `p`-th percentile (0..=100) over `sorted` ascending values.
fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = (p / 100.0) * (sorted.len() as f64 - 1.0);
    let lower = rank.floor() as usize;
    let upper = rank.ceil() as usize;
    if lower == upper {
        sorted[lower]
    } else {
        let frac = rank - lower as f64;
        sorted[lower] * (1.0 - frac) + sorted[upper] * frac
    }
}

fn p50_p95(mut latencies_ms: Vec<f64>) -> (f64, f64) {
    latencies_ms.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let p50 = percentile(&latencies_ms, 50.0);
    let p95 = percentile(&latencies_ms, 95.0);
    (p50, p95)
}

fn status_kib(field: &str) -> Result<u64, String> {
    let status = std::fs::read_to_string("/proc/self/status")
        .map_err(|e| format!("failed to read /proc/self/status: {e}"))?;
    status
        .lines()
        .find_map(|line| {
            let value = line.strip_prefix(field)?;
            value.split_whitespace().next()?.parse::<u64>().ok()
        })
        .ok_or_else(|| format!("{field} not found in /proc/self/status"))
}

fn rss_kib() -> Result<u64, String> {
    status_kib("VmRSS:")
}

fn peak_rss_kib() -> Result<u64, String> {
    status_kib("VmHWM:")
}

fn run_en(args: &EnArgs) -> Result<EnReport, String> {
    let text = read_text(&args.text_file)?;
    let eight = first_words(&text, 8);
    let seventy_five = first_words(&text, 75);
    if eight.split_whitespace().count() < 8 || seventy_five.split_whitespace().count() < 75 {
        return Err(format!(
            "text file {} must contain at least 75 whitespace-separated words",
            args.text_file.display()
        ));
    }

    let cnn = args.model_dir.join("model.int8.onnx");
    let vocab = args.model_dir.join("bpe.vocab");
    for f in [&cnn, &vocab] {
        if !f.is_file() {
            return Err(format!("model file not found: {}", f.display()));
        }
    }

    // Load once, entirely from local files; no network is involved at load or
    // inference (onnxruntime is statically linked via sherpa-onnx-sys).
    let load_start = Instant::now();
    let config = sherpa_onnx::OnlinePunctuationConfig {
        model: sherpa_onnx::OnlinePunctuationModelConfig {
            cnn_bilstm: Some(cnn.to_string_lossy().into_owned()),
            bpe_vocab: Some(vocab.to_string_lossy().into_owned()),
            num_threads: args.threads,
            ..Default::default()
        },
    };
    let punct = sherpa_onnx::OnlinePunctuation::create(&config)
        .ok_or_else(|| "failed to create sherpa OnlinePunctuation".to_string())?;
    let load_ms = load_start.elapsed().as_millis() as u64;

    // First-use (cold cache) timing on the short input.
    let first_start = Instant::now();
    let first = punct
        .add_punctuation(&eight)
        .ok_or_else(|| "first add_punctuation call failed".to_string())?;
    let first_ms = first_start.elapsed().as_millis() as u64;

    // Warm the native session, then time both inputs.
    for _ in 0..WARMUP {
        let _ = punct.add_punctuation(&seventy_five);
    }

    let mut lat8 = Vec::with_capacity(args.runs as usize);
    for _ in 0..args.runs {
        let t = Instant::now();
        let _ = punct.add_punctuation(&eight);
        lat8.push(t.elapsed().as_micros() as f64 / 1000.0);
    }
    let (p50_8, p95_8) = p50_p95(lat8);

    let mut lat75 = Vec::with_capacity(args.runs as usize);
    let mut inserted_marks = 0usize;
    for _ in 0..args.runs {
        let t = Instant::now();
        let out = punct.add_punctuation(&seventy_five);
        lat75.push(t.elapsed().as_micros() as f64 / 1000.0);
        if let Some(o) = out {
            inserted_marks = count_marks(&o);
        }
    }
    let (p50_75, p95_75) = p50_p95(lat75);

    let _ = first; // first result retained for the load/first-use check only.
    let rss = rss_kib()?;
    let peak_rss = peak_rss_kib()?;

    Ok(EnReport {
        language: "en",
        model: "sherpa-onnx OnlinePunctuation (Edge-Punct-Casing int8)",
        threads: args.threads,
        runs: args.runs,
        warmup: WARMUP,
        load_ms,
        first_ms,
        rss_kib: rss,
        peak_rss_kib: peak_rss,
        p50_ms_8w: p50_8,
        p95_ms_8w: p95_8,
        p50_ms_75w: p50_75,
        p95_ms_75w: p95_75,
        inserted_marks_75w: inserted_marks,
    })
}

fn run_fa(args: &FaArgs) -> Result<FaReport, String> {
    let text = read_text(&args.text_file)?;
    let thirty = first_words(&text, 30);
    let hundred = first_words(&text, 100);
    if thirty.split_whitespace().count() < 30 || hundred.split_whitespace().count() < 100 {
        return Err(format!(
            "text file {} must contain at least 100 whitespace-separated words",
            args.text_file.display()
        ));
    }

    let model = args.model_dir.join("model.onnx");
    let tokenizer_file = args.model_dir.join("tokenizer.json");
    for f in [&model, &tokenizer_file] {
        if !f.is_file() {
            return Err(format!("model file not found: {}", f.display()));
        }
    }

    let thread_counts = if args.threads.is_empty() {
        vec![2, 4]
    } else {
        args.threads.clone()
    };

    let mut results = Vec::with_capacity(thread_counts.len());
    for threads in thread_counts {
        if threads == 0 {
            return Err("--threads values must be >= 1".to_string());
        }
        let load_start = Instant::now();
        let mut punct = FaPunctuator::load(&args.model_dir, threads)?;
        let load_ms = load_start.elapsed().as_millis() as u64;

        for _ in 0..WARMUP {
            let _ = punct.punctuate(&hundred)?;
        }
        let (lat30, _) = time_fa(&mut punct, &thirty, args.runs)?;
        let (lat100, marks_100) = time_fa(&mut punct, &hundred, args.runs)?;
        let (p50_30, p95_30) = p50_p95(lat30);
        let (p50_100, p95_100) = p50_p95(lat100);

        // Steady-state and peak memory with one model session + tokenizer.
        let rss = rss_kib()?;
        let peak_rss = peak_rss_kib()?;
        results.push(FaThreadReport {
            threads,
            load_ms,
            rss_kib: rss,
            peak_rss_kib: peak_rss,
            p50_ms_30w: p50_30,
            p95_ms_30w: p95_30,
            p50_ms_100w: p50_100,
            p95_ms_100w: p95_100,
            inserted_marks_100w: marks_100,
        });
    }

    Ok(FaReport {
        language: "fa",
        model: "Horizon-Labs/punctuation-restoration-small (ModernBERT int8)",
        runs: args.runs,
        warmup: WARMUP,
        results,
    })
}

fn time_fa(punct: &mut FaPunctuator, text: &str, runs: u32) -> Result<(Vec<f64>, usize), String> {
    let mut latencies = Vec::with_capacity(runs as usize);
    let mut marks = 0usize;
    for _ in 0..runs {
        let t = Instant::now();
        let out = punct.punctuate(text)?;
        latencies.push(t.elapsed().as_micros() as f64 / 1000.0);
        marks = out.inserted_marks;
    }
    Ok((latencies, marks))
}

/// Count punctuation marks in a punctuated output (`.`, `,`, `?`, `!`, `-`,
/// `:`, and Arabic-script `،` `؟`).
fn count_marks(text: &str) -> usize {
    text.chars()
        .filter(|c| matches!(c, '.' | ',' | '?' | '!' | '-' | ':' | '،' | '؟' | '؛'))
        .count()
}

/// Persian token-classification punctuator: ModernBERT tokenizer + ONNX int8.
struct FaPunctuator {
    tokenizer: tokenizers::Tokenizer,
    session: ort::session::Session,
}

struct FaOutput {
    inserted_marks: usize,
}

impl FaPunctuator {
    fn load(model_dir: &Path, threads: usize) -> Result<Self, String> {
        let tokenizer = tokenizers::Tokenizer::from_file(model_dir.join("tokenizer.json"))
            .map_err(|e| format!("failed to load tokenizer.json: {e}"))?;
        let session = ort::session::Session::builder()
            .map_err(|e| format!("ort session builder: {e}"))?
            .with_intra_threads(threads)
            .map_err(|e| format!("set intra-op threads to {threads}: {e}"))?
            .commit_from_file(model_dir.join("model.onnx"))
            .map_err(|e| format!("failed to load model.onnx: {e}"))?;
        Ok(Self { tokenizer, session })
    }

    fn punctuate(&mut self, text: &str) -> Result<FaOutput, String> {
        let encoding = self
            .tokenizer
            .encode(text, false)
            .map_err(|e| format!("tokenize: {e}"))?;
        let ids = encoding.get_ids();
        let offsets = encoding.get_offsets();
        let seq = ids.len() + 2;

        let mut input_ids = Vec::with_capacity(seq);
        input_ids.push(FA_CLS_SEP_ID);
        input_ids.extend(ids.iter().map(|&id| id as i64));
        input_ids.push(FA_CLS_SEP_ID);
        let attention_mask = vec![1_i64; seq];

        let input_ids_t = ort::value::Tensor::<i64>::from_array(([1usize, seq], input_ids))
            .map_err(|e| format!("build input_ids tensor: {e}"))?;
        let attention_mask_t =
            ort::value::Tensor::<i64>::from_array(([1usize, seq], attention_mask))
                .map_err(|e| format!("build attention_mask tensor: {e}"))?;

        let outputs = self
            .session
            .run(ort::inputs![
                "input_ids" => input_ids_t,
                "attention_mask" => attention_mask_t,
            ])
            .map_err(|e| format!("ort run: {e}"))?;

        let (shape, logits) = outputs["logits"]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("extract logits: {e}"))?;
        if logits.len() != seq * FA_NUM_LABELS {
            return Err(format!(
                "unexpected logits length {} for shape {shape:?} (expected {})",
                logits.len(),
                seq * FA_NUM_LABELS
            ));
        }

        // Argmax per token over the 6 labels, dropping the CLS and SEP positions.
        let mut inserted_marks = 0usize;
        for i in 1..(seq - 1) {
            let base = i * FA_NUM_LABELS;
            let mut best = 0usize;
            let mut best_score = f32::MIN;
            for j in 0..FA_NUM_LABELS {
                let score = logits[base + j];
                if score > best_score {
                    best_score = score;
                    best = j;
                }
            }
            if best != 0 {
                inserted_marks += 1;
            }
        }

        // Full reconstruction follows the reference `punctuate.py`: a mark is
        // emitted only when its label is non-zero and it sits at a token end
        // (next character is a space or end of text). We exercise the path but
        // do not print transcript text.
        let mut out = String::with_capacity(text.len() + inserted_marks * 2);
        let mut prev = 0usize;
        for (k, offset) in offsets.iter().enumerate() {
            let (s, e) = *offset;
            if e <= s || k >= ids.len() {
                continue;
            }
            let label = label_at(logits, k + 1);
            if label == 0 {
                continue;
            }
            if e != text.len() && !text[e..].starts_with(' ') {
                continue;
            }
            let prev_char = text[..e].chars().next_back().unwrap_or(' ');
            let mark = mark_for(label, prev_char);
            out.push_str(&text[prev..e]);
            out.push_str(mark);
            prev = e;
        }
        out.push_str(&text[prev..]);

        // Insert-only property: stripping every mark yields the original text
        // with whitespace collapsed.
        let stripped: String = out
            .chars()
            .filter(|c| !matches!(c, '.' | ',' | '?' | '!' | '-' | ':' | '،' | '؟' | '؛'))
            .collect();
        let normalized_in: Vec<&str> = text.split_whitespace().collect();
        let normalized_out: Vec<&str> = stripped.split_whitespace().collect();
        if normalized_in != normalized_out {
            return Err("punctuation pass changed or dropped words".to_string());
        }

        Ok(FaOutput { inserted_marks })
    }
}

/// Predicted label index for token position `pos` in the flat `[1, seq, 6]` logits.
fn label_at(logits: &[f32], pos: usize) -> usize {
    let base = pos * FA_NUM_LABELS;
    let mut best = 0usize;
    let mut best_score = f32::MIN;
    for j in 0..FA_NUM_LABELS {
        let score = logits[base + j];
        if score > best_score {
            best_score = score;
            best = j;
        }
    }
    best
}

fn is_arabic_script(c: char) -> bool {
    matches!(c, '\u{0600}'..='\u{06FF}' | '\u{0750}'..='\u{077F}' | '\u{08A0}'..='\u{08FF}')
}

fn mark_for(label: usize, prev_char: char) -> &'static str {
    match label {
        1 => ".",
        2 => {
            if is_arabic_script(prev_char) {
                "،"
            } else {
                ","
            }
        }
        3 => {
            if is_arabic_script(prev_char) {
                "؟"
            } else {
                "?"
            }
        }
        4 => "-",
        5 => ":",
        _ => "",
    }
}
