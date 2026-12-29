//! Audio decoding and PipeWire/Pulse microphone and system-monitor capture for mg-asr.

pub mod decode;
pub mod error;

pub use decode::{FFMPEG_ENV, PcmReader, decode_file};
pub use error::AudioError;
