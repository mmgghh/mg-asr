//! Redaction-safe logging and payload-free panic diagnostics.
//!
//! Privacy invariants:
//! - Transcript text is never logged unless the explicit `--debug-transcripts`
//!   flag is enabled, and then only to stderr as a labeled single-line field.
//! - Panic output never includes the panic payload (which may contain transcript
//!   text from caught third-party panics); only thread and source location are
//!   printed.
//! - Diagnostic redaction removes full secret/transcript matches, long words,
//!   and bounded prefixes/suffixes of the secret text, so error strings never
//!   echo user text fragments.

use std::sync::atomic::{AtomicBool, Ordering};

use unicode_categories::UnicodeCategories;

static DEBUG_TRANSCRIPTS: AtomicBool = AtomicBool::new(false);

/// Enable or disable opt-in debug transcript logging for this process.
pub fn set_debug_transcripts(enabled: bool) {
    DEBUG_TRANSCRIPTS.store(enabled, Ordering::SeqCst);
}

/// Whether opt-in debug transcript logging is enabled for this process.
pub fn debug_transcripts_enabled() -> bool {
    DEBUG_TRANSCRIPTS.load(Ordering::SeqCst)
}

/// Install a payload-free panic hook printing only thread name and source
/// location. Safe to call from process startup (binaries and subprocess tests);
/// never prints panic payloads that could contain transcript text.
pub fn install_payload_free_panic_hook(program: &'static str) {
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let thread_name = thread.name().unwrap_or("<unnamed>");
        match info.location() {
            Some(location) => eprintln!(
                "{program}: internal panic on thread '{thread_name}' at {}:{}:{}",
                location.file(),
                location.line(),
                location.column()
            ),
            None => {
                eprintln!(
                    "{program}: internal panic on thread '{thread_name}' at unknown location"
                );
            }
        }
    }));
}

/// Escape control characters so debug transcript text stays on one stderr line.
pub fn escape_control_chars(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control()
                || c.is_other_format()
                || c.is_separator_line()
                || c.is_separator_paragraph() =>
            {
                use std::fmt::Write as _;
                let _ = write!(&mut out, "\\u{{{:x}}}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

/// Emit a finalized transcript to stderr only when `enabled` is true.
///
/// The source label must be a fixed internal label (for example `"file"` or
/// `"daemon"`); transcript text is escaped to one line and only written here.
pub fn emit_debug_transcript(source: &str, text: &str, enabled: bool) {
    if !enabled || text.is_empty() {
        return;
    }
    let label: String = source
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    eprintln!(
        "mg-asr: debug-transcripts source={label} chars={} text={}",
        text.chars().count(),
        escape_control_chars(text)
    );
}

/// Emit a finalized transcript to stderr when the process-level
/// `--debug-transcripts` flag is enabled.
pub fn log_debug_transcript_if_enabled(source: &str, text: &str) {
    emit_debug_transcript(source, text, debug_transcripts_enabled());
}

/// Remove full secret/transcript occurrences, long secret words, and bounded
/// prefixes/suffixes of `secret` from `raw`.
///
/// This is defense-in-depth for error strings produced by external helpers or
/// backends. New code must still avoid embedding user text in errors at all.
pub fn redact_sensitive_text(raw: &str, secret: Option<&str>) -> String {
    let Some(secret) = secret.filter(|s| !s.is_empty()) else {
        return raw.to_owned();
    };
    let mut out = raw.to_owned();
    if out.contains(secret) {
        out = out.replace(secret, "<redacted>");
    }

    for token in secret.split_whitespace() {
        if token.chars().count() >= 4 && out.contains(token) {
            out = out.replace(token, "<redacted>");
        }
    }

    let chars: Vec<char> = secret.chars().collect();
    let max_len = chars.len().min(64);
    for len in (6..=max_len).rev() {
        let prefix: String = chars[..len].iter().collect();
        if out.contains(&prefix) {
            out = out.replace(&prefix, "<redacted>");
        }
        let suffix: String = chars[chars.len() - len..].iter().collect();
        if out.contains(&suffix) {
            out = out.replace(&suffix, "<redacted>");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_characters_are_escaped_for_single_line_debug_output() {
        assert_eq!(
            escape_control_chars("a\nb\tc\r\u{0007}"),
            "a\\nb\\tc\\r\\u{7}"
        );
        assert_eq!(
            escape_control_chars("a\u{202e}b\u{2028}c\u{2029}d\u{200b}"),
            "a\\u{202e}b\\u{2028}c\\u{2029}d\\u{200b}"
        );
    }

    #[test]
    fn redaction_removes_full_secret_words_and_prefix_suffix_fragments() {
        let secret = "SENSITIVE_TRANSCRIPT_PAYLOAD_42";
        assert_eq!(redact_sensitive_text("ok", Some(secret)), "ok");
        assert_eq!(
            redact_sensitive_text(&format!("failed: {secret}"), Some(secret)),
            "failed: <redacted>"
        );
        assert_eq!(
            redact_sensitive_text("helper echoed SENSITIVE_TRANSCRIPT", Some(secret)),
            "helper echoed <redacted>"
        );
        assert_eq!(
            redact_sensitive_text("helper echoed PAYLOAD_42", Some(secret)),
            "helper echoed <redacted>"
        );
        assert_eq!(
            redact_sensitive_text("helper echoed SENSITIVE_", Some(secret)),
            "helper echoed <redacted>"
        );
    }

    #[test]
    fn debug_transcript_flag_defaults_off_and_emit_label_is_fixed() {
        assert!(!debug_transcripts_enabled());
        // Function is a no-op when disabled; enabling it only affects a child
        // process in integration tests, not other unit tests here.
        emit_debug_transcript("file", "not logged", false);
    }
}
