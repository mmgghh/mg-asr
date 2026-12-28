use std::path::Path;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use crossbeam_channel::{Receiver, Sender};
use mg_asr_core::{AsrEvent, Language, Word};

use crate::backend::{AsrBackend, EngineMode, SessionOptions};
use crate::error::EngineError;

enum NativeRequest {
    Push {
        pcm: Vec<f32>,
        reply: Sender<Result<Vec<AsrEvent>, EngineError>>,
    },
    Finish {
        reply: Sender<Result<Vec<AsrEvent>, EngineError>>,
    },
    Cancel,
}

struct NativeSession {
    mode: EngineMode,
    tx: Sender<NativeRequest>,
    join: JoinHandle<()>,
}

/// Pinned native TinyASR backend.
///
/// `Models` are loaded once by [`NativeBackend::load`] and shared read-only with
/// one fresh session per `start_*`. Upstream `Session<'m>`/`Transcription<'m>`
/// borrow `Models`, so each session is created, used, and dropped inside a
/// dedicated session thread that owns an `Arc<Models>` binding on its stack
/// (session declared after models, so it drops before the `Arc`). No session
/// exists while idle, and no `unsafe` or self-referential struct is needed.
pub struct NativeBackend {
    models: Arc<tinyasr::Models>,
    configured_threads: usize,
    active: Option<NativeSession>,
}

impl NativeBackend {
    /// Load `en-fa.tzf` and `silero_vad.onnx` from `model_dir` once.
    pub fn load(model_dir: &Path) -> Result<Self, EngineError> {
        let asr_path = model_dir.join("en-fa.tzf");
        let vad_path = model_dir.join("silero_vad.onnx");
        let models = tinyasr::Models::load_file(&asr_path, &vad_path).map_err(|err| {
            EngineError::ModelLoad(format!(
                "{} and {}: {err}",
                asr_path.display(),
                vad_path.display()
            ))
        })?;
        Ok(Self {
            models: Arc::new(models),
            configured_threads: 1,
            active: None,
        })
    }

    fn start_session(
        &mut self,
        mode: EngineMode,
        options: &SessionOptions,
    ) -> Result<(), EngineError> {
        // Always drop/cancel any previous session before creating another one.
        self.cancel_session();

        // Set threads before creating a session, while no session holds `Models`.
        let requested_threads = usize::from(options.threads.max(1));
        if self.configured_threads != requested_threads {
            if let Some(models) = Arc::get_mut(&mut self.models) {
                models.set_threads(requested_threads);
            }
            self.configured_threads = requested_threads;
        }

        let models = Arc::clone(&self.models);
        let options = *options;
        let (tx, rx) = crossbeam_channel::unbounded::<NativeRequest>();
        let (start_tx, start_rx) = crossbeam_channel::bounded::<Result<(), EngineError>>(1);

        let join = match mode {
            EngineMode::Stream => {
                let lang = lang_code(options.language);
                let beam = if options.beam > 0 {
                    usize::from(options.beam)
                } else {
                    tinyasr::DEFAULT_BEAM
                };
                let low_cpu = options.low_cpu;
                thread::Builder::new()
                    .name("mg-asr-native-stream".to_owned())
                    .spawn(move || {
                        // Options holds `Option<Box<dyn Fn() -> f64>>` (not Send),
                        // so it and Session are both built on this thread.
                        let tiny_opts = tinyasr::Options {
                            beam,
                            low_cpu,
                            ..tinyasr::Options::default()
                        };
                        match tinyasr::Session::new(&models, lang, tiny_opts) {
                            Ok(mut session) => {
                                if start_tx.send(Ok(())).is_err() {
                                    return;
                                }
                                run_stream_session(&mut session, &rx);
                            }
                            Err(err) => {
                                let _ = start_tx.send(Err(EngineError::Backend(err)));
                            }
                        }
                    })
            }
            EngineMode::File => {
                let lang = lang_code(options.language);
                let beam = if options.beam > 0 {
                    usize::from(options.beam)
                } else {
                    tinyasr::DEFAULT_BEAM
                };
                thread::Builder::new()
                    .name("mg-asr-native-file".to_owned())
                    .spawn(
                        move || match tinyasr::Transcription::new(&models, lang, beam) {
                            Ok(mut file) => {
                                if start_tx.send(Ok(())).is_err() {
                                    return;
                                }
                                run_file_session(&mut file, &rx);
                            }
                            Err(err) => {
                                let _ = start_tx.send(Err(EngineError::Backend(err)));
                            }
                        },
                    )
            }
        }
        .map_err(|err| {
            EngineError::Backend(format!("failed to spawn native session thread: {err}"))
        })?;

        let started = start_rx
            .recv()
            .map_err(|_| EngineError::ChannelClosed)
            .and_then(|r| r);
        if let Err(err) = started {
            drop(tx);
            let _ = join.join();
            return Err(err);
        }

        self.active = Some(NativeSession { mode, tx, join });
        Ok(())
    }

    fn cancel_session(&mut self) {
        if let Some(NativeSession { tx, join, .. }) = self.active.take() {
            let _ = tx.send(NativeRequest::Cancel);
            drop(tx);
            let _ = join.join();
        }
    }

    fn push_session(
        &mut self,
        mode: EngineMode,
        pcm: &[f32],
    ) -> Result<Vec<AsrEvent>, EngineError> {
        match self.active.as_ref() {
            Some(session) if session.mode == mode => {
                let tx = &session.tx;
                let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
                tx.send(NativeRequest::Push {
                    pcm: pcm.to_vec(),
                    reply: reply_tx,
                })
                .map_err(|_| EngineError::ChannelClosed)?;
                reply_rx.recv().map_err(|_| EngineError::ChannelClosed)?
            }
            Some(_) => Err(EngineError::InvalidState(
                "session mode does not match push method",
            )),
            None => Err(EngineError::InvalidState("no active session")),
        }
    }

    fn finish_session(&mut self, mode: EngineMode) -> Result<Vec<AsrEvent>, EngineError> {
        let Some(session) = self.active.take() else {
            return Err(EngineError::InvalidState("no active session"));
        };
        if session.mode != mode {
            self.active = Some(session);
            return Err(EngineError::InvalidState(
                "session mode does not match finish method",
            ));
        }

        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        let sent = session
            .tx
            .send(NativeRequest::Finish { reply: reply_tx })
            .map_err(|_| EngineError::ChannelClosed);
        drop(session.tx);
        let result = match sent {
            Ok(()) => reply_rx
                .recv()
                .map_err(|_| EngineError::ChannelClosed)
                .and_then(|r| r),
            Err(err) => Err(err),
        };
        // Joining guarantees the session and its Arc<Models> clone are fully
        // dropped before returning to idle (or before any next start).
        let _ = session.join.join();
        result
    }
}

impl AsrBackend for NativeBackend {
    fn start_stream(&mut self, options: &SessionOptions) -> Result<(), EngineError> {
        self.start_session(EngineMode::Stream, options)
    }

    fn push_stream(&mut self, pcm: &[f32]) -> Result<Vec<AsrEvent>, EngineError> {
        self.push_session(EngineMode::Stream, pcm)
    }

    fn finish_stream(&mut self) -> Result<Vec<AsrEvent>, EngineError> {
        self.finish_session(EngineMode::Stream)
    }

    fn start_file(&mut self, options: &SessionOptions) -> Result<(), EngineError> {
        self.start_session(EngineMode::File, options)
    }

    fn push_file(&mut self, pcm: &[f32]) -> Result<Vec<AsrEvent>, EngineError> {
        self.push_session(EngineMode::File, pcm)
    }

    fn finish_file(&mut self) -> Result<Vec<AsrEvent>, EngineError> {
        self.finish_session(EngineMode::File)
    }

    fn cancel(&mut self) {
        self.cancel_session();
    }
}

impl Drop for NativeBackend {
    fn drop(&mut self) {
        self.cancel_session();
    }
}

fn lang_code(language: Language) -> &'static str {
    match language {
        Language::En => "en",
        Language::Fa => "fa",
    }
}

fn run_stream_session(session: &mut tinyasr::Session<'_>, rx: &Receiver<NativeRequest>) {
    while let Ok(request) = rx.recv() {
        match request {
            NativeRequest::Push { pcm, reply } => {
                let events = map_stream_events(session.push(&pcm));
                let _ = reply.send(Ok(events));
            }
            NativeRequest::Finish { reply } => {
                let events = map_stream_events(session.finish());
                let _ = reply.send(Ok(events));
                break;
            }
            NativeRequest::Cancel => break,
        }
    }
}

fn run_file_session(file: &mut tinyasr::Transcription<'_>, rx: &Receiver<NativeRequest>) {
    while let Ok(request) = rx.recv() {
        match request {
            NativeRequest::Push { pcm, reply } => {
                file.push(&pcm);
                let events = drain_transcription(file);
                let _ = reply.send(Ok(events));
            }
            NativeRequest::Finish { reply } => {
                file.finish();
                let events = drain_transcription(file);
                let _ = reply.send(Ok(events));
                break;
            }
            NativeRequest::Cancel => break,
        }
    }
}

fn drain_transcription(file: &mut tinyasr::Transcription<'_>) -> Vec<AsrEvent> {
    let mut events = Vec::new();
    for words in file.by_ref() {
        if !words.is_empty() {
            events.push(AsrEvent::Commit {
                words: map_words(words),
            });
        }
    }
    events
}

fn seconds_to_ms(seconds: f32) -> u64 {
    if !seconds.is_finite() || seconds <= 0.0 {
        0
    } else {
        (f64::from(seconds) * 1000.0).round() as u64
    }
}

fn map_words(words: Vec<tinyasr::Word>) -> Vec<Word> {
    words
        .into_iter()
        .map(|w| Word {
            text: w.text,
            start_ms: seconds_to_ms(w.start),
            end_ms: seconds_to_ms(w.end),
            join: w.join,
        })
        .collect()
}

fn map_stream_events(events: Vec<tinyasr::Event>) -> Vec<AsrEvent> {
    events
        .into_iter()
        .filter_map(|event| match event {
            tinyasr::Event::Commit(words) => Some(AsrEvent::Commit {
                words: map_words(words),
            }),
            tinyasr::Event::Partial { open, tail } => Some(AsrEvent::Partial {
                open: map_words(open),
                tail: map_words(tail),
            }),
            tinyasr::Event::Eou { at, p } => Some(AsrEvent::Eou {
                at_ms: seconds_to_ms(at),
                probability: p,
            }),
            // Only emitted when a tinypar model is bound; NativeBackend never
            // binds one, and core AsrEvent has no replace operation.
            tinyasr::Event::Replace(_) => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seconds_round_to_nearest_millisecond() {
        assert_eq!(seconds_to_ms(0.0), 0);
        assert_eq!(seconds_to_ms(-0.25), 0);
        assert_eq!(seconds_to_ms(f32::NAN), 0);
        assert_eq!(seconds_to_ms(0.0014), 1);
        assert_eq!(seconds_to_ms(0.0016), 2);
        assert_eq!(seconds_to_ms(1.2344), 1234);
        assert_eq!(seconds_to_ms(1.2346), 1235);
    }

    #[test]
    fn events_preserve_join_partial_open_tail_and_eou() {
        let w = |text: &str, start: f32, end: f32, join: bool| tinyasr::Word {
            text: text.to_owned(),
            start,
            end,
            join,
        };
        let mapped = map_stream_events(vec![
            tinyasr::Event::Commit(vec![w("سلام", 0.0016, 0.5, true)]),
            tinyasr::Event::Partial {
                open: vec![w("open", 0.5, 0.9, false)],
                tail: vec![w("tail", 0.9, 1.0, false)],
            },
            tinyasr::Event::Eou {
                at: 1.2346,
                p: 0.87,
            },
            tinyasr::Event::Replace(vec![w("ignored", 0.0, 0.1, false)]),
        ]);

        assert_eq!(
            mapped,
            vec![
                AsrEvent::Commit {
                    words: vec![Word {
                        text: "سلام".to_owned(),
                        start_ms: 2,
                        end_ms: 500,
                        join: true,
                    }],
                },
                AsrEvent::Partial {
                    open: vec![Word {
                        text: "open".to_owned(),
                        start_ms: 500,
                        end_ms: 900,
                        join: false,
                    }],
                    tail: vec![Word {
                        text: "tail".to_owned(),
                        start_ms: 900,
                        end_ms: 1000,
                        join: false,
                    }],
                },
                AsrEvent::Eou {
                    at_ms: 1235,
                    probability: 0.87,
                },
            ]
        );
    }
}
