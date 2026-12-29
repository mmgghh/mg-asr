//! Benchmark binary: decodes an audio file to 16 kHz mono `f32` and runs one streaming TinyASR session.

use std::io::{self, Read};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::Instant;

use clap::{Args, Parser, Subcommand, ValueEnum};
use mg_asr_bench::gates::{evaluate_scenario_file, report_to_json};
use mg_asr_bench::{rss_kib_from_status, rtf};
use serde::Serialize;

const SAMPLE_RATE: u64 = 16_000;
/// 100 ms of 16 kHz audio = 1600 samples = 6400 little-endian `f32` bytes.
const CHUNK_SAMPLES: usize = 1_600;
const CHUNK_BYTES: usize = CHUNK_SAMPLES * size_of::<f32>();

#[derive(Parser)]
#[command(name = "mg-asr-bench", version, about = "Benchmark helper for mg-asr")]
struct Cli {
    #[command(subcommand)]
    command: BenchCommand,
}

#[derive(Subcommand)]
enum BenchCommand {
    /// Run a streaming engine session on an audio fixture and print one JSON line.
    Engine(EngineArgs),
    /// Evaluate recorded v1.0 scenario metrics against the release gate.
    Gates(GatesArgs),
}

#[derive(Args)]
struct GatesArgs {
    /// Scenario JSON file to evaluate (for example bench/scenarios/v1.0.json).
    #[arg(long)]
    scenario: PathBuf,
}

#[derive(Args)]
struct EngineArgs {
    /// Input audio file (decoded to 16 kHz mono f32 through ffmpeg).
    #[arg(long)]
    audio: PathBuf,

    /// Session language; one TinyASR language per session.
    #[arg(long, value_enum)]
    lang: Lang,

    /// Number of TinyASR threads to run on.
    #[arg(long, default_value = "4")]
    threads: NonZeroUsize,

    /// Full-context beam width (1 = greedy).
    #[arg(long, default_value = "4")]
    beam: NonZeroUsize,

    /// Enable TinyASR low-CPU mode (spaced re-decodes, greedy live refreshes).
    #[arg(long)]
    low_cpu: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum Lang {
    En,
    Fa,
}

impl Lang {
    fn code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Fa => "fa",
        }
    }
}

#[derive(Serialize)]
struct EngineReport {
    wall_ms: u64,
    audio_ms: u64,
    rtf: f64,
    load_ms: u64,
    final_ms: u64,
    rss_kib: u64,
}

struct BenchError {
    code: u8,
    message: String,
}

impl BenchError {
    fn other(message: impl Into<String>) -> Self {
        Self {
            code: 1,
            message: message.into(),
        }
    }

    fn missing_fixture(path: &Path) -> Self {
        Self {
            code: 2,
            message: format!("fixture not found: {}", path.display()),
        }
    }

    fn bad_input(message: impl Into<String>) -> Self {
        Self {
            code: 2,
            message: message.into(),
        }
    }
}

/// Kills and reaps ffmpeg if dropped before it has exited, so error paths never leak a child.
struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn model_dir() -> PathBuf {
    std::env::var_os("MG_ASR_MODEL_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/usr/local/share/tinyasr/models"))
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let outcome = match cli.command {
        BenchCommand::Engine(args) => run_engine_report(&args),
        BenchCommand::Gates(args) => run_gates_report(&args),
    };
    match outcome {
        Ok((line, code)) => {
            println!("{line}");
            code
        }
        Err(err) => {
            eprintln!("mg-asr-bench: {}", err.message);
            ExitCode::from(err.code)
        }
    }
}

fn run_engine_report(args: &EngineArgs) -> Result<(String, ExitCode), BenchError> {
    let report = run_engine(args)?;
    let line = serde_json::to_string(&report)
        .map_err(|err| BenchError::other(format!("failed to serialize metrics: {err}")))?;
    Ok((line, ExitCode::SUCCESS))
}

fn run_gates_report(args: &GatesArgs) -> Result<(String, ExitCode), BenchError> {
    let report = evaluate_scenario_file(&args.scenario)
        .map_err(|err| BenchError::bad_input(err.to_string()))?;
    let line = report_to_json(&report)
        .map_err(|err| BenchError::other(format!("failed to serialize gate report: {err}")))?;
    let code = if report.pass {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    };
    Ok((line, code))
}

fn run_engine(args: &EngineArgs) -> Result<EngineReport, BenchError> {
    // Fail fast (before model load or ffmpeg spawn) with exit code 2 for a missing fixture.
    if !args.audio.is_file() {
        return Err(BenchError::missing_fixture(&args.audio));
    }

    let dir = model_dir();
    let asr_path = dir.join("en-fa.tzf");
    let vad_path = dir.join("silero_vad.onnx");

    // Load models once in-process on warm page cache; never reload between chunks.
    let load_start = Instant::now();
    let mut models = tinyasr::Models::load_file(&asr_path, &vad_path).map_err(|err| {
        BenchError::other(format!(
            "failed to load TinyASR models ({}): {err}",
            dir.display()
        ))
    })?;
    models.set_threads(args.threads.get());
    let load_ms = load_start.elapsed().as_millis() as u64;

    let ffmpeg_bin = std::env::var_os("MG_ASR_FFMPEG").unwrap_or_else(|| "ffmpeg".into());
    let child = Command::new(&ffmpeg_bin)
        .args(["-v", "error", "-i"])
        .arg(&args.audio)
        .args(["-vn", "-f", "f32le", "-ac", "1", "-ar", "16000", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| BenchError::other(format!("failed to spawn ffmpeg: {err}")))?;
    let mut guard = ChildGuard(child);

    let mut stdout = guard
        .0
        .stdout
        .take()
        .ok_or_else(|| BenchError::other("failed to open ffmpeg stdout pipe"))?;
    let mut stderr = guard
        .0
        .stderr
        .take()
        .ok_or_else(|| BenchError::other("failed to open ffmpeg stderr pipe"))?;

    let options = tinyasr::Options {
        beam: args.beam.get(),
        low_cpu: args.low_cpu,
        ..Default::default()
    };
    let lang = args.lang.code();

    // Wall clock around the whole session: session creation + all 100 ms pushes + finish().
    let wall_start = Instant::now();
    let mut session = tinyasr::Session::new(&models, lang, options)
        .map_err(|err| BenchError::other(format!("failed to create `{lang}` session: {err}")))?;

    let mut chunk_bytes = [0_u8; CHUNK_BYTES];
    let mut filled = 0_usize;
    let mut samples = Vec::with_capacity(CHUNK_SAMPLES);
    let mut total_samples: u64 = 0;

    loop {
        let n = match stdout.read(&mut chunk_bytes[filled..]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                return Err(BenchError::other(format!(
                    "reading ffmpeg stdout failed: {err}"
                )));
            }
        };
        filled += n;
        if filled == CHUNK_BYTES {
            push_bytes(&mut session, &chunk_bytes[..filled], &mut samples);
            total_samples += CHUNK_SAMPLES as u64;
            filled = 0;
        }
    }
    drop(stdout);

    if filled % size_of::<f32>() != 0 {
        return Err(BenchError::other(
            "ffmpeg output length is not a whole number of f32 samples",
        ));
    }
    if filled > 0 {
        push_bytes(&mut session, &chunk_bytes[..filled], &mut samples);
        total_samples += (filled / size_of::<f32>()) as u64;
    }

    // Drain stderr after stdout reaches EOF (avoids pipe deadlock), then reap ffmpeg.
    let mut stderr_text = String::new();
    let _ = stderr.read_to_string(&mut stderr_text);
    let status = guard
        .0
        .wait()
        .map_err(|err| BenchError::other(format!("failed to wait for ffmpeg: {err}")))?;
    if !status.success() {
        let detail = stderr_text.trim();
        return Err(BenchError::other(format!(
            "ffmpeg exited with {status}: {detail}"
        )));
    }
    if total_samples == 0 {
        return Err(BenchError::other(format!(
            "decoded audio from {} is empty",
            args.audio.display()
        )));
    }

    // Stop-to-final latency: time to freeze and emit the final commit after audio ends.
    let finish_start = Instant::now();
    let _final_events = session.finish();
    let final_ms = finish_start.elapsed().as_millis() as u64;
    let wall_ms = wall_start.elapsed().as_millis() as u64;
    let audio_ms = total_samples * 1_000 / SAMPLE_RATE;

    let status_text = std::fs::read_to_string("/proc/self/status")
        .map_err(|err| BenchError::other(format!("failed to read /proc/self/status: {err}")))?;
    let rss_kib = rss_kib_from_status(&status_text)
        .ok_or_else(|| BenchError::other("VmRSS not found in /proc/self/status"))?;

    Ok(EngineReport {
        wall_ms,
        audio_ms,
        rtf: rtf(audio_ms, wall_ms),
        load_ms,
        final_ms,
        rss_kib,
    })
}

fn push_bytes(session: &mut tinyasr::Session<'_>, bytes: &[u8], scratch: &mut Vec<f32>) {
    scratch.clear();
    for chunk in bytes.chunks_exact(size_of::<f32>()) {
        let arr: [u8; 4] = [chunk[0], chunk[1], chunk[2], chunk[3]];
        scratch.push(f32::from_le_bytes(arr));
    }
    // Events contain transcript text: never log or print them; drop immediately after push.
    let _events = session.push(scratch);
}
