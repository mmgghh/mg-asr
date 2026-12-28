use std::process::Command;

use mg_asr_bench::{rss_kib_from_status, rtf};

#[test]
fn rtf_is_wall_over_audio() {
    assert!((rtf(2_000, 500) - 0.25).abs() < 1e-9);
}

#[test]
fn rtf_handles_unit_and_zero_audio() {
    assert!((rtf(1_000, 1_000) - 1.0).abs() < 1e-9);
    assert!((rtf(10_000, 3_500) - 0.35).abs() < 1e-9);
    assert_eq!(rtf(0, 500), 0.0);
    assert_eq!(rtf(1_000, 0), 0.0);
}

#[test]
fn rss_kib_parses_vm_rss_line() {
    let status = "Name:\tmg-asr-bench\nState:\tR (running)\nVmHWM:\t   70000 kB\nVmRSS:\t   65432 kB\nVmSize:\t  123456 kB\n";
    assert_eq!(rss_kib_from_status(status), Some(65_432));
}

#[test]
fn rss_kib_handles_real_proc_status_and_missing_line() {
    let status = std::fs::read_to_string("/proc/self/status").expect("read /proc/self/status");
    let rss = rss_kib_from_status(&status).expect("VmRSS present in /proc/self/status");
    assert!(rss > 0);

    assert_eq!(rss_kib_from_status("Name:\tmg-asr-bench\n"), None);
}

#[test]
fn engine_missing_fixture_exits_2_without_stdout() {
    let missing = std::env::temp_dir().join(format!(
        "mg-asr-bench-missing-fixture-{}-do-not-create.wav",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&missing);

    let output = Command::new(env!("CARGO_BIN_EXE_mg-asr-bench"))
        .args([
            "engine",
            "--audio",
            missing.to_str().expect("utf-8 temp path"),
            "--lang",
            "en",
            "--threads",
            "4",
            "--beam",
            "4",
        ])
        .output()
        .expect("run mg-asr-bench");

    assert_eq!(
        output.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.is_empty(),
        "stdout must stay empty on failure"
    );
    assert!(
        !output.stderr.is_empty(),
        "expected a short diagnostic on stderr"
    );
}
