//! `mg-asr file` implementation: decode -> engine -> transcript -> postproc -> export.

use std::env;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::RecvTimeoutError;
use mg_asr_audio::{AudioError, decode_file};
use mg_asr_core::paths::{MODEL_ASR_FILE, MODEL_VAD_FILE, model_dir_candidates, resolve_model_dir};
use mg_asr_core::{
    AsrEvent, Language, PostprocSettings, Transcript, config_path, load_config_from,
};
use mg_asr_engine::{
    AsrBackend, EngineError, EngineEvent, EngineHandle, EngineMode, NativeBackend, SessionOptions,
    child_backend_from_env,
};
use mg_asr_post::{
    EnglishPunctuator, PersianPunctuator, PostprocPipeline, ProcessedSegment, Punctuator,
};

use crate::cli::{BackendArg, FileArgs};
use crate::export::{build_file_document, render_document, write_atomic};

/// 100 ms PCM chunks buffered in EngineHandle: 200 chunks is 20 s of audio.
const QUEUE_STALL_TIMEOUT: Duration = Duration::from_secs(30);
const QUEUE_RETRY_INTERVAL: Duration = Duration::from_millis(10);
const FINAL_EVENT_TIMEOUT: Duration = Duration::from_secs(60);
const FINAL_RECV_POLL: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BackendKind {
    Native,
    Child,
}

pub(crate) fn resolve_backend_kind(
    flag: Option<BackendArg>,
    env_value: Option<&str>,
) -> Result<BackendKind, String> {
    if let Some(flag) = flag {
        return Ok(match flag {
            BackendArg::Native => BackendKind::Native,
            BackendArg::Child => BackendKind::Child,
        });
    }

    match env_value.map(str::trim).filter(|value| !value.is_empty()) {
        None => Ok(BackendKind::Native),
        Some("native") => Ok(BackendKind::Native),
        Some("child") => Ok(BackendKind::Child),
        Some(_) => Err(
            "invalid MG_ASR_BACKEND value (expected 'native' or 'child'); use --backend to override"
                .to_owned(),
        ),
    }
}

/// Error strings safe for stderr: child/decoder diagnostics and backend payloads never forwarded.
pub(crate) fn safe_engine_error(err: &EngineError) -> String {
    err.log_debug_detail_if_enabled("file");
    err.safe_message()
}

fn format_audio_error(err: &AudioError) -> String {
    match err {
        AudioError::Open(message) => format!("failed to open audio input: {message}"),
        AudioError::Spawn(message) => format!("failed to spawn ffmpeg for audio: {message}"),
        AudioError::Ffmpeg(_) => {
            "ffmpeg audio decoding failed (decoder exited unsuccessfully; stderr omitted for privacy)"
                .to_owned()
        }
        AudioError::Decode(_) => {
            "audio PCM decode failed (malformed decoder output)".to_owned()
        }
        AudioError::Unavailable(message) => format!("audio input unavailable: {message}"),
        AudioError::NotImplemented(message) => {
            format!("audio input mode not implemented: {message}")
        }
    }
}

pub(crate) fn backend_env_value() -> Result<Option<String>, String> {
    match env::var("MG_ASR_BACKEND") {
        Ok(value) => Ok(Some(value)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => {
            Err("MG_ASR_BACKEND is not valid UTF-8 (expected 'native' or 'child')".to_owned())
        }
    }
}

/// Candidate directory for English punctuation, or None when pack files are absent.
fn english_punct_dir() -> Option<PathBuf> {
    if let Some(override_dir) = env::var_os("MG_ASR_EN_PUNCT_DIR").filter(|v| !v.is_empty()) {
        let dir = PathBuf::from(override_dir);
        return EnglishPunctuator::is_available(&dir).then_some(dir);
    }

    for base in model_dir_candidates() {
        let candidate = base.join("en-punctuation");
        if EnglishPunctuator::is_available(&candidate) {
            return Some(candidate);
        }
    }

    // Development checkout convenience; never overrides explicit env or system packs.
    let dev_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../models/en-punctuation");
    if EnglishPunctuator::is_available(&dev_dir) {
        Some(dev_dir)
    } else {
        None
    }
}

/// Load the English punctuator once per command, or return None on absent/failed pack
/// so PostprocPipeline normalizes and records `en_punctuator_unavailable`.
pub(crate) fn load_english_punctuator(threads: u16) -> Option<Arc<dyn Punctuator>> {
    let dir = english_punct_dir()?;
    let punct = EnglishPunctuator::load(&dir, threads.max(1)).ok()?;
    Some(Arc::new(punct) as Arc<dyn Punctuator>)
}

/// Candidate directory for the optional Persian punctuation pack, or None when
/// the pack files/labels or worker binary are unavailable (loading is lazy).
fn persian_punct_dir() -> Option<PathBuf> {
    if let Some(override_dir) = env::var_os("MG_ASR_FA_PUNCT_DIR").filter(|v| !v.is_empty()) {
        let dir = PathBuf::from(override_dir);
        return PersianPunctuator::load(&dir, 2).is_ok().then_some(dir);
    }
    for base in model_dir_candidates() {
        let candidate = base.join("fa-punctuation");
        if PersianPunctuator::load(&candidate, 2).is_ok() {
            return Some(candidate);
        }
    }
    let dev_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../models/fa-punctuation");
    PersianPunctuator::load(&dev_dir, 2)
        .is_ok()
        .then_some(dev_dir)
}

/// Validate and load the optional Persian punctuator once, or return None on
/// absent/failed pack. This only validates the pack layout and locates the
/// worker binary; the ONNX worker starts lazily on first punctuation use.
/// Runs on the background worker only, so intra-op threads are capped.
pub(crate) fn load_persian_punctuator(threads: u16) -> Option<Arc<dyn Punctuator>> {
    let dir = persian_punct_dir()?;
    let punct = PersianPunctuator::load(&dir, threads.max(1)).ok()?;
    Some(Arc::new(punct) as Arc<dyn Punctuator>)
}

struct FileCollector {
    transcript: Transcript,
    processed: Vec<ProcessedSegment>,
}

impl FileCollector {
    fn new(language: Language) -> Self {
        Self {
            transcript: Transcript::new(language),
            processed: Vec::new(),
        }
    }

    fn apply_batch(&mut self, events: Vec<AsrEvent>, pipeline: &PostprocPipeline) {
        for event in events {
            let delta = self.transcript.apply(event);
            for segment in &delta.finalized {
                self.processed.push(pipeline.process_fast(segment));
            }
        }
    }

    fn finish_transcript(&mut self, pipeline: &PostprocPipeline) {
        let delta = self.transcript.finish();
        for segment in &delta.finalized {
            self.processed.push(pipeline.process_fast(segment));
        }
    }
}

/// Drain already-queued engine events during audio feed without blocking.
/// Any terminal `Finished` or `Cancelled` before we request finish is an error.
fn drain_ready(
    engine: &EngineHandle,
    collector: &mut FileCollector,
    pipeline: &PostprocPipeline,
) -> Result<(), String> {
    loop {
        match engine.events().try_recv() {
            Ok(EngineEvent::Events(events)) => collector.apply_batch(events, pipeline),
            Ok(EngineEvent::Finished(result)) => {
                let _ = engine.cancel();
                return Err(match result {
                    Ok(()) => "engine finished unexpectedly during audio feed".to_owned(),
                    Err(err) => safe_engine_error(&err),
                });
            }
            Ok(EngineEvent::Cancelled) => {
                return Err("engine session was cancelled during file transcription".to_owned());
            }
            Err(_) => return Ok(()),
        }
    }
}

/// Push one chunk without ever dropping PCM on QueueFull (EngineHandle::push consumes the Vec).
fn push_chunk(
    engine: &EngineHandle,
    pcm: Vec<f32>,
    collector: &mut FileCollector,
    pipeline: &PostprocPipeline,
) -> Result<(), String> {
    let mut waited = Duration::ZERO;
    loop {
        match engine.push(pcm.clone()) {
            Ok(()) => {
                drain_ready(engine, collector, pipeline)?;
                return Ok(());
            }
            Err(EngineError::QueueFull) => {
                drain_ready(engine, collector, pipeline)?;
                if waited >= QUEUE_STALL_TIMEOUT {
                    return Err(safe_engine_error(&EngineError::QueueFull));
                }
                thread::sleep(QUEUE_RETRY_INTERVAL);
                waited += QUEUE_RETRY_INTERVAL;
            }
            Err(err) => {
                // Prefer the underlying worker failure already queued in event_rx.
                drain_ready(engine, collector, pipeline)?;
                return Err(safe_engine_error(&err));
            }
        }
    }
}

fn transcribe_stream<I>(
    engine: &EngineHandle,
    reader: I,
    collector: &mut FileCollector,
    pipeline: &PostprocPipeline,
) -> Result<(), String>
where
    I: Iterator<Item = Result<Vec<f32>, AudioError>>,
{
    for chunk in reader {
        let pcm = chunk.map_err(|err| format_audio_error(&err))?;
        push_chunk(engine, pcm, collector, pipeline)?;
    }

    let finish_send_error = engine.finish().err();
    let deadline = Instant::now() + FINAL_EVENT_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let wait = FINAL_RECV_POLL.min(remaining).max(Duration::from_millis(1));
        match engine.events().recv_timeout(wait) {
            Ok(EngineEvent::Events(events)) => collector.apply_batch(events, pipeline),
            Ok(EngineEvent::Finished(Ok(()))) => break,
            Ok(EngineEvent::Finished(Err(err))) => return Err(safe_engine_error(&err)),
            Ok(EngineEvent::Cancelled) => {
                return Err("engine session was cancelled during finish".to_owned());
            }
            Err(RecvTimeoutError::Timeout) => {
                if let Some(err) = &finish_send_error {
                    return Err(safe_engine_error(err));
                }
                if Instant::now() >= deadline {
                    return Err(
                        "timed out waiting for engine to finish file transcription".to_owned()
                    );
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err(finish_send_error
                    .as_ref()
                    .map(safe_engine_error)
                    .unwrap_or_else(|| "engine event stream closed before Finished".to_owned()));
            }
        }
    }

    collector.finish_transcript(pipeline);
    Ok(())
}

fn write_stdout(text: &str) -> Result<(), String> {
    let stdout = io::stdout();
    let mut handle = stdout.lock();
    handle
        .write_all(text.as_bytes())
        .and_then(|()| handle.flush())
        .map_err(|err| format!("failed to write transcript to stdout: {err}"))
}

/// Effective file-mode post-processing settings: loaded config `[postproc]`
/// defaults, with `--no-postproc` forcing post-processing off. Config loading
/// failures fall back to schema defaults so file mode never requires D-Bus or
/// a graphical session and never blocks transcription.
fn effective_file_postproc(config: &mg_asr_core::Config, no_postproc: bool) -> PostprocSettings {
    let mut settings = config.postproc;
    if no_postproc {
        settings.enabled = false;
    }
    settings
}

fn file_postproc_settings(no_postproc: bool) -> PostprocSettings {
    let config = load_config_from(&config_path())
        .map(|(config, _warnings)| config)
        .unwrap_or_default();
    effective_file_postproc(&config, no_postproc)
}

pub fn run(args: &FileArgs, debug_transcripts: bool) -> Result<(), String> {
    let language: Language = args.lang.into();
    let env_backend = backend_env_value()?;
    let backend_kind = resolve_backend_kind(args.backend, env_backend.as_deref())?;

    // Open/decode input first so missing or unopenable audio fails fast before model load.
    let reader = decode_file(&args.audio).map_err(|err| format_audio_error(&err))?;

    let settings = file_postproc_settings(args.no_postproc);
    let english: Option<Arc<dyn Punctuator>> =
        if settings.enabled && settings.english_punctuation && language == Language::En {
            load_english_punctuator(args.threads.max(1))
        } else {
            None
        };
    let pipeline = PostprocPipeline::new(settings, english, None);

    let backend: Box<dyn AsrBackend> = match backend_kind {
        BackendKind::Native => {
            let model_dir = resolve_model_dir().ok_or_else(|| {
                format!(
                    "no model directory containing {MODEL_ASR_FILE} and {MODEL_VAD_FILE} found (set MG_ASR_MODEL_DIR)"
                )
            })?;
            Box::new(NativeBackend::load(&model_dir).map_err(|err| safe_engine_error(&err))?)
        }
        BackendKind::Child => {
            Box::new(child_backend_from_env().map_err(|err| safe_engine_error(&err))?)
        }
    };

    let engine = EngineHandle::spawn(backend);
    let options = SessionOptions {
        language,
        threads: args.threads,
        beam: args.beam,
        low_cpu: args.low_cpu,
    };
    if let Err(err) = engine.start(EngineMode::File, options) {
        return Err(safe_engine_error(&err));
    }

    let mut collector = FileCollector::new(language);
    if let Err(err) = transcribe_stream(&engine, reader, &mut collector, &pipeline) {
        let _ = engine.cancel();
        return Err(err);
    }

    let document = build_file_document(
        language,
        &args.audio,
        settings.enabled,
        &collector.transcript,
        &collector.processed,
    );
    let rendered = render_document(&document, args.format)?;

    // Opt-in debug logging is stderr-only; normal output/export is unchanged.
    mg_asr_core::logging::emit_debug_transcript("file", &document.text, debug_transcripts);

    match args.output.as_deref() {
        None => write_stdout(&rendered),
        Some(path) if path == Path::new("-") => write_stdout(&rendered),
        Some(path) => write_atomic(path, &rendered),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_selection_prefers_flag_then_env_then_native_default() {
        assert_eq!(
            resolve_backend_kind(Some(BackendArg::Native), Some("child")).unwrap(),
            BackendKind::Native
        );
        assert_eq!(
            resolve_backend_kind(Some(BackendArg::Child), Some("native")).unwrap(),
            BackendKind::Child
        );
        assert_eq!(
            resolve_backend_kind(None, None).unwrap(),
            BackendKind::Native
        );
        assert_eq!(
            resolve_backend_kind(None, Some("child")).unwrap(),
            BackendKind::Child
        );
        assert_eq!(
            resolve_backend_kind(None, Some("native")).unwrap(),
            BackendKind::Native
        );
        assert_eq!(
            resolve_backend_kind(None, Some("  ")).unwrap(),
            BackendKind::Native
        );

        let sentinel = "ENV_TRANSCRIPT_SENTINEL_1123";
        let err = resolve_backend_kind(None, Some(sentinel)).unwrap_err();
        assert!(!err.contains(sentinel));
        assert!(err.contains("MG_ASR_BACKEND"));
    }

    #[test]
    fn backend_errors_never_forward_external_payload_strings() {
        let sentinel = "ENGINE_ERROR_SENTINEL_9988";
        let child_exit = safe_engine_error(&EngineError::ChildExit(format!(
            "child exited with exit status: 7: {sentinel}"
        )));
        assert!(!child_exit.contains(sentinel));
        assert!(child_exit.contains("child"));

        let backend = safe_engine_error(&EngineError::Backend(sentinel.to_owned()));
        assert!(!backend.contains(sentinel));
        assert!(backend.contains("backend"));

        assert!(safe_engine_error(&EngineError::QueueFull).contains("queue"));
        assert!(safe_engine_error(&EngineError::ChannelClosed).contains("channel"));
    }

    #[test]
    fn file_mode_honors_config_postproc_defaults_and_no_postproc_override() {
        let mut config = mg_asr_core::Config::default();
        config.postproc.enabled = false;
        config.postproc.normalize = false;
        config.postproc.english_punctuation = false;
        config.postproc.persian_punctuation = false;

        let settings = effective_file_postproc(&config, false);
        assert!(!settings.enabled);
        assert!(!settings.normalize);
        assert!(!settings.english_punctuation);
        assert!(!settings.persian_punctuation);

        // --no-postproc also forces off while config enables post-processing.
        let defaults = mg_asr_core::Config::default();
        let enabled = effective_file_postproc(&defaults, false);
        assert!(enabled.enabled);
        assert!(enabled.english_punctuation);
        let forced_off = effective_file_postproc(&defaults, true);
        assert!(!forced_off.enabled);
        assert!(forced_off.english_punctuation);
    }

    use mg_asr_core::Word;
    use std::sync::Mutex;

    struct ScriptedBackend {
        delay: Duration,
        fail_on_push: Option<String>,
        received: Arc<Mutex<Vec<Vec<f32>>>>,
    }

    impl AsrBackend for ScriptedBackend {
        fn start_stream(&mut self, _o: &SessionOptions) -> Result<(), EngineError> {
            Ok(())
        }
        fn push_stream(&mut self, pcm: &[f32]) -> Result<Vec<AsrEvent>, EngineError> {
            self.push_file(pcm)
        }
        fn finish_stream(&mut self) -> Result<Vec<AsrEvent>, EngineError> {
            Ok(Vec::new())
        }
        fn start_file(&mut self, _o: &SessionOptions) -> Result<(), EngineError> {
            Ok(())
        }
        fn push_file(&mut self, pcm: &[f32]) -> Result<Vec<AsrEvent>, EngineError> {
            if self.delay > Duration::ZERO {
                thread::sleep(self.delay);
            }
            if let Some(message) = &self.fail_on_push {
                return Err(EngineError::Backend(message.clone()));
            }
            self.received.lock().unwrap().push(pcm.to_vec());
            Ok(Vec::new())
        }
        fn finish_file(&mut self) -> Result<Vec<AsrEvent>, EngineError> {
            Ok(vec![AsrEvent::Commit {
                words: vec![Word {
                    text: "final".to_owned(),
                    start_ms: 0,
                    end_ms: 10,
                    join: false,
                }],
            }])
        }
        fn cancel(&mut self) {}
    }

    #[test]
    fn queue_full_backpressure_does_not_drop_chunks_or_words() {
        let received = Arc::new(Mutex::new(Vec::new()));
        let backend = ScriptedBackend {
            delay: Duration::from_millis(2),
            fail_on_push: None,
            received: Arc::clone(&received),
        };
        let engine = EngineHandle::spawn(Box::new(backend));
        engine
            .start(EngineMode::File, SessionOptions::default())
            .unwrap();

        // Producer is much faster than the 2 ms/chunk backend, saturating the 200-chunk
        // PCM queue so later pushes must retry rather than drop PCM on QueueFull.
        let pipeline = test_pipeline();
        let mut collector = FileCollector::new(Language::En);
        for i in 0..220usize {
            let value = i as f32 + 0.5;
            push_chunk(&engine, vec![value; 4], &mut collector, &pipeline)
                .unwrap_or_else(|err| panic!("push {i} failed under backpressure: {err}"));
        }

        engine.finish().unwrap();
        loop {
            match engine
                .events()
                .recv_timeout(Duration::from_secs(10))
                .unwrap()
            {
                EngineEvent::Events(events) => collector.apply_batch(events, &pipeline),
                EngineEvent::Finished(result) => {
                    result.unwrap();
                    break;
                }
                EngineEvent::Cancelled => panic!("unexpected cancel"),
            }
        }
        collector.finish_transcript(&pipeline);
        assert_eq!(collector.transcript.committed_text(), "final");

        let received = received.lock().unwrap();
        assert_eq!(
            received.len(),
            220,
            "backend must receive every chunk exactly once"
        );
        for (i, chunk) in received.iter().enumerate() {
            assert_eq!(
                chunk,
                &vec![i as f32 + 0.5; 4],
                "chunk {i} altered or reordered"
            );
        }
        drop(engine);
    }

    #[test]
    fn transcribe_stream_surfaces_mid_feed_backend_error_without_payload_or_hang() {
        let sentinel = "MID_FEED_BACKEND_SENTINEL_5521";
        let backend = ScriptedBackend {
            delay: Duration::ZERO,
            fail_on_push: Some(sentinel.to_owned()),
            received: Arc::new(Mutex::new(Vec::new())),
        };
        let engine = EngineHandle::spawn(Box::new(backend));
        engine
            .start(EngineMode::File, SessionOptions::default())
            .unwrap();
        let pipeline = test_pipeline();
        let mut collector = FileCollector::new(Language::En);
        let chunks = vec![
            Ok(vec![0.1_f32; 1_600]),
            Ok(vec![0.2_f32; 1_600]),
            Ok(vec![0.3_f32; 1_600]),
        ];
        let start = Instant::now();
        let err =
            transcribe_stream(&engine, chunks.into_iter(), &mut collector, &pipeline).unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(!err.contains(sentinel), "backend payload leaked: {err}");
        assert!(
            !collector
                .transcript
                .raw_words()
                .iter()
                .any(|w| w.text == "final")
        );
    }

    fn test_pipeline() -> PostprocPipeline {
        PostprocPipeline::new(PostprocSettings::default(), None, None)
    }
}
