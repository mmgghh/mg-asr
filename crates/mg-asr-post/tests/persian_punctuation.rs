//! Persian punctuation pack: label application, windowing, manifest validation,
//! and (ignored) real-model smoke tests.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use mg_asr_post::Punctuator;
use mg_asr_post::{
    PersianPunctuator, PostError, model_pack, punctuate_windows, reassemble, render_mark,
    split_word_spans, word_marks_from_tokens, words_equivalent,
};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
    let path = std::env::temp_dir().join(format!(
        "mg-asr-persian-punct-test-{}-{id}-{tag}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

/// The label table used throughout: index -> mark (0 = no mark).
fn labels() -> Vec<Option<String>> {
    vec![
        None,
        Some(".".to_owned()),
        Some(",".to_owned()),
        Some("?".to_owned()),
        Some("-".to_owned()),
        Some(":".to_owned()),
    ]
}

const ABC_SHA: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
const JSON_SHA: &str = "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a";
const DUMMY_MODEL_SHA: &str = "12188a5d2fe96cf076f28f62388bb779631e3fa68a7d377a294662147d8676a3";

#[test]
fn marks_insert_at_word_boundaries_with_persian_marks() {
    // Each word is a single token (offsets are the real Persian byte spans);
    // boundaries at each word end.
    let text = "سلام دنیا خوب است";
    let spans = split_word_spans(text);
    assert_eq!(spans.len(), 4);
    let offsets = spans.clone();
    let token_labels = [2usize, 1, 2, 3]; // comma, period, comma, question
    let marks_map = labels();

    let marks = word_marks_from_tokens(text, &offsets, &token_labels, &marks_map).unwrap();
    assert_eq!(
        marks,
        vec![
            Some("،".to_owned()), // Arabic comma
            Some(".".to_owned()),
            Some("،".to_owned()),
            Some("؟".to_owned()), // Arabic question mark
        ]
    );

    let out = reassemble(text, &spans, &marks);
    assert_eq!(out, "سلام، دنیا. خوب، است؟");
    assert!(words_equivalent(text, &out));
}

#[test]
fn multi_token_words_only_receive_mark_at_word_boundary() {
    // "ab cd": "ab" is split into subword tokens "a" and "b"; a mid-word comma
    // label on "a" must be ignored, while the boundary period on "b" applies.
    let text = "ab cd";
    let offsets = [(0usize, 1usize), (1, 2), (3, 4), (4, 5)];
    let token_labels = [2usize, 1, 0, 0];
    let marks_map = labels();

    let marks = word_marks_from_tokens(text, &offsets, &token_labels, &marks_map).unwrap();
    assert_eq!(marks, vec![Some(".".to_owned()), None]);

    let spans = split_word_spans(text);
    let out = reassemble(text, &spans, &marks);
    assert_eq!(out, "ab. cd");
    assert!(words_equivalent(text, &out));
}

#[test]
fn dash_and_unknown_labels_are_omitted() {
    assert_eq!(render_mark(Some("-"), 'ب'), None);
    assert_eq!(render_mark(Some("-"), 'a'), None);
    // Persian marks are unconditional, including after Latin/digits in mixed text.
    assert_eq!(render_mark(Some(","), 'a'), Some("،".to_owned()));
    assert_eq!(render_mark(Some("?"), '7'), Some("؟".to_owned()));
    assert_eq!(render_mark(Some(":"), 'a'), Some(":".to_owned()));
    assert_eq!(render_mark(Some("!"), 'a'), None);
    assert_eq!(render_mark(None, 'a'), None);
}

#[test]
fn zwnj_and_zwnj_adjacent_chars_are_never_changed() {
    let text = "می\u{200c}روم بیرون";
    let spans = split_word_spans(text);
    assert_eq!(spans.len(), 2);
    // The first span covers the whole ZWNJ word, leaving the ZWNJ untouched.
    let first = &text[spans[0].0..spans[0].1];
    assert_eq!(first, "می\u{200c}روم");

    let marks = vec![Some(".".to_owned()), None];
    let out = reassemble(text, &spans, &marks);
    assert_eq!(out, "می\u{200c}روم. بیرون");
    // The ZWNJ word text is byte-identical to the input word.
    assert!(out.starts_with("می\u{200c}روم."));
    assert!(words_equivalent(text, &out));
}

#[test]
fn output_that_changes_words_is_rejected() {
    let err = punctuate_windows("سلام دنیا", 50, 8, |_words| {
        // A "mark" containing a space splits a word and must be rejected.
        Ok(vec![Some("،".to_owned()), Some("x y".to_owned())])
    })
    .expect_err("word-changing mark must be rejected");
    assert!(matches!(err, PostError::PunctuatorFailed(_)));
}

#[test]
fn long_segment_windows_are_bounded_and_overlap_uses_non_overlap_side() {
    let words: Vec<String> = (0..60).map(|i| format!("w{i}")).collect();
    let text = words.join(" ");

    let mut max_window = 0usize;
    let mut calls = 0usize;
    let out = punctuate_windows(&text, 50, 8, |window| {
        calls += 1;
        max_window = max_window.max(window.len());
        assert!(window.len() <= 50, "window must be <= 50 words");
        let mark = if calls == 1 { "." } else { "," };
        Ok(window
            .iter()
            .map(|_| Some(mark.to_owned()))
            .collect::<Vec<_>>())
    })
    .unwrap();

    assert_eq!(calls, 2, "60 words in 50-word windows -> 2 calls");
    assert!(max_window <= 50);
    assert_eq!(max_window, 50);

    let out_words: Vec<&str> = out.split_whitespace().collect();
    assert_eq!(out_words.len(), 60);
    // Words 0..50 use the first window's mark (including the 42..50 overlap,
    // which is non-overlap in window 0). Words 50..60 use the second window.
    for (i, w) in out_words.iter().enumerate() {
        if i < 50 {
            assert!(w.ends_with('.'), "word {i} = {w} should use window 0 mark");
        } else {
            assert!(w.ends_with(','), "word {i} = {w} should use window 1 mark");
        }
    }
    assert!(
        out_words[48].ends_with('.'),
        "overlap word 48 keeps window-0 mark"
    );
}

#[test]
fn invalid_window_and_overlap_arguments_are_rejected() {
    assert!(matches!(
        punctuate_windows("a b", 0, 0, |_| Ok(Vec::new())),
        Err(PostError::PunctuatorFailed(_))
    ));
    assert!(matches!(
        punctuate_windows("a b", 1, 1, |_| Ok(vec![None])),
        Err(PostError::PunctuatorFailed(_))
    ));
    assert!(matches!(
        punctuate_windows("a b", 2, 2, |_| Ok(vec![None, None])),
        Err(PostError::PunctuatorFailed(_))
    ));
}

#[test]
fn equivalence_holds_for_inserted_persian_marks() {
    let punctuation_map = labels();
    let text = "کتاب من خوب است";
    let out = punctuate_windows(text, 50, 8, |window| {
        let joined = window.join(" ");
        // Simulate a classifier that puts a comma after every word via offsets:
        // tokens are whole words, trailing marks map to ",." sequence.
        let _ = joined;
        Ok(window
            .iter()
            .enumerate()
            .map(|(i, _)| {
                Some(if i % 2 == 0 {
                    ".".to_owned()
                } else {
                    ",".to_owned()
                })
            })
            .collect::<Vec<_>>())
    })
    .unwrap();
    assert!(words_equivalent(text, &out));
    assert_eq!(
        punctuation_map.get(2).cloned().flatten(),
        Some(",".to_owned())
    );
}

fn manifest_with_hashes(model_sha: &str, tokenizer_sha: &str) -> String {
    format!(
        r#"
[package]
version = 1
license = "Apache-2.0"

[labels]
"0" = "0"
"1" = "."
"2" = ","
"3" = "?"
"4" = "-"
"5" = ":"

[[files]]
name = "model.onnx"
sha256 = "{model_sha}"
required = true

[[files]]
name = "tokenizer.json"
sha256 = "{tokenizer_sha}"
required = true
"#
    )
}

#[test]
fn manifest_parse_rejects_missing_version_and_license() {
    let no_version = "[package]\nlicense = \"Apache-2.0\"\n";
    assert!(matches!(
        model_pack::parse_manifest(no_version),
        Err(PostError::ModelLoad(_))
    ));

    let no_license = "[package]\nversion = 1\n";
    assert!(matches!(
        model_pack::parse_manifest(no_license),
        Err(PostError::ModelLoad(_))
    ));

    let too_new = manifest_with_hashes(ABC_SHA, JSON_SHA).replace("version = 1", "version = 99");
    assert!(matches!(
        model_pack::parse_manifest(&too_new),
        Err(PostError::ModelLoad(_))
    ));
}

#[test]
fn manifest_parse_rejects_missing_or_disabled_required_checksums() {
    // Missing model.onnx entry entirely (only tokenizer declared).
    let only_tokenizer = format!(
        r#"
[package]
version = 1
license = "Apache-2.0"

[[files]]
name = "tokenizer.json"
sha256 = "{JSON_SHA}"
required = true
"#
    );
    assert!(matches!(
        model_pack::parse_manifest(&only_tokenizer),
        Err(PostError::ModelLoad(_))
    ));

    // model.onnx present but marked optional.
    let model_optional = manifest_with_hashes(ABC_SHA, JSON_SHA).replace(
        "sha256 = \"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad\"\nrequired = true",
        "sha256 = \"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad\"\nrequired = false",
    );
    assert!(matches!(
        model_pack::parse_manifest(&model_optional),
        Err(PostError::ModelLoad(_))
    ));

    // Required file missing sha256.
    let model_no_hash = manifest_with_hashes(ABC_SHA, JSON_SHA).replace(
        "sha256 = \"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad\"\n",
        "",
    );
    assert!(matches!(
        model_pack::parse_manifest(&model_no_hash),
        Err(PostError::ModelLoad(_))
    ));

    // Malformed sha256 (not 64 hex chars).
    let model_short_hash = manifest_with_hashes("abc", JSON_SHA);
    assert!(matches!(
        model_pack::parse_manifest(&model_short_hash),
        Err(PostError::ModelLoad(_))
    ));

    // Tokenizer required but missing checksum.
    let tokenizer_no_hash = manifest_with_hashes(ABC_SHA, JSON_SHA).replace(
        "sha256 = \"44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a\"\n",
        "",
    );
    assert!(matches!(
        model_pack::parse_manifest(&tokenizer_no_hash),
        Err(PostError::ModelLoad(_))
    ));
}

#[test]
fn manifest_labels_and_files_parse() {
    let src = manifest_with_hashes(ABC_SHA, JSON_SHA);
    let pack = model_pack::parse_manifest(&src).unwrap();
    assert_eq!(pack.version, 1);
    assert_eq!(pack.license, "Apache-2.0");
    assert_eq!(
        pack.labels,
        vec![
            None,
            Some(".".to_owned()),
            Some(",".to_owned()),
            Some("?".to_owned()),
            Some("-".to_owned()),
            Some(":".to_owned()),
        ]
    );
    assert_eq!(pack.files.len(), 2);
    assert_eq!(pack.files[0].name, "model.onnx");
    assert_eq!(pack.files[1].name, "tokenizer.json");
}

#[test]
fn validate_pack_checks_required_files_and_hashes() {
    let dir = temp_dir("validate");
    std::fs::write(dir.join("model.onnx"), b"abc").unwrap();
    std::fs::write(dir.join("tokenizer.json"), b"{}").unwrap();

    let manifest = manifest_with_hashes(ABC_SHA, JSON_SHA);
    std::fs::write(dir.join("manifest.toml"), &manifest).unwrap();

    let pack = model_pack::validate_pack(&dir).unwrap();
    assert_eq!(pack.labels.len(), 6);
    assert!(PersianPunctuator::is_available(&dir));

    // Wrong but well-formed hash -> full validation rejects it, while the
    // parent's checksum-free layout check still accepts existing required files
    // (the worker hashes once at startup).
    let wrong_sha = "deadbeef".repeat(8);
    std::fs::write(
        dir.join("manifest.toml"),
        manifest_with_hashes(&wrong_sha, JSON_SHA),
    )
    .unwrap();
    assert!(matches!(
        model_pack::validate_pack(&dir),
        Err(PostError::ModelLoad(_))
    ));
    assert!(model_pack::validate_pack_files(&dir).is_ok());

    // Missing required file -> ModelLoad.
    std::fs::remove_file(dir.join("tokenizer.json")).unwrap();
    std::fs::write(dir.join("manifest.toml"), &manifest).unwrap();
    assert!(matches!(
        model_pack::validate_pack(&dir),
        Err(PostError::ModelLoad(_))
    ));

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn labels_json_overrides_manifest_labels() {
    let dir = temp_dir("labels-json");
    std::fs::write(dir.join("model.onnx"), b"abc").unwrap();
    std::fs::write(dir.join("tokenizer.json"), b"{}").unwrap();
    let manifest = manifest_with_hashes(ABC_SHA, JSON_SHA);
    std::fs::write(dir.join("manifest.toml"), manifest).unwrap();

    // No labels.json -> manifest labels (6 entries).
    let pack = model_pack::load_manifest(&dir).unwrap();
    let from_manifest = model_pack::labels_from_json_or_manifest(&dir, &pack).unwrap();
    assert_eq!(from_manifest.len(), 6);

    // labels.json with a smaller table -> overrides.
    let labels_json = r#"{"0":"0","1":"."}"#;
    std::fs::write(dir.join("labels.json"), labels_json).unwrap();
    let from_json = model_pack::labels_from_json_or_manifest(&dir, &pack).unwrap();
    assert_eq!(from_json.len(), 2);
    assert_eq!(from_json[1], Some(".".to_owned()));

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn is_available_rejects_missing_or_invalid_pack() {
    let empty = temp_dir("empty");
    assert!(!PersianPunctuator::is_available(&empty));
    std::fs::remove_dir_all(&empty).unwrap();
}

/// Real-model smoke test. Only runs when the pack is installed (local `models/fa-punctuation`
/// or `MG_ASR_FA_PUNCT_DIR`); otherwise it is skipped (counts as ignored, not failed).
#[test]
#[ignore = "requires the Persian punctuation pack and mg-asr-fa-punct worker on disk"]
fn real_model_inserts_persian_marks_and_passes_guard() {
    use std::time::Duration;

    let dir = persian_model_dir().expect("Persian punctuation pack not found");
    // Debug worker builds hash the 268 MB model during startup (~24 s here), so
    // allow extra headroom while keeping the normal 5 s per-segment timeout.
    let punctuator = PersianPunctuator::load_with_timeouts(
        &dir,
        2,
        Duration::from_secs(120),
        Duration::from_secs(5),
    )
    .expect("load Persian punctuator");

    // Explicit newline/whitespace-free Persian sentence.
    let text = "سلام دنیا این یک جمله آزمایشی است";
    let out = punctuator
        .punctuate(text)
        .expect("punctuate Persian sample");

    assert!(
        words_equivalent(text, &out),
        "real output changed words: {out}"
    );
    assert!(
        out.contains('،') || out.contains('.') || out.contains('؟'),
        "expected at least one inserted Persian mark in output: {out}"
    );
}

fn persian_model_dir() -> Option<PathBuf> {
    if let Some(env_dir) = std::env::var_os("MG_ASR_FA_PUNCT_DIR").filter(|v| !v.is_empty()) {
        let dir = PathBuf::from(env_dir);
        return PersianPunctuator::is_available(&dir).then_some(dir);
    }
    for base in mg_asr_core::paths::model_dir_candidates() {
        let candidate = base.join("fa-punctuation");
        if PersianPunctuator::is_available(&candidate) {
            return Some(candidate);
        }
    }
    let dev = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../models/fa-punctuation");
    PersianPunctuator::is_available(&dev).then_some(dev)
}

fn dummy_pack(tag: &str) -> PathBuf {
    let dir = temp_dir(tag);
    std::fs::write(dir.join("model.onnx"), b"dummy-model").unwrap();
    std::fs::write(dir.join("tokenizer.json"), b"{}").unwrap();
    std::fs::write(
        dir.join("manifest.toml"),
        manifest_with_hashes(DUMMY_MODEL_SHA, JSON_SHA),
    )
    .unwrap();
    dir
}

fn fake_worker(dir: &Path, tag: &str, body: &str) -> PathBuf {
    let path = dir.join(format!("worker-{tag}.sh"));
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
    path
}

#[test]
fn worker_protocol_returns_punctuated_text_and_passes_guard() {
    use std::time::Duration;

    let dir = dummy_pack("worker-ok");
    let worker = fake_worker(
        &dir,
        "ok",
        r#"printf '%s\n' '{"ready":true}'
IFS= read -r line
id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{"id":%s,"ok":"سلام، دنیا"}\n' "$id""#,
    );
    let punct = PersianPunctuator::load_with_worker(
        &dir,
        &worker,
        2,
        Duration::from_secs(2),
        Duration::from_secs(1),
    )
    .expect("fake worker loads");
    assert_eq!(punct.id(), "fa-horizon-punct-small-int8");
    let out = punct.punctuate("سلام دنیا").expect("punctuate");
    assert_eq!(out, "سلام، دنیا");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn worker_startup_failure_and_timeout_fail_closed_on_first_use() {
    use std::time::Duration;

    let dir = dummy_pack("worker-load-fail");
    let failing = fake_worker(
        &dir,
        "fail",
        r#"printf '%s\n' '{"error":"model_load_failed"}'"#,
    );
    let punct = PersianPunctuator::load_with_worker(
        &dir,
        &failing,
        2,
        Duration::from_millis(500),
        Duration::from_millis(500),
    )
    .expect("lazy load only validates pack structure and worker presence");
    let err = punct
        .punctuate("سلام")
        .expect_err("failed handshake must fail the first inference");
    assert!(matches!(err, PostError::PunctuatorFailed(_)));
    // Fail closed: a failed startup is not retried on every segment.
    let err2 = punct
        .punctuate("سلام")
        .expect_err("failed worker stays unavailable");
    assert!(err2.to_string().contains("unavailable"));

    let slow = fake_worker(
        &dir,
        "slow-start",
        r#"exec sleep 5
printf '%s\n' '{"ready":true}'"#,
    );
    let punct = PersianPunctuator::load_with_worker(
        &dir,
        &slow,
        2,
        Duration::from_millis(150),
        Duration::from_millis(500),
    )
    .expect("lazy load accepts existing worker");
    let err = punct
        .punctuate("سلام")
        .expect_err("startup timeout must fail the first inference");
    assert!(matches!(err, PostError::PunctuatorFailed(_)));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn worker_is_not_spawned_until_first_punctuate() {
    use std::time::Duration;

    let dir = dummy_pack("worker-lazy");
    let marker = dir.join("spawned.marker");
    let worker = fake_worker(
        &dir,
        "lazy",
        &format!(
            r#"printf 'started' > '{}'
printf '%s\n' '{{"ready":true}}'
IFS= read -r line
id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{{"id":%s,"ok":"سلام،"}}\n' "$id""#,
            marker.display()
        ),
    );
    let punct = PersianPunctuator::load_with_worker(
        &dir,
        &worker,
        2,
        Duration::from_secs(2),
        Duration::from_secs(1),
    )
    .expect("load without spawning");
    assert!(
        !marker.exists(),
        "loading the punctuator must not spawn the worker process"
    );
    let out = punct
        .punctuate("سلام")
        .expect("first call spawns and queries worker");
    assert_eq!(out, "سلام،");
    assert!(marker.exists(), "worker should spawn on first use");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn worker_timeout_returns_punctuator_failed_and_kills_worker() {
    use std::time::Duration;

    let dir = dummy_pack("worker-timeout");
    let worker = fake_worker(
        &dir,
        "slow",
        r#"printf '%s\n' '{"ready":true}'
IFS= read -r line
exec sleep 5
printf '%s\n' '{"id":1,"ok":"سلام"}'"#,
    );
    let punct = PersianPunctuator::load_with_worker(
        &dir,
        &worker,
        2,
        Duration::from_secs(2),
        Duration::from_millis(150),
    )
    .expect("fake worker loads");
    let err = punct.punctuate("سلام").expect_err("slow job must time out");
    assert!(matches!(err, PostError::PunctuatorFailed(_)));
    assert!(!err.to_string().contains("سلام"));
    // Once timed out the worker is killed; later calls fail immediately.
    let err2 = punct.punctuate("سلام").expect_err("dead worker must fail");
    assert!(matches!(err2, PostError::PunctuatorFailed(_)));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn worker_crash_error_and_word_changes_return_punctuator_failed() {
    use std::time::Duration;

    let dir = dummy_pack("worker-bad");
    let crashing = fake_worker(
        &dir,
        "crash",
        r#"printf '%s\n' '{"ready":true}'
IFS= read -r line
exit 7"#,
    );
    let punct = PersianPunctuator::load_with_worker(
        &dir,
        &crashing,
        2,
        Duration::from_secs(2),
        Duration::from_secs(1),
    )
    .expect("fake worker loads");
    assert!(matches!(
        punct.punctuate("سلام دنیا"),
        Err(PostError::PunctuatorFailed(_))
    ));

    let sentinel = "FAKE_WORKER_SENTINEL";
    let erroring = fake_worker(
        &dir,
        "error",
        &format!(
            r#"printf '%s\n' '{{"ready":true}}'
IFS= read -r line
id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{{"id":%s,"error":"{sentinel}"}}\n' "$id""#
        ),
    );
    let punct = PersianPunctuator::load_with_worker(
        &dir,
        &erroring,
        2,
        Duration::from_secs(2),
        Duration::from_secs(1),
    )
    .expect("fake error worker loads");
    let err = punct
        .punctuate("سلام دنیا")
        .expect_err("worker error must surface");
    assert!(!err.to_string().contains(sentinel));

    let changing = fake_worker(
        &dir,
        "change",
        r#"printf '%s\n' '{"ready":true}'
IFS= read -r line
id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{"id":%s,"ok":"words changed"}\n' "$id""#,
    );
    let punct = PersianPunctuator::load_with_worker(
        &dir,
        &changing,
        2,
        Duration::from_secs(2),
        Duration::from_secs(1),
    )
    .expect("fake guard worker loads");
    assert!(matches!(
        punct.punctuate("سلام دنیا"),
        Err(PostError::PunctuatorFailed(_))
    ));

    let err = PersianPunctuator::load_with_worker(
        &dir,
        Path::new("/definitely/not/a/worker"),
        2,
        Duration::from_millis(100),
        Duration::from_millis(100),
    )
    .expect_err("missing worker must fail load");
    assert!(matches!(err, PostError::ModelLoad(_)));
    std::fs::remove_dir_all(&dir).unwrap();
}
