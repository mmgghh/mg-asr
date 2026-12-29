//! Embedded `TuiClient` implementation backed by an in-process `RuntimeHandle`.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crossbeam_channel::Receiver;
use mg_asr_audio::AudioError;
use mg_asr_core::{
    ClientError, ClipboardSink, InputDevice, RuntimeCommand, RuntimeError, RuntimeEvent,
    SessionSnapshot, StartRequest, TuiClient,
};

use crate::runtime::RuntimeHandle;

type InputLister = Arc<dyn Fn() -> Result<Vec<InputDevice>, AudioError> + Send + Sync>;

/// `TuiClient` that drives an embedded session runtime directly over channels
/// and shared state (no D-Bus, no daemon).
///
/// Copy delegates to an injected `ClipboardSink` (e.g. desktop system clipboard);
/// until one is attached, `copy_last`/`copy_text` return `ClientError::Unavailable`.
pub struct EmbeddedClient {
    runtime: Arc<RuntimeHandle>,
    clipboard: Option<Arc<dyn ClipboardSink>>,
    input_lister: InputLister,
    prefer_raw: AtomicBool,
}

impl EmbeddedClient {
    /// Wrap a running session runtime. Accepts an owned `RuntimeHandle` or `Arc<RuntimeHandle>`.
    pub fn new(runtime: impl Into<Arc<RuntimeHandle>>) -> Self {
        Self {
            runtime: runtime.into(),
            clipboard: None,
            input_lister: Arc::new(mg_asr_audio::list_inputs),
            prefer_raw: AtomicBool::new(false),
        }
    }

    /// Attach the clipboard sink used by `copy_last` and `copy_text`.
    #[must_use]
    pub fn with_clipboard_sink(mut self, sink: Arc<dyn ClipboardSink>) -> Self {
        self.clipboard = Some(sink);
        self
    }

    /// Replace (or clear, with `None`) the clipboard sink at runtime.
    pub fn set_clipboard_sink(&mut self, sink: Option<Arc<dyn ClipboardSink>>) {
        self.clipboard = sink;
    }

    /// Inject an input inventory lister (defaults to `mg_asr_audio::list_inputs`).
    #[must_use]
    pub fn with_input_lister<F>(mut self, lister: F) -> Self
    where
        F: Fn() -> Result<Vec<InputDevice>, AudioError> + Send + Sync + 'static,
    {
        self.input_lister = Arc::new(lister);
        self
    }

    /// Prefer raw text over processed text in `copy_last` (synced with TUI Raw view).
    pub fn set_prefer_raw(&self, prefer_raw: bool) {
        self.prefer_raw.store(prefer_raw, Ordering::Relaxed);
    }

    /// Access the underlying session runtime handle.
    pub fn runtime(&self) -> &Arc<RuntimeHandle> {
        &self.runtime
    }

    /// Copy explicit text to the attached `ClipboardSink` (never puts text in argv or logs).
    pub fn copy_text(&self, text: &str) -> Result<(), ClientError> {
        match &self.clipboard {
            Some(sink) => sink.copy(text).map_err(ClientError::Unavailable),
            None => Err(ClientError::Unavailable(
                "clipboard unavailable: no clipboard sink is configured".to_owned(),
            )),
        }
    }
}

impl fmt::Debug for EmbeddedClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EmbeddedClient")
            .field("phase", &self.runtime.snapshot().phase)
            .field("clipboard_configured", &self.clipboard.is_some())
            .finish_non_exhaustive()
    }
}

impl TuiClient for EmbeddedClient {
    fn snapshot(&self) -> Result<SessionSnapshot, ClientError> {
        Ok(self.runtime.snapshot())
    }

    fn start(&self, request: StartRequest) -> Result<(), ClientError> {
        self.runtime
            .command(RuntimeCommand::Start(request))
            .map_err(|err| map_runtime_error(&err))
    }

    fn stop(&self) -> Result<(), ClientError> {
        self.runtime
            .command(RuntimeCommand::Stop)
            .map_err(|err| map_runtime_error(&err))
    }

    fn cancel(&self) -> Result<(), ClientError> {
        self.runtime
            .command(RuntimeCommand::Cancel)
            .map_err(|err| map_runtime_error(&err))
    }

    fn copy_last(&self) -> Result<(), ClientError> {
        let snapshot = self.runtime.snapshot();
        let prefer_raw = self.prefer_raw.load(Ordering::Relaxed);
        let text = if prefer_raw || snapshot.processed_text.is_empty() {
            snapshot.raw_text
        } else {
            snapshot.processed_text
        };
        self.copy_text(&text)
    }

    fn list_inputs(&self) -> Result<Vec<InputDevice>, ClientError> {
        (self.input_lister)().map_err(|err| ClientError::Unavailable(err.to_string()))
    }

    fn subscribe(&self) -> Result<Receiver<RuntimeEvent>, ClientError> {
        // Crossbeam Receiver::clone shares the runtime event stream with this subscriber.
        Ok(self.runtime.events().clone())
    }
}

fn map_runtime_error(err: &RuntimeError) -> ClientError {
    let message = err.to_string();
    match err {
        RuntimeError::Busy => ClientError::Rejected(message),
        RuntimeError::Capture(_) | RuntimeError::Engine(_) => ClientError::Unavailable(message),
        RuntimeError::ChannelClosed | RuntimeError::Timeout => ClientError::Transport(message),
    }
}
