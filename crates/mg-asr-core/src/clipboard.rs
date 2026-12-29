//! Clipboard delivery sink contract shared by TUI export and embedded client.

/// Destination for clipboard text (platform clipboard backend or test fake).
///
/// Implementations pass text via helper stdin (never argv), never log transcript
/// text, and return non-transcript diagnostics on failure.
pub trait ClipboardSink: Send + Sync {
    fn copy(&self, text: &str) -> Result<(), String>;
}
