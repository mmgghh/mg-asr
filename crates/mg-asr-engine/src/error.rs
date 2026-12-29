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
