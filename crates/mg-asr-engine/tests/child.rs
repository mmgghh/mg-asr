#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use mg_asr_core::{AsrEvent, Language, Word};
use mg_asr_engine::{AsrBackend, ChildBackend, EngineError, SessionOptions};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

struct TempModelDir {
    path: PathBuf,
}

impl TempModelDir {
    fn new(tag: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "mg-asr-child-test-{}-{id}-{tag}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("en-fa.tzf"), b"").unwrap();
        fs::write(path.join("silero_vad.onnx"), b"").unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempModelDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn fake_script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("fake_listen_core.sh")
}

fn options(language: Language, threads: u16, beam: u8) -> SessionOptions {
    SessionOptions {
        language,
        threads,
        beam,
        low_cpu: false,
    }
}

fn word(text: &str, start_ms: u64, end_ms: u64, join: bool) -> Word {
    Word {
        text: text.to_owned(),
        start_ms,
        end_ms,
        join,
    }
}

fn expected_default_events() -> Vec<AsrEvent> {
    vec![
        AsrEvent::Commit {
            words: vec![word("hello", 2, 123, false), word("world", 200, 300, true)],
        },
        AsrEvent::Eou {
            at_ms: 457,
            probability: 0.875,
        },
        AsrEvent::Commit {
            words: vec![word("again", 1234, 1235, false)],
        },
    ]
}

fn expected_args(dir: &Path, lang: &str, threads: &str, beam: &str) -> String {
    [
        dir.join("en-fa.tzf").display().to_string(),
        dir.join("silero_vad.onnx").display().to_string(),
        lang.to_owned(),
        threads.to_owned(),
        beam.to_owned(),
    ]
    .join("\n")
        + "\n"
}

fn read_pid(dir: &Path) -> u32 {
    fs::read_to_string(dir.join("child.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

fn proc_exists(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

fn wait_for_new_pid(dir: &Path, previous: Option<u32>) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(text) = fs::read_to_string(dir.join("child.pid"))
            && let Ok(pid) = text.trim().parse::<u32>()
            && Some(pid) != previous
            && proc_exists(pid)
        {
            return pid;
        }
        assert!(
            Instant::now() < deadline,
            "child pid did not appear for {}",
            dir.display()
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn wait_pid_gone(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while proc_exists(pid) {
        assert!(
            Instant::now() < deadline,
            "child process {pid} still exists after finish/cancel/drop"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn maps_json_events_with_millisecond_rounding_join_and_ignores_blank_lines() {
    let dir = TempModelDir::new("ok");
    let mut backend = ChildBackend::new(fake_script(), dir.path());
    backend
        .start_stream(&options(Language::En, 2, 3))
        .expect("start stream");

    let pushed = [0.25_f32, -0.5, 0.0];
    let events = backend.push_stream(&pushed).expect("push stream");
    assert!(events.is_empty(), "child emits events after stdin EOF");

    let events = backend.finish_stream().expect("finish stream");
    assert_eq!(events, expected_default_events());

    let args = fs::read_to_string(dir.path().join("args.log")).unwrap();
    assert_eq!(args, expected_args(dir.path(), "en", "2", "3"));

    let stdin = fs::read(dir.path().join("stdin.bin")).unwrap();
    let mut expected_stdin = Vec::new();
    for sample in pushed {
        expected_stdin.extend_from_slice(&sample.to_le_bytes());
    }
    assert_eq!(stdin, expected_stdin);
}

#[test]
fn maps_partial_events_and_ignores_replace_lines() {
    let dir = TempModelDir::new("partial");
    let mut backend = ChildBackend::new(fake_script(), dir.path());
    backend
        .start_stream(&options(Language::En, 4, 4))
        .expect("start stream");

    let events = backend.finish_stream().expect("finish stream");
    assert_eq!(
        events,
        vec![
            AsrEvent::Commit {
                words: vec![word("hello", 2, 123, false), word("world", 200, 300, true),],
            },
            AsrEvent::Eou {
                at_ms: 457,
                probability: 0.875,
            },
            AsrEvent::Partial {
                open: vec![word("open", 500, 600, false)],
                tail: vec![word("tail", 600, 700, true)],
            },
            AsrEvent::Commit {
                words: vec![word("again", 1234, 1235, false)],
            },
        ]
    );
    assert!(
        !events.iter().any(|event| matches!(
            event,
            AsrEvent::Commit { words } if words.iter().any(|w| w.text == "replaced")
        )),
        "replace events must be ignored rather than mapped to commits"
    );
}

#[test]
fn missing_executable_returns_spawn_error() {
    let dir = TempModelDir::new("ok");

    let mut backend = ChildBackend::new(dir.path().join("missing-binary"), dir.path());
    let err = backend
        .start_stream(&options(Language::En, 4, 4))
        .unwrap_err();
    assert!(
        matches!(err, EngineError::Spawn(_)),
        "unexpected error: {err:?}"
    );

    let not_executable = dir.path().join("not-executable");
    fs::write(&not_executable, b"#!/bin/sh\nexit 0\n").unwrap();
    let mut backend = ChildBackend::new(&not_executable, dir.path());
    let err = backend
        .start_stream(&options(Language::En, 4, 4))
        .unwrap_err();
    assert!(
        matches!(err, EngineError::Spawn(_)),
        "unexpected error: {err:?}"
    );
}

#[test]
fn nonzero_exit_during_finish_returns_child_exit() {
    let dir = TempModelDir::new("fail");
    let mut backend = ChildBackend::new(fake_script(), dir.path());
    backend
        .start_stream(&options(Language::En, 2, 2))
        .expect("start stream");
    backend.push_stream(&[0.1; 160]).expect("push stream");

    let err = backend.finish_stream().unwrap_err();
    match err {
        EngineError::ChildExit(message) => {
            assert!(
                message.contains('7'),
                "message should include exit status: {message}"
            );
            assert!(
                message.contains("fake child exiting nonzero"),
                "message should include stderr diagnostic: {message}"
            );
        }
        other => panic!("unexpected error: {other:?}"),
    }

    assert!(matches!(
        backend.push_stream(&[]),
        Err(EngineError::InvalidState(_))
    ));
    let pid = read_pid(dir.path());
    wait_pid_gone(pid);
}

#[test]
fn cancel_kills_and_reaps_child() {
    let dir = TempModelDir::new("sleep");
    let mut backend = ChildBackend::new(fake_script(), dir.path());
    backend
        .start_stream(&options(Language::En, 1, 1))
        .expect("start stream");
    let pid = wait_for_new_pid(dir.path(), None);
    assert!(proc_exists(pid), "sleeping child should be alive");

    backend.cancel();
    wait_pid_gone(pid);
    assert!(matches!(
        backend.push_stream(&[]),
        Err(EngineError::InvalidState(_))
    ));

    backend
        .start_stream(&options(Language::Fa, 1, 1))
        .expect("start second stream");
    let pid2 = wait_for_new_pid(dir.path(), Some(pid));
    assert_ne!(pid, pid2, "each session spawns a fresh child");
    backend.cancel();
    wait_pid_gone(pid2);
}

#[test]
fn drop_kills_and_reaps_child() {
    let dir = TempModelDir::new("sleep");
    let pid;
    {
        let mut backend = ChildBackend::new(fake_script(), dir.path());
        backend
            .start_stream(&options(Language::En, 1, 1))
            .expect("start stream");
        pid = wait_for_new_pid(dir.path(), None);
        assert!(proc_exists(pid), "sleeping child should be alive");
    }
    wait_pid_gone(pid);
}

#[test]
fn file_mode_uses_streaming_child_and_preserves_f32le_chunks() {
    let dir = TempModelDir::new("ok");
    let mut backend = ChildBackend::new(fake_script(), dir.path());
    backend
        .start_file(&options(Language::Fa, 4, 2))
        .expect("start file");

    let pcm: Vec<f32> = (0..3_200).map(|i| (i as f32 / 3_200.0) - 0.5).collect();
    assert!(
        backend
            .push_file(&pcm[..1_600])
            .expect("push first chunk")
            .is_empty()
    );
    assert!(
        backend
            .push_file(&pcm[1_600..])
            .expect("push rest")
            .is_empty()
    );
    let events = backend.finish_file().expect("finish file");
    assert_eq!(events, expected_default_events());

    let args = fs::read_to_string(dir.path().join("args.log")).unwrap();
    assert_eq!(args.lines().count(), 5);
    assert_eq!(args, expected_args(dir.path(), "fa", "4", "2"));

    let stdin = fs::read(dir.path().join("stdin.bin")).unwrap();
    let expected_stdin: Vec<u8> = pcm.iter().flat_map(|sample| sample.to_le_bytes()).collect();
    assert_eq!(stdin, expected_stdin);
}

#[test]
fn each_session_and_language_restarts_child() {
    let dir = TempModelDir::new("ok");
    let mut backend = ChildBackend::new(fake_script(), dir.path());
    backend
        .start_stream(&options(Language::En, 4, 4))
        .expect("start en");
    backend.finish_stream().expect("finish en");
    backend
        .start_stream(&options(Language::Fa, 4, 4))
        .expect("start fa");
    backend.finish_stream().expect("finish fa");

    let args = fs::read_to_string(dir.path().join("args.log")).unwrap();
    let args: Vec<&str> = args.lines().collect();
    assert_eq!(args.len(), 10, "two invocations with five args each");
    assert_eq!(args[2], "en");
    assert_eq!(args[7], "fa");

    let pids = fs::read_to_string(dir.path().join("pids.log")).unwrap();
    let pids: Vec<&str> = pids.lines().collect();
    assert_eq!(pids.len(), 2);
    assert_ne!(pids[0], pids[1]);
}

#[test]
#[ignore = "requires installed /usr/local/libexec/tinyasr/tinyasr-listen-core and real TinyASR models"]
fn real_child_smoke_one_second_of_zeros() {
    let binary = PathBuf::from("/usr/local/libexec/tinyasr/tinyasr-listen-core");
    if !binary.is_file() {
        eprintln!("skip: {} is not installed", binary.display());
        return;
    }
    let Some(model_dir) = mg_asr_core::paths::resolve_model_dir() else {
        eprintln!("skip: no directory with en-fa.tzf and silero_vad.onnx found");
        return;
    };

    let mut backend = ChildBackend::new(&binary, &model_dir);
    backend
        .start_stream(&options(Language::En, 4, 4))
        .expect("start real child");
    let silence = vec![0.0_f32; 1_600];
    let mut event_count = 0usize;
    for _ in 0..10 {
        event_count += backend
            .push_stream(&silence)
            .expect("push real child")
            .len();
    }
    event_count += backend.finish_stream().expect("finish real child").len();
    println!(
        "real child smoke ok model_dir={} events={event_count}",
        model_dir.display()
    );
}
