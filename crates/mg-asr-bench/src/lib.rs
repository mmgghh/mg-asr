//! Reusable metric functions and v1.0 release-gate evaluation for `mg-asr-bench`.

pub mod gates;

/// Real-time factor: wall time divided by audio duration, both in milliseconds.
///
/// Returns `0.0` for `audio_ms == 0` so serialized metrics never contain `NaN` or infinity.
pub fn rtf(audio_ms: u64, wall_ms: u64) -> f64 {
    if audio_ms == 0 {
        0.0
    } else {
        wall_ms as f64 / audio_ms as f64
    }
}

/// Extract current resident set size in KiB (`VmRSS`) from Linux `/proc/<pid>/status` text.
pub fn rss_kib_from_status(status: &str) -> Option<u64> {
    status.lines().find_map(|line| {
        let value = line.strip_prefix("VmRSS:")?;
        value.split_whitespace().next()?.parse().ok()
    })
}
