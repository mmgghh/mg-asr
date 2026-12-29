//! Pure, test-friendly helpers for the optional Persian insert-only
//! punctuation overlay (label application, word-boundary insertion, windowing,
//! and the word-equivalence guard). No ONNX/tokenizer dependencies.

use crate::error::PostError;
use crate::guard::words_equivalent;

/// Punctuator identifier recorded in `ProcessedSegment::stages`.
pub const PERSIAN_PUNCTUATOR_ID: &str = "fa-horizon-punct-small-int8";

/// Maximum words fed to the model in one window before splitting.
pub const MAX_WINDOW_WORDS: usize = 50;
/// Left-overlap (in words) between consecutive windows.
pub const OVERLAP_WORDS: usize = 8;

/// Split `text` into whitespace-delimited word byte spans `(start, end)`.
///
/// ZWNJ (`U+200C`), ZWJ, and other formatting characters are treated as part of
/// a word, never as separators, so a word containing a ZWNJ keeps a single span.
pub fn split_word_spans(text: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut start: Option<usize> = None;
    for (idx, ch) in text.char_indices() {
        if ch.is_whitespace() {
            if let Some(start_idx) = start.take() {
                spans.push((start_idx, idx));
            }
        } else if start.is_none() {
            start = Some(idx);
        }
    }
    if let Some(start_idx) = start {
        spans.push((start_idx, text.len()));
    }
    spans
}

/// Reassemble `text` by inserting each word's mark (if any) immediately after
/// the word, preserving every input byte and all original whitespace.
pub fn reassemble(text: &str, spans: &[(usize, usize)], marks: &[Option<String>]) -> String {
    let extra: usize = marks
        .iter()
        .filter_map(|m| m.as_ref().map(String::len))
        .sum();
    let mut out = String::with_capacity(text.len() + extra);
    let mut cursor = 0usize;
    for (idx, &(_, end)) in spans.iter().enumerate() {
        out.push_str(&text[cursor..end]);
        if let Some(mark) = &marks[idx] {
            out.push_str(mark);
        }
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    out
}

fn is_arabic_script(c: char) -> bool {
    matches!(
        c,
        '\u{0600}'..='\u{06FF}' | '\u{0750}'..='\u{077F}' | '\u{08A0}'..='\u{08FF}'
    )
}

/// Render a recorded mark string next to the previous character, using Persian
/// marks when the character is Arabic-script. The dash mark (`-`) is dropped
/// because research marks it unreliable.
pub fn render_mark(label_mark: Option<&str>, prev_char: char) -> Option<String> {
    let mark = label_mark?;
    match mark {
        "." => Some(".".to_owned()),
        "," => Some(
            if is_arabic_script(prev_char) {
                "،"
            } else {
                ","
            }
            .to_owned(),
        ),
        "?" => Some(
            if is_arabic_script(prev_char) {
                "؟"
            } else {
                "?"
            }
            .to_owned(),
        ),
        ":" => Some(":".to_owned()),
        "-" => None,
        _ => None,
    }
}

/// Map per-token predicted labels to one trailing mark per word.
///
/// A mark is attached only when a labelled token's end byte is at a word
/// boundary (followed by whitespace or end of text), so marks are never inserted
/// into the middle of a word and multi-token words receive at most the mark
/// predicted on their final token.
pub fn word_marks_from_tokens(
    text: &str,
    offsets: &[(usize, usize)],
    token_labels: &[usize],
    marks_map: &[Option<String>],
) -> Result<Vec<Option<String>>, PostError> {
    let spans = split_word_spans(text);
    let mut result = vec![None; spans.len()];

    for (token_index, &(start, end)) in offsets.iter().enumerate() {
        if end <= start {
            continue;
        }
        let Some(&label) = token_labels.get(token_index) else {
            continue;
        };
        let mark = match marks_map.get(label) {
            Some(Some(mark)) => mark,
            _ => continue,
        };
        // Only word-boundary marks: next character must be whitespace or EOF.
        if let Some(next) = text[end..].chars().next()
            && !next.is_whitespace()
        {
            continue;
        }
        let prev_char = text[..end].chars().next_back().unwrap_or(' ');
        let Some(rendered) = render_mark(Some(mark.as_str()), prev_char) else {
            continue;
        };
        if let Some(word_index) = spans.iter().position(|&(_, word_end)| word_end == end)
            && result[word_index].is_none()
        {
            result[word_index] = Some(rendered);
        }
    }

    Ok(result)
}

/// Split `text` into overlapping word windows and merge per-word marks, taking
/// marks from each window's non-overlapping side only.
///
/// `classify` must return exactly one mark entry per word in the window.
pub fn punctuate_windows<F>(
    text: &str,
    max_words: usize,
    overlap_words: usize,
    mut classify: F,
) -> Result<String, PostError>
where
    F: FnMut(&[&str]) -> Result<Vec<Option<String>>, PostError>,
{
    if max_words == 0 {
        return Err(PostError::PunctuatorFailed(
            "window size must be at least 1 word".to_owned(),
        ));
    }
    let spans = split_word_spans(text);
    if spans.is_empty() {
        return Ok(text.to_owned());
    }
    let words: Vec<&str> = spans
        .iter()
        .map(|&(start, end)| &text[start..end])
        .collect();
    let windows = build_windows(words.len(), max_words, overlap_words);

    let mut marks: Vec<Option<String>> = vec![None; words.len()];
    for (start, end, assign_start) in windows {
        let window_words = &words[start..end];
        let window_marks = classify(window_words)?;
        if window_marks.len() != window_words.len() {
            return Err(PostError::PunctuatorFailed(format!(
                "classifier returned {} marks for {} words",
                window_marks.len(),
                window_words.len()
            )));
        }
        for (offset, mark) in window_marks.into_iter().enumerate() {
            let word_index = start + offset;
            // Skip the left-overlap region of later windows: those words already
            // received their mark from the earlier window's non-overlap side.
            if word_index < assign_start {
                continue;
            }
            if marks[word_index].is_none() {
                marks[word_index] = mark;
            }
        }
    }

    let out = reassemble(text, &spans, &marks);
    if !words_equivalent(text, &out) {
        return Err(PostError::PunctuatorFailed(
            "punctuation changed or dropped words".to_owned(),
        ));
    }
    Ok(out)
}

/// Build `(start, end, assign_start)` word windows. `assign_start` is the first
/// word index in this window whose mark is authoritative (the non-overlap side).
fn build_windows(
    word_count: usize,
    max_words: usize,
    overlap_words: usize,
) -> Vec<(usize, usize, usize)> {
    if word_count == 0 {
        return Vec::new();
    }
    let overlap = overlap_words.min(max_words);
    let step = max_words - overlap;
    let mut windows = Vec::new();
    let mut start = 0usize;
    while start < word_count {
        let end = (start + max_words).min(word_count);
        let assign_start = if start == 0 {
            start
        } else {
            (start + overlap).min(end)
        };
        windows.push((start, end, assign_start));
        if end == word_count {
            break;
        }
        start += step.max(1);
    }
    windows
}
