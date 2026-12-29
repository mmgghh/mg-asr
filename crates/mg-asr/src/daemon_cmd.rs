//! `mg-asr daemon` and `mg-asr doctor` CLI dispatch (no TUI or windows).

use std::time::Duration;

use mg_asr_desktop::daemon::{DaemonOptions, run_daemon};
use mg_asr_desktop::dbus::{INTERFACE_NAME, OBJECT_PATH, SERVICE_NAME};
use mg_asr_desktop::service::standalone_doctor_json;

use crate::cli::{DaemonArgs, DoctorArgs};

/// Run the resident daemon. `NameTaken` and clean stop both exit 0 so XDG autostart
/// and optional systemd user units can safely coexist.
pub fn run_daemon_cmd(args: &DaemonArgs) -> Result<(), String> {
    let options = DaemonOptions {
        hidden: args.hidden,
        handle_signals: true,
        ..DaemonOptions::default()
    };
    run_daemon(options).map(|_| ())
}

/// Print `Doctor` JSON from the running daemon if reachable, otherwise a local
/// minimal capability report. Never requires a graphical session or D-Bus.
pub fn run_doctor_cmd(_args: &DoctorArgs) -> Result<(), String> {
    let json = doctor_from_daemon().unwrap_or_else(|| standalone_doctor_json(false));
    println!("{json}");
    Ok(())
}

fn doctor_from_daemon() -> Option<String> {
    let conn = zbus::blocking::connection::Builder::session()
        .ok()?
        .method_timeout(Duration::from_secs(3))
        .build()
        .ok()?;
    let proxy =
        zbus::blocking::Proxy::new(&conn, SERVICE_NAME, OBJECT_PATH, INTERFACE_NAME).ok()?;
    proxy.call::<_, _, String>("Doctor", &()).ok()
}
