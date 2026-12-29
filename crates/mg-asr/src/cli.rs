use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use mg_asr_core::Language;

/// Top-level `mg-asr` command line.
#[derive(Debug, Parser)]
#[command(
    name = "mg-asr",
    version,
    about = "Speech recognition built on TinyASR"
)]
pub struct Cli {
    /// Log transcript text to stderr only (opt-in; disabled by default).
    #[arg(long, global = true)]
    pub debug_transcripts: bool,

    /// Subcommand to run; without one, `mg-asr` opens the TUI.
    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Transcribe an audio file and export text or JSON.
    File(FileArgs),
    /// Open the interactive TUI dashboard (default attaches to daemon over D-Bus).
    Tui(TuiArgs),
    /// Run the resident D-Bus daemon (never opens a window or TUI).
    Daemon(DaemonArgs),
    /// Toggle dictation in the daemon (starts if idle, stops if listening; never opens a TUI).
    Toggle(ToggleArgs),
    /// Stop the active daemon dictation and finalize delivery (never opens a TUI).
    Stop,
    /// Discard and cancel the active daemon dictation (never opens a TUI).
    Cancel,
    /// Show concise daemon session status (never prints transcript text).
    Status(StatusArgs),
    /// List available audio input devices from the daemon.
    Devices(DevicesArgs),
    /// Print desktop/audio/model capability diagnostics as JSON.
    Doctor(DoctorArgs),
}

#[derive(Debug, Args, Default)]
pub struct DaemonArgs {
    /// Autostart/background mode hint (daemon never displays UI either way).
    #[arg(long)]
    pub hidden: bool,

    /// Ensure a single daemon is running detached and ready, then exit 0.
    #[arg(long)]
    pub ensure: bool,
}

#[derive(Debug, Args, Default)]
pub struct ToggleArgs {
    /// Session language when starting (`en` or `fa`); omitted uses persisted last-used language.
    #[arg(long, value_enum, value_name = "en|fa")]
    pub lang: Option<LanguageArg>,
}

#[derive(Debug, Args, Default)]
pub struct StatusArgs {
    /// Print full `SessionSnapshot` JSON (explicit JSON output for scripts).
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args, Default)]
pub struct DevicesArgs {
    /// Print input devices as a JSON array.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args, Default)]
pub struct DoctorArgs {
    /// Emit JSON (`Doctor` output is JSON by default as well).
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct FileArgs {
    /// Input audio file (decoded to 16 kHz mono PCM with ffmpeg).
    #[arg(value_name = "AUDIO")]
    pub audio: PathBuf,

    /// Session recognition language.
    #[arg(long, value_enum, value_name = "en|fa")]
    pub lang: LanguageArg,

    /// Write atomically to PATH instead of stdout; `-` writes to stdout.
    #[arg(long, value_name = "PATH")]
    pub output: Option<PathBuf>,

    /// Output format.
    #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
    pub format: OutputFormat,

    /// Disable post-processing; output equals the raw transcript.
    #[arg(long)]
    pub no_postproc: bool,

    /// Recognition backend (overrides MG_ASR_BACKEND; default native).
    #[arg(long, value_enum)]
    pub backend: Option<BackendArg>,

    /// CPU threads used for recognition and punctuation.
    #[arg(long, default_value_t = 4)]
    pub threads: u16,

    /// Beam width (1 = greedy).
    #[arg(long, default_value_t = 4)]
    pub beam: u8,

    /// Enable TinyASR low-CPU recognition mode.
    #[arg(long)]
    pub low_cpu: bool,
}

#[derive(Debug, Args, Default)]
pub struct TuiArgs {
    /// Run TUI standalone without attaching to a daemon.
    #[arg(long)]
    pub embedded: bool,

    /// Initial session language (`--lang en|fa`; draft override in attached mode).
    #[arg(long, value_enum, value_name = "en|fa")]
    pub lang: Option<LanguageArg>,

    /// Recognition backend for embedded TUI (overrides MG_ASR_BACKEND; default native).
    #[arg(long, value_enum)]
    pub backend: Option<BackendArg>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum LanguageArg {
    En,
    Fa,
}

impl From<LanguageArg> for Language {
    fn from(value: LanguageArg) -> Self {
        match value {
            LanguageArg::En => Self::En,
            LanguageArg::Fa => Self::Fa,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum BackendArg {
    Native,
    Child,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    Text,
    Json,
}
