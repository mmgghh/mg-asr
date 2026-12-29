//! Shared audio input source and device inventory types.

use serde::{Deserialize, Serialize};

/// Requested audio input for a capture session.
///
/// Supports both microphone capture and system-output capture from a single
/// sink monitor (a specific sink or the default sink resolved at Start).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputSource {
    /// Microphone capture (`device` is a Pulse source name or PipeWire `node.name`, or `None` for default).
    Microphone {
        /// Selected device identifier, or `None` for the server's default source.
        device: Option<String>,
    },
    /// System-audio capture from a sink monitor (`sink` is a sink name or `None` for default).
    SystemOutput {
        /// Selected sink identifier, or `None` for the default sink at Start.
        sink: Option<String>,
    },
}

/// Category of an entry returned by input inventory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputKind {
    /// A microphone/input source.
    Microphone,
    /// A system output (sink monitor source in UI choices).
    SystemOutput,
}

/// One selectable audio input device.
///
/// `id` is passed back in [`InputSource::Microphone::device`] (or sink in
/// `InputSource::SystemOutput::sink`); `label` is a human-readable description.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputDevice {
    /// Stable device/source identifier used for capture targeting.
    pub id: String,
    /// Human-readable device label (device description or name).
    pub label: String,
    /// Device category.
    pub kind: InputKind,
    /// Whether this device is currently the server's default source/sink.
    pub is_default: bool,
}
