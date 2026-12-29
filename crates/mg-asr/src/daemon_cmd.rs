//! `mg-asr daemon` and `mg-asr doctor` CLI dispatch (no TUI or windows).

use mg_asr_desktop::daemon::{DaemonOptions, run_daemon};

use crate::cli::{DaemonArgs, DoctorArgs};

/// Run the resident daemon, or ensure one is running detached with `--ensure`.
///
/// For foreground mode, `NameTaken` and clean stop both exit 0 so XDG autostart
/// and optional systemd user units can safely coexist.
pub fn run_daemon_cmd(args: &DaemonArgs, debug_transcripts: bool) -> Result<(), String> {
    if args.ensure {
        return crate::commands::ensure_daemon(args, debug_transcripts);
    }
    let options = DaemonOptions {
        hidden: args.hidden,
        debug_transcripts,
        handle_signals: true,
        ..DaemonOptions::default()
    };
    run_daemon(options).map(|_| ())
}

/// Print `Doctor` JSON from the running daemon if reachable, otherwise a local
/// standalone capability report. Never requires a graphical session or D-Bus.
pub fn run_doctor_cmd(args: &DoctorArgs) -> Result<(), String> {
    crate::commands::doctor(args)
}
