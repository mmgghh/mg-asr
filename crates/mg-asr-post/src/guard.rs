use unicode_categories::UnicodeCategories;

fn is_stripped_punctuation(c: char) -> bool {
    c.is_ascii_punctuation() || c.is_punctuation()
}

fn stripped_lower(text: &str) -> String {
    text.chars()
        .filter(|c| !is_stripped_punctuation(*c))
        .flat_map(char::to_lowercase)
        .collect()
}

/// Returns `true` when `a` and `b` contain the same sequence of words after
/// stripping punctuation and case-folding, splitting only on whitespace.
///
/// ZWNJ (`U+200C`) is neither punctuation nor whitespace, so it stays inside
/// tokens: inserting, removing, or replacing a ZWNJ with a space changes the
/// token sequence and fails the guard.
pub fn words_equivalent(a: &str, b: &str) -> bool {
    let a_clean = stripped_lower(a);
    let b_clean = stripped_lower(b);
    a_clean.split_whitespace().eq(b_clean.split_whitespace())
}
