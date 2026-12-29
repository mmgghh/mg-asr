//! Line-delimited JSON worker for the optional Persian punctuation model.
//!
//! Protocol (stdin/stdout, one JSON object per line; never logs transcript):
//! - startup: `{"ready":true}` on success or `{"error":"model_load_failed"}`.
//! - request: `{"id":<u64>,"text":"<normalized text>"}`
//! - response: `{"id":<u64>,"ok":"<punctuated text>"}` or
//!   `{"id":<u64>,"error":"punctuator_failed"}`.

use std::io::{self, BufRead, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::process::ExitCode;

use mg_asr_fa_punct::PersianModel;
use mg_asr_fa_punct::bench::run_bench_cli;
use serde::{Deserialize, Serialize};

/// Install a payload-free panic hook so caught third-party panics never print
/// transcript text to stderr (the worker also redirects stderr to null in
/// production, but direct/bench runs must stay payload-free too).
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let thread = std::thread::current();
        let thread_name = thread.name().unwrap_or("<unnamed>");
        match info.location() {
            Some(location) => eprintln!(
                "mg-asr-fa-punct: internal panic on thread '{thread_name}' at {}:{}:{}",
                location.file(),
                location.line(),
                location.column()
            ),
            None => {
                eprintln!(
                    "mg-asr-fa-punct: internal panic on thread '{thread_name}' at unknown location"
                );
            }
        }
    }));
}

#[derive(Deserialize)]
struct Request {
    id: u64,
    text: String,
}

#[derive(Serialize)]
struct Ready {
    ready: bool,
}

#[derive(Serialize)]
struct ErrorLine {
    error: &'static str,
}

#[derive(Serialize)]
struct SuccessResponse {
    id: u64,
    ok: String,
}

#[derive(Serialize)]
struct FailureResponse {
    id: u64,
    error: &'static str,
}

struct Args {
    model_dir: PathBuf,
    threads: u16,
}

fn parse_args() -> Option<Args> {
    let mut model_dir: Option<PathBuf> = None;
    let mut threads: Option<u16> = None;
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--model-dir" {
            model_dir = Some(PathBuf::from(args.next()?));
        } else if arg == "--threads" {
            let value = args.next()?;
            threads = Some(value.to_str()?.parse().ok()?);
        } else {
            return None;
        }
    }
    let threads = threads?.clamp(1, 2);
    Some(Args {
        model_dir: model_dir?,
        threads,
    })
}

fn write_line<T: Serialize>(out: &mut impl Write, value: &T) -> io::Result<()> {
    serde_json::to_writer(&mut *out, value).map_err(|err| io::Error::other(err.to_string()))?;
    out.write_all(b"\n")?;
    out.flush()
}

fn main() -> ExitCode {
    install_panic_hook();
    let mut raw_args = std::env::args_os().skip(1).peekable();
    if raw_args.peek().is_some_and(|arg| arg == "--bench") {
        let _ = raw_args.next();
        match run_bench_cli(raw_args) {
            Ok(json) => println!("{json}"),
            Err(_) => {
                eprintln!("benchmark failed");
                return ExitCode::from(2);
            }
        }
        return ExitCode::SUCCESS;
    }

    let stdout = io::stdout();
    let mut out = stdout.lock();
    let Some(args) = parse_args() else {
        let _ = write_line(
            &mut out,
            &ErrorLine {
                error: "invalid_args",
            },
        );
        return ExitCode::from(2);
    };

    let model = match PersianModel::load(&args.model_dir, args.threads) {
        Ok(model) => model,
        Err(_) => {
            let _ = write_line(
                &mut out,
                &ErrorLine {
                    error: "model_load_failed",
                },
            );
            return ExitCode::from(1);
        }
    };
    if write_line(&mut out, &Ready { ready: true }).is_err() {
        return ExitCode::from(1);
    }

    let stdin = io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(request) = serde_json::from_str::<Request>(&line) else {
            let _ = write_line(
                &mut out,
                &ErrorLine {
                    error: "bad_request",
                },
            );
            continue;
        };
        let outcome = catch_unwind(AssertUnwindSafe(|| model.punctuate(&request.text)));
        let response_ok = match outcome {
            Ok(Ok(text)) => write_line(
                &mut out,
                &SuccessResponse {
                    id: request.id,
                    ok: text,
                },
            ),
            Ok(Err(_)) | Err(_) => write_line(
                &mut out,
                &FailureResponse {
                    id: request.id,
                    error: "punctuator_failed",
                },
            ),
        };
        if response_ok.is_err() {
            // Parent closed the pipe; exit quietly.
            break;
        }
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    const PANIC_SENTINEL: &str = "WORKER_PANIC_PAYLOAD_TRANSCRIPT_SENTINEL_4471";

    #[test]
    fn panic_hook_omits_payload_and_keeps_thread_and_location() {
        if std::env::var_os("MG_ASR_FA_PUNCT_PANIC_HOOK_CHILD").is_some() {
            super::install_panic_hook();
            let join = std::thread::Builder::new()
                .name("worker-privacy-hook-probe".to_owned())
                .spawn(|| {
                    panic!("{PANIC_SENTINEL}");
                })
                .expect("spawn probe thread");
            assert!(join.join().is_err(), "probe thread should panic");
            return;
        }

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::panic_hook_omits_payload_and_keeps_thread_and_location",
                "--nocapture",
            ])
            .env("MG_ASR_FA_PUNCT_PANIC_HOOK_CHILD", "1")
            .output()
            .expect("run panic hook child test process");

        assert!(
            output.status.success(),
            "child test failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains(PANIC_SENTINEL),
            "panic payload leaked to stderr: {stderr}"
        );
        assert!(
            stderr.contains("worker-privacy-hook-probe"),
            "stderr: {stderr}"
        );
        assert!(stderr.contains("main.rs:"), "stderr: {stderr}");
    }
}
