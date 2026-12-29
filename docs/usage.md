# mg-asr Usage

This document covers commands, configuration, keybindings, models, and
diagnostics. Privacy details are in [privacy.md](privacy.md); desktop platform
behavior and the open validation matrix are in
[desktop-support.md](desktop-support.md).

## Command overview

```bash
mg-asr [--debug-transcripts] [COMMAND]
```

Without a subcommand, `mg-asr` opens the attached TUI over D-Bus. Global flags
may appear before or after the subcommand.

### File transcription

```bash
mg-asr file AUDIO --lang en|fa [--output PATH] [--format text|json]
          [--no-postproc] [--backend native|child]
          [--threads N] [--beam N] [--low-cpu]
```

- `AUDIO` is decoded with `ffmpeg` to 16 kHz mono PCM and streamed in 100 ms
  chunks to the engine (never whole-file in memory).
- Default output is text on stdout; `--output PATH` writes atomically to `PATH`
  (`--output -` is stdout). JSON output is version 1 with immutable `raw` words,
  derived `segments`, `postprocessing` status, `language`, `source`, and final
  `text`.
- `--no-postproc` makes output equal the raw transcript. Otherwise file mode
  uses the configured `[postproc]` defaults (for example, config
  `enabled = false` disables post-processing globally).
- `--lang` is required (`en` or `fa`); there is no language auto-detection.
- `--backend native` (default) uses the pinned TinyASR library; `child` uses a
  streaming `tinyasr-listen-core` helper (`MG_ASR_TINYASR_CLI` overrides path;
  `MG_ASR_BACKEND` selects default backend when `--backend` is omitted).
- File mode never requires D-Bus or a graphical display.

### TUI

```bash
mg-asr tui --embedded     # standalone, no daemon or D-Bus
mg-asr tui                # attaches to (or ensures) the resident daemon
mg-asr                    # same as `mg-asr tui`
```

The TUI is a dashboard with live partial/final text and Raw/Processed view
toggle. It has no inline editor. Actions:

| Key | Action |
|---|---|
| `Ctrl+R` | Start/stop dictation |
| `Tab` / `Shift+Tab` | Toggle Processed/Raw view and reset scroll |
| `Up` / `Down` / `PageUp` / `PageDown` / `Home` | Scroll transcript |
| `l` | Toggle language (`en`/`fa`) when idle |
| `i` | Open input settings overlay when idle |
| `p` | Toggle post-processing when idle |
| `f` | Toggle optional Persian punctuation when idle and pack installed |
| `s` | Save transcript to a file (explicit export) |
| `c` | Copy transcript to clipboard (clipboard-only, never auto-pastes) |
| `b` | Save + Copy |
| `r` | Restart with last settings after Finished/Error |
| `d` | Discard/cancel current session and return to Idle |
| `q` | Close overlay / quit; attached mode only detaches, embedded cancels active session |
| `Ctrl+C` | Quit (same cancel-vs-detach semantics as `q`) |

Input/settings overlay: `Up`/`Down` or `j`/`k` select, `Enter` choose, `u`
refresh input inventory, `Esc` or `i` close. Rows are default microphone,
specific microphones, `System audio (default output)`, and specific system
output sinks (never “all system audio”). Settings are locked while a session is
active. Save prompt: type a path, `Enter` confirm, `Esc` cancel; overwrite
prompts with `y`/`Enter` or `n`/`Esc`.

### Daemon and control commands

```bash
mg-asr daemon [--hidden] [--ensure] [--debug-transcripts]
mg-asr toggle [--lang en|fa]
mg-asr stop
mg-asr cancel
mg-asr status [--json]
mg-asr devices [--json]
mg-asr doctor [--json]
```

- `daemon` owns the session-bus name `org.mgasr.MgAsr` and serves object
  `/org/mgasr/MgAsr`, interface `org.mgasr.MgAsr1` with JSON payloads. A second
  daemon exits 0 cleanly without touching state.
- `--hidden` is the autostart/background marker; the daemon never opens a window
  or TUI either way.
- `--ensure` spawns a detached daemon if needed and waits for readiness.
- Control commands (`toggle`, `stop`, `cancel`, `status`, `devices`) auto-ensure
  the daemon on a reachable session bus, fail fast with an actionable error when
  no session bus is reachable, and never open a TUI. Read-only `status`/`devices`
  may auto-launch the resident daemon.
- `status` human output shows phase/language/input/elapsed only; `status --json`
  explicitly prints the full `SessionSnapshot` JSON (including current transcript
  fields for scripts).
- `toggle` starts when idle and stops when listening; `toggle --lang en|fa`
  starts that language when idle and stops an active session when pressed again.
- `stop` finalizes and delivers; `cancel` discards and returns to Idle.

### `--debug-transcripts`

`--debug-transcripts` is a global opt-in flag for CLI, daemon, and TUI invocations:

```bash
mg-asr --debug-transcripts file recording.wav --lang en --output out.txt
mg-asr --debug-transcripts daemon --hidden
mg-asr --debug-transcripts tui --embedded
mg-asr --debug-transcripts tui
```

- It logs finalized transcript text to **stderr only**, labeled
  `mg-asr: debug-transcripts source=file|daemon|tui ...` with control
  characters, line/paragraph separators, and Unicode format/bidi controls
  escaped.
- `--debug-transcripts daemon --ensure` forwards the flag to the detached
  daemon, but detached stdio is discarded; use a foreground
  `mg-asr --debug-transcripts daemon --hidden` terminal to observe daemon debug
  output. Attached TUI runs log the finished events they receive on the TUI's
  stderr.
- Without the flag, transcript text never reaches logs, stderr, notifications,
  config, or state files. Explicit stdout/file export, clipboard delivery, and
  TUI display remain the intended transcript destinations.
- Errors and panic output never embed typed text; redaction helpers remove
  transcript fragments from external helper error details.

## Configuration

Config path: `$XDG_CONFIG_HOME/mg-asr/config.toml` (fallback
`$HOME/.config/mg-asr/config.toml`). State directory:
`$XDG_STATE_HOME/mg-asr/` (mode `0700`) for the Wayland restore token. User
models: `$XDG_DATA_HOME/mg-asr/models/`. Missing config uses schema defaults
(`version = 1`). Unknown keys are tolerated on load with a key-path-only warning
and dropped on next save. No API keys or transcript text are stored in TOML.

Common settings:

```toml
version = 1

[general]
language = "en"          # "en" or "fa"
push_to_talk = false     # toggle by default; PTT only where backend supports release

[engine]
threads = 4              # or omit for auto (physical cores clamped 2..=4)
beam = 4
low_cpu = false

[postproc]
enabled = true
normalize = true
english_punctuation = true
persian_punctuation = false   # opt-in; requires optional Persian pack + worker

[delivery]
auto_paste = false       # opt-in; clipboard is always copied first

[input]
active = "microphone"          # "microphone" or "system_output" (last-used kind)
microphone = "device-id"       # omit for server default
system_output = "sink-name"    # omit for default sink resolved at Start

[shortcuts]
toggle = "Ctrl+Alt+Space"
english = "Ctrl+Alt+E"
persian = "Ctrl+Alt+P"
```

Shortcut strings are preferred X11/portal triggers; on Wayland the portal's
returned trigger description is authoritative. `auto_paste` can also be changed
through D-Bus `SetAutoPaste(bool)`; secrets never go in config (future v1.1
providers use Secret Service via `oo7`). The daemon persists the last-used
language, input kind/device, and `auto_paste`; TUI drafts and file post-processing
defaults are seeded from the same config so changes apply consistently across
file, embedded TUI, attached TUI, and daemon/hotkey paths.

## Models and post-processing

Resolution order for model directories:

1. `MG_ASR_MODEL_DIR`
2. `$XDG_DATA_HOME/mg-asr/models/` (or `$HOME/.local/share/mg-asr/models/`)
3. `/usr/share/mg-asr/models`
4. `/usr/local/share/tinyasr/models`

Required files: `en-fa.tzf` (TinyASR model) and `silero_vad.onnx` (VAD). If no
complete directory exists, native sessions fail with a clear non-transcript
error (unless `--backend child` is used with a configured helper). Models are
never downloaded at runtime.

- **English punctuation** (`en-punctuation/`: `model.int8.onnx`, `bpe.vocab`,
  `manifest.toml`): runs fast, insert-only deterministic + ONNX punctuation on
  finalized English segments; failure retains normalized raw text and records a
  fallback reason.
- **Optional Persian punctuation** (`fa-punctuation/`: `model.onnx`,
  `tokenizer.json`, `labels.json`, `manifest.toml`, `config.json`): opt-in via
  `[postproc] persian_punctuation = true` (TUI `f` toggle) only when the pack and
  the isolated `mg-asr-fa-punct` worker are present. The worker starts lazily on
  the first punctuated Persian segment; asynchronous overlay never delays
  `Finished` or clipboard delivery, and a failed/slow worker leaves resulting
  text on the fast normalized layer. If the worker fails to start, times out,
  crashes, or breaks protocol, Persian punctuation fails closed until the daemon
  or TUI process restarts (fast normalized text remains). Active worker memory
  is roughly 0.6–0.75 GiB separate-process cost. The base package deliberately
  excludes the pack and
  worker; install `mg-asr-models-fa-punctuation` (or fetch into a user model
  directory and ensure the worker binary is locatable via installation beside
  `mg-asr`, `PATH`, or `MG_ASR_FA_PUNCT_WORKER`).
- Environment overrides for tests/development: `MG_ASR_EN_PUNCT_DIR`,
  `MG_ASR_FA_PUNCT_DIR`, `MG_ASR_FA_PUNCT_WORKER`, `MG_ASR_MODEL_DIR`.

## Global shortcuts

Preferred defaults: `Ctrl+Alt+Space` (toggle), `Ctrl+Alt+E` (English),
`Ctrl+Alt+P` (Persian). On Wayland the XDG GlobalShortcuts portal is used
(registering host app ID `org.mgasr.MgAsr` before portal calls, binding all three
actions in one `BindShortcuts`, using returned triggers). On X11 the daemon uses
root-window passive grabs. Shortcut dispatch never opens a TUI and never changes
settings during an active session.

If the portal/backend is unavailable, denied, or returns empty bindings, Doctor
reports `portal shortcuts unavailable; bind \`mg-asr toggle\` manually` plus
manual instructions. Bind these exact commands in your desktop's keyboard
settings:

```text
mg-asr toggle
mg-asr toggle --lang en
mg-asr toggle --lang fa
```

These CLI commands never open a TUI. See
[desktop-support.md](desktop-support.md) for auto-paste and audio details.

## Diagnostics (`doctor`)

`mg-asr doctor` prints structured JSON (also when `--json` is passed) from the
running daemon when reachable, otherwise a local standalone report. It never
loads models, touches portals interactively, or prints secrets/transcripts.

Key sections include the 14 required keys (`session_type`, `desktop`,
`dbus_running`, `shortcut_backend`, `shortcut_bindings`, `clipboard_backend`,
`paste_backend`, `audio_server`, `input_backend`, `model_dir`, `models`,
`postproc`, `capabilities`, `warnings`) plus:

- `daemon`: `running` and `standalone`/`running` status.
- `portal`: `available` and `headless`/`unavailable`/`activatable`/`running`/`timeout` status.
- `autostart` and `systemd`: installed unit/autostart detection and enabled state.
- `models`: availability plus per-file `asr_model_present`/`vad_model_present`.
- `postproc`: English/Persian pack availability, `persian_pack_present`,
  `persian_worker_available`, `persian_pack_available`, loaded flags, and lazy
  worker note (`persian_worker_lazy`).
- `shortcut_bindings`: per-action requested trigger, authoritative actual
  trigger (or null), and backend.
- `warnings`: actionable non-secret messages (missing display, desktop tools,
  models, packs/worker, auto-paste fallback, manual shortcut binding).

Health checks use bounded probes (audio server command timeout, portal D-Bus
status query on a short-lived bounded thread) so headless or SSH invocations
never hang.

## Exit codes and errors

- `0`: success (including second daemon on `NameTaken` and clean SIGTERM shutdown).
- `1`: runtime/command failure with a non-transcript error on stderr (`mg-asr: ...`).
- `2`: CLI usage/validation errors (clap), e.g. unsupported `--lang de`.

Error messages use fixed descriptions, error codes, and bounded non-transcript
diagnostics (never transcript prefixes/suffixes). External helper stderr/stdout
that might echo audio or text is omitted from surfaced errors.
