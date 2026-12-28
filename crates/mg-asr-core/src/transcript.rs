use serde::{Deserialize, Serialize};

use crate::Language;

/// One immutable raw recognized word with its timestamps and joining flag.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Word {
    pub text: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub join: bool,
}

/// Streaming recognition events consumed by [`Transcript`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AsrEvent {
    Commit { words: Vec<Word> },
    Partial { open: Vec<Word>, tail: Vec<Word> },
    Eou { at_ms: u64, probability: f32 },
}

/// Committed words closed together by end-of-utterance or [`Transcript::finish`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinalizedSegment {
    pub index: usize,
    pub language: Language,
    pub words: Vec<Word>,
}

/// Visible-state change and newly finalized segments from an update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptDelta {
    pub changed: bool,
    pub finalized: Vec<FinalizedSegment>,
}

/// Accumulates immutable raw committed words plus derived partial and finalized views.
#[derive(Debug, Clone)]
pub struct Transcript {
    language: Language,
    committed: Vec<Word>,
    partial_open: Vec<Word>,
    partial_tail: Vec<Word>,
    finalized: Vec<FinalizedSegment>,
    finalized_words: usize,
    pending_eou: bool,
}

impl Transcript {
    /// Create an empty transcript for a single session `language`.
    pub fn new(language: Language) -> Self {
        Self {
            language,
            committed: Vec::new(),
            partial_open: Vec::new(),
            partial_tail: Vec::new(),
            finalized: Vec::new(),
            finalized_words: 0,
            pending_eou: false,
        }
    }

    /// Apply one recognition event without mutating previously committed or finalized words.
    pub fn apply(&mut self, event: AsrEvent) -> TranscriptDelta {
        let mut delta = TranscriptDelta {
            changed: false,
            finalized: Vec::new(),
        };
        match event {
            AsrEvent::Commit { words } => {
                if !self.partial_open.is_empty() || !self.partial_tail.is_empty() {
                    self.partial_open.clear();
                    self.partial_tail.clear();
                    delta.changed = true;
                }
                if !words.is_empty() {
                    self.committed.extend(words);
                    delta.changed = true;
                }
                if self.pending_eou {
                    self.pending_eou = false;
                    self.cut_segment(&mut delta);
                }
            }
            AsrEvent::Partial { open, tail } => {
                if self.partial_open != open || self.partial_tail != tail {
                    self.partial_open = open;
                    self.partial_tail = tail;
                    delta.changed = true;
                }
            }
            AsrEvent::Eou { probability, .. } => {
                if probability > 0.5 {
                    self.pending_eou = true;
                }
            }
        }
        delta
    }

    /// Finalize only the unfinalized committed tail and clear partial words.
    ///
    /// Idempotent once all committed words are finalized and partial is empty.
    pub fn finish(&mut self) -> TranscriptDelta {
        let mut delta = TranscriptDelta {
            changed: false,
            finalized: Vec::new(),
        };
        self.pending_eou = false;
        if !self.partial_open.is_empty() || !self.partial_tail.is_empty() {
            self.partial_open.clear();
            self.partial_tail.clear();
            delta.changed = true;
        }
        self.cut_segment(&mut delta);
        delta
    }

    /// All committed raw words in session order, never modified after commit.
    pub fn raw_words(&self) -> &[Word] {
        &self.committed
    }

    /// Current uncommitted partial words (`open` followed by `tail`).
    pub fn partial_words(&self) -> Vec<&Word> {
        self.partial_open
            .iter()
            .chain(self.partial_tail.iter())
            .collect()
    }

    /// Joined text of all committed words.
    pub fn committed_text(&self) -> String {
        join_words(self.language, &self.committed)
    }

    /// Joined text of the current partial words only.
    pub fn partial_text(&self) -> String {
        join_iter(self.partial_open.iter().chain(self.partial_tail.iter()))
    }

    /// Finalized segments in creation order.
    pub fn finalized_segments(&self) -> &[FinalizedSegment] {
        &self.finalized
    }

    /// Whether committed words exist beyond those already in finalized segments.
    pub fn has_unfinalized_words(&self) -> bool {
        self.committed.len() > self.finalized_words
    }

    fn cut_segment(&mut self, delta: &mut TranscriptDelta) {
        if self.committed.len() <= self.finalized_words {
            return;
        }
        let segment = FinalizedSegment {
            index: self.finalized.len(),
            language: self.language,
            words: self.committed[self.finalized_words..].to_vec(),
        };
        self.finalized_words = self.committed.len();
        self.finalized.push(segment.clone());
        delta.finalized.push(segment);
        delta.changed = true;
    }
}

/// Join words into plain text matching upstream `tinypar::join_words` semantics:
/// `Word.join == true` suppresses the space before that word.
pub fn join_words(_language: Language, words: &[Word]) -> String {
    join_iter(words.iter())
}

fn join_iter<'a>(words: impl Iterator<Item = &'a Word>) -> String {
    let mut out = String::new();
    for w in words {
        if w.text == "\n" || w.text == "\n\n" {
            continue;
        }
        if !w.join && !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&w.text);
    }
    out
}
