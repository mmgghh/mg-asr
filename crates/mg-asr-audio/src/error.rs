use std::fmt;

/// Errors produced while opening, decoding, or streaming audio input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioError {
    /// The input path could not be opened for reading.
    Open(String),
    /// The child capture/decoder process or its helper thread could not be spawned.
    Spawn(String),
    /// ffmpeg exited unsuccessfully or its output pipe failed while decoding.
    Ffmpeg(String),
    /// The decoded PCM stream was malformed (e.g. non-finite or partial sample).
    Decode(String),
    /// A required helper binary (`pactl`, `pw-record`, `parecord`) or audio server is unavailable.
    Unavailable(String),
    /// The requested capture mode is not implemented in this phase.
    NotImplemented(String),
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Open(message) => write!(f, "failed to open audio input: {message}"),
            Self::Spawn(message) => write!(f, "failed to spawn ffmpeg: {message}"),
            Self::Ffmpeg(message) => write!(f, "ffmpeg decoding failed: {message}"),
            Self::Decode(message) => write!(f, "audio PCM decode error: {message}"),
            Self::Unavailable(message) => write!(f, "audio input unavailable: {message}"),
            Self::NotImplemented(message) => write!(f, "audio input not implemented: {message}"),
        }
    }
}

impl std::error::Error for AudioError {}
