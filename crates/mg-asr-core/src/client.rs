//! TUI-facing client trait shared by embedded and D-Bus clients.

use std::fmt;

use crossbeam_channel::Receiver;
use serde::{Deserialize, Serialize};

use crate::input::InputDevice;
use crate::session::{RuntimeEvent, SessionSnapshot, StartRequest};

/// Errors reported by a `TuiClient` implementation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientError {
    Unavailable(String),
    Rejected(String),
    Transport(String),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(message) => write!(f, "client unavailable: {message}"),
            Self::Rejected(message) => write!(f, "request rejected: {message}"),
            Self::Transport(message) => write!(f, "transport error: {message}"),
        }
    }
}

impl std::error::Error for ClientError {}

/// Client interface consumed by the TUI (embedded runtime or D-Bus daemon).
pub trait TuiClient {
    fn snapshot(&self) -> Result<SessionSnapshot, ClientError>;
    fn start(&self, request: StartRequest) -> Result<(), ClientError>;
    fn stop(&self) -> Result<(), ClientError>;
    fn cancel(&self) -> Result<(), ClientError>;
    fn copy_last(&self) -> Result<(), ClientError>;
    fn list_inputs(&self) -> Result<Vec<InputDevice>, ClientError>;
    fn subscribe(&self) -> Result<Receiver<RuntimeEvent>, ClientError>;
}
