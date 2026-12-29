use thiserror::Error;

/// Errors produced by ASR backends, the engine worker, or `EngineHandle` calls.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum EngineError {
    /// A session is already active and must be finished or cancelled before another `start`.
    #[error("an ASR session is already active")]
    Busy,
    /// Model files could not be loaded.
    #[error("failed to load ASR models: {0}")]
    ModelLoad(String),
    /// The underlying recognition backend reported an error.
    #[error("ASR backend error: {0}")]
    Backend(String),
    /// Operation is not valid in the current engine/session state.
    #[error("invalid engine state: {0}")]
    InvalidState(&'static str),
    /// A worker or session channel was disconnected (owner thread exited).
    #[error("engine channel closed")]
    ChannelClosed,
    /// The bounded PCM queue is full or stayed full past the push timeout.
    #[error("engine audio queue is full")]
    QueueFull,
    /// The child backend executable could not be found or spawned.
    #[error("failed to spawn ASR child process: {0}")]
    Spawn(String),
    /// A child backend process exited unsuccessfully, timed out, or broke its pipe.
    #[error("ASR child process failed: {0}")]
    ChildExit(String),
}

impl EngineError {
    /// Fixed, privacy-safe diagnostic string for snapshots, D-Bus errors, CLI
    /// output, notifications, and logs.
    ///
    /// `Backend` and `ChildExit` payloads can contain arbitrary child/backend
    /// stderr (including echoed transcript text), so they are never included
    /// here. Only fixed categories/error codes and safe startup/path details
    /// (model-load and child-spawn messages) are surfaced.
    pub fn safe_message(&self) -> String {
        match self {
            Self::Busy => "an ASR session is already active".to_owned(),
            Self::ModelLoad(message) => {
                // Model load runs before any audio is transcribed, so paths only.
                format!("failed to load ASR models: {message}")
            }
            Self::Backend(_) => {
                "ASR backend failed during recognition (backend diagnostic omitted for privacy)"
                    .to_owned()
            }
            Self::InvalidState(state) => format!("invalid engine state: {state}"),
            Self::ChannelClosed => "engine channel closed unexpectedly".to_owned(),
            Self::QueueFull => {
                "engine audio queue is full and did not drain in time".to_owned()
            }
            Self::Spawn(message) => {
                format!("failed to spawn ASR child process: {message}")
            }
            Self::ChildExit(_) => {
                "ASR child process failed (nonzero exit, timeout, or pipe error; child stderr omitted for privacy)"
                    .to_owned()
            }
        }
    }

    /// Raw diagnostic for `Backend`/`ChildExit` failures, if any.
    ///
    /// Only for opt-in stderr debug logging; never put this in snapshots,
    /// D-Bus errors, notifications, or status messages.
    pub fn raw_diagnostic(&self) -> Option<&str> {
        match self {
            Self::Backend(message) | Self::ChildExit(message) => Some(message.as_str()),
            _ => None,
        }
    }

    /// Emit the raw backend/child diagnostic to stderr only when the explicit
    /// `--debug-transcripts` flag is enabled. Never returns or stores it in
    /// user-facing error strings.
    pub fn log_debug_detail_if_enabled(&self, source: &str) {
        if !mg_asr_core::logging::debug_transcripts_enabled() {
            return;
        }
        let Some(detail) = self.raw_diagnostic() else {
            return;
        };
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
            "mg-asr: debug-transcripts source={label} engine_error={}",
            mg_asr_core::logging::escape_control_chars(detail)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_message_omits_backend_and_child_payloads() {
        let sentinel = "BACKEND_STDERR_TRANSCRIPT_SENTINEL_9E3A";
        let backend = EngineError::Backend(format!("child stderr: {sentinel}"));
        let text = backend.safe_message();
        assert!(!text.contains(sentinel));
        assert!(text.contains("backend"));
        assert!(
            backend
                .raw_diagnostic()
                .is_some_and(|detail| detail.contains(sentinel))
        );

        let child = EngineError::ChildExit(format!("exit 7: {sentinel}"));
        let text = child.safe_message();
        assert!(!text.contains(sentinel));
        assert!(text.contains("child"));
        assert!(
            child
                .raw_diagnostic()
                .is_some_and(|detail| detail.contains(sentinel))
        );

        assert!(EngineError::QueueFull.safe_message().contains("queue"));
        assert!(
            EngineError::ChannelClosed
                .safe_message()
                .contains("channel")
        );
        assert!(EngineError::Busy.safe_message().contains("active"));
    }
}
