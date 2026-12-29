//! Regression corpus schema and coverage checks for the post-processing
//! punctuation fixtures.
//!
//! `expected` models only the defined insert-only post-processing layers:
//!
//! * English: punctuation insertion plus casing and `tidy_english` whitespace/
//!   sentence-start/terminal-punctuation cleanup.
//! * Persian: deterministic normalization (whitespace/punctuation spacing and
//!   character unification) plus optional insert-only punctuation.
//!
//! No case may merge or split words, insert ZWNJ, or add diacritics/tanween:
//! those are not behaviors of the punctuation layer. ZWNJ and colloquial input
//! forms are covered by `raw` and must be preserved in `expected`. This corpus
//! is authoritative only for the defined insert-only punctuation/casing/tidy
//! layers; normalization-only expectations (for example Arabic-to-Persian
//! character unification) belong in the Task 1.5 normalization tests.

use std::collections::BTreeSet;
use std::path::PathBuf;

use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct CorpusLine {
    id: String,
    language: String,
    raw: String,
    #[serde(default)]
    category: String,
    expected: String,
}

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../bench/fixtures/postproc")
        .join(name)
}

fn load(name: &str) -> Vec<CorpusLine> {
    let path = fixture_path(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    text.lines()
        .enumerate()
        .map(|(idx, line)| {
            serde_json::from_str::<CorpusLine>(line).unwrap_or_else(|e| {
                panic!(
                    "{} line {} is not valid corpus JSON: {e}",
                    path.display(),
                    idx + 1
                )
            })
        })
        .collect()
}

fn categories(lines: &[CorpusLine]) -> BTreeSet<&str> {
    lines
        .iter()
        .map(|l| l.category.as_str())
        .filter(|c| !c.is_empty())
        .collect()
}

/// Punctuation marks the post-processing layers may insert (or normalize the
/// spacing around). Kept here so the word-preservation check ignores only
/// punctuation and still catches hyphenation/word merging.
fn is_punctuation(c: char) -> bool {
    matches!(c, '.' | ',' | '?' | '!' | ':' | ';' | '،' | '؛' | '؟' | '-')
}

fn normalized_words(text: &str) -> Vec<String> {
    text.chars()
        .filter(|c| !is_punctuation(*c))
        .collect::<String>()
        .split_whitespace()
        .map(|w| w.to_lowercase())
        .collect()
}

fn has_ascii_latin(text: &str) -> bool {
    text.chars().any(|c| c.is_ascii_alphabetic())
}

fn diacritic_count(text: &str) -> usize {
    text.chars()
        .filter(|c| matches!(*c, '\u{064B}'..='\u{065F}' | '\u{0670}'))
        .count()
}

fn validate_common(lines: &[CorpusLine], language: &str) {
    for line in lines {
        assert_eq!(
            line.language, language,
            "unexpected language for {}",
            line.id
        );
        assert!(!line.raw.is_empty(), "empty raw for {}", line.id);
        assert!(!line.expected.is_empty(), "empty expected for {}", line.id);
        assert_eq!(
            normalized_words(&line.raw),
            normalized_words(&line.expected),
            "expected for {} must preserve words (punctuation/casing only)",
            line.id
        );
        assert_eq!(
            line.raw.matches('\u{200C}').count(),
            line.expected.matches('\u{200C}').count(),
            "expected for {} must not add or remove ZWNJ",
            line.id
        );
        assert!(
            diacritic_count(&line.expected) <= diacritic_count(&line.raw),
            "expected for {} must not add diacritics/tanween",
            line.id
        );
        if line.category == "mixed-latin" {
            assert!(
                has_ascii_latin(&line.raw),
                "mixed-latin raw for {} has no ASCII Latin term",
                line.id
            );
            assert!(
                has_ascii_latin(&line.expected),
                "mixed-latin expected for {} has no ASCII Latin term",
                line.id
            );
        }
    }
}

#[test]
fn english_corpus_parses_and_is_unique() {
    let lines = load("en.jsonl");
    assert!(
        lines.len() >= 20,
        "en corpus must have >= 20 cases, got {}",
        lines.len()
    );
    validate_common(&lines, "en");

    let mut ids = BTreeSet::new();
    for line in &lines {
        assert!(!line.id.is_empty(), "empty id in en corpus");
        assert!(
            ids.insert(line.id.clone()),
            "duplicate id {} in en corpus",
            line.id
        );
    }

    let cats = categories(&lines);
    for required in ["numbers", "negation", "mixed-latin", "protected-names"] {
        assert!(
            cats.contains(required),
            "en corpus missing required category {required}; got {cats:?}"
        );
    }
}

#[test]
fn persian_corpus_parses_and_is_unique() {
    let lines = load("fa.jsonl");
    assert!(
        lines.len() >= 20,
        "fa corpus must have >= 20 cases, got {}",
        lines.len()
    );
    validate_common(&lines, "fa");

    let mut ids = BTreeSet::new();
    for line in &lines {
        assert!(!line.id.is_empty(), "empty id in fa corpus");
        assert!(
            ids.insert(line.id.clone()),
            "duplicate id {} in fa corpus",
            line.id
        );
    }

    let cats = categories(&lines);
    for required in [
        "numbers",
        "negation",
        "zwnj",
        "colloquial",
        "mixed-latin",
        "protected-names",
    ] {
        assert!(
            cats.contains(required),
            "fa corpus missing required category {required}; got {cats:?}"
        );
    }

    // The ZWNJ category must actually exercise the zero-width non-joiner so
    // future spacing/ZWNJ regression tests have a real fixture to run on.
    let zwnj_lines: Vec<_> = lines.iter().filter(|l| l.category == "zwnj").collect();
    assert!(
        !zwnj_lines.is_empty(),
        "fa corpus has no zwnj-category lines"
    );
    for line in zwnj_lines {
        assert!(
            line.raw.contains('\u{200C}'),
            "zwnj line {} does not contain U+200C",
            line.id
        );
    }
}

#[test]
fn ids_are_unique_across_languages() {
    let en = load("en.jsonl");
    let fa = load("fa.jsonl");
    let mut all = BTreeSet::new();
    for line in en.iter().chain(fa.iter()) {
        assert!(
            all.insert(line.id.clone()),
            "id {} is not unique across the whole corpus",
            line.id
        );
    }
}

fn dev_pack_dir(subdir: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../models")
        .join(subdir)
}

#[test]
#[ignore = "requires the English punctuation pack (MG_ASR_EN_PUNCT_DIR or models/en-punctuation)"]
fn real_model_english_corpus_preserves_word_sequences() {
    use mg_asr_post::{EnglishPunctuator, Punctuator, normalize, words_equivalent};

    let configured = std::env::var_os("MG_ASR_EN_PUNCT_DIR").filter(|v| !v.is_empty());
    let dir = match &configured {
        Some(dir) => PathBuf::from(dir),
        None => dev_pack_dir("en-punctuation"),
    };
    if !EnglishPunctuator::is_available(&dir) {
        assert!(
            configured.is_none(),
            "MG_ASR_EN_PUNCT_DIR is set but pack is unavailable at {}",
            dir.display()
        );
        eprintln!(
            "skipping real-model English corpus test: pack missing at {}",
            dir.display()
        );
        return;
    }
    let punct = EnglishPunctuator::load(&dir, 2).expect("load English punctuator");
    let lines = load("en.jsonl");
    let mut checked = 0usize;
    for line in &lines {
        let input = normalize(mg_asr_core::Language::En, &line.raw);
        let out = punct.punctuate(&input).expect("punctuate corpus case");
        assert!(
            words_equivalent(&line.raw, &out),
            "real-model English punctuation changed words for {}: {out}",
            line.id
        );
        checked += 1;
    }
    assert!(
        checked >= 20,
        "expected >=20 English cases, checked {checked}"
    );
    eprintln!("real-model English corpus checked {checked} cases");
}

#[test]
#[ignore = "requires the Persian punctuation pack and mg-asr-fa-punct worker on disk"]
fn real_model_persian_corpus_preserves_word_sequences() {
    use std::time::Duration;

    use mg_asr_post::{PersianPunctuator, Punctuator, normalize, words_equivalent};

    let configured = std::env::var_os("MG_ASR_FA_PUNCT_DIR").filter(|v| !v.is_empty());
    let dir = match &configured {
        Some(dir) => PathBuf::from(dir),
        None => dev_pack_dir("fa-punctuation"),
    };
    if !PersianPunctuator::is_available(&dir) {
        assert!(
            configured.is_none(),
            "MG_ASR_FA_PUNCT_DIR is set but pack is unavailable at {}",
            dir.display()
        );
        eprintln!(
            "skipping real-model Persian corpus test: pack missing at {}",
            dir.display()
        );
        return;
    }
    let punct = PersianPunctuator::load_with_timeouts(
        &dir,
        2,
        Duration::from_secs(120),
        Duration::from_secs(5),
    )
    .expect("load Persian punctuator");
    let lines = load("fa.jsonl");
    let mut checked = 0usize;
    for line in &lines {
        let input = normalize(mg_asr_core::Language::Fa, &line.raw);
        let out = punct.punctuate(&input).expect("punctuate corpus case");
        assert!(
            words_equivalent(&line.raw, &out),
            "real-model Persian punctuation changed words for {}: {out}",
            line.id
        );
        checked += 1;
    }
    assert!(
        checked >= 20,
        "expected >=20 Persian cases, checked {checked}"
    );
    eprintln!("real-model Persian corpus checked {checked} cases");
}
