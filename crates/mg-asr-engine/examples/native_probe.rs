//! Manual smoke probe for the pinned native `tinyasr` crate.
//!
//! Usage: `cargo run -p mg-asr-engine --example native_probe -- <model-dir>`
//! Loads `en-fa.tzf` and `silero_vad.onnx`, opens an `en` streaming session,
//! pushes 2 seconds of 16 kHz mono `f32` silence in 100 ms chunks, finishes the
//! session, and prints `loaded` followed by `events=<n>`.

use std::path::PathBuf;

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let model_dir = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("MG_ASR_MODEL_DIR").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("/usr/local/share/tinyasr/models"));

    let asr_path = model_dir.join("en-fa.tzf");
    let vad_path = model_dir.join("silero_vad.onnx");

    let mut models = tinyasr::Models::load_file(&asr_path, &vad_path).map_err(|err| {
        format!(
            "failed to load TinyASR models ({}, {}): {err}",
            asr_path.display(),
            vad_path.display()
        )
    })?;
    models.set_threads(4);

    println!("loaded");

    let options = tinyasr::Options {
        beam: tinyasr::DEFAULT_BEAM,
        ..Default::default()
    };
    let mut session = tinyasr::Session::new(&models, "en", options)
        .map_err(|err| format!("failed to create `en` session: {err}"))?;

    // 100 ms of 16 kHz mono f32 silence per chunk; 20 chunks = 2 seconds.
    let silence_chunk = [0.0_f32; 1_600];
    let mut events = Vec::new();
    for _ in 0..20 {
        events.extend(session.push(&silence_chunk));
    }
    events.extend(session.finish());

    println!("events={}", events.len());
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    run()
}
