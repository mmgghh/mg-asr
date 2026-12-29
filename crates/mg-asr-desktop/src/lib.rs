//! Desktop integration: clipboard, shortcuts, auto-paste, notifications, and D-Bus service/client.

/// Shared helpers for the Phase 0 desktop capability probes (Task 0.3).
///
/// Later tasks reuse or promote these helpers into their production modules
/// (`identity.rs` in Task 3.1, `shortcuts/portal.rs` in Task 3.3, and
/// `delivery/tokens.rs` / `delivery/wayland.rs` in Task 2.4).
pub mod clipboard;
pub mod probe;

pub use clipboard::{ClipboardBackendKind, ClipboardError, SystemClipboard, system_clipboard};
