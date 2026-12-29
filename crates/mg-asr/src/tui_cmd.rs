//! Placeholder TUI dispatch. Replaced by Task 2.3 with embedded/daemon TUI wiring.

/// Placeholder entry point for `mg-asr tui` (and bare `mg-asr`).
pub fn run(_embedded: bool) -> Result<(), String> {
    Err("TUI mode is not implemented yet (arrives in Task 2.3); use `mg-asr file`".to_owned())
}
