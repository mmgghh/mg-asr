//! Isolated benchmark mode for the Persian punctuation worker.
//!
//! Usage:
//! `mg-asr-fa-punct --bench --model-dir <dir> --text-file <file> [--runs N] [--threads 2,4]`
//!
//! Prints one JSON line with warm-inference p50/p95 latency, model load time,
//! and `/proc/self/status` RSS metrics. Transcript text is never printed.

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Instant;

use serde::Serialize;

use crate::PersianModel;

const WARMUP: u32 = 3;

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

struct BenchArgs {
    model_dir: PathBuf,
    text_file: PathBuf,
    runs: u32,
    threads: Vec<usize>,
}

fn parse_bench_args(args: impl Iterator<Item = OsString>) -> Result<BenchArgs, String> {
    let mut model_dir: Option<PathBuf> = None;
    let mut text_file: Option<PathBuf> = None;
    let mut runs: u32 = 20;
    let mut threads: Vec<usize> = Vec::new();
    let mut args = args;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--model-dir") => {
                model_dir = Some(PathBuf::from(
                    args.next().ok_or("--model-dir requires a value")?,
                ));
            }
            Some("--text-file") => {
                text_file = Some(PathBuf::from(
                    args.next().ok_or("--text-file requires a value")?,
                ));
            }
            Some("--runs") => {
                let value = args.next().ok_or("--runs requires a value")?;
                runs = value
                    .to_str()
                    .ok_or("--runs must be UTF-8")?
                    .parse()
                    .map_err(|_| "--runs must be an unsigned integer".to_owned())?;
            }
            Some("--threads") => {
                let value = args.next().ok_or("--threads requires a value")?;
                let text = value.to_str().ok_or("--threads must be UTF-8")?;
                for part in text.split(',') {
                    let parsed: usize = part
                        .trim()
                        .parse()
                        .map_err(|_| "--threads values must be integers".to_owned())?;
                    if parsed == 0 {
                        return Err("--threads values must be >= 1".to_owned());
                    }
                    threads.push(parsed);
                }
            }
            _ => return Err("unknown benchmark argument".to_owned()),
        }
    }
    let model_dir = model_dir.ok_or("--model-dir is required")?;
    let text_file = text_file.ok_or("--text-file is required")?;
    if threads.is_empty() {
        threads = vec![2, 4];
    }
    Ok(BenchArgs {
        model_dir,
        text_file,
        runs,
        threads,
    })
}

pub fn run_bench_cli(args: impl Iterator<Item = OsString>) -> Result<String, String> {
    let args = parse_bench_args(args)?;
    let report = run_fa(&args)?;
    serde_json::to_string(&report).map_err(|err| format!("serialize fa report: {err}"))
}

fn run_fa(args: &BenchArgs) -> Result<FaReport, String> {
    let text = std::fs::read_to_string(&args.text_file)
        .map_err(|err| format!("failed to read {}: {err}", args.text_file.display()))?;
    let thirty = first_words(&text, 30);
    let hundred = first_words(&text, 100);
    if thirty.split_whitespace().count() < 30 || hundred.split_whitespace().count() < 100 {
        return Err(format!(
            "text file {} must contain at least 100 whitespace-separated words",
            args.text_file.display()
        ));
    }

    let mut results = Vec::with_capacity(args.threads.len());
    for &threads in &args.threads {
        let load_start = Instant::now();
        let model = PersianModel::load_for_bench(&args.model_dir, threads)
            .map_err(|err| err.to_string())?;
        let load_ms = load_start.elapsed().as_millis() as u64;

        for _ in 0..WARMUP {
            let _ = model.punctuate(&hundred).map_err(|err| err.to_string())?;
        }
        let (lat30, _) = time_model(&model, &thirty, args.runs)?;
        let (lat100, marks_100) = time_model(&model, &hundred, args.runs)?;
        let (p50_30, p95_30) = p50_p95(lat30);
        let (p50_100, p95_100) = p50_p95(lat100);

        results.push(FaThreadReport {
            threads,
            load_ms,
            rss_kib: rss_kib()?,
            peak_rss_kib: peak_rss_kib()?,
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

fn time_model(model: &PersianModel, text: &str, runs: u32) -> Result<(Vec<f64>, usize), String> {
    let mut latencies = Vec::with_capacity(runs as usize);
    let input_marks = count_marks(text);
    let mut inserted = 0usize;
    for _ in 0..runs {
        let start = Instant::now();
        let out = model.punctuate(text).map_err(|err| err.to_string())?;
        latencies.push(start.elapsed().as_micros() as f64 / 1000.0);
        inserted = count_marks(&out).saturating_sub(input_marks);
    }
    Ok((latencies, inserted))
}

fn first_words(text: &str, n: usize) -> String {
    text.split_whitespace()
        .take(n)
        .collect::<Vec<_>>()
        .join(" ")
}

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
    (
        percentile(&latencies_ms, 50.0),
        percentile(&latencies_ms, 95.0),
    )
}

fn count_marks(text: &str) -> usize {
    text.chars()
        .filter(|c| matches!(c, '.' | ',' | '?' | '!' | '-' | ':' | '،' | '؟' | '؛'))
        .count()
}

fn rss_kib() -> Result<u64, String> {
    status_field("VmRSS:")
}

fn peak_rss_kib() -> Result<u64, String> {
    status_field("VmHWM:")
}

fn status_field(prefix: &str) -> Result<u64, String> {
    let status = std::fs::read_to_string("/proc/self/status")
        .map_err(|err| format!("read /proc/self/status: {err}"))?;
    parse_status_field(&status, prefix)
        .ok_or_else(|| format!("{prefix} missing from /proc/self/status"))
}

fn parse_status_field(status: &str, prefix: &str) -> Option<u64> {
    status
        .lines()
        .find_map(|line| line.strip_prefix(prefix))
        .and_then(|value| value.split_whitespace().next())
        .and_then(|number| number.parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_interpolates_and_status_fields_parse() {
        assert_eq!(percentile(&[1.0, 2.0, 3.0], 50.0), 2.0);
        assert_eq!(percentile(&[1.0, 2.0], 100.0), 2.0);
        assert_eq!(percentile(&[], 95.0), 0.0);
        let status = "Name:\tworker\nVmRSS:\t   467660 kB\nVmHWM:\t 539116 kB\n";
        assert_eq!(parse_status_field(status, "VmRSS:"), Some(467_660));
        assert_eq!(parse_status_field(status, "VmHWM:"), Some(539_116));
        assert_eq!(parse_status_field(status, "VmSwap:"), None);
    }

    #[test]
    fn first_words_limits_and_joins() {
        let text = "a  b\tc\nd";
        assert_eq!(first_words(text, 2), "a b");
        assert_eq!(first_words(text, 10), "a b c d");
    }
}
