//! Post-processing punctuation benchmark.
//!
//! Measures warm-inference latency (p50/p95), model load and first-use timing,
//! and resident set size for the two post-processing punctuation candidates:
//!
//! * `punct_bench en --model-dir <dir> --text-file <file> [--threads N] [--runs N]`
//!   — `sherpa-onnx` `OnlinePunctuation` (Edge-Punct-Casing CNN-BiLSTM int8),
//!   files `model.int8.onnx` + `bpe.vocab`, 8-word and 75-word inputs.
//!
//! The Persian ModernBERT benchmark runs inside the isolated
//! `mg-asr-fa-punct` worker crate (`mg-asr-fa-punct --bench ...`), keeping the
//! `ort` and `sherpa-onnx` ONNX Runtimes in separate processes.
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
/// Warmup iterations before timing.
const WARMUP: u32 = 3;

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

fn main() -> Result<(), String> {
    let cli = Cli::parse();
    let result = match cli.command {
        Cmd::En(args) => run_en(&args).and_then(|r| {
            serde_json::to_string(&r).map_err(|e| format!("serialize en report: {e}"))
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

/// Count punctuation marks in a punctuated output (`.`, `,`, `?`, `!`, `-`,
/// `:`, and Arabic-script `،` `؟`).
fn count_marks(text: &str) -> usize {
    text.chars()
        .filter(|c| matches!(c, '.' | ',' | '?' | '!' | '-' | ':' | '،' | '؟' | '؛'))
        .count()
}
