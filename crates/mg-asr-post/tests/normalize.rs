//! Normalization tests for English and Persian display text.

use mg_asr_core::Language;
use mg_asr_post::normalize;

#[test]
fn english_collapses_whitespace_and_fixes_punctuation_spacing() {
    assert_eq!(
        normalize(Language::En, "  hello ,  world  "),
        "hello, world"
    );
    assert_eq!(
        normalize(Language::En, "hello\t\n\r\n  world"),
        "hello world"
    );
    assert_eq!(normalize(Language::En, "foo . bar ; baz"), "foo. bar; baz");
}

#[test]
fn english_leaves_word_case_unchanged() {
    assert_eq!(
        normalize(Language::En, "  Hello  WORLD  rust  "),
        "Hello WORLD rust"
    );
    assert_eq!(
        normalize(Language::En, "OpenAI and iPhone"),
        "OpenAI and iPhone"
    );
}

#[test]
fn english_adds_one_space_after_punctuation_before_non_space() {
    assert_eq!(normalize(Language::En, "Hello,world"), "Hello, world");
    assert_eq!(
        normalize(Language::En, "Hi!Are you there?Yes: fine; ok"),
        "Hi! Are you there? Yes: fine; ok"
    );
}

#[test]
fn normalize_handles_empty_and_whitespace_only_inputs() {
    assert_eq!(normalize(Language::En, ""), "");
    assert_eq!(normalize(Language::En, " \t\n\r  "), "");
    assert_eq!(normalize(Language::Fa, "\u{00a0}\t "), "");
}

#[test]
fn persian_maps_arabic_characters_and_spaces() {
    assert_eq!(
        normalize(Language::Fa, "كتاب  من  ،  خوب  است ."),
        "کتاب من، خوب است."
    );
}

#[test]
fn persian_maps_all_explicit_arabic_letters() {
    // Arabic yeh U+064A -> Persian yeh U+06CC.
    assert_eq!(normalize(Language::Fa, "\u{064a}"), "\u{06cc}");
    assert_eq!(normalize(Language::Fa, "علي"), "علی");
    // Alef maksura U+0649 -> Persian yeh U+06CC.
    assert_eq!(normalize(Language::Fa, "\u{0649}"), "\u{06cc}");
    assert_eq!(
        normalize(Language::Fa, "\u{0645}\u{0635}\u{0637}\u{0649}"),
        "\u{0645}\u{0635}\u{0637}\u{06cc}"
    );
    // Arabic kaf U+0643 -> Persian keheh U+06A9.
    assert_eq!(normalize(Language::Fa, "\u{0643}"), "\u{06a9}");
    // Teh marbuta U+0629 -> heh U+0647.
    assert_eq!(normalize(Language::Fa, "\u{0629}"), "\u{0647}");
    assert_eq!(normalize(Language::Fa, "كتابة"), "کتابه");
}

#[test]
fn persian_nfkc_unifies_presentation_forms_then_maps() {
    // Isolated presentation form of kaf (U+FED9) decomposes to U+0643 under NFKC.
    assert_eq!(normalize(Language::Fa, "\u{fed9}"), "\u{06a9}");
    // Isolated presentation form of teh marbuta (U+FE93) decomposes to U+0629.
    assert_eq!(normalize(Language::Fa, "\u{fe93}"), "\u{0647}");
}

#[test]
fn normalize_applies_nfkc_compatibility_decomposition() {
    assert_eq!(
        normalize(Language::En, "Ｈｅｌｌｏ　ｗｏｒｌｄ"),
        "Hello world"
    );
    assert_eq!(normalize(Language::En, "hello\u{00a0}world"), "hello world");
}

#[test]
fn persian_preserves_zwnj_and_never_adds_it() {
    let with_zwnj = "می\u{200c}روم";
    let normalized = normalize(Language::Fa, with_zwnj);
    assert_eq!(normalized, with_zwnj);
    assert_eq!(normalized.matches('\u{200c}').count(), 1);

    // Spaced input stays spaced: normalization does not insert ZWNJ.
    assert_eq!(normalize(Language::Fa, "خانه ها"), "خانه ها");
    assert_eq!(
        normalize(Language::Fa, "نمی\u{200c}خواهم  و  کتاب\u{200c}ها"),
        "نمی\u{200c}خواهم و کتاب\u{200c}ها"
    );
}

#[test]
fn persian_preserves_colloquial_forms_digits_and_punctuation() {
    assert_eq!(
        normalize(Language::Fa, "میشه  بیای  خونه  ما"),
        "میشه بیای خونه ما"
    );
    assert_eq!(normalize(Language::Fa, "یه  اگه  داره"), "یه اگه داره");

    // Existing digit scripts are preserved as-is.
    assert_eq!(
        normalize(Language::Fa, "شماره  ۰۹۱۲  و  123"),
        "شماره ۰۹۱۲ و 123"
    );

    // Punctuation is never stripped and no terminal mark is invented.
    assert_eq!(
        normalize(Language::Fa, "سلام، دنیا! چطور هستی؟"),
        "سلام، دنیا! چطور هستی؟"
    );
    assert_eq!(normalize(Language::Fa, "سلام"), "سلام");
    assert_eq!(normalize(Language::En, "hello"), "hello");
}

#[test]
fn persian_spacing_handles_persian_and_latin_marks() {
    assert_eq!(
        normalize(Language::Fa, "سلام ،دنیا ؛ خوب ؟ آره : بله ."),
        "سلام، دنیا؛ خوب؟ آره: بله."
    );
    assert_eq!(
        normalize(Language::Fa, "ببخشید , این چیه ؟"),
        "ببخشید, این چیه؟"
    );
}
