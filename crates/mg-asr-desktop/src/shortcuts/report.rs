//! Shortcut binding reports, manual fallback instructions, and shared status.
//!
//! `BindingReport` preserves the user's configured `requested` trigger separately
//! from the authoritative portal-returned (or X11-grabbed) `actual` trigger.
//! Portal-returned `trigger_description` strings are never rewritten to match
//! `requested`.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use mg_asr_core::ShortcutConfig;
use serde::Serialize;
use serde_json::Value;

use crate::probe::SHORTCUT_ACTION_IDS;
use crate::service::ShortcutHooks;

/// Backend name for XDG GlobalShortcuts portal bindings.
pub const BACKEND_PORTAL: &str = "portal";
/// Backend name for X11 root-window passive grabs.
pub const BACKEND_X11: &str = "x11";
/// Backend name when no shortcut backend is active.
pub const BACKEND_UNAVAILABLE: &str = "unavailable";

/// Actionable manual fallback instructions shown in `Doctor` and errors.
pub const MANUAL_SHORTCUT_INSTRUCTIONS: &str = concat!(
    "Bind shortcuts manually in desktop settings (keyboard shortcut settings): ",
    "'mg-asr toggle' (default language), 'mg-asr toggle --lang en' (English), and ",
    "'mg-asr toggle --lang fa' (Persian) (mg-asr toggle --lang en|fa); these ",
    "daemon CLI commands never open a TUI."
);

/// Return the canonical manual shortcut fallback instructions.
pub fn manual_shortcut_instructions() -> &'static str {
    MANUAL_SHORTCUT_INSTRUCTIONS
}

/// One configured global shortcut binding and its effective trigger, if bound.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BindingReport {
    /// Action identifier (`toggle`, `toggle-en`, or `toggle-fa`).
    pub action: &'static str,
    /// Trigger string requested in `ShortcutConfig`.
    pub requested: String,
    /// Authoritative trigger string (portal `trigger_description` or X11 grab),
    /// or `None` when the action is unbound/unavailable.
    pub actual: Option<String>,
    /// Backend that produced this report (`portal`, `x11`, or `unavailable`).
    pub backend: &'static str,
}

/// Configured `requested` string for a known shortcut action ID.
pub fn requested_trigger_for(config: &ShortcutConfig, action: &str) -> Option<String> {
    match action {
        "toggle" => Some(config.toggle.clone()),
        "toggle-en" => Some(config.english.clone()),
        "toggle-fa" => Some(config.persian.clone()),
        _ => None,
    }
}

/// Initial unbound reports for all three shortcut actions in canonical order.
pub fn initial_reports(config: &ShortcutConfig, backend: &'static str) -> Vec<BindingReport> {
    SHORTCUT_ACTION_IDS
        .iter()
        .map(|&action| BindingReport {
            action,
            requested: requested_trigger_for(config, action).unwrap_or_default(),
            actual: None,
            backend,
        })
        .collect()
}

/// Serialize reports into JSON values for `Doctor` `shortcut_bindings`.
pub fn reports_to_json(reports: &[BindingReport]) -> Vec<Value> {
    reports
        .iter()
        .map(|r| serde_json::to_value(r).unwrap_or(Value::Null))
        .collect()
}

/// Human-readable single-line description of a binding report (no transcript text).
pub fn format_binding_label(report: &BindingReport) -> String {
    match report.actual.as_deref() {
        Some(actual) if !actual.trim().is_empty() => format!(
            "{}: {} (actual {}) [{}]",
            report.action, report.requested, actual, report.backend
        ),
        _ => format!(
            "{}: {} (unbound) [{}]",
            report.action, report.requested, report.backend
        ),
    }
}

/// Human-readable lines for all binding reports (for TUI/Doctor text displays).
pub fn binding_display_strings(reports: &[BindingReport]) -> Vec<String> {
    reports.iter().map(format_binding_label).collect()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct StatusInner {
    backend: &'static str,
    reports: Vec<BindingReport>,
    available: bool,
    persistent_warnings: Vec<String>,
    transient_warnings: Vec<String>,
    push_to_talk_available: bool,
}

/// Thread-safe shortcut status shared between the backend worker and `Doctor`/TUI.
#[derive(Debug)]
pub struct SharedShortcutStatus {
    inner: Mutex<StatusInner>,
}

impl std::fmt::Debug for StatusInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StatusInner")
            .field("backend", &self.backend)
            .field("available", &self.available)
            .field("reports", &self.reports)
            .finish()
    }
}

impl SharedShortcutStatus {
    /// Build initial status for `backend` (`portal`, `x11`, or `unavailable`).
    pub fn new(
        config: &ShortcutConfig,
        backend: &'static str,
        push_to_talk_requested: bool,
        push_to_talk_supported: bool,
    ) -> Self {
        let ptt_available = push_to_talk_requested && push_to_talk_supported;
        let mut persistent_warnings = Vec::new();
        if push_to_talk_requested && !push_to_talk_supported {
            persistent_warnings.push(
                "push-to-talk is unavailable because this shortcut backend does not provide release events; using toggle shortcuts instead"
                    .to_owned(),
            );
        }
        Self {
            inner: Mutex::new(StatusInner {
                backend,
                reports: initial_reports(config, backend),
                available: false,
                persistent_warnings,
                transient_warnings: Vec::new(),
                push_to_talk_available: ptt_available,
            }),
        }
    }

    /// Current backend name string (`portal`, `x11`, or `unavailable`).
    pub fn backend_name(&self) -> String {
        lock(&self.inner).backend.to_owned()
    }

    /// Current binding reports snapshot.
    pub fn reports(&self) -> Vec<BindingReport> {
        lock(&self.inner).reports.clone()
    }

    /// Alias for [`Self::reports`].
    pub fn bindings(&self) -> Vec<BindingReport> {
        self.reports()
    }

    /// Whether at least one global shortcut is currently bound and active.
    pub fn available(&self) -> bool {
        lock(&self.inner).available
    }

    /// Whether push-to-talk press/release is active on this backend.
    pub fn push_to_talk_available(&self) -> bool {
        lock(&self.inner).push_to_talk_available
    }

    /// Current non-transcript warnings (including manual fallback instructions).
    pub fn warnings(&self) -> Vec<String> {
        let inner = lock(&self.inner);
        let mut out: Vec<String> = Vec::new();
        for w in inner
            .persistent_warnings
            .iter()
            .chain(inner.transient_warnings.iter())
        {
            if !out.contains(w) {
                out.push(w.clone());
            }
        }
        out
    }

    /// Update push-to-talk capability status and its persistent warning.
    pub fn set_push_to_talk_capability(&self, requested: bool, supported: bool) {
        const PTT_WARNING: &str = "push-to-talk is unavailable because this shortcut backend does not provide release events; using toggle shortcuts instead";
        let mut inner = lock(&self.inner);
        inner.push_to_talk_available = requested && supported;
        inner
            .persistent_warnings
            .retain(|w| w.as_str() != PTT_WARNING);
        if requested && !supported {
            inner.persistent_warnings.push(PTT_WARNING.to_owned());
        }
    }

    /// Set the backend name for status and all binding reports.
    pub fn set_backend(&self, backend: &'static str) {
        let mut inner = lock(&self.inner);
        inner.backend = backend;
        for report in &mut inner.reports {
            report.backend = backend;
        }
    }

    /// Apply authoritative bound triggers (`action_id -> trigger string`).
    ///
    /// Exact strings are preserved (never replaced with `requested`). Missing or
    /// blank entries become `None`. Updates `available` and warnings accordingly.
    pub fn apply_bound_triggers(&self, bound: &BTreeMap<String, String>) {
        let mut inner = lock(&self.inner);
        let mut missing: Vec<&'static str> = Vec::new();
        let mut bound_count = 0usize;
        for report in &mut inner.reports {
            let actual = bound
                .get(report.action)
                .filter(|s| !s.trim().is_empty())
                .cloned();
            if actual.is_some() {
                bound_count += 1;
            } else {
                missing.push(report.action);
            }
            report.actual = actual;
        }
        inner.available = bound_count > 0;
        inner.transient_warnings = if bound_count == 0 {
            vec![format!(
                "global shortcut binding is unavailable (portal/backend returned no bindings). {MANUAL_SHORTCUT_INSTRUCTIONS}"
            )]
        } else if !missing.is_empty() {
            vec![format!(
                "some global shortcuts are unbound ({}). {MANUAL_SHORTCUT_INSTRUCTIONS}",
                missing.join(", ")
            )]
        } else {
            Vec::new()
        };
    }

    /// Apply shortcuts from a `ShortcutsChanged` payload, preserving exact strings.
    pub fn apply_changed_triggers<I, S>(&self, entries: I)
    where
        I: IntoIterator<Item = (S, S)>,
        S: AsRef<str>,
    {
        let mut map = BTreeMap::new();
        for (id, trigger) in entries {
            let id_str = id.as_ref();
            if SHORTCUT_ACTION_IDS.contains(&id_str) {
                map.insert(id_str.to_owned(), trigger.as_ref().to_owned());
            }
        }
        self.apply_bound_triggers(&map);
    }

    /// Mark the backend unavailable, clear `actual` bindings to `None`, and attach
    /// manual instructions in warnings.
    pub fn mark_unavailable(&self, reason: impl Into<String>) {
        let mut inner = lock(&self.inner);
        inner.available = false;
        for report in &mut inner.reports {
            report.actual = None;
        }
        let reason = reason.into();
        let reason_trimmed = reason.trim();
        let warning = if reason_trimmed.is_empty() {
            format!("global shortcuts are unavailable. {MANUAL_SHORTCUT_INSTRUCTIONS}")
        } else {
            format!("{reason_trimmed}. {MANUAL_SHORTCUT_INSTRUCTIONS}")
        };
        inner.transient_warnings = vec![warning];
    }

    /// Set an informational transient status note (keeps `available` unchanged).
    pub fn set_status_note(&self, note: impl Into<String>) {
        lock(&self.inner).transient_warnings = vec![note.into()];
    }

    /// Append extra transient warnings (deduplicated, non-transcript text).
    pub fn add_transient_warnings(&self, extra: Vec<String>) {
        let mut inner = lock(&self.inner);
        for w in extra {
            if !w.trim().is_empty() && !inner.transient_warnings.contains(&w) {
                inner.transient_warnings.push(w);
            }
        }
    }

    /// Clear transient status notes/warnings (keeps persistent warnings).
    pub fn clear_status_notes(&self) {
        lock(&self.inner).transient_warnings = Vec::new();
    }
}

impl ShortcutHooks for SharedShortcutStatus {
    fn backend_name(&self) -> String {
        self.backend_name()
    }

    fn bindings(&self) -> Vec<Value> {
        reports_to_json(&self.reports())
    }

    fn available(&self) -> bool {
        self.available()
    }

    fn warnings(&self) -> Vec<String> {
        self.warnings()
    }
}
