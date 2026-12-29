//! Binary-side export assembly, rendering, and atomic file output.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use mg_asr_core::{
    EXPORT_VERSION, ExportDocument, ExportPostprocessing, ExportRaw, ExportSegment, ExportSource,
    FinalizedSegment, Language, Transcript, join_words,
};
use mg_asr_post::ProcessedSegment;

use crate::cli::OutputFormat;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Build a schema version 1 document from immutable transcript words and processed segments.
pub fn build_file_document(
    language: Language,
    source_path: &Path,
    postproc_enabled: bool,
    transcript: &Transcript,
    processed: &[ProcessedSegment],
) -> ExportDocument {
    let raw_words = transcript.raw_words().to_vec();
    let raw_text = join_words(language, &raw_words);

    let mut stages: Vec<String> = Vec::new();
    if postproc_enabled {
        for stage in processed.iter().flat_map(|p| &p.stages) {
            if !stages.contains(stage) {
                stages.push(stage.clone());
            }
        }
    }

    let text = if postproc_enabled {
        join_processed_segments(transcript, processed)
    } else {
        raw_text.clone()
    };

    let segments = processed
        .iter()
        .map(|p| ExportSegment {
            index: p.index,
            raw: p.raw.clone(),
            processed: p.text.clone(),
            stages: p.stages.clone(),
            fallback: p.fallback.clone(),
        })
        .collect();

    ExportDocument {
        version: EXPORT_VERSION,
        language,
        source: ExportSource {
            kind: "file".to_owned(),
            path: source_path.to_string_lossy().into_owned(),
        },
        postprocessing: ExportPostprocessing {
            enabled: postproc_enabled,
            stages,
        },
        raw: ExportRaw {
            words: raw_words,
            text: raw_text,
        },
        segments,
        text,
    }
}

fn join_processed_segments(transcript: &Transcript, processed: &[ProcessedSegment]) -> String {
    let mut out = String::new();
    let finalized = transcript.finalized_segments();
    for (pos, segment) in processed.iter().enumerate() {
        if segment.text.trim().is_empty() {
            continue;
        }
        if !out.is_empty() && needs_boundary_space(&out, &segment.text, finalized.get(pos)) {
            out.push(' ');
        }
        out.push_str(&segment.text);
    }
    out
}

fn needs_boundary_space(prev: &str, next: &str, segment: Option<&FinalizedSegment>) -> bool {
    if prev.chars().next_back().is_some_and(char::is_whitespace)
        || next.chars().next().is_some_and(char::is_whitespace)
    {
        return false;
    }
    if next.chars().next().is_some_and(is_tight_punctuation) {
        return false;
    }
    if let Some(segment) = segment
        && let Some(first_word) = segment
            .words
            .iter()
            .find(|w| !w.text.is_empty() && w.text != "\n" && w.text != "\n\n")
        && first_word.join
    {
        return false;
    }
    true
}

fn is_tight_punctuation(c: char) -> bool {
    matches!(c, '.' | ',' | '!' | '?' | ':' | ';' | '،' | '؛' | '؟')
}

/// Render plain text ending with `\n`.
pub fn render_text(display_text: &str) -> String {
    let mut out = String::with_capacity(display_text.len() + 1);
    out.push_str(display_text);
    out.push('\n');
    out
}

/// Render pretty-printed JSON with a trailing `\n`.
pub fn render_json(document: &ExportDocument) -> Result<String, String> {
    let mut out = serde_json::to_string_pretty(document)
        .map_err(|_| "failed to serialize JSON export".to_owned())?;
    out.push('\n');
    Ok(out)
}

/// Render a document in the requested output format.
pub fn render_document(document: &ExportDocument, format: OutputFormat) -> Result<String, String> {
    match format {
        OutputFormat::Text => Ok(render_text(&document.text)),
        OutputFormat::Json => render_json(document),
    }
}

/// Atomically write `contents` to `path` via a new temp file in the destination directory,
/// flush, and rename. Cleans up the temporary file on write or rename failure.
pub fn write_atomic(path: &Path, contents: &str) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let metadata = fs::metadata(parent).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            format!("output directory {} does not exist", parent.display())
        } else {
            format!("cannot access output directory {}: {err}", parent.display())
        }
    })?;
    if !metadata.is_dir() {
        return Err(format!(
            "output directory {} is not a directory",
            parent.display()
        ));
    }
    if path.file_name().is_none() {
        return Err(format!("output path {} has no file name", path.display()));
    }

    let mut opened = None;
    for _ in 0..128 {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".mg-asr-{}-{counter}.tmp", std::process::id()));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                opened = Some((candidate, file));
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(format!(
                    "failed to create temporary output file in {}: {err}",
                    parent.display()
                ));
            }
        }
    }

    let Some((temp_path, mut file)) = opened else {
        return Err(format!(
            "failed to allocate a unique temporary file in {}",
            parent.display()
        ));
    };

    let write_result = file
        .write_all(contents.as_bytes())
        .and_then(|()| file.flush());
    drop(file);

    if let Err(err) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(format!("failed to write output file: {err}"));
    }

    if let Err(err) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(format!(
            "failed to atomically replace output {}: {err}",
            path.display()
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mg_asr_core::{AsrEvent, Word, join_words};

    fn word(text: &str, start_ms: u64, end_ms: u64, join: bool) -> Word {
        Word {
            text: text.to_owned(),
            start_ms,
            end_ms,
            join,
        }
    }

    fn seg_out(index: usize, raw: &str, text: &str, stages: &[&str]) -> ProcessedSegment {
        ProcessedSegment {
            index,
            raw: raw.to_owned(),
            text: text.to_owned(),
            stages: stages.iter().map(|s| (*s).to_owned()).collect(),
            pending: false,
            fallback: None,
        }
    }

    #[test]
    fn render_text_always_ends_with_newline() {
        assert_eq!(render_text("hello world"), "hello world\n");
        assert_eq!(render_text(""), "\n");
    }

    #[test]
    fn build_document_joins_processed_boundaries_and_preserves_raw() {
        let mut transcript = Transcript::new(Language::En);
        // Reducer cuts on the first Commit after EOU, so EOU-first isolates segment 0.
        transcript.apply(AsrEvent::Eou {
            at_ms: 5,
            probability: 0.99,
        });
        let first = transcript.apply(AsrEvent::Commit {
            words: vec![word("hello", 10, 90, false)],
        });
        assert_eq!(first.finalized.len(), 1);
        transcript.apply(AsrEvent::Commit {
            words: vec![word("world", 100, 200, true)],
        });
        let delta = transcript.finish();
        assert_eq!(delta.finalized.len(), 1);
        assert_eq!(transcript.finalized_segments().len(), 2);

        let processed = vec![
            seg_out(0, "hello", "Hello", &["normalize"]),
            seg_out(
                1,
                "world",
                "world.",
                &["normalize", "en-sherpa-edge-punct-int8"],
            ),
        ];
        let doc = build_file_document(
            Language::En,
            Path::new("in.wav"),
            true,
            &transcript,
            &processed,
        );
        assert_eq!(doc.version, 1);
        assert_eq!(doc.source.kind, "file");
        assert_eq!(doc.source.path, "in.wav");
        assert_eq!(doc.raw.text, "helloworld");
        assert_eq!(doc.text, "Helloworld.");
        assert_eq!(
            doc.postprocessing.stages,
            vec!["normalize", "en-sherpa-edge-punct-int8"]
        );
        assert_eq!(doc.segments[1].processed, "world.");
        assert_eq!(doc.raw.words, transcript.raw_words());

        let disabled = build_file_document(
            Language::En,
            Path::new("in.wav"),
            false,
            &transcript,
            &[
                seg_out(0, "hello", "hello", &[]),
                seg_out(1, "world", "world", &[]),
            ],
        );
        assert_eq!(
            disabled.text,
            join_words(Language::En, transcript.raw_words())
        );
        assert!(!disabled.postprocessing.enabled);
        assert!(disabled.postprocessing.stages.is_empty());

        let punct_processed = vec![
            seg_out(0, "hello", "hello", &["normalize"]),
            seg_out(1, "world", ", world", &["normalize"]),
        ];
        let mut two = Transcript::new(Language::En);
        two.apply(AsrEvent::Eou {
            at_ms: 1,
            probability: 0.99,
        });
        two.apply(AsrEvent::Commit {
            words: vec![word("hello", 0, 50, false)],
        });
        two.apply(AsrEvent::Commit {
            words: vec![word("world", 50, 100, false)],
        });
        two.finish();
        assert_eq!(two.finalized_segments().len(), 2);
        let punct_doc = build_file_document(
            Language::En,
            Path::new("in.wav"),
            true,
            &two,
            &punct_processed,
        );
        assert_eq!(punct_doc.text, "hello, world");
    }

    #[test]
    fn json_and_atomic_write_round_trip_exact_bytes() {
        let mut transcript = Transcript::new(Language::En);
        transcript.apply(AsrEvent::Commit {
            words: vec![word("سلام", 0, 100, false)],
        });
        transcript.finish();
        let processed = vec![seg_out(0, "سلام", "سلام", &["normalize"])];
        let doc = build_file_document(
            Language::Fa,
            Path::new("/tmp/input.wav"),
            true,
            &transcript,
            &processed,
        );
        let json_text = render_json(&doc).unwrap();
        assert!(json_text.ends_with('\n'));
        assert!(json_text.contains("\n  \"version\": 1"));
        assert_eq!(render_document(&doc, OutputFormat::Text).unwrap(), "سلام\n");
        assert_eq!(
            render_document(&doc, OutputFormat::Json).unwrap(),
            json_text
        );

        let dir =
            std::env::temp_dir().join(format!("mg-asr-bin-export-unit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("export.json");
        write_atomic(&target, &json_text).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), json_text);
        write_atomic(&target, "second\n").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "second\n");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hostile_megabyte_text_and_control_characters_round_trip_and_leave_no_temp_on_error() {
        let hostile = format!(
            "-leading {}\n\n\t\"quoted\"\u{0001} {}",
            "سلام\u{200c}دنیا ".repeat(80_000),
            "x".repeat(64)
        );
        let mut transcript = Transcript::new(Language::En);
        transcript.apply(AsrEvent::Commit {
            words: vec![word(&hostile, 123, 456_789, false)],
        });
        transcript.finish();
        let mut p = seg_out(0, &hostile, &hostile, &[]);
        p.fallback = None;
        let doc = build_file_document(
            Language::En,
            Path::new("/tmp/hostile.wav"),
            false,
            &transcript,
            &[p],
        );
        let json_text = render_json(&doc).unwrap();
        let parsed: mg_asr_core::ExportDocument = serde_json::from_str(&json_text).unwrap();
        assert_eq!(parsed, doc);

        let root =
            std::env::temp_dir().join(format!("mg-asr-hostile-export-unit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let target = root.join("hostile.json");
        write_atomic(&target, &json_text).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), json_text);

        // Renaming a temp file onto a non-empty directory fails and removes the temp file.
        let existing_dir = root.join("occupied");
        fs::create_dir_all(existing_dir.join("child")).unwrap();
        assert!(write_atomic(&existing_dir, "replacement").is_err());
        let leftovers: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp leftovers: {leftovers:?}");
        fs::remove_dir_all(&root).unwrap();
    }
}
