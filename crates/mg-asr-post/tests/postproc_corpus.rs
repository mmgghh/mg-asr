//! Regression corpus schema and coverage checks for the post-processing
//! punctuation fixtures.
//!
//! The corpus is the authoritative raw/expected source for the English and
//! Persian post-processing paths. These tests enforce the schema every
//! fixture line must satisfy (`id`, `language`, `raw`; optional `category` and
//! `expected`) and the required category coverage, so a malformed or
//! under-covered corpus fails before any downstream regression can rely on it.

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
    #[serde(default)]
    #[allow(dead_code)]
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

#[test]
fn english_corpus_parses_and_is_unique() {
    let lines = load("en.jsonl");
    assert!(
        lines.len() >= 20,
        "en corpus must have >= 20 cases, got {}",
        lines.len()
    );

    let mut ids = BTreeSet::new();
    for line in &lines {
        assert!(!line.id.is_empty(), "empty id in en corpus");
        assert_eq!(line.language, "en", "unexpected language for {}", line.id);
        assert!(!line.raw.is_empty(), "empty raw for {}", line.id);
        assert!(
            ids.insert(line.id.clone()),
            "duplicate id {} in en corpus",
            line.id
        );
    }

    let cats = categories(&lines);
    for required in ["numbers", "negation", "protected-names"] {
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

    let mut ids = BTreeSet::new();
    for line in &lines {
        assert!(!line.id.is_empty(), "empty id in fa corpus");
        assert_eq!(line.language, "fa", "unexpected language for {}", line.id);
        assert!(!line.raw.is_empty(), "empty raw for {}", line.id);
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
