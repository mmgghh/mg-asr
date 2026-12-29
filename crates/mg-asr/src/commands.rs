//! CLI control commands, single-flight `ensure_daemon`, and `doctor` reporting.
//!
//! Invariants:
//! - Control commands (`toggle`, `stop`, `cancel`, `status`, `devices`) never open a
//!   TUI or window. They connect to `org.mgasr.MgAsr` on the session bus, and if the
//!   daemon is unavailable they launch `mg-asr daemon --ensure` detached and retry
//!   briefly. Without a reachable session bus (or when the daemon still cannot be
//!   ensured) they fail fast with exit 1 and an actionable non-transcript message.
//! - `status` (human) never prints transcript text; `status --json` and `devices
//!   --json` print explicit JSON command output to stdout only. Nothing here logs
//!   transcripts or secrets to stderr.

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use mg_asr_core::{InputDevice, Language, SessionPhase, SessionSnapshot, TuiClient};
use mg_asr_desktop::doctor::standalone_doctor_json;
use mg_asr_desktop::{DbusClient, INTERFACE_NAME, OBJECT_PATH, SERVICE_NAME};

use crate::cli::{DaemonArgs, DevicesArgs, DoctorArgs, LanguageArg, StatusArgs, ToggleArgs};

const POLL_INTERVAL: Duration = Duration::from_millis(50);
const ENSURE_READY_TIMEOUT: Duration = Duration::from_secs(20);
const EXISTING_OWNER_READY_TIMEOUT: Duration = Duration::from_secs(10);

/// Connect to a running `mg-asr` daemon on the session bus (no auto-launch).
///
/// Readiness is probed on a short-timeout connection (`probe_timeout`, so a hung
/// or non-owning bus answers quickly during polling), and once `GetSnapshot`
/// succeeds we build the production `DbusClient` via `DbusClient::connect()` with
/// `OPERATIONAL_METHOD_TIMEOUT` (12 s). This ensures slow first `toggle`/`stop`
/// commands never inherit the 0.8–1.5 s probe timeout.
pub fn try_connect_running_client(probe_timeout: Duration) -> Result<DbusClient, String> {
    try_connect_running_client_at(None, probe_timeout)
}

fn try_connect_running_client_at(
    bus_address: Option<&str>,
    probe_timeout: Duration,
) -> Result<DbusClient, String> {
    probe_ready_connection(bus_address, probe_timeout)?;

    // Readiness confirmed: build the operational DbusClient whose connection uses
    // the full 12 s operational method timeout (never the short probe timeout).
    let client = match bus_address {
        Some(addr) => DbusClient::connect_address(addr),
        None => DbusClient::connect(),
    };
    client.map_err(|err| err.to_string())
}

fn probe_ready_connection(
    bus_address: Option<&str>,
    probe_timeout: Duration,
) -> Result<(), String> {
    let builder = match bus_address {
        Some(addr) => zbus::blocking::connection::Builder::address(addr),
        None => zbus::blocking::connection::Builder::session(),
    }
    .map_err(|err| {
        format!(
            "invalid session D-Bus address: {}",
            clean_message(&err.to_string())
        )
    })?;
    let conn = builder
        .method_timeout(probe_timeout)
        .build()
        .map_err(|err| {
            format!(
                "cannot connect to session D-Bus: {}",
                clean_message(&err.to_string())
            )
        })?;
    let proxy = zbus::blocking::Proxy::new(&conn, SERVICE_NAME, OBJECT_PATH, INTERFACE_NAME)
        .map_err(|err| {
            format!(
                "failed to create daemon proxy: {}",
                clean_message(&err.to_string())
            )
        })?;
    let json: String = proxy
        .call("GetSnapshot", &())
        .map_err(|_| "mg-asr daemon is not answering GetSnapshot on the session bus".to_owned())?;
    serde_json::from_str::<SessionSnapshot>(&json)
        .map_err(|_| "mg-asr daemon returned malformed GetSnapshot JSON".to_owned())?;
    drop(proxy);
    drop(conn);
    Ok(())
}

/// Connect to `org.mgasr.MgAsr`, launching `mg-asr daemon --ensure` detached and
/// retrying once/briefly if the daemon is not yet serving. Exits with `Err` (-> 1)
/// immediately when no session bus is reachable.
pub fn connect_or_ensure_client() -> Result<DbusClient, String> {
    if let Ok(client) = try_connect_running_client(Duration::from_millis(1500)) {
        return Ok(client);
    }

    if !session_bus_reachable() {
        return Err(
            "session D-Bus is unavailable, so `mg-asr daemon` cannot be reached or started; start a desktop/session bus and retry (or run `mg-asr daemon` where a session bus is running), or use `mg-asr file <audio> --lang en|fa` / `mg-asr tui --embedded` which work without a daemon or D-Bus"
                .to_owned(),
        );
    }

    let mut ensure_args = vec!["daemon", "--ensure"];
    if mg_asr_core::logging::debug_transcripts_enabled() {
        ensure_args.push("--debug-transcripts");
    }
    let mut ensure_child = spawn_detached(&ensure_args).map_err(|err| {
        format!(
            "mg-asr daemon is not running and launching `mg-asr daemon --ensure` failed ({err}); start the daemon manually with `mg-asr daemon --hidden`"
        )
    })?;

    let deadline = Instant::now() + ENSURE_READY_TIMEOUT;
    loop {
        if let Ok(client) = try_connect_running_client(Duration::from_millis(800)) {
            return Ok(client);
        }

        // Fast failure when `daemon --ensure` exited unsuccessfully and nobody owns the name.
        if let Ok(Some(status)) = ensure_child.try_wait()
            && !status.success()
            && !name_has_owner_on_bus(Duration::from_millis(500)).unwrap_or(false)
        {
            return Err(format!(
                "`mg-asr daemon --ensure` could not start the daemon (exit status {status}); run `mg-asr daemon --hidden` in a terminal to inspect startup errors or run `mg-asr doctor --json` for diagnostics"
            ));
        }

        if Instant::now() >= deadline {
            return Err(
                "mg-asr daemon did not become ready on the session bus after `mg-asr daemon --ensure`; run `mg-asr daemon --hidden` in a terminal to inspect startup errors or run `mg-asr doctor --json`"
                    .to_owned(),
            );
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// `mg-asr daemon --ensure`: single-flight ready daemon on session bus.
///
/// - If the name is already owned and `GetSnapshot` answers, exits 0 immediately.
/// - Otherwise spawns `mg-asr daemon [--hidden] [--debug-transcripts]` detached
///   with null stdio (never `--ensure`, so there is no recursive loop) and waits
///   until it serves D-Bus. Detached daemon stderr is intentionally discarded;
///   run `mg-asr --debug-transcripts daemon --hidden` in a foreground terminal
///   to observe debug transcript output.
/// - Concurrent racers are safe because each daemon requests `org.mgasr.MgAsr` with
///   `DoNotQueue` and exits 0 on `NameTaken` before touching config/models/shortcuts.
pub fn ensure_daemon(args: &DaemonArgs, debug_transcripts: bool) -> Result<(), String> {
    if !session_bus_reachable() {
        return Err(
            "cannot ensure mg-asr daemon: session D-Bus is not reachable (check DBUS_SESSION_BUS_ADDRESS or run inside a graphical/session-bus environment)"
                .to_owned(),
        );
    }

    let poll_conn = build_poll_connection()
        .ok_or_else(|| "session D-Bus became unreachable while ensuring daemon".to_owned())?;

    if name_has_owner_on_bus(Duration::from_millis(800)).unwrap_or(false) {
        let deadline = Instant::now() + EXISTING_OWNER_READY_TIMEOUT;
        while Instant::now() < deadline {
            if service_ready_on(&poll_conn) {
                return Ok(());
            }
            std::thread::sleep(POLL_INTERVAL);
        }
        return Err(
            "D-Bus name org.mgasr.MgAsr is already owned, but GetSnapshot did not respond within 10s; stop the unresponsive owner before starting `mg-asr daemon`"
                .to_owned(),
        );
    }

    let daemon_args = daemon_spawn_args(args.hidden, debug_transcripts);
    let mut child = spawn_detached(&daemon_args).map_err(|err| {
        format!(
            "failed to launch `mg-asr daemon` detached: {err}; run `mg-asr daemon --hidden` in a terminal"
        )
    })?;

    let deadline = Instant::now() + ENSURE_READY_TIMEOUT;
    loop {
        if service_ready_on(&poll_conn) {
            return Ok(());
        }
        if let Ok(Some(status)) = child.try_wait()
            && !status.success()
            && !name_has_owner_on_bus(Duration::from_millis(300)).unwrap_or(false)
        {
            return Err(format!(
                "`mg-asr daemon` exited before acquiring org.mgasr.MgAsr (exit status {status}); run `mg-asr daemon --hidden` in a terminal to inspect startup errors"
            ));
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out after {}s waiting for `mg-asr daemon` to acquire {SERVICE_NAME} and answer GetSnapshot; check `mg-asr doctor --json`",
                ENSURE_READY_TIMEOUT.as_secs()
            ));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn daemon_spawn_args(hidden: bool, debug_transcripts: bool) -> Vec<&'static str> {
    let mut args = vec!["daemon"];
    if hidden {
        args.push("--hidden");
    }
    if debug_transcripts {
        args.push("--debug-transcripts");
    }
    args
}

fn spawn_detached(args: &[&str]) -> Result<Child, String> {
    let bin = std::env::current_exe()
        .map_err(|err| format!("cannot resolve current mg-asr executable: {err}"))?;
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // New process group so the detached daemon is not in the caller's process group.
        cmd.process_group(0);
    }
    cmd.spawn().map_err(|err| clean_message(&err.to_string()))
}

fn session_bus_reachable() -> bool {
    name_has_owner_on_bus(Duration::from_millis(800)).is_ok()
}

fn name_has_owner_on_bus(timeout: Duration) -> Result<bool, String> {
    let builder = zbus::blocking::connection::Builder::session()
        .map_err(|err| clean_message(&err.to_string()))?;
    let conn = builder
        .method_timeout(timeout)
        .build()
        .map_err(|err| clean_message(&err.to_string()))?;
    let proxy = zbus::blocking::Proxy::new(
        &conn,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    )
    .map_err(|err| clean_message(&err.to_string()))?;
    proxy
        .call::<_, _, bool>("NameHasOwner", &(SERVICE_NAME,))
        .map_err(|err| clean_message(&err.to_string()))
}

fn build_poll_connection() -> Option<zbus::blocking::Connection> {
    zbus::blocking::connection::Builder::session()
        .ok()?
        .method_timeout(Duration::from_millis(800))
        .build()
        .ok()
}

fn service_ready_on(conn: &zbus::blocking::Connection) -> bool {
    let Ok(proxy) = zbus::blocking::Proxy::new(conn, SERVICE_NAME, OBJECT_PATH, INTERFACE_NAME)
    else {
        return false;
    };
    match proxy.call::<_, _, String>("GetSnapshot", &()) {
        Ok(json) => serde_json::from_str::<SessionSnapshot>(&json).is_ok(),
        Err(_) => false,
    }
}

/// `mg-asr toggle [--lang en|fa]`.
pub fn toggle(args: &ToggleArgs) -> Result<(), String> {
    let client = connect_or_ensure_client()?;
    let lang = match args.lang {
        Some(LanguageArg::En) => "en",
        Some(LanguageArg::Fa) => "fa",
        None => "",
    };
    client.toggle(lang).map_err(|err| err.to_string())
}

/// `mg-asr stop`.
pub fn stop() -> Result<(), String> {
    let client = connect_or_ensure_client()?;
    client.stop().map_err(|err| err.to_string())
}

/// `mg-asr cancel`.
pub fn cancel() -> Result<(), String> {
    let client = connect_or_ensure_client()?;
    client.cancel().map_err(|err| err.to_string())
}

/// `mg-asr status [--json]`.
pub fn status(args: &StatusArgs) -> Result<(), String> {
    let client = connect_or_ensure_client()?;
    let snap = client.snapshot().map_err(|err| err.to_string())?;
    if args.json {
        let json = serde_json::to_string(&snap)
            .map_err(|_| "failed to serialize SessionSnapshot JSON".to_owned())?;
        println!("{json}");
    } else {
        print!("{}", format_human_status(&snap));
    }
    Ok(())
}

/// Concise human status with no transcript fields (`raw_text`/`partial_text`/
/// `processed_text` are never read here).
pub(crate) fn format_human_status(snap: &SessionSnapshot) -> String {
    let phase = match snap.phase {
        SessionPhase::Idle => "idle",
        SessionPhase::Listening => "listening",
        SessionPhase::Finishing => "finishing",
        SessionPhase::Finished => "finished",
        SessionPhase::Error => "error",
    };
    let language = match snap.language {
        Some(Language::En) => "en",
        Some(Language::Fa) => "fa",
        None => "unset",
    };
    let input = format_input_summary(&snap.input);
    let mut out = format!(
        "phase: {phase}\nlanguage: {language}\ninput: {input}\nelapsed_ms: {}\n",
        snap.elapsed_ms
    );
    if snap.phase == SessionPhase::Error {
        out.push_str(
            "hint: session is in error state (open `mg-asr tui` or run `mg-asr doctor --json`)\n",
        );
    }
    out
}

fn format_input_summary(input: &Option<mg_asr_core::InputSource>) -> String {
    match input {
        None => "default microphone".to_owned(),
        Some(mg_asr_core::InputSource::Microphone { device: None }) => {
            "microphone (default)".to_owned()
        }
        Some(mg_asr_core::InputSource::Microphone { device: Some(id) }) => {
            format!("microphone ({})", clean_bounded(id, 80))
        }
        Some(mg_asr_core::InputSource::SystemOutput { sink: None }) => {
            "system output (default)".to_owned()
        }
        Some(mg_asr_core::InputSource::SystemOutput { sink: Some(id) }) => {
            format!("system output ({})", clean_bounded(id, 80))
        }
    }
}

/// `mg-asr devices [--json]`.
pub fn devices(args: &DevicesArgs) -> Result<(), String> {
    let client = connect_or_ensure_client()?;
    let inputs = client.list_inputs().map_err(|err| err.to_string())?;
    if args.json {
        let json = serde_json::to_string(&inputs)
            .map_err(|_| "failed to serialize input device list".to_owned())?;
        println!("{json}");
    } else {
        print!("{}", format_human_devices(&inputs));
    }
    Ok(())
}

fn format_human_devices(inputs: &[InputDevice]) -> String {
    if inputs.is_empty() {
        return "No audio inputs found.\n".to_owned();
    }
    let mut out = String::new();
    for dev in inputs {
        let kind = match dev.kind {
            mg_asr_core::InputKind::Microphone => "microphone",
            mg_asr_core::InputKind::SystemOutput => "system output",
        };
        let default_tag = if dev.is_default { ", default" } else { "" };
        out.push_str(&format!(
            "{} — {} ({kind}{default_tag})\n",
            clean_bounded(&dev.id, 80),
            clean_bounded(&dev.label, 120)
        ));
    }
    out
}

/// `mg-asr doctor [--json]`: query daemon `Doctor` when reachable, else standalone
/// non-hanging report. JSON is emitted in both modes (`--json` explicit alias).
pub fn doctor(_args: &DoctorArgs) -> Result<(), String> {
    if let Some(json) = doctor_from_daemon() {
        println!("{json}");
    } else {
        println!("{}", standalone_doctor_json(false));
    }
    Ok(())
}

fn doctor_from_daemon() -> Option<String> {
    let builder = zbus::blocking::connection::Builder::session().ok()?;
    let conn = builder
        .method_timeout(Duration::from_secs(3))
        .build()
        .ok()?;
    let client = DbusClient::from_connection(conn);
    let json = client.doctor().ok()?;
    match serde_json::from_str::<serde_json::Value>(&json) {
        Ok(value) if value.is_object() => Some(json),
        _ => None,
    }
}

fn clean_message(raw: &str) -> String {
    clean_bounded(raw, 240)
}

fn clean_bounded(raw: &str, max_chars: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let joined = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    joined.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mg_asr_core::SessionPhase;

    #[test]
    fn human_status_never_includes_transcript_fields() {
        let snap = SessionSnapshot {
            phase: SessionPhase::Finished,
            language: Some(Language::Fa),
            raw_text: "SECRET_RAW_TRANSCRIPT".to_owned(),
            processed_text: "SECRET_PROCESSED_TRANSCRIPT".to_owned(),
            partial_text: "SECRET_PARTIAL".to_owned(),
            ..SessionSnapshot::default()
        };
        let text = format_human_status(&snap);
        assert!(text.contains("phase: finished"));
        assert!(text.contains("language: fa"));
        assert!(!text.contains("SECRET"));
    }

    #[test]
    fn daemon_spawn_args_forwards_hidden_and_debug_transcripts() {
        assert_eq!(daemon_spawn_args(false, false), vec!["daemon"]);
        assert_eq!(daemon_spawn_args(true, false), vec!["daemon", "--hidden"]);
        assert_eq!(
            daemon_spawn_args(false, true),
            vec!["daemon", "--debug-transcripts"]
        );
        assert_eq!(
            daemon_spawn_args(true, true),
            vec!["daemon", "--hidden", "--debug-transcripts"]
        );
    }

    struct StubService;

    #[zbus::interface(name = "org.mgasr.MgAsr1", spawn = false)]
    impl StubService {
        fn get_snapshot(&self) -> String {
            "{\"phase\":\"idle\"}".to_owned()
        }
    }

    #[cfg(unix)]
    #[test]
    fn try_connect_running_client_returns_operational_timeout_not_probe_timeout() {
        use mg_asr_desktop::client::OPERATIONAL_METHOD_TIMEOUT;
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};

        let mut bus = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn private dbus-daemon");
        let stdout = bus.stdout.take().expect("dbus stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader.read_line(&mut line).expect("read bus address");
        let addr = line.trim().to_owned();
        assert!(addr.starts_with("unix:"), "unexpected bus address: {line}");

        // Bus alive, no daemon yet: short probe timeout fails fast with Err.
        let start = Instant::now();
        let err = try_connect_running_client_at(Some(&addr), Duration::from_millis(400))
            .expect_err("bare bus has no service");
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "probe must be short: {err}"
        );

        // Serve minimal GetSnapshot on org.mgasr.MgAsr over this private bus.
        let server_conn = zbus::blocking::connection::Builder::address(addr.as_str())
            .expect("server builder")
            .serve_at(OBJECT_PATH, StubService)
            .expect("serve stub")
            .build()
            .expect("build stub connection");
        server_conn
            .request_name(SERVICE_NAME)
            .expect("own service name");

        let probe = Duration::from_millis(800);
        let client = try_connect_running_client_at(Some(&addr), probe)
            .expect("connect to serving stub daemon");
        assert_eq!(
            client.connection().method_timeout(),
            Some(OPERATIONAL_METHOD_TIMEOUT),
            "production operational client must keep 12 s timeout, not {} ms probe timeout",
            probe.as_millis()
        );
        assert_eq!(
            client
                .snapshot()
                .expect("snapshot over operational client")
                .phase,
            SessionPhase::Idle
        );

        drop(client);
        let _ = server_conn.close();
        let _ = bus.kill();
        let _ = bus.wait();
    }
}
