# mg-asr

`mg-asr` is a GPL-3.0-or-later, CPU-first desktop speech-recognition app for
Debian 13 built on TinyASR. It supports English and Persian from audio files,
microphones, and PipeWire/PulseAudio system-audio monitors, with a light TUI,
CLI controls, a resident per-user D-Bus daemon, global shortcuts, clipboard
delivery, and opt-in auto-paste.

## Validation status (honest gates)

This branch implements v1.0 (Phases 0–4). Per recorded controller waiver **R20**,
the four-session desktop matrix (GNOME 48 and KDE Plasma 6.3, each on X11 and
Wayland) is **NOT RUN / OPEN** and the real-hardware/Bluetooth checks and the
Phase 0 real-speech performance gate remain open. No desktop or performance gate
is claimed as passed; see [docs/desktop-support.md](docs/desktop-support.md) and
`bench/results/` for per-cell `NOT RUN` status and measured evidence. Phase 5
(optional local/cloud generative polish) is v1.1 and not part of this v1.0 tree.

## Features

- File transcription (`mg-asr file`) with text or versioned JSON output.
- Embedded TUI (`mg-asr tui --embedded`) or attached daemon TUI (`mg-asr` / `mg-asr tui`).
- Resident D-Bus daemon (`org.mgasr.MgAsr`) with JSON-over-D-Bus methods and events.
- Toggle-to-talk global shortcuts via the XDG GlobalShortcuts portal on Wayland and
  X11 passive grabs on X11. Shortcut commands never open a TUI.
- Clipboard delivery by default (`wl-copy`/`xclip`); opt-in auto-paste sends
  Ctrl+V to the focused window using the RemoteDesktop portal (Wayland) or
  `xdotool` (X11), and always keeps the clipboard copy as fallback.
- English deterministic normalization + fast insert-only punctuation; automatic
  deterministic Persian normalization + optional asynchronous neural punctuation
  pack.
- Immutable raw words are always preserved; post-processing layers are derived
  and can fail or be disabled without losing raw text.
- Privacy-first: no hidden transcript history; transcript text is never written
  to logs, notifications, config, or state. `--debug-transcripts` is opt-in and
  enables stderr logging only (never notifications, config, or state).

## Requirements

- Debian 13 target; Linux.
- Rust **1.89 or newer** (workspace `rust-version = "1.89"`; the pinned TinyASR
  revision uses AVX-512/target features stabilized in Rust 1.89, so Debian 13's
  packaged Rust 1.85 cannot build it). `rust-toolchain.toml` pins 1.89.0.
- Runtime helpers: `ffmpeg` for file decoding; `pactl` plus `pw-record`
  (`pipewire-bin`) or `parecord` (`pulseaudio-utils`) for capture/device
  inventory; `wl-clipboard` (`wl-copy`) or `xclip` for clipboard; `xdotool` for
  X11 auto-paste; `xdg-desktop-portal` plus the desktop backend for portal
  shortcuts/auto-paste. Missing helpers reduce capabilities rather than crash;
  `mg-asr doctor` reports them.
- Models are not committed to git; fetch/verify them for release builds (see
  [Models](#models)).

## Build

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo build --release --offline --locked
```

The workspace pins dependencies in `Cargo.lock` and builds offline from a warm
Cargo cache (or a vendored source tarball for packaging). See
`packaging/debian/README.source`.

Validation commands used by this repository:

```bash
cargo fmt --all -- --check
cargo clippy --offline --locked --workspace --all-targets -- -D warnings
dbus-run-session -- cargo test --offline --locked --workspace
```

Real-model, real-audio, and hardware checks are `#[ignore]` or documented manual
probes and are run explicitly.

## Install (Debian packages)

Release preparation downloads/verifies the TinyASR, Silero VAD, English
punctuation, and optional Persian punctuation assets with pinned SHA-256 checks.
Model binaries stay untracked in git.

```bash
bash tools/fetch-models.sh          # release preparation; verifies SHA-256
# or only verify an existing local checkout:
bash tools/fetch-models.sh --check
bash tools/verify-deb.sh            # builds both packages under target/deb/
sudo apt install ./target/deb/mg-asr_*.deb
# optional Persian punctuation pack + isolated worker, ~0.6–0.75 GiB extra RSS:
sudo apt install ./target/deb/mg-asr-models-fa-punctuation_*.deb
```

The base `mg-asr` package installs `/usr/bin/mg-asr`, the desktop entry
`/usr/share/applications/org.mgasr.MgAsr.desktop`, an XDG autostart entry, and a
systemd user unit (`/usr/lib/systemd/user/mg-asr.service`). No maintainer script
starts a daemon or prompts for consent. To run via systemd instead of XDG
autostart:

```bash
systemctl --user enable --now mg-asr.service
```

The optional package installs `/usr/bin/mg-asr-fa-punct` and the model pack under
`/usr/share/mg-asr/models/fa-punctuation/`. The clean-install disposable-VM
verification step is not run on this host and remains open under R20.

## Usage quick start

```bash
# Transcribe a file (text to stdout, raw words preserved in JSON mode)
mg-asr file recording.wav --lang en
mg-asr file recording.wav --lang fa --format json --output transcript.json

# Standalone TUI, or attached to the resident daemon over D-Bus
mg-asr tui --embedded
mg-asr daemon --hidden
mg-asr tui

# Keyboard/CLI control (never open a TUI)
mg-asr toggle
mg-asr toggle --lang en
mg-asr toggle --lang fa
mg-asr stop
mg-asr cancel
mg-asr status
mg-asr devices
mg-asr doctor
```

Transcript text leaves the app only through explicit destinations: `mg-asr file`
stdout/`--output`, TUI Save/Copy, clipboard delivery (the default for daemon and
hotkey sessions), explicit `mg-asr status --json`, and D-Bus snapshot/event
responses. Configuration, the Wayland restore token, and model files never
contain transcript text. There is no hidden history or transcript log.

## Keybindings

Global shortcuts (defaults; the portal returns authoritative triggers on Wayland):

| Action | Default trigger | Manual command |
|---|---|---|
| Toggle dictation | `Ctrl+Alt+Space` | `mg-asr toggle` |
| English session | `Ctrl+Alt+E` | `mg-asr toggle --lang en` |
| Persian session | `Ctrl+Alt+P` | `mg-asr toggle --lang fa` |

Toggle starts when idle and stops when listening; language shortcuts start that
language when idle and stop an active session when pressed again. Language,
input, and post-processing settings are locked while a session is active. If
global shortcuts are unavailable, bind the manual commands in desktop keyboard
settings; see [docs/desktop-support.md](docs/desktop-support.md).

TUI keys: `Ctrl+R` start/stop, `Tab` toggle Raw/Processed view, `Up`/`Down`/
`PageUp`/`PageDown`/`Home` scroll, `l` language, `i` input settings, `p`
post-processing on/off, `f` optional Persian punctuation, `s` Save, `c` Copy,
`b` Save+Copy, `r` Restart, `d` Discard, `q` quit/close overlay (in attached
mode `q` only detaches and leaves the daemon session running), `Ctrl+C` quit.
Inside the input overlay: `Up`/`Down` or `j`/`k` select, `Enter` choose, `u`
refresh inputs, `Esc`/`i` close. See [docs/usage.md](docs/usage.md).

## Models

Runtime model resolution order (exact global constraint):

1. `MG_ASR_MODEL_DIR` (if set and complete)
2. `$XDG_DATA_HOME/mg-asr/models/` (fallback `$HOME/.local/share/mg-asr/models/`)
3. `/usr/share/mg-asr/models`
4. `/usr/local/share/tinyasr/models`

Required ASR/VAD files: `en-fa.tzf` and `silero_vad.onnx`. The English punctuation
pack lives in `en-punctuation/` (`model.int8.onnx`, `bpe.vocab`, `manifest.toml`)
and ships with the base package. It runs automatically for English when present;
if missing/corrupt, normalized raw text is retained.

The optional Persian punctuation pack lives in `fa-punctuation/` (`model.onnx`,
`tokenizer.json`, `labels.json`, `manifest.toml`, `config.json`) and runs in the
isolated `mg-asr-fa-punct` worker binary because of conflicting static ONNX
Runtime symbols. It is **opt-in and default-off** (`postproc.persian_punctuation =
false`); the worker is spawned lazily on first punctuated Persian segment so a
disabled pack consumes no model memory. When active it costs roughly **0.6–0.75
GiB of separate-process memory** on top of the daemon. Install it only if needed
via `mg-asr-models-fa-punctuation`; uninstall that package (or remove a user
copy under `$XDG_DATA_HOME/mg-asr/models/fa-punctuation`) to remove it. No model
downloads happen at runtime.

## License

`mg-asr` is free software licensed under **GPL-3.0-or-later**. See `LICENSE` and
`NOTICE` for third-party components and attributions: TinyASR and its model
files (GPL-3.0-or-later), Silero VAD (MIT), sherpa-onnx/Edge-Punct-Casing and
Horizon-Labs Persian model (Apache-2.0); see `packaging/TINYASR-SOURCE` for
corresponding-source information. Acquired model files are distributed under
their upstream licenses and are never committed to git.

## Privacy

No transcript history is stored. Explicit transcript destinations are `mg-asr
file` stdout/`--output`, TUI Save/Copy, clipboard delivery, explicit `mg-asr
status --json`, and D-Bus snapshot/event responses. Configuration, the Wayland
restore token, and model files never contain transcript text; `docs/privacy.md`
documents exactly what is stored where, how to clear the clipboard and optional
pack, what the clipboard holds, and how `--debug-transcripts` works (stderr-only
logging, opt-in, never notifications/config/state). Panic output and error
messages are payload-free. See [docs/privacy.md](docs/privacy.md).

## Troubleshooting

- Run `mg-asr doctor` (JSON in both modes; `--json` is an explicit alias) to see
  portal, shortcuts, clipboard/paste, audio server, model, Persian worker,
  daemon, autostart/systemd, and warning status without secrets or transcripts.
- `portal shortcuts unavailable; bind \`mg-asr toggle\` manually`: bind
  `mg-asr toggle`, `mg-asr toggle --lang en`, and `mg-asr toggle --lang fa` in
  desktop keyboard settings, or use the CLI directly.
- Headless/SSH/no display: `mg-asr file` and `mg-asr doctor` still work; attach
  to an existing session bus for daemon commands, or use `mg-asr tui --embedded`.
- Missing model files: set `MG_ASR_MODEL_DIR` or install/fetch models into a
  standard location; run `tools/fetch-models.sh --check` in a release checkout.
- Missing audio tools: install `pipewire-bin`/`pulseaudio-utils` for `pactl` +
  `pw-record`/`parecord`; raw ALSA capture is never used.
- Missing clipboard/paste tools: install `wl-clipboard` or `xclip` (+ `xdotool`
  for X11 auto-paste); delivery falls back to clipboard and manual Ctrl+V.
- Auto-paste did not type: it sends Ctrl+V only to the currently focused window;
  the transcript remains on the clipboard. Wayland requires first-use
  RemoteDesktop portal consent and may re-prompt if the restore token is absent
  or invalid; see [docs/desktop-support.md](docs/desktop-support.md).
- Persian punctuation toggle says “pack not installed”: install
  `mg-asr-models-fa-punctuation` and ensure `mg-asr-fa-punct` is on `PATH` or
  `MG_ASR_FA_PUNCT_WORKER` points to it.
- Need transcript diagnostics? Pass global `--debug-transcripts`; transcript text
  is then printed to stderr only for that invocation (file, daemon, and TUI;
  detached `--ensure` daemon discards stdio, so run a foreground daemon to see
  its debug logs — never notifications, config, state, or files unless an
  explicit export action writes it).

See [docs/usage.md](docs/usage.md), [docs/desktop-support.md](docs/desktop-support.md),
and [docs/privacy.md](docs/privacy.md).
