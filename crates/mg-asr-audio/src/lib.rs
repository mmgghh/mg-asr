//! Audio decoding and PipeWire/Pulse microphone and system-monitor capture for mg-asr.

mod backend;
pub mod capture;
mod command;
pub mod decode;
pub mod devices;
pub mod error;

pub use capture::{AudioEvent, CaptureHandle, spawn_capture};
pub use decode::{FFMPEG_ENV, PcmReader, decode_file};
pub use devices::list_inputs;
pub use error::AudioError;
pub use mg_asr_core::input::{InputDevice, InputKind, InputSource};
