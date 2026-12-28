//! Phase 0 GlobalShortcuts capability probe (Task 0.3).
//!
//! Registers host app `org.mgasr.MgAsr` before any portal call, creates a
//! GlobalShortcuts session, calls `ListShortcuts`, issues exactly one
//! `BindShortcuts` request for `toggle`, `toggle-en`, and `toggle-fa` together,
//! prints the authoritative returned triggers, and waits for one activation.
//!
//! Diagnostics and progress go to stderr; stdout receives one compact JSON
//! object describing the outcome (no transcript text is ever involved).

use std::collections::BTreeMap;
use std::future::Future;
use std::time::Duration;

use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
use clap::Parser;
use futures_util::StreamExt;
use mg_asr_desktop::probe::{
    APP_ID, EnvSnapshot, PREFERRED_TRIGGERS, SHORTCUT_ACTION_IDS, SHORTCUT_DESCRIPTIONS,
    classify_ashpd_error, close_session_best_effort, emit_report_and_exit,
    portal_interface_version, register_host_app_id, session_object_path, unix_timestamp_ms,
};
use serde::Serialize;
use tokio::time::{Instant, timeout};

#[derive(Debug, Parser)]
#[command(
    name = "shortcut_probe",
    about = "Probe XDG GlobalShortcuts portal support for mg-asr (org.mgasr.MgAsr)",
    after_help = "EXIT CODES:\n  0  primary 'toggle' binding returned non-empty trigger and one Activated signal received\n  1  probe failed: denied/cancelled, timeout, empty/missing bindings, session closed, portal unsupported/unavailable, or error\n  2  command-line usage error\n\nNOTES:\n  Run inside an active desktop session with the org.mgasr.MgAsr.desktop file installed.\n  Returned trigger descriptions are authoritative; preferred triggers are hints only.\n  Prompt count seen by the user must be recorded in bench/results/phase0-desktop-matrix.md."
)]
struct Args {
    /// Maximum seconds to wait for the BindShortcuts user interaction to finish.
    #[arg(long, default_value_t = 120)]
    prompt_timeout_secs: u64,

    /// Maximum seconds to wait for one shortcut activation after binding.
    #[arg(long, default_value_t = 60)]
    activation_timeout_secs: u64,

    /// Maximum seconds to wait for non-interactive D-Bus/portal calls.
    #[arg(long, default_value_t = 15)]
    call_timeout_secs: u64,
}

#[derive(Debug, Serialize)]
struct ShortcutEntry {
    id: String,
    description: String,
    trigger_description: String,
}

#[derive(Debug, Serialize)]
struct RequestedShortcutEntry {
    id: &'static str,
    description: &'static str,
    preferred_trigger: &'static str,
}

#[derive(Debug, Serialize)]
struct ShortcutProbeReport {
    probe: &'static str,
    app_id: &'static str,
    unix_timestamp_ms: u64,
    env: EnvSnapshot,
    host_app_registered: bool,
    portal_version: Option<u32>,
    portal_version_2_or_newer: Option<bool>,
    session_created: bool,
    listed_shortcuts: Vec<ShortcutEntry>,
    list_error: Option<String>,
    requested_shortcuts: Vec<RequestedShortcutEntry>,
    bind_requests_issued: u32,
    bound_shortcuts: Vec<ShortcutEntry>,
    actual_triggers: BTreeMap<String, String>,
    missing_action_ids: Vec<&'static str>,
    primary_binding_ok: bool,
    all_requested_bound: bool,
    activation_received: bool,
    activated_shortcut_id: Option<String>,
    activated_timestamp_ms: Option<u64>,
    session_closed_by_portal: bool,
    session_closed_cleanly: Option<bool>,
    pass: bool,
    status: &'static str,
    stage: &'static str,
    error: Option<String>,
}

impl ShortcutProbeReport {
    fn new() -> Self {
        Self {
            probe: "shortcut_probe",
            app_id: APP_ID,
            unix_timestamp_ms: unix_timestamp_ms(),
            env: EnvSnapshot::capture(),
            host_app_registered: false,
            portal_version: None,
            portal_version_2_or_newer: None,
            session_created: false,
            listed_shortcuts: Vec::new(),
            list_error: None,
            requested_shortcuts: (0..SHORTCUT_ACTION_IDS.len())
                .map(|i| RequestedShortcutEntry {
                    id: SHORTCUT_ACTION_IDS[i],
                    description: SHORTCUT_DESCRIPTIONS[i],
                    preferred_trigger: PREFERRED_TRIGGERS[i],
                })
                .collect(),
            bind_requests_issued: 0,
            bound_shortcuts: Vec::new(),
            actual_triggers: BTreeMap::new(),
            missing_action_ids: Vec::new(),
            primary_binding_ok: false,
            all_requested_bound: false,
            activation_received: false,
            activated_shortcut_id: None,
            activated_timestamp_ms: None,
            session_closed_by_portal: false,
            session_closed_cleanly: None,
            pass: false,
            status: "portal_error",
            stage: "init",
            error: None,
        }
    }

    fn fail(&mut self, status: &'static str, stage: &'static str, error: Option<String>) {
        self.pass = false;
        self.status = status;
        self.stage = stage;
        self.error = error;
        if let Some(err) = self.error.as_deref() {
            eprintln!("shortcut_probe: FAIL status={status} stage={stage}: {err}");
        } else {
            eprintln!("shortcut_probe: FAIL status={status} stage={stage}");
        }
    }
}

fn call_timeout(args: &Args) -> Duration {
    Duration::from_secs(args.call_timeout_secs.clamp(1, 3600))
}

fn prompt_timeout(args: &Args) -> Duration {
    Duration::from_secs(args.prompt_timeout_secs.min(3600))
}

fn activation_timeout(args: &Args) -> Duration {
    Duration::from_secs(args.activation_timeout_secs.min(3600))
}

async fn with_timeout<F>(dur: Duration, fut: F) -> Option<F::Output>
where
    F: Future,
{
    timeout(dur, fut).await.ok()
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    let mut report = ShortcutProbeReport::new();
    run_probe(&args, &mut report).await;
    report.pass = report.status == "ok";
    emit_report_and_exit(&report, report.pass);
}

async fn run_probe(args: &Args, report: &mut ShortcutProbeReport) {
    report.stage = "register_host_app";
    eprintln!("shortcut_probe: registering host app {APP_ID} before any portal call");
    match register_host_app_id(call_timeout(args)).await {
        Ok(()) => report.host_app_registered = true,
        Err((status, msg)) => {
            report.fail(status, "register_host_app", Some(msg));
            return;
        }
    }

    report.stage = "global_shortcuts_proxy";
    let gs = match with_timeout(call_timeout(args), GlobalShortcuts::new()).await {
        Some(Ok(gs)) => gs,
        Some(Err(e)) => {
            report.fail(
                classify_ashpd_error(&e),
                "global_shortcuts_proxy",
                Some(e.to_string()),
            );
            return;
        }
        None => {
            report.fail(
                "timeout",
                "global_shortcuts_proxy",
                Some("timed out creating GlobalShortcuts portal proxy".to_owned()),
            );
            return;
        }
    };
    let version = portal_interface_version(&gs, call_timeout(args)).await;
    report.portal_version = version;
    report.portal_version_2_or_newer = version.map(|v| v >= 2);

    // Subscribe to Activated before binding so no activation can be missed.
    report.stage = "subscribe_activated";
    let activated_stream = match with_timeout(call_timeout(args), gs.receive_activated()).await {
        Some(Ok(s)) => s,
        Some(Err(e)) => {
            report.fail(
                classify_ashpd_error(&e),
                "subscribe_activated",
                Some(e.to_string()),
            );
            return;
        }
        None => {
            report.fail(
                "timeout",
                "subscribe_activated",
                Some("timed out subscribing to GlobalShortcuts Activated signal".to_owned()),
            );
            return;
        }
    };
    let mut activated_stream = std::pin::pin!(activated_stream);

    report.stage = "create_session";
    let session = match with_timeout(
        Duration::from_secs(30).max(call_timeout(args)),
        gs.create_session(),
    )
    .await
    {
        Some(Ok(s)) => s,
        Some(Err(e)) => {
            report.fail(
                classify_ashpd_error(&e),
                "create_session",
                Some(e.to_string()),
            );
            return;
        }
        None => {
            report.fail(
                "timeout",
                "create_session",
                Some("timed out creating GlobalShortcuts session".to_owned()),
            );
            return;
        }
    };
    report.session_created = true;
    let session_path = session_object_path(&session);
    eprintln!(
        "shortcut_probe: created session {}",
        session_path.as_deref().unwrap_or("<unknown>")
    );

    let closed_stream = session.receive_closed().await.ok();
    let mut closed_stream = std::pin::pin!(closed_stream);

    // ListShortcuts first (to observe existing bindings on a fresh session).
    report.stage = "list_shortcuts";
    match with_timeout(call_timeout(args), gs.list_shortcuts(&session)).await {
        Some(Ok(req)) => match req.response() {
            Ok(list) => {
                report.listed_shortcuts = list
                    .shortcuts()
                    .iter()
                    .map(|s| ShortcutEntry {
                        id: s.id().to_owned(),
                        description: s.description().to_owned(),
                        trigger_description: s.trigger_description().to_owned(),
                    })
                    .collect();
            }
            Err(e) => {
                report.list_error = Some(e.to_string());
            }
        },
        Some(Err(e)) => {
            report.list_error = Some(format!(
                "ListShortcuts error ({}): {e}",
                classify_ashpd_error(&e)
            ));
        }
        None => {
            report.list_error = Some(format!(
                "ListShortcuts timed out after {}s",
                call_timeout(args).as_secs()
            ));
        }
    }
    if let Some(err) = report.list_error.as_deref() {
        eprintln!("shortcut_probe: ListShortcuts note (continuing to BindShortcuts once): {err}");
    }

    let new_shortcuts: Vec<NewShortcut> = (0..SHORTCUT_ACTION_IDS.len())
        .map(|i| {
            NewShortcut::new(SHORTCUT_ACTION_IDS[i], SHORTCUT_DESCRIPTIONS[i])
                .preferred_trigger(Some(PREFERRED_TRIGGERS[i]))
        })
        .collect();

    report.stage = "bind_shortcuts";
    report.bind_requests_issued = 1;
    let prompt_timeout_dur = prompt_timeout(args);
    eprintln!(
        "shortcut_probe: issuing ONE BindShortcuts for toggle, toggle-en, toggle-fa (timeout {}s). Respond to the portal dialog if shown.",
        prompt_timeout_dur.as_secs()
    );

    let bind_req = match with_timeout(
        prompt_timeout_dur,
        gs.bind_shortcuts(&session, &new_shortcuts, None),
    )
    .await
    {
        None => {
            let closed = close_session_best_effort(&session, Duration::from_secs(5)).await;
            report.session_closed_cleanly = Some(closed);
            report.fail(
                "timeout",
                "bind_shortcuts",
                Some(format!(
                    "BindShortcuts timed out after {}s (user did not finish dialog or portal hung); session close requested",
                    prompt_timeout_dur.as_secs()
                )),
            );
            return;
        }
        Some(Err(e)) => {
            let status = classify_ashpd_error(&e);
            let closed = close_session_best_effort(&session, Duration::from_secs(5)).await;
            report.session_closed_cleanly = Some(closed);
            report.fail(status, "bind_shortcuts", Some(e.to_string()));
            return;
        }
        Some(Ok(req)) => req,
    };

    let bound = match bind_req.response() {
        Ok(b) => b,
        Err(e) => {
            let status = classify_ashpd_error(&e);
            let closed = close_session_best_effort(&session, Duration::from_secs(5)).await;
            report.session_closed_cleanly = Some(closed);
            report.fail(status, "bind_shortcuts_response", Some(e.to_string()));
            return;
        }
    };

    report.bound_shortcuts = bound
        .shortcuts()
        .iter()
        .map(|s| ShortcutEntry {
            id: s.id().to_owned(),
            description: s.description().to_owned(),
            trigger_description: s.trigger_description().to_owned(),
        })
        .collect();
    for entry in &report.bound_shortcuts {
        report
            .actual_triggers
            .insert(entry.id.clone(), entry.trigger_description.clone());
    }
    report.missing_action_ids = SHORTCUT_ACTION_IDS
        .iter()
        .copied()
        .filter(|id| {
            report
                .actual_triggers
                .get(*id)
                .map(|t| t.trim().is_empty())
                .unwrap_or(true)
        })
        .collect();
    report.primary_binding_ok = report
        .actual_triggers
        .get("toggle")
        .map(|t| !t.trim().is_empty())
        .unwrap_or(false);
    report.all_requested_bound = report.missing_action_ids.is_empty();

    eprintln!("shortcut_probe: authoritative returned bindings:");
    for entry in &report.bound_shortcuts {
        eprintln!("  {} => {}", entry.id, entry.trigger_description);
    }

    if report.bound_shortcuts.is_empty() {
        let closed = close_session_best_effort(&session, Duration::from_secs(5)).await;
        report.session_closed_cleanly = Some(closed);
        report.fail(
            "empty_bindings",
            "bind_shortcuts",
            Some("BindShortcuts returned an empty shortcut list (user denied all or backend bound nothing)".to_owned()),
        );
        return;
    }

    report.stage = "activation";
    let activation_wait = activation_timeout(args);
    eprintln!(
        "Press one of the bound shortcuts now. Waiting up to {}s for one Activated signal...",
        activation_wait.as_secs()
    );
    let deadline = Instant::now()
        .checked_add(activation_wait)
        .unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));
    let mut session_closed_early = false;

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            report.fail(
                "timeout",
                "activation",
                Some(format!(
                    "no Activated signal received within {}s",
                    activation_wait.as_secs()
                )),
            );
            break;
        }

        let closed_next = async {
            match closed_stream.as_mut().as_pin_mut() {
                Some(mut s) => {
                    s.next().await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        let activated_next = StreamExt::next(&mut activated_stream);

        tokio::select! {
            _ = tokio::time::sleep(remaining) => {
                report.fail(
                    "timeout",
                    "activation",
                    Some(format!("no Activated signal received within {}s", activation_wait.as_secs())),
                );
                break;
            }
            ev = activated_next => {
                match ev {
                    Some(a) => {
                        if session_path.as_deref() != Some(a.session_handle().as_str()) {
                            // Ignore signals belonging to another app's session on this bus.
                            continue;
                        }
                        report.activation_received = true;
                        report.activated_shortcut_id = Some(a.shortcut_id().to_owned());
                        report.activated_timestamp_ms = Some(a.timestamp().as_millis() as u64);
                        eprintln!(
                            "shortcut_probe: received Activated for shortcut '{}'",
                            a.shortcut_id()
                        );
                        break;
                    }
                    None => {
                        report.fail(
                            "portal_unavailable",
                            "activation",
                            Some("Activated signal stream ended unexpectedly".to_owned()),
                        );
                        break;
                    }
                }
            }
            _ = closed_next => {
                session_closed_early = true;
                report.session_closed_by_portal = true;
                report.fail(
                    "session_closed",
                    "activation",
                    Some("portal closed the GlobalShortcuts session before an activation arrived".to_owned()),
                );
                break;
            }
        }
    }

    if !session_closed_early {
        report.session_closed_cleanly =
            Some(close_session_best_effort(&session, Duration::from_secs(5)).await);
    }

    if report.activation_received {
        if report.primary_binding_ok {
            report.status = "ok";
            report.stage = "done";
            report.error = None;
        } else {
            report.fail(
                "missing_primary_binding",
                "bind_shortcuts",
                Some(format!(
                    "primary shortcut 'toggle' missing or empty in returned bindings; missing_action_ids={:?}",
                    report.missing_action_ids
                )),
            );
        }
    }
}
