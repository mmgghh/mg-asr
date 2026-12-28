//! Phase 0 RemoteDesktop keyboard auto-paste capability probe (Task 0.3).
//!
//! Registers host app `org.mgasr.MgAsr` before any portal call, creates a
//! keyboard-only RemoteDesktop session with `persist_mode=2`, loads/stores a
//! rotated restore token atomically with mode `0600` in a `0700` state dir,
//! sends Ctrl+V after a short delay, and exits cleanly on denial, unsupported
//! portal, or timeout. Restore tokens and transcript text are never logged;
//! stdout receives one compact JSON report.

use std::future::Future;
use std::path::PathBuf;
use std::time::Duration;

use ashpd::desktop::remote_desktop::{DeviceType, RemoteDesktop};
use clap::Parser;
use mg_asr_desktop::probe::{
    APP_ID, EnvSnapshot, PERSIST_MODE, RestoreToken, TokenLoadOutcome, classify_ashpd_error,
    close_session_best_effort, default_token_path, emit_report_and_exit, keyboard_only_devices,
    load_restore_token, portal_interface_version, register_host_app_id, save_restore_token,
    send_ctrl_v, unix_timestamp_ms, verify_saved_token,
};
use serde::Serialize;
use tokio::time::timeout;

#[derive(Debug, Parser)]
#[command(
    name = "paste_probe",
    about = "Probe XDG RemoteDesktop keyboard-only auto-paste with persist_mode=2 (org.mgasr.MgAsr)",
    after_help = "EXIT CODES:\n  0  keyboard-only session started and Ctrl+V was sent (also passes if backend issues no persistent token; see token_persisted)\n  1  probe failed: denied/cancelled, timeout, unsupported, portal unavailable, keyboard not granted, or Ctrl+V failed\n  2  command-line usage error\n\nUSAGE NOTES:\n  - Prepare clipboard first, e.g.: printf '%s' 'mg-asr-paste-probe-OK' | wl-copy  (or xclip -selection clipboard)\n  - Open a scratch GUI text editor (gnome-text-editor, kate, etc.), not a password field.\n  - Ctrl+V targets the focused window; many terminals expect Ctrl+Shift+V instead of Ctrl+V.\n  - Restore token values are never printed or logged; cross-restart/reboot persistence is verified by re-running.\n  - Prompt count seen by the user must be recorded in bench/results/phase0-desktop-matrix.md."
)]
struct Args {
    /// Restore token file path (default: $XDG_STATE_HOME/mg-asr/remote-desktop-restore-token).
    #[arg(long)]
    token_path: Option<PathBuf>,

    /// Do not send a stored restore_token; force a fresh consent request (still saves rotated token).
    #[arg(long)]
    no_restore: bool,

    /// Delay in milliseconds after Start before sending Ctrl+V (time to focus scratch field).
    #[arg(long, default_value_t = 3000)]
    delay_ms: u64,

    /// Maximum seconds to wait for the Start consent interaction to finish.
    #[arg(long, default_value_t = 120)]
    prompt_timeout_secs: u64,

    /// Maximum seconds to wait for non-interactive D-Bus/portal calls.
    #[arg(long, default_value_t = 15)]
    call_timeout_secs: u64,
}

#[derive(Debug, Serialize)]
struct PasteProbeReport {
    probe: &'static str,
    app_id: &'static str,
    unix_timestamp_ms: u64,
    env: EnvSnapshot,
    host_app_registered: bool,
    portal_version: Option<u32>,
    session_created: bool,
    token_path: Option<String>,
    token_load_status: &'static str,
    restore_requested: bool,
    persist_mode: u32,
    requested_devices: &'static str,
    select_devices_requests_issued: u32,
    start_requests_issued: u32,
    start_completed: bool,
    granted_devices_bits: Option<u32>,
    keyboard_granted: bool,
    pointer_granted: bool,
    touchscreen_granted: bool,
    token_returned: bool,
    token_saved: bool,
    token_rotated: bool,
    token_mode_octal: Option<String>,
    token_persisted: bool,
    token_persistence_scope: &'static str,
    token_error: Option<String>,
    delay_ms: u64,
    injection_method: Option<&'static str>,
    ctrl_v_sent: bool,
    session_closed_cleanly: Option<bool>,
    pass: bool,
    status: &'static str,
    stage: &'static str,
    error: Option<String>,
}

impl PasteProbeReport {
    fn new(args: &Args) -> Self {
        Self {
            probe: "paste_probe",
            app_id: APP_ID,
            unix_timestamp_ms: unix_timestamp_ms(),
            env: EnvSnapshot::capture(),
            host_app_registered: false,
            portal_version: None,
            session_created: false,
            token_path: None,
            token_load_status: "not_checked",
            restore_requested: false,
            persist_mode: PERSIST_MODE as u32,
            requested_devices: "keyboard_only",
            select_devices_requests_issued: 0,
            start_requests_issued: 0,
            start_completed: false,
            granted_devices_bits: None,
            keyboard_granted: false,
            pointer_granted: false,
            touchscreen_granted: false,
            token_returned: false,
            token_saved: false,
            token_rotated: false,
            token_mode_octal: None,
            token_persisted: false,
            token_persistence_scope: "local_file_mode_0600_readback_only__verify_restart_and_reboot_by_rerunning",
            token_error: None,
            delay_ms: args.delay_ms.min(600_000),
            injection_method: None,
            ctrl_v_sent: false,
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
            eprintln!("paste_probe: FAIL status={status} stage={stage}: {err}");
        } else {
            eprintln!("paste_probe: FAIL status={status} stage={stage}");
        }
    }
}

fn call_timeout(args: &Args) -> Duration {
    Duration::from_secs(args.call_timeout_secs.clamp(1, 3600))
}

fn prompt_timeout(args: &Args) -> Duration {
    Duration::from_secs(args.prompt_timeout_secs.min(3600))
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
    let mut report = PasteProbeReport::new(&args);
    run_probe(&args, &mut report).await;
    report.pass = report.status == "ok";
    emit_report_and_exit(&report, report.pass);
}

async fn run_probe(args: &Args, report: &mut PasteProbeReport) {
    let Some(token_path) = args.token_path.clone().or_else(default_token_path) else {
        report.fail(
            "error",
            "token_path",
            Some("XDG_STATE_HOME/HOME unset and --token-path not given; pass --token-path explicitly".to_owned()),
        );
        return;
    };
    report.token_path = Some(token_path.display().to_string());

    report.stage = "register_host_app";
    eprintln!("paste_probe: registering host app {APP_ID} before any portal call");
    match register_host_app_id(call_timeout(args)).await {
        Ok(()) => report.host_app_registered = true,
        Err((status, msg)) => {
            report.fail(status, "register_host_app", Some(msg));
            return;
        }
    }

    report.stage = "remote_desktop_proxy";
    let rd = match with_timeout(call_timeout(args), RemoteDesktop::new()).await {
        Some(Ok(rd)) => rd,
        Some(Err(e)) => {
            report.fail(
                classify_ashpd_error(&e),
                "remote_desktop_proxy",
                Some(e.to_string()),
            );
            return;
        }
        None => {
            report.fail(
                "timeout",
                "remote_desktop_proxy",
                Some("timed out creating RemoteDesktop portal proxy".to_owned()),
            );
            return;
        }
    };
    let version = portal_interface_version(&rd, call_timeout(args)).await;
    report.portal_version = version;
    match version {
        Some(v) if v >= 2 => {}
        Some(v) => {
            report.fail(
                "unsupported",
                "version_check",
                Some(format!(
                    "RemoteDesktop portal version {v} < 2; persist_mode=2 and restore_token require version 2"
                )),
            );
            return;
        }
        None => {
            report.fail(
                "portal_error",
                "version_check",
                Some("failed to read RemoteDesktop 'version' property".to_owned()),
            );
            return;
        }
    }

    // Load stored token once; corrupt/invalid content is ignored for one fresh consent (no loops).
    let stored_token: Option<RestoreToken> = if args.no_restore {
        report.token_load_status = "disabled_by_flag";
        None
    } else {
        match load_restore_token(&token_path) {
            Ok(TokenLoadOutcome::Loaded(tok)) => {
                report.token_load_status = "loaded";
                Some(tok)
            }
            Ok(TokenLoadOutcome::Missing) => {
                report.token_load_status = "missing";
                None
            }
            Ok(TokenLoadOutcome::InvalidIgnored(reason)) => {
                report.token_load_status = "invalid_ignored";
                eprintln!(
                    "paste_probe: ignoring invalid stored token ({reason}); will do one fresh consent"
                );
                None
            }
            Err(e) => {
                report.token_load_status = "load_error";
                report.token_error = Some(format!(
                    "failed to read stored token (continuing without it): {e}"
                ));
                None
            }
        }
    };
    let restore_token_arg = stored_token.as_ref().map(|t| t.as_str());
    report.restore_requested = restore_token_arg.is_some();

    report.stage = "create_session";
    let session = match with_timeout(
        Duration::from_secs(30).max(call_timeout(args)),
        rd.create_session(),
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
                Some("timed out creating RemoteDesktop session".to_owned()),
            );
            return;
        }
    };
    report.session_created = true;

    report.stage = "select_devices";
    report.select_devices_requests_issued = 1;
    eprintln!(
        "paste_probe: SelectDevices types=Keyboard persist_mode={} restore_token={}",
        PERSIST_MODE as u32,
        if report.restore_requested {
            "<stored-token-present>"
        } else {
            "<none>"
        }
    );
    match with_timeout(
        call_timeout(args),
        rd.select_devices(
            &session,
            keyboard_only_devices(),
            restore_token_arg,
            PERSIST_MODE,
        ),
    )
    .await
    {
        Some(Ok(req)) => {
            if let Err(e) = req.response() {
                let status = classify_ashpd_error(&e);
                let closed = close_session_best_effort(&session, Duration::from_secs(5)).await;
                report.session_closed_cleanly = Some(closed);
                report.fail(status, "select_devices", Some(e.to_string()));
                return;
            }
        }
        Some(Err(e)) => {
            let status = classify_ashpd_error(&e);
            let closed = close_session_best_effort(&session, Duration::from_secs(5)).await;
            report.session_closed_cleanly = Some(closed);
            report.fail(status, "select_devices", Some(e.to_string()));
            return;
        }
        None => {
            let closed = close_session_best_effort(&session, Duration::from_secs(5)).await;
            report.session_closed_cleanly = Some(closed);
            report.fail(
                "timeout",
                "select_devices",
                Some(format!(
                    "SelectDevices timed out after {}s",
                    call_timeout(args).as_secs()
                )),
            );
            return;
        }
    }

    report.stage = "start";
    report.start_requests_issued = 1;
    eprintln!(
        "paste_probe: calling Start ONCE (persist_mode=2, keyboard-only). Consent dialog may appear on first use or failed restore."
    );
    let prompt_timeout_dur = prompt_timeout(args);
    let start_req = match with_timeout(prompt_timeout_dur, rd.start(&session, None)).await {
        None => {
            let closed = close_session_best_effort(&session, Duration::from_secs(5)).await;
            report.session_closed_cleanly = Some(closed);
            report.fail(
                "timeout",
                "start",
                Some(format!(
                    "Start timed out after {}s; session close requested to dismiss dialog",
                    prompt_timeout_dur.as_secs()
                )),
            );
            return;
        }
        Some(Err(e)) => {
            let status = classify_ashpd_error(&e);
            let closed = close_session_best_effort(&session, Duration::from_secs(5)).await;
            report.session_closed_cleanly = Some(closed);
            report.fail(status, "start", Some(e.to_string()));
            return;
        }
        Some(Ok(req)) => req,
    };

    let selected = match start_req.response() {
        Ok(s) => s,
        Err(e) => {
            let status = classify_ashpd_error(&e);
            let closed = close_session_best_effort(&session, Duration::from_secs(5)).await;
            report.session_closed_cleanly = Some(closed);
            report.fail(status, "start_response", Some(e.to_string()));
            return;
        }
    };
    report.start_completed = true;

    // Persist and rotate the new restore token IMMEDIATELY: tokens are single-use
    // and the old token is already invalidated once Start succeeds.
    if let Some(tok_str) = selected.restore_token() {
        match RestoreToken::new(tok_str) {
            Some(tok) => {
                report.token_returned = true;
                report.token_rotated = match stored_token.as_ref() {
                    Some(prev) => prev != &tok,
                    None => false,
                };
                match save_restore_token(&token_path, &tok) {
                    Ok(mode) => {
                        report.token_saved = true;
                        report.token_mode_octal = Some(format!("{mode:04o}"));
                        report.token_persisted = verify_saved_token(&token_path, &tok, mode);
                        if !report.token_persisted {
                            report.token_error =
                                Some("token file failed 0600 read-back verification".to_owned());
                        }
                    }
                    Err(e) => {
                        report.token_persisted = false;
                        report.token_error = Some(format!(
                            "failed to save restore token atomically (re-consent on next run): {e}"
                        ));
                    }
                }
            }
            None => {
                report.token_error = Some(
                    "portal returned a restore_token with invalid/empty characters; not stored"
                        .to_owned(),
                );
            }
        }
    } else {
        report.token_returned = false;
        report.token_persisted = false;
        report.token_error = Some(
            "portal returned no restore_token; next session requires re-consent (documented re-consent fallback)"
                .to_owned(),
        );
    }
    if let Some(tok_err) = report.token_error.as_deref() {
        eprintln!("paste_probe: token persistence warning: {tok_err}");
    }

    let devices = selected.devices();
    report.granted_devices_bits = Some(devices.bits());
    report.keyboard_granted = devices.contains(DeviceType::Keyboard);
    report.pointer_granted = devices.contains(DeviceType::Pointer);
    report.touchscreen_granted = devices.contains(DeviceType::Touchscreen);
    eprintln!(
        "paste_probe: granted devices bits={} keyboard={} pointer={} touchscreen={}",
        devices.bits(),
        report.keyboard_granted,
        report.pointer_granted,
        report.touchscreen_granted
    );

    if !report.keyboard_granted {
        let closed = close_session_best_effort(&session, Duration::from_secs(5)).await;
        report.session_closed_cleanly = Some(closed);
        report.fail(
            "keyboard_not_granted",
            "start",
            Some("RemoteDesktop session started without KEYBOARD device access".to_owned()),
        );
        return;
    }

    eprintln!(
        "paste_probe: sending Ctrl+V in {} ms to the CURRENTLY FOCUSED window. Focus a scratch GUI text field NOW (not a password field; terminals usually need Ctrl+Shift+V).",
        args.delay_ms
    );
    tokio::time::sleep(Duration::from_millis(report.delay_ms)).await;

    report.stage = "notify_keyboard";
    match send_ctrl_v(&rd, &session, call_timeout(args)).await {
        Ok(method) => {
            report.injection_method = Some(method);
            report.ctrl_v_sent = true;
            eprintln!("paste_probe: Ctrl+V sent successfully via {method}");
        }
        Err(e) => {
            report.fail("paste_failed", "notify_keyboard", Some(e));
        }
    }

    report.session_closed_cleanly =
        Some(close_session_best_effort(&session, Duration::from_secs(5)).await);

    if report.ctrl_v_sent {
        // Step 3 gate: token persistence failure/non-issuance still passes with
        // documented re-consent behavior; matrix must record it.
        report.status = "ok";
        report.stage = "done";
        report.error = None;
    }
}
