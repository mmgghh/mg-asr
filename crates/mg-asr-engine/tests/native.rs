use std::path::PathBuf;
use std::time::Instant;

use mg_asr_core::{AsrEvent, Language};
use mg_asr_engine::{AsrBackend, NativeBackend, SessionOptions};

fn model_dir() -> PathBuf {
    std::env::var_os("MG_ASR_MODEL_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/usr/local/share/tinyasr/models"))
}

fn options(language: Language) -> SessionOptions {
    SessionOptions {
        language,
        threads: 4,
        beam: 4,
        low_cpu: false,
    }
}

fn count_events(events: &[Vec<AsrEvent>]) -> usize {
    events.iter().map(Vec::len).sum()
}

#[test]
#[ignore = "requires real TinyASR model files (set MG_ASR_MODEL_DIR)"]
fn native_stream_starts_both_languages_without_reload() {
    let dir = model_dir();
    let t0 = Instant::now();
    let mut backend = NativeBackend::load(&dir).expect("load native models once");
    println!("native load_ms={}", t0.elapsed().as_millis());

    // 100 ms of 16 kHz mono silence per chunk; 10 chunks = 1 second.
    let silence = vec![0.0_f32; 1_600];
    for lang in [Language::En, Language::Fa] {
        backend
            .start_stream(&options(lang))
            .unwrap_or_else(|err| panic!("start stream {lang:?}: {err}"));
        let mut batches = Vec::new();
        for _ in 0..10 {
            batches.push(
                backend
                    .push_stream(&silence)
                    .unwrap_or_else(|err| panic!("push stream {lang:?}: {err}")),
            );
        }
        batches.push(
            backend
                .finish_stream()
                .unwrap_or_else(|err| panic!("finish stream {lang:?}: {err}")),
        );
        println!(
            "stream lang={lang:?} batches={} events={} ok",
            batches.len(),
            count_events(&batches)
        );
    }
}

#[test]
#[ignore = "requires real TinyASR model files (set MG_ASR_MODEL_DIR)"]
fn native_file_accepts_chunked_input() {
    let dir = model_dir();
    let mut backend = NativeBackend::load(&dir).expect("load native models once");

    // 100 ms of 16 kHz mono silence per chunk; 10 chunks = 1 second.
    let silence = vec![0.0_f32; 1_600];
    for lang in [Language::En, Language::Fa] {
        backend
            .start_file(&options(lang))
            .unwrap_or_else(|err| panic!("start file {lang:?}: {err}"));
        let mut batches = Vec::new();
        for _ in 0..10 {
            batches.push(
                backend
                    .push_file(&silence)
                    .unwrap_or_else(|err| panic!("push file {lang:?}: {err}")),
            );
        }
        batches.push(
            backend
                .finish_file()
                .unwrap_or_else(|err| panic!("finish file {lang:?}: {err}")),
        );
        println!(
            "file lang={lang:?} batches={} events={} ok",
            batches.len(),
            count_events(&batches)
        );
    }
}
