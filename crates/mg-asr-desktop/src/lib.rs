//! Desktop integration: clipboard, shortcuts, auto-paste, notifications, and D-Bus service/client.

/// Shared helpers for the Phase 0 desktop capability probes (Task 0.3).
///
/// Later tasks reuse or promote these helpers into their production modules
/// (`identity.rs` for host-app registration, `shortcuts/portal.rs` in Task 3.3, and
/// `delivery/tokens.rs` / `delivery/wayland.rs` in Tasks 3.4).
pub mod client;
pub mod clipboard;
pub mod daemon;
pub mod dbus;
pub mod delivery;
pub mod doctor;
pub mod identity;
pub mod notifications;
pub mod probe;
pub mod service;
pub mod shortcuts;

pub use client::DbusClient;
pub use clipboard::{ClipboardBackendKind, ClipboardError, SystemClipboard, system_clipboard};
pub use daemon::{
    DaemonExit, DaemonHandle, DaemonOptions, SpawnedDaemon, run_daemon, spawn_daemon,
};
pub use dbus::{INTERFACE_NAME, OBJECT_PATH, SERVICE_NAME};
pub use delivery::{
    DeliveryManager, DeliveryManagerHooks, DeliveryNotice, DeliveryNotifier, DeliveryOutcome,
    DeliveryStatusInfo, PasteBackend, PasteError, PasteErrorKind, RestoreTokenStore,
    WaylandPasteBackend, X11PasteBackend,
};
pub use notifications::{DesktopNotifier, NotificationSink};
pub use service::{DaemonService, DeliveryHooks, ShortcutHooks};
pub use shortcuts::{
    BindingReport, ShortcutCommand, ShortcutError, ShortcutRuntime, spawn_shortcuts,
};
