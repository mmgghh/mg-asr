//! Tests for global shortcuts (portal + X11), pure dispatch, binding reports, and
//! daemon service integration (Task 3.3).
//!
//! All tests are deterministic and self-contained: portal tests use an in-memory
//! fake `PortalAdapter`, X11 tests use pure trigger parsing or non-existent local
//! display sockets, and daemon tests use fake ASR backends, fake capture, and
//! private D-Bus buses. No real GNOME/KDE portal dialog, real X server grab, real
//! ASR model, or TUI process is ever invoked.

#![cfg(unix)]

use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

use crossbeam_channel::{TryRecvError, unbounded};
use mg_asr_audio::{AudioError, AudioEvent, InputSource};
use mg_asr_core::{AsrEvent, DeliveryIntent, Language, SessionPhase, ShortcutConfig, Word};
use mg_asr_desktop::service::{DaemonOptions, DaemonService, DeliveryHooks, ShortcutHooks};
use mg_asr_desktop::shortcuts::dispatch::{
    EventDispatcher, ServiceAction, ShortcutEdge, command_for_action, dispatch_for_phase,
    map_shortcut_event,
};
use mg_asr_desktop::shortcuts::portal::{
    PortalAdapter, PortalBindAction, PortalEvent, PortalEventStream, PortalFailure,
    PortalFailureKind, PortalFuture, PortalSession, PortalShortcutInfo, PortalTimeouts,
    spawn_portal_shortcuts_with, spawn_portal_shortcuts_with_timeouts,
};
use mg_asr_desktop::shortcuts::report::{
    MANUAL_SHORTCUT_INSTRUCTIONS, SharedShortcutStatus, binding_display_strings,
    format_binding_label, initial_reports, reports_to_json,
};
use mg_asr_desktop::shortcuts::x11::{find_keycode_in_mapping, parse_trigger};
use mg_asr_desktop::shortcuts::{
    ShortcutBackendKind, ShortcutCommand, ShortcutError, ShortcutSessionEnv, select_backend,
    spawn_shortcuts, spawn_shortcuts_for_session,
};
use mg_asr_desktop::{SERVICE_NAME, spawn_daemon};
use mg_asr_engine::{AsrBackend, EngineError, EngineHandle, SessionOptions};
use mg_asr_session::{CaptureControl, CaptureFactory, PostprocResources};
use serde_json::{Value, json};
use tempfile::TempDir;
use x11rb::protocol::xproto::ModMask;

const TIMEOUT: Duration = Duration::from_secs(5);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn assert_manual_instructions(text: &str) {
    let lower = text.to_lowercase();
    assert!(
        text.contains("mg-asr toggle"),
        "manual instructions must mention `mg-asr toggle`: {text}"
    );
    assert!(
        text.contains("--lang en") || text.contains("en|fa"),
        "manual instructions must mention language CLI flags: {text}"
    );
    assert!(
        lower.contains("desktop settings") || lower.contains("keyboard settings"),
        "manual instructions must mention desktop settings: {text}"
    );
}

fn assert_unavailable_with_manual(err: ShortcutError) {
    assert!(
        matches!(err, ShortcutError::Unavailable(_)),
        "expected ShortcutError::Unavailable, got {err:?}"
    );
    assert_manual_instructions(&err.to_string());
}

fn assert_implements_error_trait<T: std::error::Error>() {}

// ---------------------------------------------------------------------------
// Pure action ID -> ShortcutCommand mapping and phase dispatch
// ---------------------------------------------------------------------------

#[test]
fn action_ids_map_to_exact_shortcut_commands() {
    assert_eq!(command_for_action("toggle"), Some(ShortcutCommand::Toggle));
    assert_eq!(
        command_for_action("toggle-en"),
        Some(ShortcutCommand::ToggleLanguage(Language::En))
    );
    assert_eq!(
        command_for_action("toggle-fa"),
        Some(ShortcutCommand::ToggleLanguage(Language::Fa))
    );
    assert_eq!(command_for_action("toggle-de"), None);
    assert_eq!(command_for_action(""), None);
    assert_eq!(command_for_action("Toggle"), None, "action IDs are exact");

    let mut ptt_held = false;
    assert_eq!(
        map_shortcut_event(ShortcutEdge::Press, "toggle", false, true, &mut ptt_held),
        Some(ShortcutCommand::Toggle)
    );
    assert_eq!(
        map_shortcut_event(ShortcutEdge::Press, "toggle-en", false, true, &mut ptt_held),
        Some(ShortcutCommand::ToggleLanguage(Language::En))
    );
    assert_eq!(
        map_shortcut_event(ShortcutEdge::Press, "toggle-fa", false, true, &mut ptt_held),
        Some(ShortcutCommand::ToggleLanguage(Language::Fa))
    );
    assert_eq!(
        map_shortcut_event(ShortcutEdge::Release, "toggle", false, true, &mut ptt_held),
        None
    );
    assert_eq!(
        map_shortcut_event(ShortcutEdge::Press, "bogus", false, true, &mut ptt_held),
        None
    );
}

#[test]
fn toggle_phase_mapping_idle_start_listening_stop_finishing_ignored() {
    assert_eq!(
        dispatch_for_phase(&ShortcutCommand::Toggle, SessionPhase::Idle),
        Some(ServiceAction::Toggle)
    );
    assert_eq!(
        dispatch_for_phase(&ShortcutCommand::Toggle, SessionPhase::Listening),
        Some(ServiceAction::Stop)
    );
    assert_eq!(
        dispatch_for_phase(&ShortcutCommand::Toggle, SessionPhase::Finishing),
        None,
        "Toggle in Finishing must be ignored before calling daemon Toggle"
    );
    assert_eq!(
        dispatch_for_phase(&ShortcutCommand::Toggle, SessionPhase::Finished),
        Some(ServiceAction::Toggle)
    );
    assert_eq!(
        dispatch_for_phase(&ShortcutCommand::Toggle, SessionPhase::Error),
        Some(ServiceAction::Toggle)
    );
}

#[test]
fn language_specific_mapping_starts_language_when_idle_and_stops_any_active_session() {
    for lang in [Language::En, Language::Fa] {
        let cmd = ShortcutCommand::ToggleLanguage(lang);
        assert_eq!(
            dispatch_for_phase(&cmd, SessionPhase::Idle),
            Some(ServiceAction::ToggleLanguage(lang))
        );
        assert_eq!(
            dispatch_for_phase(&cmd, SessionPhase::Finished),
            Some(ServiceAction::ToggleLanguage(lang))
        );
        assert_eq!(
            dispatch_for_phase(&cmd, SessionPhase::Listening),
            Some(ServiceAction::Stop),
            "language-specific shortcut in an active session stops regardless of language"
        );
        assert_eq!(
            dispatch_for_phase(&cmd, SessionPhase::Finishing),
            Some(ServiceAction::Stop)
        );
    }
}

#[test]
fn push_to_talk_press_release_ordering_and_repeat_guards() {
    let mut held = false;
    assert_eq!(
        map_shortcut_event(ShortcutEdge::Press, "toggle", true, true, &mut held),
        Some(ShortcutCommand::PushToTalkStart)
    );
    assert!(held);
    assert_eq!(
        map_shortcut_event(ShortcutEdge::Press, "toggle", true, true, &mut held),
        None
    );
    assert_eq!(
        map_shortcut_event(ShortcutEdge::Release, "toggle", true, true, &mut held),
        Some(ShortcutCommand::PushToTalkStop)
    );
    assert!(!held);
    assert_eq!(
        map_shortcut_event(ShortcutEdge::Release, "toggle", true, true, &mut held),
        None
    );

    // Language-specific shortcuts remain language-toggle commands in PTT mode.
    assert_eq!(
        map_shortcut_event(ShortcutEdge::Press, "toggle-en", true, true, &mut held),
        Some(ShortcutCommand::ToggleLanguage(Language::En))
    );
    assert_eq!(
        map_shortcut_event(ShortcutEdge::Release, "toggle-en", true, true, &mut held),
        None
    );

    let mut dispatcher = EventDispatcher::new(true, true);
    assert!(dispatcher.push_to_talk_active());
    let seq = [
        (ShortcutEdge::Press, "toggle"),
        (ShortcutEdge::Press, "toggle"),
        (ShortcutEdge::Release, "toggle"),
        (ShortcutEdge::Release, "toggle"),
        (ShortcutEdge::Press, "toggle"),
        (ShortcutEdge::Release, "toggle"),
    ];
    let commands: Vec<ShortcutCommand> = seq
        .iter()
        .filter_map(|(edge, id)| dispatcher.handle_event(id, *edge))
        .collect();
    assert_eq!(
        commands,
        vec![
            ShortcutCommand::PushToTalkStart,
            ShortcutCommand::PushToTalkStop,
            ShortcutCommand::PushToTalkStart,
            ShortcutCommand::PushToTalkStop,
        ]
    );
}

#[test]
fn backend_without_release_events_disables_ptt_and_keeps_toggle_behavior() {
    let mut dispatcher = EventDispatcher::new(true, false);
    assert!(!dispatcher.push_to_talk_active());
    assert_eq!(
        dispatcher.handle_event("toggle", ShortcutEdge::Press),
        Some(ShortcutCommand::Toggle)
    );
    assert_eq!(
        dispatcher.handle_event("toggle", ShortcutEdge::Release),
        None,
        "backend without release events must not emit PTT stop commands"
    );

    assert_eq!(
        dispatch_for_phase(&ShortcutCommand::PushToTalkStart, SessionPhase::Idle),
        Some(ServiceAction::Toggle)
    );
    assert_eq!(
        dispatch_for_phase(&ShortcutCommand::PushToTalkStart, SessionPhase::Listening),
        None
    );
    assert_eq!(
        dispatch_for_phase(&ShortcutCommand::PushToTalkStop, SessionPhase::Listening),
        Some(ServiceAction::Stop)
    );
    assert_eq!(
        dispatch_for_phase(&ShortcutCommand::PushToTalkStop, SessionPhase::Idle),
        None
    );
}

// ---------------------------------------------------------------------------
// BindingReport, JSON, labels, and ShortcutError formatting
// ---------------------------------------------------------------------------

#[test]
fn binding_report_preserves_requested_and_actual_and_serializes_for_doctor() {
    let cfg = ShortcutConfig::default();
    let mut reports = initial_reports(&cfg, "portal");
    assert_eq!(reports.len(), 3);
    assert_eq!(
        reports.iter().map(|r| r.action).collect::<Vec<_>>(),
        vec!["toggle", "toggle-en", "toggle-fa"]
    );
    assert_eq!(reports[0].requested, cfg.toggle);
    assert_eq!(reports[1].requested, cfg.english);
    assert_eq!(reports[2].requested, cfg.persian);
    assert!(
        reports
            .iter()
            .all(|r| r.actual.is_none() && r.backend == "portal")
    );

    reports[0].actual = Some("CTRL+SHIFT+F9".to_owned());
    reports[1].actual = Some("Alt+F10".to_owned());

    let json_values = reports_to_json(&reports);
    assert_eq!(json_values.len(), 3);
    assert_eq!(
        json_values[0],
        json!({
            "action": "toggle",
            "requested": cfg.toggle,
            "actual": "CTRL+SHIFT+F9",
            "backend": "portal",
        })
    );
    assert_eq!(json_values[2]["actual"], Value::Null);
    assert_eq!(json_values[2]["requested"], json!(cfg.persian));

    let labels = binding_display_strings(&reports);
    assert_eq!(labels.len(), 3);
    assert!(labels[0].contains("CTRL+SHIFT+F9") && labels[0].contains(&cfg.toggle));
    assert!(
        labels[2].to_lowercase().contains("unbound") || labels[2].to_lowercase().contains("none")
    );
    assert_eq!(labels[1], format_binding_label(&reports[1]));
}

#[test]
fn shortcut_error_variants_display_and_manual_instructions() {
    assert_implements_error_trait::<ShortcutError>();
    let u = ShortcutError::Unavailable("portal missing".to_owned());
    assert!(u.to_string().contains("portal missing"));
    let b = ShortcutError::Backend("x11 grab failed".to_owned());
    assert!(b.to_string().contains("x11 grab failed"));
    let c = ShortcutError::Config("invalid trigger".to_owned());
    assert!(c.to_string().contains("invalid trigger"));
    assert_manual_instructions(MANUAL_SHORTCUT_INSTRUCTIONS);
    assert_manual_instructions(ShortcutError::manual_instructions());
}

// ---------------------------------------------------------------------------
// Backend selection and X11 trigger parsing (pure)
// ---------------------------------------------------------------------------

#[test]
fn backend_selection_prefers_portal_on_wayland_and_never_x11_grabs() {
    let wl_only = ShortcutSessionEnv {
        wayland_display: Some("wayland-0".to_owned()),
        display: None,
        xdg_session_type: Some("wayland".to_owned()),
    };
    assert_eq!(select_backend(&wl_only), ShortcutBackendKind::Portal);

    // Even when XWayland DISPLAY is also set, Wayland session must select portal,
    // never X11 grabs.
    let wl_and_x11 = ShortcutSessionEnv {
        wayland_display: Some("wayland-0".to_owned()),
        display: Some(":0".to_owned()),
        xdg_session_type: Some("wayland".to_owned()),
    };
    assert_eq!(select_backend(&wl_and_x11), ShortcutBackendKind::Portal);

    let wl_display_var_only = ShortcutSessionEnv {
        wayland_display: Some("wayland-1".to_owned()),
        display: Some(":1".to_owned()),
        xdg_session_type: None,
    };
    assert_eq!(
        select_backend(&wl_display_var_only),
        ShortcutBackendKind::Portal
    );

    let x11_session = ShortcutSessionEnv {
        wayland_display: None,
        display: Some(":0".to_owned()),
        xdg_session_type: Some("x11".to_owned()),
    };
    assert_eq!(select_backend(&x11_session), ShortcutBackendKind::X11);

    // Explicit X11 session type with a leftover WAYLAND_DISPLAY uses X11.
    let x11_with_leftover_wl = ShortcutSessionEnv {
        wayland_display: Some("wayland-0".to_owned()),
        display: Some(":0".to_owned()),
        xdg_session_type: Some("x11".to_owned()),
    };
    assert_eq!(
        select_backend(&x11_with_leftover_wl),
        ShortcutBackendKind::X11
    );

    let headless = ShortcutSessionEnv::headless();
    assert_eq!(select_backend(&headless), ShortcutBackendKind::Unavailable);
}

#[test]
fn x11_parse_trigger_is_case_insensitive_and_parses_keys_and_modifiers() {
    let p = parse_trigger("Ctrl+Alt+Space").expect("Ctrl+Alt+Space valid");
    assert_eq!(p.modifiers, ModMask::CONTROL | ModMask::M1);
    assert_eq!(p.keysym, 0x0020);

    let lower = parse_trigger("ctrl+alt+e").expect("lowercase valid");
    let upper = parse_trigger("CTRL+ALT+E").expect("uppercase valid");
    assert_eq!(lower, upper);
    assert_eq!(upper.keysym, 'e' as u32);
    assert_eq!(upper.modifiers, ModMask::CONTROL | ModMask::M1);

    let p_key = parse_trigger("cTrL+aLt+p").expect("mixed case p valid");
    assert_eq!(p_key.keysym, 'p' as u32);

    let super_f5 = parse_trigger("Super+Shift+F5").expect("Super+Shift+F5 valid");
    assert_eq!(super_f5.modifiers, ModMask::M4 | ModMask::SHIFT);
    assert_eq!(super_f5.keysym, 0xFFBE + 4);

    let meta = parse_trigger("Meta+Return").expect("Meta+Return valid");
    assert_eq!(meta.modifiers, ModMask::M4);
    assert_eq!(meta.keysym, 0xFF0D);
}

#[test]
fn x11_parse_trigger_rejects_invalid_and_unsupported_config_cleanly() {
    for bad in [
        "",
        "   ",
        "Ctrl+",
        "+Space",
        "Ctrl++Space",
        "Bogus+Space",
        "Ctrl+UnknownKeyName",
        "Ctrl+Alt",
        "Ctrl+Alt+Shift",
        "F0",
        "F99",
        "Ctrl+Alt+AltGr",
        "Ctrl+Alt+\n",
    ] {
        let err = parse_trigger(bad).expect_err("expected parse error");
        assert!(
            matches!(err, ShortcutError::Config(_)),
            "expected Config error for {bad:?}, got {err:?}"
        );
    }
}

#[test]
fn x11_event_mapper_handles_press_release_modifiers_and_auto_repeat() {
    use mg_asr_desktop::shortcuts::x11::X11EventMapper;

    let ctrl_alt: u16 = u16::from(ModMask::CONTROL | ModMask::M1);
    let lock = u16::from(ModMask::LOCK | ModMask::M2);
    let bindings = vec![(38u8, ctrl_alt, "toggle"), (26u8, ctrl_alt, "toggle-en")];

    // Toggle mode: press toggles, auto-repeat press while held ignored, release
    // ignored for command emission but clears held state so next press works.
    let mut toggle_mapper = X11EventMapper::new(false, bindings.clone());
    assert_eq!(
        toggle_mapper.on_key_press(38, ctrl_alt | lock),
        Some(ShortcutCommand::Toggle)
    );
    assert_eq!(toggle_mapper.on_key_press(38, ctrl_alt | lock), None);
    assert_eq!(toggle_mapper.on_key_release(38, ctrl_alt | lock), None);
    assert_eq!(
        toggle_mapper.on_key_press(38, ctrl_alt),
        Some(ShortcutCommand::Toggle)
    );
    // Wrong modifiers do not trigger binding.
    assert_eq!(toggle_mapper.on_key_press(38, 0), None);
    assert_eq!(toggle_mapper.on_key_press(99, ctrl_alt), None);

    // PTT mode: press -> start, release -> stop in order, no repeat flap.
    let mut ptt_mapper = X11EventMapper::new(true, bindings);
    assert_eq!(
        ptt_mapper.on_key_press(38, ctrl_alt),
        Some(ShortcutCommand::PushToTalkStart)
    );
    assert_eq!(ptt_mapper.on_key_press(38, ctrl_alt), None);
    assert_eq!(
        ptt_mapper.on_key_release(38, ctrl_alt),
        Some(ShortcutCommand::PushToTalkStop)
    );
    assert_eq!(ptt_mapper.on_key_release(38, ctrl_alt), None);
    assert_eq!(
        ptt_mapper.on_key_press(26, ctrl_alt),
        Some(ShortcutCommand::ToggleLanguage(Language::En))
    );
    assert_eq!(ptt_mapper.on_key_release(26, ctrl_alt), None);
}

#[test]
fn keycode_lookup_prefers_unshifted_and_reports_shift_requirement() {
    let keysyms = [0u32, 0, 0x65, 0x45, 0x20, 0x20];
    assert_eq!(
        find_keycode_in_mapping(&keysyms, 8, 2, 0x65),
        Some((9, false))
    );
    assert_eq!(
        find_keycode_in_mapping(&keysyms, 8, 2, 0x20),
        Some((10, false))
    );
    assert_eq!(
        find_keycode_in_mapping(&keysyms, 8, 2, 0x45),
        Some((9, true))
    );
    assert_eq!(find_keycode_in_mapping(&keysyms, 8, 2, 0x9999), None);
}

// ---------------------------------------------------------------------------
// In-memory fake portal adapter for portal backend tests
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum BindResponse {
    Triggers(Vec<PortalShortcutInfo>),
    Error(PortalFailure),
    Pending,
}

#[derive(Default)]
struct FakePortalInner {
    calls: Vec<String>,
    bind_calls: Vec<Vec<PortalBindAction>>,
    sessions_created: usize,
    session_senders: HashMap<String, tokio::sync::mpsc::UnboundedSender<PortalEvent>>,
    closed_sessions: Vec<String>,
    current_session_path: Option<String>,
}

struct FakePortalAdapter {
    inner: Mutex<FakePortalInner>,
    register_result: Result<(), PortalFailure>,
    rebind_failures: bool,
    create_failure: PortalFailure,
    bind_queue: Mutex<VecDeque<BindResponse>>,
    supports_release: bool,
}

impl FakePortalAdapter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(FakePortalInner::default()),
            register_result: Ok(()),
            rebind_failures: false,
            create_failure: PortalFailure::new(
                PortalFailureKind::Unavailable,
                "portal session creation failed",
            ),
            bind_queue: Mutex::new(VecDeque::new()),
            supports_release: true,
        })
    }

    fn with_register_error(kind: PortalFailureKind) -> Arc<Self> {
        let mut inner = Self::new();
        Arc::get_mut(&mut inner).unwrap().register_result =
            Err(PortalFailure::new(kind, "fake register_host_app failure"));
        inner
    }

    fn with_rebind_failures() -> Arc<Self> {
        let mut inner = Self::new();
        Arc::get_mut(&mut inner).unwrap().rebind_failures = true;
        inner
    }

    fn with_bind_queue(responses: Vec<BindResponse>) -> Arc<Self> {
        let mut inner = Self::new();
        Arc::get_mut(&mut inner).unwrap().bind_queue = Mutex::new(VecDeque::from(responses));
        inner
    }

    fn with_supports_release(supports: bool) -> Arc<Self> {
        let mut inner = Self::new();
        Arc::get_mut(&mut inner).unwrap().supports_release = supports;
        inner
    }

    fn calls(&self) -> Vec<String> {
        lock(&self.inner).calls.clone()
    }

    fn bind_call_count(&self) -> usize {
        lock(&self.inner).bind_calls.len()
    }

    fn sessions_created_count(&self) -> usize {
        lock(&self.inner).sessions_created
    }

    fn current_session_path(&self) -> String {
        lock(&self.inner)
            .current_session_path
            .clone()
            .expect("current session exists")
    }

    fn emit(&self, event: PortalEvent) {
        let inner = lock(&self.inner);
        let path = inner
            .current_session_path
            .as_deref()
            .expect("current session for emit");
        let tx = inner
            .session_senders
            .get(path)
            .expect("sender for current session");
        tx.send(event).expect("event stream receiver alive");
    }

    fn emit_activated(&self, action: &str) {
        let path = self.current_session_path();
        self.emit(PortalEvent::Activated {
            session_path: path,
            action: action.to_owned(),
        });
    }

    fn emit_deactivated(&self, action: &str) {
        let path = self.current_session_path();
        self.emit(PortalEvent::Deactivated {
            session_path: path,
            action: action.to_owned(),
        });
    }

    fn closed_session_count(&self) -> usize {
        lock(&self.inner).closed_sessions.len()
    }

    fn bind_calls(&self) -> Vec<Vec<PortalBindAction>> {
        lock(&self.inner).bind_calls.clone()
    }
}

fn shortcut_info(id: &str, trigger: &str) -> PortalShortcutInfo {
    PortalShortcutInfo {
        id: id.to_owned(),
        trigger_description: trigger.to_owned(),
    }
}

fn default_fake_triggers() -> Vec<PortalShortcutInfo> {
    vec![
        shortcut_info("toggle", "CTRL+ALT+SPACE (portal)"),
        shortcut_info("toggle-en", "META+1"),
        shortcut_info("toggle-fa", "XF86Launch2"),
    ]
}

impl PortalAdapter for FakePortalAdapter {
    fn register_host_app<'a>(
        &'a self,
        _timeout: Duration,
    ) -> PortalFuture<'a, Result<(), PortalFailure>> {
        Box::pin(async move {
            lock(&self.inner).calls.push("register_host_app".to_owned());
            self.register_result.clone()
        })
    }

    fn create_session(
        &self,
    ) -> PortalFuture<'_, Result<(PortalSession, PortalEventStream), PortalFailure>> {
        Box::pin(async move {
            let mut inner = lock(&self.inner);
            inner.calls.push("create_session".to_owned());
            inner.sessions_created += 1;
            let session_num = inner.sessions_created;
            if self.rebind_failures && session_num > 1 {
                return Err(self.create_failure.clone());
            }
            let path = format!("/org/freedesktop/portal/desktop/session/test/{session_num}");
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<PortalEvent>();
            inner.session_senders.insert(path.clone(), tx);
            inner.current_session_path = Some(path.clone());
            inner
                .calls
                .push("subscribed_activated_deactivated_changed".to_owned());
            drop(inner);
            let stream = futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx));
            Ok((
                PortalSession { path },
                Box::pin(stream) as PortalEventStream,
            ))
        })
    }

    fn list_shortcuts<'a>(
        &'a self,
        _session: &'a PortalSession,
    ) -> PortalFuture<'a, Result<Vec<PortalShortcutInfo>, PortalFailure>> {
        Box::pin(async move {
            lock(&self.inner).calls.push("list_shortcuts".to_owned());
            Ok(Vec::new())
        })
    }

    fn bind_shortcuts<'a>(
        &'a self,
        _session: &'a PortalSession,
        actions: &'a [PortalBindAction],
    ) -> PortalFuture<'a, Result<Vec<PortalShortcutInfo>, PortalFailure>> {
        Box::pin(async move {
            {
                let mut inner = lock(&self.inner);
                inner.calls.push("bind_shortcuts".to_owned());
                inner.bind_calls.push(actions.to_vec());
            }
            let response = lock(&self.bind_queue)
                .pop_front()
                .unwrap_or_else(|| BindResponse::Triggers(default_fake_triggers()));
            match response {
                BindResponse::Triggers(list) => Ok(list),
                BindResponse::Error(e) => Err(e),
                BindResponse::Pending => std::future::pending().await,
            }
        })
    }

    fn close_session<'a>(&'a self, session: PortalSession) -> PortalFuture<'a, ()> {
        Box::pin(async move {
            let mut inner = lock(&self.inner);
            inner.calls.push("close_session".to_owned());
            inner.closed_sessions.push(session.path.clone());
            inner.session_senders.remove(&session.path);
        })
    }

    fn supports_release_events(&self) -> bool {
        self.supports_release
    }
}

// ---------------------------------------------------------------------------
// Portal backend tests with fake adapter
// ---------------------------------------------------------------------------

#[test]
fn portal_registers_host_first_lists_then_single_bind_and_preserves_actual_triggers() {
    let portal = FakePortalAdapter::new();
    let cfg = ShortcutConfig::default();
    let (rt, _rx) = spawn_portal_shortcuts_with(portal.clone(), &cfg, false)
        .expect("fake portal binds successfully");

    let calls = portal.calls();
    assert_eq!(calls.first().map(String::as_str), Some("register_host_app"));
    let pos_create = calls
        .iter()
        .position(|c| c == "create_session")
        .expect("create_session called");
    let pos_list = calls
        .iter()
        .position(|c| c == "list_shortcuts")
        .expect("list_shortcuts called");
    let pos_bind = calls
        .iter()
        .position(|c| c == "bind_shortcuts")
        .expect("bind_shortcuts called");
    assert!(
        pos_create > 0
            && pos_list > pos_create
            && pos_bind > pos_list
            && calls.iter().filter(|c| *c == "register_host_app").count() == 1
            && calls.iter().filter(|c| *c == "bind_shortcuts").count() == 1,
        "unexpected portal call order: {calls:?}"
    );

    assert_eq!(
        portal.bind_call_count(),
        1,
        "all actions must be bound in one BindShortcuts call"
    );
    let reports = rt.reports();
    assert_eq!(reports.len(), 3);
    assert_eq!(reports[0].action, "toggle");
    assert_eq!(reports[0].requested, cfg.toggle);
    assert_eq!(
        reports[0].actual.as_deref(),
        Some("CTRL+ALT+SPACE (portal)")
    );
    assert_eq!(reports[0].backend, "portal");
    assert_ne!(reports[0].actual.as_deref(), Some(cfg.toggle.as_str()));
    assert_eq!(reports[1].requested, cfg.english);
    assert_eq!(reports[1].actual.as_deref(), Some("META+1"));
    assert_eq!(reports[2].requested, cfg.persian);
    assert_eq!(reports[2].actual.as_deref(), Some("XF86Launch2"));
    assert!(rt.available());
    assert_eq!(rt.backend_name(), "portal");

    let hook_values = ShortcutHooks::bindings(&rt);
    assert_eq!(hook_values[1]["actual"], json!("META+1"));
    assert_eq!(hook_values[1]["requested"], json!(cfg.english));

    rt.shutdown();
    assert_eq!(rt.bindings(), rt.reports());
    assert!(
        portal.closed_session_count() >= 1,
        "shutdown closes portal session cleanly"
    );
}

#[test]
fn portal_preferred_triggers_and_requested_strings_come_from_config() {
    let portal = FakePortalAdapter::new();
    let cfg = ShortcutConfig {
        toggle: "Ctrl+Shift+F9".to_owned(),
        english: "Ctrl+Shift+F10".to_owned(),
        persian: "Ctrl+Shift+F11".to_owned(),
    };
    let (rt, _rx) = spawn_portal_shortcuts_with(portal.clone(), &cfg, false).expect("spawn ok");
    let reports = rt.reports();
    assert_eq!(reports[0].requested, "Ctrl+Shift+F9");
    assert_eq!(reports[1].requested, "Ctrl+Shift+F10");
    assert_eq!(reports[2].requested, "Ctrl+Shift+F11");
    // Actual triggers from portal differ and are never overwritten with config strings.
    assert_eq!(
        reports[0].actual.as_deref(),
        Some("CTRL+ALT+SPACE (portal)")
    );
    rt.shutdown();

    // BindShortcuts received all three actions together with config preferred triggers.
    let binds = portal.bind_calls();
    assert_eq!(binds.len(), 1);
    assert_eq!(
        binds[0].iter().map(|a| a.id).collect::<Vec<_>>(),
        vec!["toggle", "toggle-en", "toggle-fa"]
    );
    assert_eq!(binds[0][0].preferred_trigger, "Ctrl+Shift+F9");
    assert_eq!(binds[0][1].preferred_trigger, "Ctrl+Shift+F10");
    assert_eq!(binds[0][2].preferred_trigger, "Ctrl+Shift+F11");
}

#[test]
fn portal_missing_backend_and_register_failure_return_unavailable_with_manual_instructions() {
    let cfg = ShortcutConfig::default();
    for kind in [
        PortalFailureKind::Unsupported,
        PortalFailureKind::Unavailable,
        PortalFailureKind::Denied,
    ] {
        let portal = FakePortalAdapter::with_register_error(kind);
        let err = spawn_portal_shortcuts_with(portal.clone(), &cfg, false)
            .expect_err("missing/failing portal must return error");
        assert_unavailable_with_manual(err);
        assert_eq!(
            portal.calls(),
            vec!["register_host_app".to_owned()],
            "no portal session/proxy calls may happen before successful register_host_app"
        );
    }

    let portal = FakePortalAdapter::with_bind_queue(vec![BindResponse::Error(PortalFailure::new(
        PortalFailureKind::Unsupported,
        "BindShortcuts unsupported",
    ))]);
    let err = spawn_portal_shortcuts_with(portal, &cfg, false)
        .expect_err("unsupported BindShortcuts must return Unavailable");
    assert_unavailable_with_manual(err);

    let portal_empty = FakePortalAdapter::with_bind_queue(vec![BindResponse::Triggers(Vec::new())]);
    let err_empty = spawn_portal_shortcuts_with(portal_empty, &cfg, false)
        .expect_err("empty bind must return Unavailable");
    assert_unavailable_with_manual(err_empty);
}

#[test]
fn portal_partial_bind_marks_missing_actions_none_and_warns_manual_instructions() {
    let portal =
        FakePortalAdapter::with_bind_queue(vec![BindResponse::Triggers(vec![shortcut_info(
            "toggle", "CTRL+F7",
        )])]);
    let cfg = ShortcutConfig::default();
    let (rt, _rx) =
        spawn_portal_shortcuts_with(portal, &cfg, false).expect("partial bind returns runtime");
    let reports = rt.reports();
    assert_eq!(reports[0].actual.as_deref(), Some("CTRL+F7"));
    assert_eq!(reports[1].actual, None);
    assert_eq!(reports[2].actual, None);
    assert!(rt.available(), "one bound action keeps backend usable");
    assert_manual_instructions(&rt.warnings().join(" "));
    rt.shutdown();
}

#[test]
fn portal_activated_deactivated_and_shortcuts_changed_signals_handled() {
    let portal = FakePortalAdapter::new();
    let cfg = ShortcutConfig::default();
    let (rt, rx) = spawn_portal_shortcuts_with(portal.clone(), &cfg, false).expect("spawn ok");

    portal.emit(PortalEvent::Activated {
        session_path: "/org/freedesktop/portal/desktop/session/other/app".to_owned(),
        action: "toggle-en".to_owned(),
    });
    portal.emit_activated("toggle");
    portal.emit_activated("toggle-en");
    portal.emit_activated("toggle-fa");
    portal.emit_activated("unknown-action");

    assert_eq!(rx.recv_timeout(TIMEOUT).unwrap(), ShortcutCommand::Toggle);
    assert_eq!(
        rx.recv_timeout(TIMEOUT).unwrap(),
        ShortcutCommand::ToggleLanguage(Language::En)
    );
    assert_eq!(
        rx.recv_timeout(TIMEOUT).unwrap(),
        ShortcutCommand::ToggleLanguage(Language::Fa)
    );
    assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));

    portal.emit(PortalEvent::ShortcutsChanged {
        session_path: portal.current_session_path(),
        shortcuts: vec![
            shortcut_info("toggle", "F24"),
            shortcut_info("toggle-en", "SUPER+E"),
        ],
    });
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let reports = rt.reports();
        if reports[0].actual.as_deref() == Some("F24") {
            assert_eq!(reports[0].requested, cfg.toggle);
            assert_eq!(reports[1].actual.as_deref(), Some("SUPER+E"));
            assert_eq!(reports[1].requested, cfg.english);
            assert_eq!(reports[2].actual, None);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "ShortcutsChanged did not update reports: {reports:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    portal.emit_deactivated("toggle");
    assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));

    rt.shutdown();
    assert_eq!(
        rx.recv_timeout(TIMEOUT).unwrap_err(),
        crossbeam_channel::RecvTimeoutError::Disconnected
    );
}

#[test]
fn portal_push_to_talk_maps_activated_and_deactivated_and_reports_ptt_capability() {
    let portal = FakePortalAdapter::new();
    let cfg = ShortcutConfig::default();
    let (rt, rx) = spawn_portal_shortcuts_with(portal.clone(), &cfg, true).expect("spawn PTT ok");
    assert!(rt.push_to_talk_available());
    portal.emit_activated("toggle");
    portal.emit_deactivated("toggle");
    assert_eq!(
        rx.recv_timeout(TIMEOUT).unwrap(),
        ShortcutCommand::PushToTalkStart
    );
    assert_eq!(
        rx.recv_timeout(TIMEOUT).unwrap(),
        ShortcutCommand::PushToTalkStop
    );
    rt.shutdown();

    let portal_no_rel = FakePortalAdapter::with_supports_release(false);
    let (rt2, rx2) =
        spawn_portal_shortcuts_with(portal_no_rel.clone(), &cfg, true).expect("spawn fallback ok");
    assert!(!rt2.push_to_talk_available());
    assert!(
        rt2.warnings()
            .iter()
            .any(|w| w.to_lowercase().contains("push-to-talk")),
        "expected push-to-talk unavailable warning: {:?}",
        rt2.warnings()
    );
    portal_no_rel.emit_activated("toggle");
    portal_no_rel.emit_deactivated("toggle");
    assert_eq!(rx2.recv_timeout(TIMEOUT).unwrap(), ShortcutCommand::Toggle);
    assert_eq!(rx2.try_recv(), Err(TryRecvError::Empty));
    rt2.shutdown();
}

#[test]
fn portal_session_loss_rebinds_and_reports_unavailable_without_prompt_loop() {
    // A: first session closes -> rebinds on a fresh session and keeps working.
    let portal = FakePortalAdapter::new();
    let cfg = ShortcutConfig::default();
    let (rt, rx) = spawn_portal_shortcuts_with_timeouts(
        portal.clone(),
        &cfg,
        false,
        PortalTimeouts {
            rebind_backoff: Duration::from_millis(20),
            ..PortalTimeouts::default()
        },
    )
    .expect("initial bind ok");
    assert_eq!(portal.sessions_created_count(), 1);
    let old_path = portal.current_session_path();
    portal.emit(PortalEvent::SessionClosed {
        session_path: old_path,
    });
    let deadline = Instant::now() + TIMEOUT;
    while portal.sessions_created_count() < 2 || portal.bind_call_count() < 2 {
        assert!(
            Instant::now() < deadline,
            "session loss did not trigger rebind"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    portal.emit_activated("toggle-en");
    assert_eq!(
        rx.recv_timeout(TIMEOUT).unwrap(),
        ShortcutCommand::ToggleLanguage(Language::En)
    );
    rt.shutdown();

    // B: persistent rebind failures stop after bounded attempts and report unavailable.
    let failing = FakePortalAdapter::with_rebind_failures();
    let (rt2, _rx2) = spawn_portal_shortcuts_with_timeouts(
        failing.clone(),
        &cfg,
        false,
        PortalTimeouts {
            rebind_backoff: Duration::from_millis(20),
            ..PortalTimeouts::default()
        },
    )
    .expect("first bind succeeds");
    failing.emit(PortalEvent::SessionClosed {
        session_path: failing.current_session_path(),
    });
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let w = rt2.warnings().join(" ");
        if !rt2.available() && w.contains("automatic rebind limit") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "did not settle at unavailable after bounded rebind attempts: {w}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !rt2.available(),
        "runtime must report unavailable after rebind failures"
    );
    assert_manual_instructions(&rt2.warnings().join(" "));
    assert!(rt2.reports().iter().all(|r| r.actual.is_none()));
    let attempts_before = failing.sessions_created_count();
    assert_eq!(
        attempts_before, 4,
        "expected exactly 1 initial session + 3 bounded rebind attempts, got {attempts_before}"
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        failing.sessions_created_count(),
        attempts_before,
        "must not loop rebind prompts forever after bounded attempts fail"
    );
    rt2.shutdown();
}

#[test]
fn portal_stable_session_rebind_refills_budget_after_stability_period() {
    let portal = FakePortalAdapter::new();
    let cfg = ShortcutConfig::default();
    let (rt, _rx) = spawn_portal_shortcuts_with_timeouts(
        portal.clone(),
        &cfg,
        false,
        PortalTimeouts {
            rebind_backoff: Duration::from_millis(5),
            stable_session_min_age: Duration::from_millis(40),
            ..PortalTimeouts::default()
        },
    )
    .expect("initial bind ok");
    // More than MAX_TOTAL_REBINDS (3) rebinds succeed when each prior session was stable.
    for expected_total in 2..=6 {
        std::thread::sleep(Duration::from_millis(60));
        portal.emit(PortalEvent::SessionClosed {
            session_path: portal.current_session_path(),
        });
        let deadline = Instant::now() + TIMEOUT;
        while portal.sessions_created_count() < expected_total
            || portal.bind_call_count() < expected_total
            || !rt.available()
        {
            assert!(
                Instant::now() < deadline,
                "stable session {expected_total} did not rebind (refill failed)"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(rt.available());
    }
    rt.shutdown();
}

#[test]
fn portal_slow_bind_dialog_does_not_block_spawn_and_drop_cancels_prompt_cleanly() {
    let portal = FakePortalAdapter::with_bind_queue(vec![BindResponse::Pending]);
    let cfg = ShortcutConfig::default();
    let start = Instant::now();
    let (rt, _rx) = spawn_portal_shortcuts_with_timeouts(
        portal.clone(),
        &cfg,
        false,
        PortalTimeouts {
            early_bind_window: Duration::from_millis(120),
            bind_prompt: Duration::from_secs(30),
            ..PortalTimeouts::default()
        },
    )
    .expect("pending bind returns runtime after early window");
    let elapsed = start.elapsed();
    assert!(
        elapsed >= Duration::from_millis(100) && elapsed < Duration::from_secs(2),
        "spawn_shortcuts should return shortly after early_bind_window, took {elapsed:?}"
    );
    assert!(!rt.available());
    drop(rt); // Drop cleanup must close session and join worker promptly.
    assert!(portal.closed_session_count() >= 1);
}

// ---------------------------------------------------------------------------
// Real spawn_shortcuts entry points (headless, X11 no-display, private bus no-portal)
// ---------------------------------------------------------------------------

#[test]
fn spawn_shortcuts_for_session_headless_returns_unavailable_quickly() {
    let cfg = ShortcutConfig::default();
    let start = Instant::now();
    let err = spawn_shortcuts_for_session(&cfg, false, ShortcutSessionEnv::headless())
        .expect_err("headless spawn_shortcuts must return error");
    assert!(
        start.elapsed() < Duration::from_millis(500),
        "headless spawn_shortcuts must return immediately"
    );
    assert_unavailable_with_manual(err);
}

#[test]
fn spawn_shortcuts_for_session_x11_missing_display_returns_unavailable_without_panic() {
    let cfg = ShortcutConfig::default();
    let env = ShortcutSessionEnv {
        wayland_display: None,
        display: Some(":12399".to_owned()),
        xdg_session_type: Some("x11".to_owned()),
    };
    let start = Instant::now();
    let err = spawn_shortcuts_for_session(&cfg, false, env)
        .expect_err("non-existent X display must fail cleanly");
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "X11 connect failure must be fast, took {:?}",
        start.elapsed()
    );
    assert_unavailable_with_manual(err);
}

#[test]
fn spawn_shortcuts_for_session_x11_invalid_config_returns_config_error() {
    // All triggers invalid -> Config error (display never contacted if config pre-validated,
    // or clean Config error from backend). Accept Config or Unavailable-with-config-cause:
    // we require Config when every trigger is invalid.
    let cfg = ShortcutConfig {
        toggle: "Bogus++".to_owned(),
        english: "NotAKey".to_owned(),
        persian: "Ctrl+".to_owned(),
    };
    let env = ShortcutSessionEnv {
        wayland_display: None,
        display: Some(":12399".to_owned()),
        xdg_session_type: Some("x11".to_owned()),
    };
    let err = spawn_shortcuts_for_session(&cfg, false, env)
        .expect_err("all-invalid config must error cleanly");
    assert!(
        matches!(err, ShortcutError::Config(_)),
        "expected Config error for all-invalid triggers, got {err:?}"
    );
}

#[test]
fn spawn_shortcuts_real_entrypoint_headless_no_tui_and_private_bus_no_portal() {
    const CHILD_ENV: &str = "MG_ASR_SHORTCUTS_SPAWN_CHILD";
    if let Some(mode) = std::env::var_os(CHILD_ENV) {
        run_spawn_child(OsStr::new(&mode));
        return;
    }

    // 1. Headless child: no WAYLAND_DISPLAY/DISPLAY/XDG_SESSION_TYPE; fake `mg-asr` on PATH
    //    writes a sentinel file if ever executed (proving no TUI/CLI child was spawned).
    let temp = tempdir();
    let bin_dir = temp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let sentinel = temp.path().join("tui-was-spawned");
    let fake_mg_asr = bin_dir.join("mg-asr");
    fs::write(
        &fake_mg_asr,
        format!(
            "#!/bin/sh\necho invoked >> '{}'\nexit 99\n",
            sentinel.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_mg_asr, fs::Permissions::from_mode(0o755)).unwrap();

    let exe = std::env::current_exe().unwrap();
    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let headless_out = Command::new(&exe)
        .args([
            "--exact",
            "spawn_shortcuts_real_entrypoint_headless_no_tui_and_private_bus_no_portal",
            "--nocapture",
        ])
        .env(CHILD_ENV, "headless")
        .env("PATH", &path_env)
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DISPLAY")
        .env_remove("XDG_SESSION_TYPE")
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .stdin(Stdio::null())
        .output()
        .expect("run headless child");
    assert!(
        headless_out.status.success(),
        "headless child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&headless_out.stdout),
        String::from_utf8_lossy(&headless_out.stderr)
    );
    assert!(
        !sentinel.exists(),
        "shortcut path must never spawn `mg-asr` / TUI"
    );

    // 2. Private session bus child with Wayland vars set and NO portal service running.
    //    DISPLAY also set to an unused local socket to prove Wayland never falls back
    //    to XWayland grabs and portal failure returns Unavailable quickly.
    let bus = PrivateBus::start();
    let wl_out = Command::new(&exe)
        .args([
            "--exact",
            "spawn_shortcuts_real_entrypoint_headless_no_tui_and_private_bus_no_portal",
            "--nocapture",
        ])
        .env(CHILD_ENV, "wayland_no_portal")
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .env("PATH", &path_env)
        .env("XDG_SESSION_TYPE", "wayland")
        .env("WAYLAND_DISPLAY", "wayland-0")
        .env("DISPLAY", ":12399")
        .env_remove("GTK_USE_PORTAL")
        .stdin(Stdio::null())
        .output()
        .expect("run wayland-no-portal child");
    assert!(
        wl_out.status.success(),
        "wayland-no-portal child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&wl_out.stdout),
        String::from_utf8_lossy(&wl_out.stderr)
    );
    assert!(!sentinel.exists(), "portal failure must never spawn TUI");
}

fn run_spawn_child(mode: &OsStr) {
    let cfg = ShortcutConfig::default();
    let start = Instant::now();
    match mode.to_str().unwrap_or("") {
        "headless" => {
            let err = spawn_shortcuts(&cfg, false).expect_err("headless must return Err");
            assert!(start.elapsed() < Duration::from_secs(3));
            assert_unavailable_with_manual(err);
        }
        "wayland_no_portal" => {
            // Run spawn_shortcuts on its own thread and enforce bounded wait so a
            // portal hang fails fast rather than hanging the suite.
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(spawn_shortcuts(&cfg, false).map(|_| ()));
            });
            let res = rx
                .recv_timeout(Duration::from_secs(15))
                .expect("spawn_shortcuts on missing portal hung beyond 15s");
            assert!(start.elapsed() < Duration::from_secs(15));
            assert_unavailable_with_manual(res.expect_err("missing portal must be Unavailable"));
        }
        other => panic!("unknown child mode: {other}"),
    }
}

// ---------------------------------------------------------------------------
// SharedShortcutStatus & Doctor JSON integration
// ---------------------------------------------------------------------------

#[test]
fn shared_shortcut_status_reports_and_unavailable_state_work_for_doctor_hooks() {
    let cfg = ShortcutConfig::default();
    let status = SharedShortcutStatus::new(&cfg, "portal", true, false);
    assert_eq!(status.backend_name(), "portal");
    assert!(!status.available());
    assert!(!status.push_to_talk_available());
    assert!(
        status
            .warnings()
            .iter()
            .any(|w| w.to_lowercase().contains("push-to-talk"))
    );
    assert!(
        ShortcutHooks::warnings(&status)
            .iter()
            .all(|w| !w.is_empty())
    );

    status.mark_unavailable("portal backend unavailable");
    assert!(!ShortcutHooks::available(&status));
    assert_eq!(ShortcutHooks::backend_name(&status), "portal");
    assert_manual_instructions(&ShortcutHooks::warnings(&status).join(" "));
    let bindings = ShortcutHooks::bindings(&status);
    assert_eq!(bindings.len(), 3);
    assert_eq!(bindings[0]["requested"], json!(cfg.toggle));
    assert_eq!(bindings[0]["actual"], Value::Null);
}

// ---------------------------------------------------------------------------
// DaemonService integration with fake backend/capture/delivery hooks
// ---------------------------------------------------------------------------

struct FakeBackendStats {
    start_calls: usize,
    options: Vec<SessionOptions>,
}

struct FakeBackend {
    stats: Arc<Mutex<FakeBackendStats>>,
    lang: Language,
    gate: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
}

fn word(text: &str, start_ms: u64) -> Word {
    Word {
        text: text.to_owned(),
        start_ms,
        end_ms: start_ms + 100,
        join: false,
    }
}

impl AsrBackend for FakeBackend {
    fn start_stream(&mut self, options: &SessionOptions) -> Result<(), EngineError> {
        self.lang = options.language;
        let mut stats = lock(&self.stats);
        stats.start_calls += 1;
        stats.options.push(*options);
        Ok(())
    }

    fn push_stream(&mut self, _pcm: &[f32]) -> Result<Vec<AsrEvent>, EngineError> {
        Ok(Vec::new())
    }

    fn finish_stream(&mut self) -> Result<Vec<AsrEvent>, EngineError> {
        if let Some((entered_tx, release_rx)) = self.gate.take() {
            let _ = entered_tx.send(());
            let _ = release_rx.recv_timeout(TIMEOUT);
        }
        Ok(vec![AsrEvent::Commit {
            words: vec![word("done", 0)],
        }])
    }

    fn start_file(&mut self, _options: &SessionOptions) -> Result<(), EngineError> {
        Ok(())
    }

    fn push_file(&mut self, _pcm: &[f32]) -> Result<Vec<AsrEvent>, EngineError> {
        Ok(Vec::new())
    }

    fn finish_file(&mut self) -> Result<Vec<AsrEvent>, EngineError> {
        Ok(Vec::new())
    }

    fn cancel(&mut self) {}
}

struct FakeCaptureControl {
    _tx: crossbeam_channel::Sender<AudioEvent>,
}

impl CaptureControl for FakeCaptureControl {
    fn stop(self: Box<Self>) {}
}

struct FakeCaptureFactory;

impl CaptureFactory for FakeCaptureFactory {
    fn spawn(
        &self,
        _source: InputSource,
    ) -> Result<
        (
            Box<dyn CaptureControl>,
            crossbeam_channel::Receiver<AudioEvent>,
        ),
        AudioError,
    > {
        let (tx, rx) = unbounded::<AudioEvent>();
        Ok((Box::new(FakeCaptureControl { _tx: tx }), rx))
    }
}

impl mg_asr_core::ClipboardSink for FakeClipboard {
    fn copy(&self, _text: &str) -> Result<(), String> {
        Ok(())
    }
}

struct FakeClipboard;

struct RecordingDeliveryHooks {
    tx: mpsc::Sender<DeliveryIntent>,
}

impl DeliveryHooks for RecordingDeliveryHooks {
    fn on_finished(&self, _text: &str, intent: DeliveryIntent) {
        let _ = self.tx.send(intent);
    }
}

struct ServiceRig {
    _temp: TempDir,
    service: DaemonService,
    backend_stats: Arc<Mutex<FakeBackendStats>>,
    delivery_rx: mpsc::Receiver<DeliveryIntent>,
    config_path: PathBuf,
}

impl ServiceRig {
    fn new(finish_gate: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>) -> Self {
        let temp = tempdir();
        let config_path = temp.path().join("config").join("config.toml");
        let stats = Arc::new(Mutex::new(FakeBackendStats {
            start_calls: 0,
            options: Vec::new(),
        }));
        let engine = EngineHandle::spawn(Box::new(FakeBackend {
            stats: Arc::clone(&stats),
            lang: Language::En,
            gate: finish_gate,
        }));
        let (dtx, drx) = mpsc::channel();
        let service = DaemonService::new(DaemonOptions {
            hidden: true,
            config_path: Some(config_path.clone()),
            engine: Some(engine),
            capture_factory: Some(Arc::new(FakeCaptureFactory)),
            postproc_resources: Some(PostprocResources::new(None, None)),
            clipboard: Some(Arc::new(FakeClipboard)),
            delivery_hooks: Some(Arc::new(RecordingDeliveryHooks { tx: dtx })),
            handle_signals: false,
            prewarm_runtime: false,
            register_host_app: false,
            ..DaemonOptions::default()
        });
        Self {
            _temp: temp,
            service,
            backend_stats: stats,
            delivery_rx: drx,
            config_path,
        }
    }

    fn phase(&self) -> SessionPhase {
        self.service.get_snapshot().phase
    }

    fn wait_phase(&self, expected: SessionPhase) {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let snap = self.service.get_snapshot();
            if snap.phase == expected {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for phase {expected:?}: {snap:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for ServiceRig {
    fn drop(&mut self) {
        self.service.shutdown();
    }
}

#[test]
fn daemon_service_shortcut_commands_drive_sessions_and_ignore_finishing_without_tui() {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let rig = ServiceRig::new(Some((entered_tx, release_rx)));

    assert_eq!(rig.phase(), SessionPhase::Idle);
    // Toggle in Idle -> starts with config default language (En) and Clipboard delivery.
    rig.service
        .handle_shortcut_command(ShortcutCommand::Toggle)
        .expect("toggle start in Idle");
    assert_eq!(rig.phase(), SessionPhase::Listening);
    assert_eq!(rig.service.get_snapshot().language, Some(Language::En));

    // Language-specific command while listening -> stops active session (never switches).
    rig.service
        .handle_shortcut_command(ShortcutCommand::ToggleLanguage(Language::Fa))
        .expect("language shortcut in Listening stops");
    entered_rx
        .recv_timeout(TIMEOUT)
        .expect("backend entered finish_stream");
    assert_eq!(rig.phase(), SessionPhase::Finishing);

    // Toggle in Finishing must be ignored by dispatcher BEFORE calling daemon Toggle
    // (which would return an Err on Finishing): expect Ok(()) and unchanged phase.
    rig.service
        .handle_shortcut_command(ShortcutCommand::Toggle)
        .expect("shortcut Toggle in Finishing is ignored, not an error");
    rig.service
        .handle_shortcut_command(ShortcutCommand::ToggleLanguage(Language::En))
        .expect("shortcut language command in Finishing does not start or error");
    assert_eq!(rig.phase(), SessionPhase::Finishing);
    assert_eq!(lock(&rig.backend_stats).start_calls, 1);

    release_tx.send(()).unwrap();
    rig.wait_phase(SessionPhase::Finished);
    let intent1 = rig.delivery_rx.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(intent1, DeliveryIntent::Clipboard);

    // Language-specific in non-active phase starts with that language.
    rig.service
        .handle_shortcut_command(ShortcutCommand::ToggleLanguage(Language::Fa))
        .expect("language shortcut starts Fa");
    assert_eq!(rig.phase(), SessionPhase::Listening);
    assert_eq!(rig.service.get_snapshot().language, Some(Language::Fa));
    assert_eq!(lock(&rig.backend_stats).start_calls, 2);

    // Stop with plain Toggle, finish, then enable auto_paste and verify delivery intent.
    rig.service
        .handle_shortcut_command(ShortcutCommand::Toggle)
        .expect("toggle stops Fa");
    rig.wait_phase(SessionPhase::Finished);
    assert_eq!(
        rig.delivery_rx.recv_timeout(TIMEOUT).unwrap(),
        DeliveryIntent::Clipboard
    );

    rig.service.set_auto_paste(true).expect("enable auto paste");
    rig.service
        .handle_shortcut_command(ShortcutCommand::ToggleLanguage(Language::En))
        .expect("shortcut starts with auto_paste configured");
    assert_eq!(rig.phase(), SessionPhase::Listening);
    rig.service
        .handle_shortcut_command(ShortcutCommand::PushToTalkStop)
        .expect("ptt stop while listening stops session");
    rig.wait_phase(SessionPhase::Finished);
    assert_eq!(
        rig.delivery_rx.recv_timeout(TIMEOUT).unwrap(),
        DeliveryIntent::ClipboardAndPaste,
        "shortcut sessions honor configured auto_paste delivery setting"
    );

    let _ = fs::metadata(&rig.config_path).expect("config persisted");
    rig.service.shutdown();
}

#[test]
fn daemon_service_push_to_talk_shortcut_commands_start_and_stop() {
    let rig = ServiceRig::new(None);
    rig.service
        .handle_shortcut_command(ShortcutCommand::PushToTalkStart)
        .expect("ptt start");
    assert_eq!(rig.phase(), SessionPhase::Listening);
    // Duplicate start while listening is ignored and does NOT toggle off.
    rig.service
        .handle_shortcut_command(ShortcutCommand::PushToTalkStart)
        .expect("duplicate ptt start ignored");
    assert_eq!(rig.phase(), SessionPhase::Listening);
    rig.service
        .handle_shortcut_command(ShortcutCommand::PushToTalkStop)
        .expect("ptt stop");
    rig.wait_phase(SessionPhase::Finished);
    assert_eq!(lock(&rig.backend_stats).start_calls, 1);

    // PTT stop when idle is a no-op.
    rig.service
        .handle_shortcut_command(ShortcutCommand::PushToTalkStop)
        .expect("ptt stop idle no-op");
}

// ---------------------------------------------------------------------------
// Doctor JSON integration (subprocess with controlled display env)
// ---------------------------------------------------------------------------

#[test]
fn doctor_json_reports_shortcut_backend_bindings_and_manual_warnings() {
    const CHILD_ENV: &str = "MG_ASR_SHORTCUTS_DOCTOR_CHILD";
    if std::env::var_os(CHILD_ENV).is_some() {
        let cfg = ShortcutConfig::default();
        let portal = FakePortalAdapter::new();
        let (rt, _rx) = spawn_portal_shortcuts_with(portal, &cfg, false).expect("fake portal ok");
        let hooks: Arc<dyn ShortcutHooks> = Arc::new(rt);
        let service = DaemonService::new(DaemonOptions {
            hidden: true,
            config_path: Some(std::env::temp_dir().join(format!(
                "mg-asr-shortcuts-doctor-{}.toml",
                std::process::id()
            ))),
            shortcut_hooks: Some(hooks),
            handle_signals: false,
            prewarm_runtime: false,
            register_host_app: false,
            ..DaemonOptions::default()
        });
        let raw = service.doctor_json();
        let v: Value = serde_json::from_str(&raw).expect("valid doctor JSON");
        assert_eq!(v["shortcut_backend"], json!("portal"));
        assert_eq!(v["capabilities"]["global_shortcuts"], json!(true));
        assert_eq!(v["capabilities"]["shortcuts"], json!(true));
        let binds = v["shortcut_bindings"].as_array().expect("bindings array");
        assert_eq!(binds.len(), 3);
        assert_eq!(binds[0]["actual"], json!("CTRL+ALT+SPACE (portal)"));
        assert_eq!(binds[0]["requested"], json!(cfg.toggle));
        assert_eq!(binds[0]["backend"], json!("portal"));
        assert_eq!(binds[1]["actual"], json!("META+1"));
        assert!(!raw.contains("HELLO WORLD"));
        service.shutdown();

        // Unavailable portal status on a display session: shortcut_backend reflects
        // status and warnings expose manual instructions.
        let status = Arc::new(SharedShortcutStatus::new(&cfg, "portal", false, true));
        status.mark_unavailable("portal bind returned empty list");
        let hooks2: Arc<dyn ShortcutHooks> = status.clone();
        let service2 = DaemonService::new(DaemonOptions {
            hidden: true,
            config_path: Some(std::env::temp_dir().join(format!(
                "mg-asr-shortcuts-doctor2-{}.toml",
                std::process::id()
            ))),
            shortcut_hooks: Some(hooks2),
            handle_signals: false,
            prewarm_runtime: false,
            register_host_app: false,
            ..DaemonOptions::default()
        });
        let raw2 = service2.doctor_json();
        let v2: Value = serde_json::from_str(&raw2).expect("valid doctor JSON 2");
        assert_eq!(v2["capabilities"]["global_shortcuts"], json!(false));
        let warnings2 = v2["warnings"].as_array().unwrap();
        let joined = warnings2
            .iter()
            .filter_map(|w| w.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert_manual_instructions(&joined);
        service2.shutdown();
        return;
    }

    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "doctor_json_reports_shortcut_backend_bindings_and_manual_warnings",
            "--nocapture",
        ])
        .env(CHILD_ENV, "1")
        .env("WAYLAND_DISPLAY", "wayland-test")
        .env("XDG_SESSION_TYPE", "wayland")
        .env("DISPLAY", ":0")
        .stdin(Stdio::null())
        .output()
        .expect("run doctor child");
    assert!(
        out.status.success(),
        "doctor child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

// ---------------------------------------------------------------------------
// Resident daemon auto-spawn of shortcut listener (headless -> unavailable, serves D-Bus)
// ---------------------------------------------------------------------------

struct PrivateBus {
    child: Child,
    _stdout: BufReader<ChildStdout>,
    address: String,
}

impl PrivateBus {
    fn start() -> Self {
        let mut child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn private dbus-daemon");
        let stdout = child.stdout.take().expect("dbus-daemon stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .expect("read dbus-daemon address line");
        let address = line.trim().to_owned();
        assert!(address.starts_with("unix:"), "bad bus address: {line}");
        Self {
            child,
            _stdout: reader,
            address,
        }
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn daemon_auto_shortcuts_headless_reports_unavailable_and_serves_dbus() {
    let bus = PrivateBus::start();
    let temp = tempdir();
    let config_path = temp.path().join("cfg").join("config.toml");

    // Run inside a child process with display env removed so daemon's automatic
    // shortcut startup runs its real headless path.
    const CHILD_ENV: &str = "MG_ASR_DAEMON_AUTOSHORTCUT_CHILD";
    if std::env::var_os(CHILD_ENV).is_some() {
        let cfg_path = PathBuf::from(std::env::var_os("MG_ASR_TEST_CONFIG").unwrap());
        let eng = EngineHandle::spawn(Box::new(FakeBackend {
            stats: Arc::new(Mutex::new(FakeBackendStats {
                start_calls: 0,
                options: Vec::new(),
            })),
            lang: Language::En,
            gate: None,
        }));
        let bus_addr = std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap();
        let handle = match spawn_daemon(DaemonOptions {
            hidden: true,
            bus_address: Some(bus_addr),
            config_path: Some(cfg_path),
            engine: Some(eng),
            capture_factory: Some(Arc::new(FakeCaptureFactory)),
            postproc_resources: Some(PostprocResources::new(None, None)),
            clipboard: Some(Arc::new(FakeClipboard)),
            shortcut_hooks: None,
            enable_shortcuts: true,
            handle_signals: false,
            prewarm_runtime: false,
            register_host_app: true,
            ..DaemonOptions::default()
        })
        .expect("spawn daemon")
        {
            mg_asr_desktop::daemon::SpawnedDaemon::Running(h) => h,
            mg_asr_desktop::daemon::SpawnedDaemon::NameTaken => panic!("unexpected NameTaken"),
        };

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let conn = zbus::Connection::session()
                .await
                .expect("session bus connect");
            assert!(
                conn.request_name(SERVICE_NAME).await.is_err(),
                "daemon owns name"
            );
            let proxy = mg_asr_desktop::dbus::MgAsr1Proxy::new(&conn)
                .await
                .expect("proxy");
            let raw = tokio::time::timeout(TIMEOUT, proxy.doctor())
                .await
                .expect("doctor timeout")
                .expect("doctor call");
            let v: Value = serde_json::from_str(&raw).expect("doctor JSON");
            assert_eq!(v["shortcut_backend"], json!("unavailable"));
            assert_eq!(v["capabilities"]["global_shortcuts"], json!(false));
            let joined = v["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|w| w.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            assert_manual_instructions(&joined);
        });
        handle.join().expect("daemon clean join");
        return;
    }

    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "daemon_auto_shortcuts_headless_reports_unavailable_and_serves_dbus",
            "--nocapture",
        ])
        .env(CHILD_ENV, "1")
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .env("MG_ASR_TEST_CONFIG", &config_path)
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DISPLAY")
        .env_remove("XDG_SESSION_TYPE")
        .env_remove("XDG_CURRENT_DESKTOP")
        .stdin(Stdio::null())
        .output()
        .expect("run daemon auto-shortcut child");
    assert!(
        out.status.success(),
        "daemon auto-shortcut child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn daemon_auto_shortcuts_wayland_missing_portal_serves_and_reports_unavailable() {
    const CHILD_ENV: &str = "MG_ASR_DAEMON_WL_NO_PORTAL_CHILD";
    if std::env::var_os(CHILD_ENV).is_some() {
        let bus_addr = std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap();
        let cfg_path = PathBuf::from(std::env::var_os("MG_ASR_TEST_CONFIG").unwrap());
        let eng = EngineHandle::spawn(Box::new(FakeBackend {
            stats: Arc::new(Mutex::new(FakeBackendStats {
                start_calls: 0,
                options: Vec::new(),
            })),
            lang: Language::En,
            gate: None,
        }));
        let start = Instant::now();
        let handle = match spawn_daemon(DaemonOptions {
            hidden: true,
            bus_address: Some(bus_addr),
            config_path: Some(cfg_path),
            engine: Some(eng),
            capture_factory: Some(Arc::new(FakeCaptureFactory)),
            postproc_resources: Some(PostprocResources::new(None, None)),
            clipboard: Some(Arc::new(FakeClipboard)),
            shortcut_hooks: None,
            enable_shortcuts: true,
            handle_signals: false,
            prewarm_runtime: false,
            register_host_app: true,
            ..DaemonOptions::default()
        })
        .expect("daemon must start even without a portal")
        {
            mg_asr_desktop::daemon::SpawnedDaemon::Running(h) => h,
            mg_asr_desktop::daemon::SpawnedDaemon::NameTaken => panic!("unexpected NameTaken"),
        };
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "daemon startup must not block on missing portal"
        );

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let conn = zbus::connection::Builder::session()
                .unwrap()
                .method_timeout(TIMEOUT)
                .build()
                .await
                .expect("connect private session bus");
            let proxy = mg_asr_desktop::dbus::MgAsr1Proxy::new(&conn)
                .await
                .expect("proxy");

            let deadline = Instant::now() + TIMEOUT * 2;
            loop {
                let raw = tokio::time::timeout(TIMEOUT, proxy.doctor())
                    .await
                    .expect("doctor timeout")
                    .expect("doctor call");
                let v: Value = serde_json::from_str(&raw).expect("doctor JSON");
                let joined = v["warnings"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|w| w.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                if v["shortcut_backend"] == json!("unavailable") && joined.contains("mg-asr toggle")
                {
                    assert_eq!(v["capabilities"]["global_shortcuts"], json!(false));
                    let binds = v["shortcut_bindings"].as_array().unwrap();
                    assert_eq!(binds.len(), 3);
                    assert!(binds.iter().all(|b| b["actual"].is_null()));
                    assert_eq!(binds[0]["requested"], json!("Ctrl+Alt+Space"));
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "Doctor did not report unavailable shortcuts: {v}"
                );
                tokio::time::sleep(Duration::from_millis(25)).await;
            }

            // Normal D-Bus session operations still work.
            proxy.toggle("en").await.expect("toggle works on daemon");
            proxy.stop().await.expect("stop works on daemon");
        });

        let join_start = Instant::now();
        assert_eq!(
            handle.join().expect("clean daemon join"),
            mg_asr_desktop::daemon::DaemonExit::Stopped
        );
        assert!(
            join_start.elapsed() < Duration::from_secs(6),
            "daemon shutdown must not hang on missing portal"
        );
        return;
    }

    let bus = PrivateBus::start();
    let temp = tempdir();
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "daemon_auto_shortcuts_wayland_missing_portal_serves_and_reports_unavailable",
            "--nocapture",
        ])
        .env(CHILD_ENV, "1")
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .env("MG_ASR_TEST_CONFIG", temp.path().join("config.toml"))
        .env("XDG_SESSION_TYPE", "wayland")
        .env("WAYLAND_DISPLAY", "wayland-test")
        .env("DISPLAY", ":12399")
        .env_remove("GTK_USE_PORTAL")
        .stdin(Stdio::null())
        .output()
        .expect("run wayland missing-portal daemon child");
    assert!(
        out.status.success(),
        "wayland missing-portal daemon child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

// ---------------------------------------------------------------------------
// Regression: DaemonShortcutHooks bridge must feed worker status into Doctor
// ---------------------------------------------------------------------------

#[test]
fn daemon_bridge_success_populates_hooks_and_doctor_actual_bindings() {
    const CHILD_ENV: &str = "MG_ASR_SHORTCUTS_BRIDGE_DOCTOR_CHILD";
    if std::env::var_os(CHILD_ENV).is_some() {
        let cfg = ShortcutConfig::default();
        let wl_env = ShortcutSessionEnv {
            wayland_display: Some("wayland-test".to_owned()),
            display: Some(":12399".to_owned()), // must never be grabbed on Wayland
            xdg_session_type: Some("wayland".to_owned()),
        };
        let portal = FakePortalAdapter::with_bind_queue(vec![BindResponse::Triggers(vec![
            shortcut_info("toggle", "CTRL+ALT+F9"),
            shortcut_info("toggle-en", "SUPER+7"),
            shortcut_info("toggle-fa", "ALT+SHIFT+K"),
        ])]);

        let hooks = Arc::new(
            mg_asr_desktop::shortcuts::DaemonShortcutHooks::new(&cfg, false, wl_env)
                .with_portal_adapter(portal.clone()),
        );
        let hooks_trait: Arc<dyn ShortcutHooks> = hooks.clone();
        let temp = tempdir();
        let stats = Arc::new(Mutex::new(FakeBackendStats {
            start_calls: 0,
            options: Vec::new(),
        }));
        let engine = EngineHandle::spawn(Box::new(FakeBackend {
            stats: Arc::clone(&stats),
            lang: Language::En,
            gate: None,
        }));
        let (dtx, _drx) = mpsc::channel::<DeliveryIntent>();
        let service = DaemonService::new(DaemonOptions {
            hidden: true,
            config_path: Some(temp.path().join("cfg").join("config.toml")),
            engine: Some(engine),
            capture_factory: Some(Arc::new(FakeCaptureFactory)),
            postproc_resources: Some(PostprocResources::new(None, None)),
            clipboard: Some(Arc::new(FakeClipboard)),
            delivery_hooks: Some(Arc::new(RecordingDeliveryHooks { tx: dtx })),
            shortcut_hooks: Some(hooks_trait),
            handle_signals: false,
            prewarm_runtime: false,
            register_host_app: false,
            ..DaemonOptions::default()
        });

        hooks.start(service.clone());

        // Poll Doctor until bridge reports bound shortcuts (or timeout -> panic with Doctor dump).
        let deadline = Instant::now() + TIMEOUT;
        let doctor: Value = loop {
            let raw = service.doctor_json();
            let v: Value = serde_json::from_str(&raw).expect("Doctor JSON valid");
            if v["capabilities"]["global_shortcuts"] == json!(true) {
                break v;
            }
            assert!(
                Instant::now() < deadline,
                "daemon Doctor never reported working shortcuts after successful bind; last Doctor: {v}"
            );
            std::thread::sleep(Duration::from_millis(10));
        };

        assert_eq!(doctor["shortcut_backend"], json!("portal"));
        assert_eq!(doctor["capabilities"]["shortcuts"], json!(true));
        assert_eq!(doctor["capabilities"]["global_shortcuts"], json!(true));
        assert!(
            ShortcutHooks::available(hooks.as_ref()),
            "DaemonShortcutHooks.available() must be true after successful bind"
        );
        assert!(
            !doctor["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|w| w.as_str())
                .any(|w| w.contains("global shortcuts backend is unavailable or not initialized")),
            "spurious unavailable warning on healthy bound shortcuts: {}",
            doctor["warnings"]
        );

        let binds = doctor["shortcut_bindings"]
            .as_array()
            .expect("bindings array");
        assert_eq!(binds.len(), 3);
        assert_eq!(binds[0]["action"], json!("toggle"));
        assert_eq!(binds[0]["requested"], json!(cfg.toggle));
        assert_eq!(binds[0]["actual"], json!("CTRL+ALT+F9"));
        assert_eq!(binds[0]["backend"], json!("portal"));
        assert_eq!(binds[1]["requested"], json!(cfg.english));
        assert_eq!(binds[1]["actual"], json!("SUPER+7"));
        assert_eq!(binds[2]["requested"], json!(cfg.persian));
        assert_eq!(binds[2]["actual"], json!("ALT+SHIFT+K"));

        // Hooks `bindings()` and `shared_status()` see the exact same live data.
        let hook_bindings = ShortcutHooks::bindings(hooks.as_ref());
        assert_eq!(hook_bindings, binds.clone());
        assert_eq!(
            hooks.shared_status().reports()[0].actual.as_deref(),
            Some("CTRL+ALT+F9")
        );

        // Commands emitted by portal signals still flow bridge -> service.
        portal.emit_activated("toggle-en");
        let cmd_deadline = Instant::now() + TIMEOUT;
        loop {
            let snap = service.get_snapshot();
            if snap.phase == SessionPhase::Listening {
                assert_eq!(snap.language, Some(Language::En));
                break;
            }
            assert!(
                Instant::now() < cmd_deadline,
                "shortcut command from bridge did not start session: {snap:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(lock(&stats).start_calls, 1);

        // Stop via toggle shortcut signal and let it finish.
        portal.emit_activated("toggle");
        let fin_deadline = Instant::now() + TIMEOUT;
        while service.get_snapshot().phase != SessionPhase::Finished {
            assert!(
                Instant::now() < fin_deadline,
                "shortcut stop did not finish session"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        // ShortcutsChanged updates Doctor live.
        portal.emit(PortalEvent::ShortcutsChanged {
            session_path: portal.current_session_path(),
            shortcuts: vec![
                shortcut_info("toggle", "F13"),
                shortcut_info("toggle-en", "SUPER+7"),
                shortcut_info("toggle-fa", "ALT+SHIFT+K"),
            ],
        });
        let ch_deadline = Instant::now() + TIMEOUT;
        loop {
            let v: Value = serde_json::from_str(&service.doctor_json()).unwrap();
            if v["shortcut_bindings"][0]["actual"] == json!("F13") {
                assert_eq!(v["capabilities"]["global_shortcuts"], json!(true));
                break;
            }
            assert!(
                Instant::now() < ch_deadline,
                "Doctor did not reflect ShortcutsChanged update"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        // Shutdown joins bridge and backend worker threads and closes portal session.
        let shut_start = Instant::now();
        service.shutdown();
        assert!(
            shut_start.elapsed() < Duration::from_secs(5),
            "service shutdown must join bridge/worker quickly"
        );
        assert!(
            portal.closed_session_count() >= 1,
            "bridge shutdown must drop ShortcutRuntime and close portal session cleanly"
        );
        // Idempotent direct hooks shutdown is also fast.
        let h2 = Instant::now();
        ShortcutHooks::shutdown(hooks.as_ref());
        assert!(h2.elapsed() < Duration::from_secs(1));
        return;
    }

    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "daemon_bridge_success_populates_hooks_and_doctor_actual_bindings",
            "--nocapture",
        ])
        .env(CHILD_ENV, "1")
        .env("WAYLAND_DISPLAY", "wayland-test")
        .env("XDG_SESSION_TYPE", "wayland")
        .env_remove("DISPLAY")
        .stdin(Stdio::null())
        .output()
        .expect("run bridge Doctor child");
    assert!(
        out.status.success(),
        "bridge Doctor child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn daemon_hooks_x11_bridge_failure_updates_same_shared_status_cleanly() {
    let cfg = ShortcutConfig::default();
    let x11_env = ShortcutSessionEnv {
        wayland_display: None,
        display: Some(":12399".to_owned()),
        xdg_session_type: Some("x11".to_owned()),
    };
    let hooks = Arc::new(mg_asr_desktop::shortcuts::DaemonShortcutHooks::new(
        &cfg, false, x11_env,
    ));
    let temp = tempdir();
    let service = DaemonService::new(DaemonOptions {
        hidden: true,
        config_path: Some(temp.path().join("cfg").join("config.toml")),
        postproc_resources: Some(PostprocResources::new(None, None)),
        clipboard: Some(Arc::new(FakeClipboard)),
        shortcut_hooks: Some(hooks.clone()),
        handle_signals: false,
        prewarm_runtime: false,
        register_host_app: false,
        ..DaemonOptions::default()
    });
    hooks.start(service.clone());
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let warns = ShortcutHooks::warnings(hooks.as_ref());
        if warns.iter().any(|w| w.contains("mg-asr toggle")) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "X11 bridge failure did not update shared warnings: {warns:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!hooks.available());
    assert!(!ShortcutHooks::available(hooks.as_ref()));
    assert!(
        ShortcutHooks::bindings(hooks.as_ref())
            .iter()
            .all(|b| b["actual"].is_null())
    );
    service.shutdown();
}

#[test]
fn portal_spawn_with_shared_uses_exact_callers_shared_arc() {
    let cfg = ShortcutConfig::default();
    let portal = FakePortalAdapter::new();
    let shared = Arc::new(SharedShortcutStatus::new(&cfg, "portal", false, true));
    let (rt, _rx) = mg_asr_desktop::shortcuts::portal::spawn_portal_shortcuts_with_shared(
        portal,
        &cfg,
        false,
        shared.clone(),
        mg_asr_desktop::shortcuts::portal::PortalTimeouts::default(),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
    )
    .expect("portal spawn with shared ok");
    assert!(Arc::ptr_eq(&shared, &rt.shared_status()));
    assert!(shared.available());
    assert_eq!(
        shared.reports()[0].actual.as_deref(),
        Some("CTRL+ALT+SPACE (portal)")
    );
    rt.shutdown();
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn tempdir() -> TempDir {
    tempfile::Builder::new()
        .prefix("mg-asr-shortcuts-")
        .tempdir_in("/tmp/opencode")
        .unwrap_or_else(|_| tempfile::tempdir().expect("temp dir"))
}
