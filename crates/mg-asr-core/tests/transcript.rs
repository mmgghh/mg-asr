use mg_asr_core::{
    AsrEvent, FinalizedSegment, Language, PostprocSettings, Transcript, Word, join_words,
};

fn word(text: &str, start_ms: u64, end_ms: u64, join: bool) -> Word {
    Word {
        text: text.to_owned(),
        start_ms,
        end_ms,
        join,
    }
}

#[test]
fn eou_then_commit_closes_segment_and_keeps_raw_words() {
    let mut t = Transcript::new(Language::En);
    t.apply(AsrEvent::Commit {
        words: vec![word("hello", 0, 300, false)],
    });
    t.apply(AsrEvent::Partial {
        open: vec![word("world", 400, 800, false)],
        tail: vec![],
    });
    assert!(
        t.apply(AsrEvent::Eou {
            at_ms: 1000,
            probability: 0.9
        })
        .finalized
        .is_empty()
    );
    let d = t.apply(AsrEvent::Commit {
        words: vec![word("world", 400, 800, false)],
    });
    assert_eq!(d.finalized.len(), 1);
    assert_eq!(d.finalized[0].words.len(), 2);
    assert_eq!(t.partial_text(), "");
    assert_eq!(t.finalized_segments().len(), 1);
}

#[test]
fn mid_sentence_commit_does_not_finalize() {
    let mut t = Transcript::new(Language::En);
    let d1 = t.apply(AsrEvent::Commit {
        words: vec![
            word("hello", 10, 200, false),
            word("brave", 210, 400, false),
        ],
    });
    assert!(d1.changed);
    assert!(d1.finalized.is_empty());

    let d2 = t.apply(AsrEvent::Commit {
        words: vec![word("world", 500, 800, false)],
    });
    assert!(d2.changed);
    assert!(d2.finalized.is_empty());
    assert!(t.finalized_segments().is_empty());
    assert!(t.has_unfinalized_words());
    assert_eq!(t.committed_text(), "hello brave world");
    assert_eq!(t.raw_words().len(), 3);
}

#[test]
fn eou_with_probability_at_most_half_does_not_close() {
    for p in [0.0, 0.2, 0.5] {
        let mut t = Transcript::new(Language::En);
        t.apply(AsrEvent::Commit {
            words: vec![word("hello", 0, 300, false)],
        });
        let eou = t.apply(AsrEvent::Eou {
            at_ms: 500,
            probability: p,
        });
        assert!(eou.finalized.is_empty());
        assert!(!eou.changed);

        let commit = t.apply(AsrEvent::Commit {
            words: vec![word("world", 600, 900, false)],
        });
        assert!(commit.changed);
        assert!(commit.finalized.is_empty());
        assert!(t.finalized_segments().is_empty());
        assert!(t.has_unfinalized_words());
        assert_eq!(t.committed_text(), "hello world");
    }
}

#[test]
fn finish_finalizes_only_unfinalized_tail_and_is_idempotent() {
    let mut t = Transcript::new(Language::En);
    t.apply(AsrEvent::Commit {
        words: vec![word("one", 0, 100, false), word("two", 150, 250, false)],
    });
    t.apply(AsrEvent::Eou {
        at_ms: 300,
        probability: 0.95,
    });
    let d = t.apply(AsrEvent::Commit { words: vec![] });
    assert_eq!(d.finalized.len(), 1);
    assert_eq!(d.finalized[0].index, 0);
    assert_eq!(d.finalized[0].language, Language::En);
    assert_eq!(d.finalized[0].words.len(), 2);
    assert!(!t.has_unfinalized_words());

    let already_finalized = t.finalized_segments().to_vec();

    t.apply(AsrEvent::Commit {
        words: vec![word("three", 300, 450, false)],
    });
    let committed_before = t.raw_words().to_vec();
    t.apply(AsrEvent::Partial {
        open: vec![word("four", 460, 600, false)],
        tail: vec![word("five", 610, 700, false)],
    });
    assert!(t.has_unfinalized_words());

    let fin = t.finish();
    assert!(fin.changed);
    assert_eq!(fin.finalized.len(), 1);
    assert_eq!(fin.finalized[0].index, 1);
    assert_eq!(fin.finalized[0].language, Language::En);
    assert_eq!(
        fin.finalized[0].words,
        vec![word("three", 300, 450, false)],
        "finish() must finalize only unfinalized committed words, not the partial"
    );
    assert_eq!(t.finalized_segments().len(), 2);
    assert_eq!(t.finalized_segments()[0], already_finalized[0]);
    assert_eq!(
        t.raw_words(),
        committed_before.as_slice(),
        "raw words keep only committed words"
    );
    assert_eq!(t.committed_text(), "one two three");
    assert_eq!(t.partial_text(), "");
    assert!(t.partial_words().is_empty());
    assert!(!t.has_unfinalized_words());

    let second = t.finish();
    assert!(!second.changed);
    assert!(second.finalized.is_empty());
    assert_eq!(t.finalized_segments().len(), 2);
}

#[test]
fn finish_with_only_partial_clears_partial_without_creating_segment() {
    let mut t = Transcript::new(Language::En);
    t.apply(AsrEvent::Partial {
        open: vec![word("draft", 0, 200, false)],
        tail: vec![],
    });
    let fin = t.finish();
    assert!(fin.changed);
    assert!(fin.finalized.is_empty());
    assert!(t.finalized_segments().is_empty());
    assert!(t.raw_words().is_empty());
    assert_eq!(t.partial_text(), "");
    assert!(t.partial_words().is_empty());
}

#[test]
fn join_true_suppresses_space() {
    let words = vec![
        word("hello", 0, 100, false),
        word("world", 100, 200, true),
        word("!", 200, 210, true),
        word("again", 300, 400, false),
        word("?", 400, 410, true),
    ];
    assert_eq!(join_words(Language::En, &words), "helloworld! again?");
    assert_eq!(join_words(Language::Fa, &words), "helloworld! again?");
    assert_eq!(join_words(Language::En, &[]), "");

    let fa_words = vec![
        word("سلام", 0, 100, false),
        word("دنیا", 120, 200, false),
        word("!", 200, 210, true),
    ];
    assert_eq!(join_words(Language::Fa, &fa_words), "سلام دنیا!");
    assert_eq!(
        join_words(
            Language::Fa,
            &[
                word("می", 0, 100, false),
                word("\u{200c}روم", 100, 200, true)
            ]
        ),
        "می\u{200c}روم"
    );
}

#[test]
fn empty_session_finalizes_zero_segments() {
    let mut t = Transcript::new(Language::Fa);
    assert_eq!(t.raw_words(), &[]);
    assert_eq!(t.partial_words(), Vec::<&Word>::new());
    assert_eq!(t.committed_text(), "");
    assert_eq!(t.partial_text(), "");
    assert!(t.finalized_segments().is_empty());
    assert!(!t.has_unfinalized_words());

    assert!(
        t.apply(AsrEvent::Eou {
            at_ms: 0,
            probability: 0.99
        })
        .finalized
        .is_empty()
    );
    let fin = t.finish();
    assert!(!fin.changed);
    assert!(fin.finalized.is_empty());
    assert!(t.finalized_segments().is_empty());
}

#[test]
fn partial_updates_replace_previous_partial() {
    let mut t = Transcript::new(Language::En);
    t.apply(AsrEvent::Commit {
        words: vec![word("committed", 0, 100, false)],
    });

    let d1 = t.apply(AsrEvent::Partial {
        open: vec![word("open", 100, 200, false)],
        tail: vec![word("tail", 210, 300, false)],
    });
    assert!(d1.changed);
    assert!(d1.finalized.is_empty());
    assert_eq!(t.partial_text(), "open tail");
    assert_eq!(
        t.partial_words(),
        vec![
            &word("open", 100, 200, false),
            &word("tail", 210, 300, false)
        ]
    );
    assert_eq!(t.committed_text(), "committed");
    assert!(t.finalized_segments().is_empty());

    let d2 = t.apply(AsrEvent::Partial {
        open: vec![word("new", 400, 500, false)],
        tail: vec![],
    });
    assert!(d2.changed);
    assert_eq!(t.partial_text(), "new");
    assert_eq!(t.partial_words().len(), 1);
    assert_eq!(t.partial_words()[0].text, "new");

    // Re-applying an identical partial does not change visible state.
    let d3 = t.apply(AsrEvent::Partial {
        open: vec![word("new", 400, 500, false)],
        tail: vec![],
    });
    assert!(!d3.changed);

    let d4 = t.apply(AsrEvent::Partial {
        open: vec![],
        tail: vec![],
    });
    assert!(d4.changed);
    assert_eq!(t.partial_text(), "");
    assert!(t.partial_words().is_empty());
    assert_eq!(t.committed_text(), "committed");
}

#[test]
fn partial_text_joins_open_then_tail_respecting_join_flags() {
    let mut t = Transcript::new(Language::En);
    t.apply(AsrEvent::Partial {
        open: vec![word("un", 0, 100, false), word("believ", 100, 200, true)],
        tail: vec![word("able", 200, 300, true), word("now", 310, 400, false)],
    });
    assert_eq!(t.partial_text(), "unbelievable now");
    assert_eq!(t.partial_words().len(), 4);
    assert_eq!(t.partial_words()[0].text, "un");
    assert_eq!(t.partial_words()[3].text, "now");
    assert_eq!(t.committed_text(), "");
}

#[test]
fn word_timestamps_join_and_language_are_preserved_and_immutable() {
    let mut t = Transcript::new(Language::Fa);
    let w1 = Word {
        text: "سلام".to_string(),
        start_ms: 123,
        end_ms: 456,
        join: false,
    };
    let w2 = Word {
        text: "دنیا".to_string(),
        start_ms: 460,
        end_ms: 789,
        join: false,
    };
    let w3 = Word {
        text: "!".to_string(),
        start_ms: 790,
        end_ms: 800,
        join: true,
    };

    t.apply(AsrEvent::Commit {
        words: vec![w1.clone(), w2.clone()],
    });
    t.apply(AsrEvent::Eou {
        at_ms: 850,
        probability: 0.99,
    });
    t.apply(AsrEvent::Commit {
        words: vec![w3.clone()],
    });

    assert_eq!(t.raw_words(), &[w1.clone(), w2.clone(), w3.clone()]);
    assert_eq!(t.raw_words()[0].start_ms, 123);
    assert_eq!(t.raw_words()[0].end_ms, 456);
    assert!(!t.raw_words()[0].join);
    assert!(t.raw_words()[2].join);
    assert_eq!(t.committed_text(), "سلام دنیا!");

    let seg0_expected = FinalizedSegment {
        index: 0,
        language: Language::Fa,
        words: vec![w1.clone(), w2.clone(), w3.clone()],
    };
    assert_eq!(t.finalized_segments(), std::slice::from_ref(&seg0_expected));
    assert_eq!(t.finalized_segments()[0].words[0].start_ms, 123);
    assert!(t.finalized_segments()[0].words[2].join);

    // Later events never mutate earlier finalized segments or earlier raw words.
    t.apply(AsrEvent::Commit {
        words: vec![word("بعد", 900, 1000, false)],
    });
    t.apply(AsrEvent::Partial {
        open: vec![word("پیش", 1010, 1100, false)],
        tail: vec![],
    });
    assert_eq!(t.finalized_segments(), &[seg0_expected]);
    assert_eq!(&t.raw_words()[..3], &[w1, w2, w3]);

    let fin = t.finish();
    assert_eq!(fin.finalized.len(), 1);
    assert_eq!(fin.finalized[0].index, 1);
    assert_eq!(fin.finalized[0].language, Language::Fa);
    assert_eq!(fin.finalized[0].words, vec![word("بعد", 900, 1000, false)]);
    assert_eq!(t.partial_text(), "");
}

#[test]
fn eou_segments_and_finish_cut_sequential_segments() {
    let mut t = Transcript::new(Language::En);
    // An Eou closes only once on the next commit, through the new end.
    t.apply(AsrEvent::Commit {
        words: vec![word("a", 0, 100, false)],
    });
    t.apply(AsrEvent::Eou {
        at_ms: 120,
        probability: 0.8,
    });
    t.apply(AsrEvent::Eou {
        at_ms: 130,
        probability: 0.95,
    });
    let d0 = t.apply(AsrEvent::Commit {
        words: vec![word("b", 200, 300, false)],
    });
    assert_eq!(d0.finalized.len(), 1);
    assert_eq!(d0.finalized[0].words.len(), 2);

    // Without a new Eou, subsequent commits stay unfinalized.
    let d1 = t.apply(AsrEvent::Commit {
        words: vec![word("c", 400, 500, false)],
    });
    assert!(d1.finalized.is_empty());
    assert!(t.has_unfinalized_words());

    t.apply(AsrEvent::Eou {
        at_ms: 550,
        probability: 0.7,
    });
    let d2 = t.apply(AsrEvent::Commit {
        words: vec![word("d", 600, 700, false)],
    });
    assert_eq!(d2.finalized.len(), 1);
    assert_eq!(d2.finalized[0].index, 1);
    assert_eq!(
        d2.finalized[0].words,
        vec![word("c", 400, 500, false), word("d", 600, 700, false)]
    );
    assert!(!t.has_unfinalized_words());
    assert_eq!(t.raw_words().len(), 4);
    assert_eq!(t.committed_text(), "a b c d");
}

#[test]
fn eou_above_half_sets_pending_eou_without_visible_change() {
    let mut t = Transcript::new(Language::En);
    t.apply(AsrEvent::Commit {
        words: vec![word("hello", 0, 100, false)],
    });
    let eou = t.apply(AsrEvent::Eou {
        at_ms: 150,
        probability: 0.51,
    });
    assert!(!eou.changed);
    assert!(eou.finalized.is_empty());
    assert!(t.has_unfinalized_words());
    assert_eq!(t.committed_text(), "hello");
}

#[test]
fn empty_commit_without_pending_state_does_not_report_change() {
    let mut t = Transcript::new(Language::En);
    let d = t.apply(AsrEvent::Commit { words: vec![] });
    assert!(!d.changed);
    assert!(d.finalized.is_empty());
}

#[test]
fn commit_clears_partial_and_marks_delta_changed() {
    let mut t = Transcript::new(Language::En);
    t.apply(AsrEvent::Partial {
        open: vec![word("draft", 0, 100, false)],
        tail: vec![],
    });
    let d = t.apply(AsrEvent::Commit {
        words: vec![word("final", 0, 100, false)],
    });
    assert!(d.changed);
    assert_eq!(t.partial_text(), "");
    assert!(t.partial_words().is_empty());
    assert_eq!(t.committed_text(), "final");
}

#[test]
fn postproc_settings_defaults_match_plan() {
    let s = PostprocSettings::default();
    assert!(s.enabled);
    assert!(s.normalize);
    assert!(s.english_punctuation);
    assert!(!s.persian_punctuation);
}
