use mg_asr_core::Language;
use unicode_normalization::UnicodeNormalization;

/// Punctuation marks listed in the display spacing contract: never preceded by
/// a space, and followed by one space before a following non-space character.
fn is_tight_punctuation(c: char) -> bool {
    matches!(c, '.' | ',' | '!' | '?' | ':' | ';' | '،' | '؛' | '؟')
}

fn map_persian_char(c: char) -> char {
    match c {
        // Arabic yeh and alef maksura -> Persian yeh.
        '\u{064a}' | '\u{0649}' => '\u{06cc}',
        // Arabic kaf -> Persian keheh.
        '\u{0643}' => '\u{06a9}',
        // Teh marbuta -> heh.
        '\u{0629}' => '\u{0647}',
        other => other,
    }
}

/// Deterministically normalizes display text for a segment language.
///
/// Applies Unicode NFKC plus Persian letter unification (`ي→ی`, `ى→ی`, `ك→ک`,
/// `ة→ه` for `Language::Fa`), collapses all whitespace runs to single ASCII
/// spaces, trims leading/trailing whitespace, and normalizes spacing around
/// `.,!?;:،؛؟` (no space before, one space after when followed by a non-space
/// character). Word case, ZWNJ, colloquial forms, digit script, and punctuation
/// presence are preserved; no ZWNJ is inserted or removed.
pub fn normalize(language: Language, input: &str) -> String {
    let map_persian = language == Language::Fa;
    let chars = input
        .nfkc()
        .map(move |c| if map_persian { map_persian_char(c) } else { c });

    let mut out = String::with_capacity(input.len());
    let mut last_emitted: Option<char> = None;
    let mut pending_space = false;

    for c in chars {
        if c.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }

        let need_space = if out.is_empty() || is_tight_punctuation(c) {
            false
        } else {
            pending_space || last_emitted.is_some_and(is_tight_punctuation)
        };
        if need_space {
            out.push(' ');
        }
        out.push(c);
        last_emitted = Some(c);
        pending_space = false;
    }

    out
}
