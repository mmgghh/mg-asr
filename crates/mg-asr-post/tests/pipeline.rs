//! Pipeline, off-switch, and word-equivalence guard tests.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use mg_asr_core::{FinalizedSegment, Language, PostprocSettings, Word, join_words};
use mg_asr_post::{PostError, PostprocPipeline, ProcessedSegment, Punctuator, words_equivalent};

type StubFn = dyn Fn(&str) -> Result<String, PostError> + Send + Sync;

struct StubPunctuator {
    id: &'static str,
    calls: AtomicUsize,
    inputs: Mutex<Vec<String>>,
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
            inputs: Mutex::new(Vec::new()),
            f: Box::new(f),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn inputs(&self) -> Vec<String> {
        self.inputs.lock().expect("inputs mutex poisoned").clone()
    }
}

impl Punctuator for StubPunctuator {
    fn id(&self) -> &'static str {
        self.id
    }

    fn punctuate(&self, text: &str) -> Result<String, PostError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inputs
            .lock()
            .expect("inputs mutex poisoned")
            .push(text.to_string());
        (self.f)(text)
    }
}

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

fn all_on() -> PostprocSettings {
    PostprocSettings {
        enabled: true,
        normalize: true,
        english_punctuation: true,
        persian_punctuation: true,
    }
}

#[test]
fn post_error_implements_display_and_error() {
    let err = PostError::PunctuatorFailed("model error".to_string());
    let display = err.to_string();
    assert!(!display.is_empty());
    fn assert_std_error<E: std::error::Error>(_: &E) {}
    assert_std_error(&err);
}

#[test]
fn words_equivalent_strips_punctuation_and_case_folds() {
    assert!(words_equivalent("How are you?", "how are you"));
    assert!(!words_equivalent("don't", "do not"));
    assert!(words_equivalent("سلام، دنیا!", "سلام دنیا"));

    assert!(words_equivalent("Hello,   WORLD!", "hello world"));
    assert!(words_equivalent("یک، دو؛ سه؟", "یک دو سه"));
    assert!(words_equivalent("What?!", "what"));
    assert!(words_equivalent("", "  ، . "));

    assert!(!words_equivalent("hello world", "world hello"));
    assert!(!words_equivalent("hello world", "hello"));
    assert!(!words_equivalent("hello", "hello world"));
}

#[test]
fn words_equivalent_never_normalizes_zwnj_away() {
    assert!(words_equivalent("می\u{200c}روم", "می\u{200c}روم"));
    assert!(!words_equivalent("می\u{200c}روم", "می روم"));
    assert!(!words_equivalent("می روم", "می\u{200c}روم"));
    assert!(!words_equivalent("می\u{200c}روم", "میروم"));
}

#[test]
fn disabled_pipeline_returns_raw_and_skips_all_stages() {
    let settings = PostprocSettings {
        enabled: false,
        ..all_on()
    };
    let en = StubPunctuator::new("en-stub", |t| Ok(format!("{t}!")));
    let fa = StubPunctuator::new("fa-stub", |t| Ok(format!("{t}!")));
    let pipeline = PostprocPipeline::new(
        settings,
        Some(en.clone() as Arc<dyn Punctuator>),
        Some(fa.clone() as Arc<dyn Punctuator>),
    );

    let seg = segment(4, Language::En, &["hello", "world"]);
    let original = seg.clone();
    let out = pipeline.process_fast(&seg);
    assert_eq!(out.index, 4);
    assert_eq!(out.raw, join_words(Language::En, &seg.words));
    assert_eq!(out.text, out.raw);
    assert!(out.stages.is_empty());
    assert!(!out.pending);
    assert_eq!(out.fallback, None);
    assert_eq!(en.calls(), 0);
    assert_eq!(fa.calls(), 0);

    let fa_seg = segment(5, Language::Fa, &["سلام", "دنیا"]);
    let fa_out = pipeline.process_fast(&fa_seg);
    assert_eq!(fa_out.text, fa_out.raw);
    assert!(fa_out.stages.is_empty());
    assert!(!fa_out.pending);
    assert_eq!(fa_out.fallback, None);

    // Overlay on a disabled pipeline is a no-op and never calls the punctuator.
    let fa_punct_only = StubPunctuator::new("fa-only", |t| Ok(format!("{t}،")));
    let disabled_fa = PostprocPipeline::new(
        settings,
        None,
        Some(fa_punct_only.clone() as Arc<dyn Punctuator>),
    );
    let base = fa_out.clone();
    let overlaid = disabled_fa.apply_persian_overlay(&fa_seg, &base);
    assert_eq!(overlaid, base);
    assert_eq!(fa_punct_only.calls(), 0);

    assert_eq!(seg, original, "process_fast must not mutate raw words");
}

#[test]
fn disabled_normalize_with_no_punctuator_returns_raw() {
    let settings = PostprocSettings {
        enabled: true,
        normalize: false,
        english_punctuation: false,
        persian_punctuation: false,
    };
    let pipeline = PostprocPipeline::new(settings, None, None);
    let seg = segment(0, Language::En, &["  hello ,  world "]);
    let out = pipeline.process_fast(&seg);
    assert_eq!(out.raw, "  hello ,  world ");
    assert_eq!(out.text, out.raw);
    assert!(out.stages.is_empty());
    assert_eq!(out.fallback, None);
    assert!(!out.pending);

    // Also raw text when normalization is off but English punctuation is enabled yet absent.
    let settings_en_missing = PostprocSettings {
        english_punctuation: true,
        ..settings
    };
    let pipeline2 = PostprocPipeline::new(settings_en_missing, None, None);
    let out2 = pipeline2.process_fast(&seg);
    assert_eq!(out2.text, out2.raw);
    assert!(out2.stages.is_empty());
}

#[test]
fn enabled_normalize_without_models_still_normalizes() {
    let settings = PostprocSettings {
        enabled: true,
        normalize: true,
        english_punctuation: true,
        persian_punctuation: true,
    };
    let pipeline = PostprocPipeline::new(settings, None, None);

    let en_seg = segment(1, Language::En, &["  hello ,  world  "]);
    let out = pipeline.process_fast(&en_seg);
    assert_eq!(out.raw, "  hello ,  world  ");
    assert_eq!(out.text, "hello, world");
    assert_eq!(out.stages, vec!["normalize".to_string()]);
    assert_eq!(out.fallback.as_deref(), Some("en_punctuator_unavailable"));
    assert!(!out.pending);

    let fa_seg = segment(2, Language::Fa, &["كتاب  من  ،  خوب  است ."]);
    let fa_out = pipeline.process_fast(&fa_seg);
    assert_eq!(fa_out.raw, "كتاب  من  ،  خوب  است .");
    assert_eq!(fa_out.text, "کتاب من، خوب است.");
    assert_eq!(fa_out.stages, vec!["normalize".to_string()]);
    assert_eq!(fa_out.fallback, None);
    assert!(!fa_out.pending);
}

#[test]
fn english_punctuator_success_appends_id_and_keeps_raw() {
    let en = StubPunctuator::new("en-sherpa-edge-punct-int8", |t| {
        assert_eq!(t, "hello world");
        Ok("Hello, world.".to_string())
    });
    let pipeline = PostprocPipeline::new(PostprocSettings::default(), Some(en.clone()), None);
    let seg = segment(3, Language::En, &["hello", "world"]);
    let out = pipeline.process_fast(&seg);
    assert_eq!(out.index, 3);
    assert_eq!(out.raw, "hello world");
    assert_eq!(out.text, "Hello, world.");
    assert_eq!(
        out.stages,
        vec![
            "normalize".to_string(),
            "en-sherpa-edge-punct-int8".to_string()
        ]
    );
    assert!(!out.pending);
    assert_eq!(out.fallback, None);
    assert_eq!(en.calls(), 1);
    assert_eq!(en.inputs(), vec!["hello world".to_string()]);

    // With normalize disabled, the raw string is passed to the punctuator and no normalize stage is listed.
    let raw_en = StubPunctuator::new("stub-raw-en", |t| Ok(format!("{t}!")));
    let pipeline_raw = PostprocPipeline::new(
        PostprocSettings {
            normalize: false,
            english_punctuation: true,
            persian_punctuation: false,
            enabled: true,
        },
        Some(raw_en.clone()),
        None,
    );
    let raw_out = pipeline_raw.process_fast(&seg);
    assert_eq!(raw_en.inputs(), vec!["hello world".to_string()]);
    assert_eq!(raw_out.text, "hello world!");
    assert_eq!(raw_out.stages, vec!["stub-raw-en".to_string()]);
}

#[test]
fn english_punctuator_runs_only_for_english_when_enabled() {
    let en = StubPunctuator::new("en-stub", |t| Ok(format!("{t}.")));
    let pipeline = PostprocSettings {
        enabled: true,
        normalize: true,
        english_punctuation: false,
        persian_punctuation: false,
    };
    let p = PostprocPipeline::new(pipeline, Some(en.clone()), None);
    let out = p.process_fast(&segment(0, Language::En, &["hello"]));
    assert_eq!(out.text, "hello");
    assert_eq!(en.calls(), 0);

    let p_on = PostprocPipeline::new(PostprocSettings::default(), Some(en.clone()), None);
    let fa_out = p_on.process_fast(&segment(0, Language::Fa, &["سلام", "دنیا"]));
    assert_eq!(
        en.calls(),
        0,
        "English punctuator must not run on Persian segments"
    );
    assert_eq!(fa_out.text, "سلام دنیا");
    assert_eq!(fa_out.fallback, None);
}

#[test]
fn english_word_sequence_mismatch_falls_back_to_normalized_text() {
    let en = StubPunctuator::new("bad-en", |_| Ok("Hello there world.".to_string()));
    let pipeline = PostprocPipeline::new(PostprocSettings::default(), Some(en), None);
    let seg = segment(6, Language::En, &["hello", "world"]);
    let out = pipeline.process_fast(&seg);
    assert_eq!(out.raw, "hello world");
    assert_eq!(out.text, "hello world");
    assert_eq!(out.stages, vec!["normalize".to_string()]);
    assert_eq!(out.fallback.as_deref(), Some("word_sequence_changed"));
    assert!(!out.pending);

    // Dropping a word also fails the guard, and normalize=false falls back to raw.
    let drop_en = StubPunctuator::new("drop-en", |_| Ok("Hello.".to_string()));
    let p_raw = PostprocPipeline::new(
        PostprocSettings {
            normalize: false,
            ..PostprocSettings::default()
        },
        Some(drop_en),
        None,
    );
    let out_raw = p_raw.process_fast(&seg);
    assert_eq!(out_raw.text, "hello world");
    assert!(out_raw.stages.is_empty());
    assert_eq!(out_raw.fallback.as_deref(), Some("word_sequence_changed"));
}

#[test]
fn english_punctuator_errors_and_panics_never_escape() {
    let failing = StubPunctuator::new("fail-en", |_| {
        Err(PostError::PunctuatorFailed("backend failure".to_string()))
    });
    let p = PostprocPipeline::new(PostprocSettings::default(), Some(failing), None);
    let out = p.process_fast(&segment(0, Language::En, &["  hello ,", "world "]));
    assert_eq!(out.raw, "  hello , world ");
    assert_eq!(out.text, "hello, world");
    assert_eq!(out.stages, vec!["normalize".to_string()]);
    assert!(out.fallback.is_some());

    let panicking = StubPunctuator::new("panic-en", |_| panic!("stub panic"));
    let p_panic = PostprocPipeline::new(PostprocSettings::default(), Some(panicking), None);
    let out_panic = p_panic.process_fast(&segment(0, Language::En, &["  hello ,", "world "]));
    assert_eq!(out_panic.raw, "  hello , world ");
    assert_eq!(out_panic.text, "hello, world");
    assert_eq!(out_panic.stages, vec!["normalize".to_string()]);
    assert!(out_panic.fallback.is_some());
}

#[test]
fn persian_fast_path_sets_pending_only_when_enabled_and_available() {
    let fa = StubPunctuator::new("fa-horizon-punct-small-int8", |t| Ok(format!("{t}.")));

    // Enabled + model present -> pending, and NEVER runs synchronously.
    let p = PostprocPipeline::new(all_on(), None, Some(fa.clone()));
    let seg = segment(8, Language::Fa, &["سلام", "دنیا"]);
    let out = p.process_fast(&seg);
    assert!(out.pending);
    assert_eq!(out.text, "سلام دنیا");
    assert_eq!(out.stages, vec!["normalize".to_string()]);
    assert_eq!(out.fallback, None);
    assert_eq!(
        fa.calls(),
        0,
        "Persian punctuator must never run synchronously"
    );

    // Disabled Persian punctuation -> not pending.
    let p_off = PostprocPipeline::new(
        PostprocSettings {
            persian_punctuation: false,
            ..all_on()
        },
        None,
        Some(fa.clone()),
    );
    assert!(!p_off.process_fast(&seg).pending);

    // Missing Persian punctuator -> not pending.
    let p_missing = PostprocPipeline::new(all_on(), None, None);
    assert!(!p_missing.process_fast(&seg).pending);

    // English segment -> not pending even with Persian punctuator present.
    let en_seg = segment(9, Language::En, &["hello"]);
    assert!(!p.process_fast(&en_seg).pending);

    assert_eq!(fa.calls(), 0);
}

#[test]
fn persian_overlay_success_clears_pending_and_appends_stage() {
    let fa = StubPunctuator::new("fa-horizon-punct-small-int8", |t| {
        assert_eq!(t, "سلام دنیا");
        Ok("سلام، دنیا!".to_string())
    });
    let pipeline = PostprocPipeline::new(all_on(), None, Some(fa.clone()));
    // Note Arabic yeh U+064A in دنيا -> normalized to Persian ی U+06CC.
    let seg = FinalizedSegment {
        index: 11,
        language: Language::Fa,
        words: vec![word("سلام"), word("\u{062f}\u{0646}\u{064a}\u{0627}")],
    };
    let raw_with_arabic_yeh = join_words(Language::Fa, &seg.words);

    let base = pipeline.process_fast(&seg);
    assert!(base.pending);
    assert_eq!(base.text, "سلام دنیا");

    let out: ProcessedSegment = pipeline.apply_persian_overlay(&seg, &base);
    assert_eq!(out.index, 11);
    assert_eq!(out.raw, raw_with_arabic_yeh);
    assert_eq!(out.text, "سلام، دنیا!");
    assert!(!out.pending);
    assert_eq!(
        out.stages,
        vec![
            "normalize".to_string(),
            "fa-horizon-punct-small-int8".to_string()
        ]
    );
    assert_eq!(out.fallback, None);
    assert!(words_equivalent(&out.text, &base.text));
    assert_eq!(fa.calls(), 1);
}

#[test]
fn persian_overlay_with_normalize_off_uses_raw_base() {
    let fa = StubPunctuator::new("fa-stub", |t| Ok(format!("{t}؟")));
    let pipeline = PostprocPipeline::new(
        PostprocSettings {
            normalize: false,
            ..all_on()
        },
        None,
        Some(fa.clone()),
    );
    let seg = segment(1, Language::Fa, &["چطور", "هستی"]);
    let base = pipeline.process_fast(&seg);
    assert_eq!(base.text, "چطور هستی");
    assert!(base.pending);

    let out = pipeline.apply_persian_overlay(&seg, &base);
    assert_eq!(out.text, "چطور هستی؟");
    assert!(!out.pending);
    assert_eq!(out.stages, vec!["fa-stub".to_string()]);
}

#[test]
fn persian_overlay_mismatch_error_and_panic_keep_base_text() {
    let seg = segment(2, Language::Fa, &["می\u{200c}روم", "بیرون"]);
    let base_pipeline = PostprocPipeline::new(all_on(), None, None);
    let base = base_pipeline.process_fast(&seg);
    assert_eq!(base.text, "می\u{200c}روم بیرون");

    // Rewrites words.
    let rewrite = StubPunctuator::new("rewrite", |_| Ok("رفت بیرون.".to_string()));
    let p1 = PostprocPipeline::new(all_on(), None, Some(rewrite));
    let out1 = p1.apply_persian_overlay(&seg, &base);
    assert_eq!(out1.text, base.text);
    assert_eq!(out1.raw, base.raw);
    assert_eq!(out1.stages, base.stages);
    assert!(!out1.pending);
    assert_eq!(out1.fallback.as_deref(), Some("word_sequence_changed"));

    // Splits a ZWNJ word into two words (insert-only contract violated).
    let split = StubPunctuator::new("split", |_| Ok("می روم بیرون.".to_string()));
    let p_split = PostprocPipeline::new(all_on(), None, Some(split));
    let out_split = p_split.apply_persian_overlay(&seg, &base);
    assert_eq!(out_split.text, base.text);
    assert!(!out_split.pending);
    assert_eq!(out_split.fallback.as_deref(), Some("word_sequence_changed"));

    // Returns Err.
    let err = StubPunctuator::new("err", |_| {
        Err(PostError::PunctuatorFailed("oom".to_string()))
    });
    let p2 = PostprocPipeline::new(all_on(), None, Some(err));
    let out2 = p2.apply_persian_overlay(&seg, &base);
    assert_eq!(out2.text, base.text);
    assert_eq!(out2.raw, base.raw);
    assert_eq!(out2.stages, base.stages);
    assert!(!out2.pending);
    assert!(out2.fallback.is_some());

    // Panics.
    let panic_p = StubPunctuator::new("panic", |_| panic!("model exploded"));
    let p3 = PostprocPipeline::new(all_on(), None, Some(panic_p));
    let out3 = p3.apply_persian_overlay(&seg, &base);
    assert_eq!(out3.text, base.text);
    assert_eq!(out3.stages, base.stages);
    assert!(!out3.pending);
    assert!(out3.fallback.is_some());
}

#[test]
fn persian_overlay_skips_when_persian_punctuation_disabled_or_model_missing() {
    let fa = StubPunctuator::new("fa", |t| Ok(format!("{t}!")));

    // Persian punctuation disabled.
    let disabled = PostprocPipeline::new(
        PostprocSettings {
            persian_punctuation: false,
            ..all_on()
        },
        None,
        Some(fa.clone()),
    );
    let seg = segment(0, Language::Fa, &["سلام"]);
    let base = disabled.process_fast(&seg);
    assert_eq!(disabled.apply_persian_overlay(&seg, &base), base);
    assert_eq!(fa.calls(), 0);

    // Persian punctuator unavailable.
    let missing = PostprocPipeline::new(all_on(), None, None);
    let base_missing = missing.process_fast(&seg);
    let out_missing = missing.apply_persian_overlay(&seg, &base_missing);
    assert_eq!(out_missing, base_missing);
    assert!(!out_missing.pending);
    assert_eq!(fa.calls(), 0);
}

#[test]
fn hostile_control_and_large_text_does_not_hang_or_mutate_words() {
    let control = format!("{}\u{0000}\u{001b}[31m\t\n\u{200c}", "می".repeat(50_000));
    let n = mg_asr_post::normalize(Language::Fa, &control);
    assert!(words_equivalent(&control, &n));
    assert_eq!(
        n.matches('\u{200c}').count(),
        control.matches('\u{200c}').count()
    );

    let seg = FinalizedSegment {
        index: 99,
        language: Language::En,
        words: vec![
            word("hello"),
            Word {
                text: "!".to_string(),
                start_ms: 100,
                end_ms: 110,
                join: true,
            },
        ],
    };
    let pipeline = PostprocPipeline::new(PostprocSettings::default(), None, None);
    let out = pipeline.process_fast(&seg);
    assert_eq!(out.raw, "hello!");
    assert_eq!(out.text, "hello!");
}
