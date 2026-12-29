//! English punctuation overlay tests (`EnglishPunctuator`, `tidy_english`,
//! and pipeline fallback/disabled behavior with stub punctuators).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use mg_asr_core::{FinalizedSegment, Language, PostprocSettings, Word};
use mg_asr_post::{
    EnglishPunctuator, PostError, PostprocPipeline, Punctuator, tidy_english, words_equivalent,
};

// ---------------------------------------------------------------------------
// Test helpers
// ---------------------------------------------------------------------------

fn word(text: &str) -> Word {
    Word {
        text: text.to_string(),
        start_ms: 0,
        end_ms: 100,
        join: false,
    }
}

fn segment(index: usize, language: Language, texts: &[&str]) -> FinalizedSegment {
    FinalizedSegment {
        index,
        language,
        words: texts.iter().map(|t| word(t)).collect(),
    }
}

fn en_settings() -> PostprocSettings {
    PostprocSettings {
        enabled: true,
        normalize: true,
        english_punctuation: true,
        persian_punctuation: false,
    }
}

type StubFn = dyn Fn(&str) -> Result<String, PostError> + Send + Sync;

struct StubPunctuator {
    id: &'static str,
    calls: AtomicUsize,
    f: Box<StubFn>,
}

impl StubPunctuator {
    fn new(
        id: &'static str,
        f: impl Fn(&str) -> Result<String, PostError> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            id,
            calls: AtomicUsize::new(0),
            f: Box::new(f),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Punctuator for StubPunctuator {
    fn id(&self) -> &'static str {
        self.id
    }

    fn punctuate(&self, text: &str) -> Result<String, PostError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        (self.f)(text)
    }
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let path =
            std::env::temp_dir().join(format!("mg-asr-en-punct-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn model_dir_candidates() -> Vec<PathBuf> {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut dirs = Vec::new();
    if let Some(env_dir) = std::env::var_os("MG_ASR_EN_PUNCT_DIR") {
        let p = PathBuf::from(&env_dir);
        if p.is_absolute() {
            dirs.push(p);
        } else {
            // Relative env paths may be written relative to either the
            // workspace root (cargo invocation cwd) or the package cwd.
            dirs.push(manifest.join("../..").join(&p));
            dirs.push(manifest.join(&p));
            dirs.push(p);
        }
    } else {
        dirs.push(manifest.join("../../models/en-punctuation"));
        dirs.push(PathBuf::from("models/en-punctuation"));
    }
    dirs
}

fn available_model_dir() -> Option<PathBuf> {
    model_dir_candidates()
        .into_iter()
        .find(|dir| EnglishPunctuator::is_available(dir))
}

// ---------------------------------------------------------------------------
// Interface and load error tests (no model required)
// ---------------------------------------------------------------------------

#[test]
fn public_interface_signatures_match_contract() {
    fn assert_punctuator<T: Punctuator + Send + Sync>() {}
    assert_punctuator::<EnglishPunctuator>();

    let loader: fn(&Path, u16) -> Result<EnglishPunctuator, PostError> = EnglishPunctuator::load;
    let _ = loader;

    // Re-exports through `punctuation` and `punctuation::english` resolve.
    let _tidy: fn(&str) -> String = mg_asr_post::punctuation::tidy_english;
    let _tidy2: fn(&str) -> String = mg_asr_post::punctuation::english::tidy_english;
}

#[test]
fn load_missing_directory_returns_model_load() {
    let tmp = TempDir::new("missing-root");
    let missing = tmp.path().join("does-not-exist");
    let err = EnglishPunctuator::load(&missing, 2).expect_err("missing dir must fail");
    assert!(matches!(err, PostError::ModelLoad(_)), "got {err:?}");
}

#[test]
fn load_missing_or_empty_files_returns_model_load() {
    let tmp = TempDir::new("missing-files");
    let dir = tmp.path();

    // Empty directory: both files missing.
    let err = EnglishPunctuator::load(dir, 2).expect_err("empty dir must fail");
    assert!(matches!(err, PostError::ModelLoad(_)));

    // Only model present.
    std::fs::write(dir.join("model.int8.onnx"), b"placeholder").unwrap();
    let err = EnglishPunctuator::load(dir, 2).expect_err("missing bpe must fail");
    assert!(matches!(err, PostError::ModelLoad(_)));

    // Only bpe present.
    std::fs::remove_file(dir.join("model.int8.onnx")).unwrap();
    std::fs::write(dir.join("bpe.vocab"), b"placeholder").unwrap();
    let err = EnglishPunctuator::load(dir, 2).expect_err("missing model must fail");
    assert!(matches!(err, PostError::ModelLoad(_)));

    // Empty files present on disk are invalid.
    std::fs::write(dir.join("model.int8.onnx"), b"").unwrap();
    let err = EnglishPunctuator::load(dir, 2).expect_err("empty model must fail");
    assert!(matches!(err, PostError::ModelLoad(_)));

    std::fs::write(dir.join("model.int8.onnx"), b"placeholder").unwrap();
    std::fs::write(dir.join("bpe.vocab"), b"").unwrap();
    let err = EnglishPunctuator::load(dir, 2).expect_err("empty bpe must fail");
    assert!(matches!(err, PostError::ModelLoad(_)));

    // Directory in place of a required file.
    std::fs::remove_file(dir.join("model.int8.onnx")).unwrap();
    std::fs::create_dir(dir.join("model.int8.onnx")).unwrap();
    let err = EnglishPunctuator::load(dir, 2).expect_err("directory as model must fail");
    assert!(matches!(err, PostError::ModelLoad(_)));

    assert!(!EnglishPunctuator::is_available(dir));
}

#[test]
fn load_corrupt_model_files_returns_model_load_without_panicking() {
    let tmp = TempDir::new("corrupt-files");
    let dir = tmp.path();
    std::fs::write(
        dir.join("model.int8.onnx"),
        b"not a valid onnx protobuf at all",
    )
    .unwrap();
    std::fs::write(dir.join("bpe.vocab"), b"0\0not bpe").unwrap();

    let err = EnglishPunctuator::load(dir, 1).expect_err("corrupt model must fail to load");
    assert!(matches!(err, PostError::ModelLoad(_)), "got {err:?}");
    assert!(!err.to_string().is_empty());
}

// ---------------------------------------------------------------------------
// Stub punctuator + PostprocPipeline tests
// ---------------------------------------------------------------------------

#[test]
fn stub_word_sequence_mismatch_falls_back_to_normalized_text() {
    for bad_output in [
        "How are you doing today my friend?", // inserts words
        "Fine thank you.",                    // drops words
        "Thank you how are you i am fine",    // reorders words
        "How are you i am fine goodbye",      // replaces a word
    ] {
        let stub = StubPunctuator::new("en-stub-mismatch", move |_| Ok(bad_output.to_string()));
        let pipeline = PostprocPipeline::new(en_settings(), Some(stub.clone()), None);
        let seg = segment(
            0,
            Language::En,
            &["how", "are", "you", "i", "am", "fine", "thank", "you"],
        );
        let out = pipeline.process_fast(&seg);

        assert_eq!(stub.calls(), 1, "punctuator should be called once");
        assert_eq!(out.raw, "how are you i am fine thank you");
        assert_eq!(out.text, "how are you i am fine thank you");
        assert_eq!(out.fallback.as_deref(), Some("word_sequence_changed"));
        assert!(!out.stages.iter().any(|s| s == "en-stub-mismatch"));
        assert!(words_equivalent(&out.raw, &out.text));
        // Raw words in the input segment are untouched.
        assert_eq!(seg.words.len(), 8);
    }
}

#[test]
fn stub_add_punctuation_failure_falls_back_to_normalized_text() {
    let stub = StubPunctuator::new("en-stub-fail", |_text| {
        Err(PostError::PunctuatorFailed(
            "add_punctuation returned no output".to_string(),
        ))
    });
    let pipeline = PostprocPipeline::new(en_settings(), Some(stub.clone()), None);
    let seg = segment(1, Language::En, &["hello", "world"]);
    let out = pipeline.process_fast(&seg);

    assert_eq!(stub.calls(), 1);
    assert_eq!(out.index, 1);
    assert_eq!(out.raw, "hello world");
    assert_eq!(out.text, "hello world");
    assert_eq!(out.fallback.as_deref(), Some("punctuator_failed"));
    assert_eq!(out.stages, vec!["normalize".to_string()]);
    assert!(!out.pending);
}

#[test]
fn stub_successful_output_is_accepted_and_recorded() {
    let stub = StubPunctuator::new("en-sherpa-edge-punct-int8", |text| Ok(tidy_english(text)));
    let pipeline = PostprocPipeline::new(en_settings(), Some(stub.clone()), None);
    let seg = segment(2, Language::En, &["hello", ".", "because", "it", "works"]);
    let out = pipeline.process_fast(&seg);

    assert_eq!(stub.calls(), 1);
    assert_eq!(out.text, "Hello. Because it works.");
    assert_eq!(out.raw, "hello . because it works");
    assert_eq!(out.fallback, None);
    assert_eq!(
        out.stages,
        vec![
            "normalize".to_string(),
            "en-sherpa-edge-punct-int8".to_string()
        ]
    );
    assert!(words_equivalent(
        &seg.words
            .iter()
            .map(|w| w.text.as_str())
            .collect::<Vec<_>>()
            .join(" "),
        &out.text
    ));
}

#[test]
fn disabled_settings_skip_english_punctuator() {
    // Globally disabled post-processing returns raw untouched.
    let stub = StubPunctuator::new("en-stub", |t| Ok(tidy_english(t)));
    let settings = PostprocSettings {
        enabled: false,
        ..en_settings()
    };
    let pipeline = PostprocPipeline::new(settings, Some(stub.clone()), None);
    let seg = segment(3, Language::En, &["hello", "world"]);
    let out = pipeline.process_fast(&seg);
    assert_eq!(stub.calls(), 0);
    assert_eq!(out.text, "hello world");
    assert_eq!(out.raw, "hello world");
    assert!(out.stages.is_empty());
    assert_eq!(out.fallback, None);

    // English punctuation toggle off: normalize still runs, model is not called.
    let stub2 = StubPunctuator::new("en-stub", |t| Ok(tidy_english(t)));
    let settings2 = PostprocSettings {
        english_punctuation: false,
        ..en_settings()
    };
    let pipeline2 = PostprocPipeline::new(settings2, Some(stub2.clone()), None);
    let out2 = pipeline2.process_fast(&seg);
    assert_eq!(stub2.calls(), 0);
    assert_eq!(out2.text, "hello world");
    assert_eq!(out2.stages, vec!["normalize".to_string()]);
    assert_eq!(out2.fallback, None);

    // Missing punctuator with English punctuation enabled reports unavailability.
    let pipeline3 = PostprocPipeline::new(en_settings(), None, None);
    let out3 = pipeline3.process_fast(&seg);
    assert_eq!(out3.text, "hello world");
    assert_eq!(out3.fallback.as_deref(), Some("en_punctuator_unavailable"));
}

#[test]
fn pipeline_loaded_english_constructor_handles_missing_model_pack() {
    let tmp = TempDir::new("pipeline-missing-pack");
    let pipeline = PostprocPipeline::with_loaded_english(en_settings(), Some(tmp.path()), 1, None);
    let seg = segment(4, Language::En, &["hello", "world"]);
    let out = pipeline.process_fast(&seg);
    assert_eq!(out.text, "hello world");
    assert_eq!(out.fallback.as_deref(), Some("en_punctuator_unavailable"));

    // `None` model dir behaves identically (no model configured).
    let pipeline_none = PostprocPipeline::with_loaded_english(en_settings(), None, 1, None);
    let out_none = pipeline_none.process_fast(&seg);
    assert_eq!(out_none, out);
}

// ---------------------------------------------------------------------------
// `tidy_english` unit tests
// ---------------------------------------------------------------------------

#[test]
fn tidy_english_required_example() {
    assert_eq!(
        tidy_english("hello .  because it works"),
        "Hello. Because it works."
    );
}

#[test]
fn tidy_english_trailing_text_gets_terminal_punctuation() {
    assert_eq!(tidy_english("this is a test"), "This is a test.");
    assert_eq!(tidy_english("  trailing spaces   "), "Trailing spaces.");
    assert_eq!(tidy_english("already done."), "Already done.");
    assert_eq!(tidy_english("are you ready?"), "Are you ready?");
    assert_eq!(tidy_english("watch out!"), "Watch out!");
    assert_eq!(tidy_english("unfinished thought,"), "Unfinished thought.");
}

#[test]
fn tidy_english_removes_spaces_before_punctuation_and_collapses_whitespace() {
    assert_eq!(
        tidy_english("hello , world ! are you ok ? yes ."),
        "Hello, world! Are you ok? Yes."
    );
    assert_eq!(
        tidy_english("  hello\t\n world  ;  really : yes  "),
        "Hello world; really: yes."
    );
    assert_eq!(
        tidy_english("wait ... what ? no way !"),
        "Wait... What? No way!"
    );
}

#[test]
fn tidy_english_never_deletes_or_merges_words() {
    let cases = [
        "how are you i am fine thank you",
        "one two three four five six seven eight nine ten",
        "don't touch that it's mine",
        "eighty five point two percent of forty two people",
        "openai and tinyasr are tools",
        "hello , world . because it works",
        "   leading and   trailing   ",
        "123 numbers 456 mixed in",
    ];
    for input in cases {
        let out = tidy_english(input);
        assert!(
            words_equivalent(input, &out),
            "word sequence changed for input of {} bytes -> {} bytes",
            input.len(),
            out.len()
        );
        assert!(!out.contains(" ."), "space before period remained");
        assert!(!out.contains("  "), "double space remained");
    }

    assert_eq!(tidy_english(""), "");
    assert_eq!(tidy_english("   \n\t "), "");
}

#[test]
fn tidy_english_preserves_acronyms_and_supplied_casing() {
    assert_eq!(
        tidy_english("the PDF file uses NASA data"),
        "The PDF file uses NASA data."
    );
    assert_eq!(
        tidy_english("NASA and OpenAI tested TinyASR on Debian Linux"),
        "NASA and OpenAI tested TinyASR on Debian Linux."
    );
    assert_eq!(
        tidy_english("PDF files are everywhere. NASA uses them too"),
        "PDF files are everywhere. NASA uses them too."
    );
    assert_eq!(
        tidy_english("iPhone and MacBook support OpenAI and PDF export"),
        "iPhone and MacBook support OpenAI and PDF export."
    );
}

#[test]
fn tidy_english_capitalizes_after_sentence_terminators() {
    assert_eq!(
        tidy_english("hello world. how are you? i am fine! thanks a lot"),
        "Hello world. How are you? I am fine! Thanks a lot."
    );
}

#[test]
fn tidy_english_matches_english_corpus_expected_forms() {
    #[derive(serde::Deserialize)]
    struct Line {
        language: String,
        raw: String,
        expected: String,
    }

    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../bench/fixtures/postproc/en.jsonl");
    let text = std::fs::read_to_string(path).expect("read en corpus");
    let mut checked = 0usize;
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let item: Line = serde_json::from_str(line).expect("parse corpus line");
        if item.language != "en" {
            continue;
        }
        assert!(words_equivalent(&item.raw, &item.expected));
        assert_eq!(tidy_english(&item.expected), item.expected);
        checked += 1;
    }
    assert!(checked >= 20, "expected at least 20 English corpus lines");
}

// ---------------------------------------------------------------------------
// Real-model tests (ignored by default)
// ---------------------------------------------------------------------------

#[test]
#[ignore = "requires English punctuation model files (MG_ASR_EN_PUNCT_DIR=models/en-punctuation)"]
fn real_model_short_utterance_matches_expected_and_75_word_guard_passes() {
    let Some(dir) = available_model_dir() else {
        eprintln!(
            "skipping real-model test: model.int8.onnx and bpe.vocab not found \
             (set MG_ASR_EN_PUNCT_DIR)"
        );
        return;
    };

    let punct = EnglishPunctuator::load(&dir, 2).expect("load English punctuation model");
    assert_eq!(punct.id(), "en-sherpa-edge-punct-int8");

    let out = punct
        .punctuate("how are you i am fine thank you")
        .expect("punctuate short utterance");
    assert_eq!(out, "How are you? I am fine. Thank you.");

    let para = "the committee met on monday morning to review the annual budget for the public library and community center after several weeks of discussion about rising costs members agreed to prioritize repairs to the roof heating system and accessibility ramps before considering new furniture or digital equipment for the reading rooms later in the year when more families visit and they hope the new spaces will welcome students neighbors and older readers throughout the coming winter";
    assert_eq!(
        para.split_whitespace().count(),
        75,
        "fixture must be 75 words"
    );

    let out_para = punct.punctuate(para).expect("punctuate 75-word paragraph");
    assert!(
        words_equivalent(para, &out_para),
        "75-word paragraph failed word-equivalence guard"
    );
    assert!(out_para.starts_with(char::is_uppercase));
    assert!(out_para.ends_with('.') || out_para.ends_with('?') || out_para.ends_with('!'));
    assert!(!out_para.contains(" .") && !out_para.contains(" ,"));
}

#[test]
#[ignore = "requires English punctuation model files (MG_ASR_EN_PUNCT_DIR=models/en-punctuation)"]
fn real_model_integrates_with_pipeline_and_rejects_none_results() {
    let Some(dir) = available_model_dir() else {
        eprintln!(
            "skipping real-model pipeline test: model files not found \
             (set MG_ASR_EN_PUNCT_DIR)"
        );
        return;
    };

    // Loaded once at construction; reused for multiple segments via Arc.
    let punct = Arc::new(EnglishPunctuator::load(&dir, 2).expect("load model"));
    let pipeline = PostprocPipeline::new(en_settings(), Some(punct.clone()), None);

    let seg = segment(
        0,
        Language::En,
        &["how", "are", "you", "i", "am", "fine", "thank", "you"],
    );
    let out = pipeline.process_fast(&seg);
    assert_eq!(out.raw, "how are you i am fine thank you");
    assert_eq!(out.text, "How are you? I am fine. Thank you.");
    assert_eq!(out.fallback, None);
    assert_eq!(
        out.stages,
        vec![
            "normalize".to_string(),
            "en-sherpa-edge-punct-int8".to_string()
        ]
    );

    // A segment containing an interior NUL makes sherpa's `add_punctuation`
    // return `None` (CString conversion fails); it must surface as
    // `PostError::PunctuatorFailed` without leaking input text.
    let nul_err = punct
        .punctuate("hello\0world")
        .expect_err("interior NUL must fail add_punctuation");
    assert!(
        matches!(nul_err, PostError::PunctuatorFailed(_)),
        "expected PunctuatorFailed, got {nul_err:?}"
    );
    let msg = nul_err.to_string();
    assert!(!msg.contains("hello") && !msg.contains("world"));

    // Pipeline fallback on punctuator failure keeps normalized text.
    let nul_seg = FinalizedSegment {
        index: 1,
        language: Language::En,
        words: vec![
            Word {
                text: "hello\0world".to_string(),
                ..word("placeholder")
            },
            word("friend"),
        ],
    };
    let nul_out = pipeline.process_fast(&nul_seg);
    assert_eq!(nul_out.fallback.as_deref(), Some("punctuator_failed"));
    assert_eq!(nul_out.raw, "hello\0world friend");
    assert_eq!(nul_out.text, nul_out.raw);
}
