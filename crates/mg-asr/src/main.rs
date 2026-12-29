mod cli;
mod commands;
mod daemon_cmd;
mod export;
mod file_cmd;
mod tui_cmd;

use std::process::ExitCode;

use clap::Parser;
use cli::{Cli, Commands};

/// Install a payload-free panic hook so caught third-party panics never print transcript text.
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let thread = std::thread::current();
        let thread_name = thread.name().unwrap_or("<unnamed>");
        match info.location() {
            Some(location) => eprintln!(
                "mg-asr: internal panic on thread '{thread_name}' at {}:{}:{}",
                location.file(),
                location.line(),
                location.column()
            ),
            None => {
                eprintln!("mg-asr: internal panic on thread '{thread_name}' at unknown location");
            }
        }
    }));
}

fn run_command(command: Option<Commands>) -> Result<(), String> {
    match command {
        None => tui_cmd::run(&cli::TuiArgs::default()),
        Some(Commands::File(args)) => file_cmd::run(&args),
        Some(Commands::Tui(args)) => tui_cmd::run(&args),
        Some(Commands::Daemon(args)) => daemon_cmd::run_daemon_cmd(&args),
        Some(Commands::Toggle(args)) => commands::toggle(&args),
        Some(Commands::Stop) => commands::stop(),
        Some(Commands::Cancel) => commands::cancel(),
        Some(Commands::Status(args)) => commands::status(&args),
        Some(Commands::Devices(args)) => commands::devices(&args),
        Some(Commands::Doctor(args)) => daemon_cmd::run_doctor_cmd(&args),
    }
}

fn main() -> ExitCode {
    install_panic_hook();
    match run_command(Cli::parse().command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("mg-asr: {message}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    const PANIC_SENTINEL: &str = "PANIC_PAYLOAD_TRANSCRIPT_SENTINEL_7742";

    #[test]
    fn panic_hook_omits_payload_and_keeps_thread_and_location() {
        if std::env::var_os("MG_ASR_PANIC_HOOK_CHILD").is_some() {
            super::install_panic_hook();
            let join = std::thread::Builder::new()
                .name("privacy-hook-probe".to_owned())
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
            .env("MG_ASR_PANIC_HOOK_CHILD", "1")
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
        assert!(stderr.contains("privacy-hook-probe"), "stderr: {stderr}");
        assert!(stderr.contains("main.rs:"), "stderr: {stderr}");
    }
}
