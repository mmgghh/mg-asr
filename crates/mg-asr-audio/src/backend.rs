//! PipeWire-native vs PulseAudio-compatible capture backend selection.

use crate::command::{find_on_path, run_pactl};

/// Capture backend selected for a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CaptureBackend {
    /// Native PipeWire capture via `pw-record`.
    PipeWire,
    /// PulseAudio-compatible capture via `parecord` (classic PulseAudio or PipeWire-Pulse).
    Pulse,
}

/// Select native PipeWire when `pactl info` reports a PipeWire server and
/// `pw-record` exists on `PATH`; otherwise select `parecord` (`Pulse`).
pub(crate) fn select_backend() -> CaptureBackend {
    let pipewire_server = run_pactl(&["info"])
        .ok()
        .filter(|out| out.status.success())
        .map(|out| {
            String::from_utf8_lossy(&out.stdout)
                .to_lowercase()
                .contains("pipewire")
        })
        .unwrap_or(false);

    if pipewire_server && find_on_path("pw-record").is_some() {
        CaptureBackend::PipeWire
    } else {
        CaptureBackend::Pulse
    }
}
