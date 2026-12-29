# mg-asr Privacy

## Summary

- **No hidden transcript history.** Transcripts exist in memory only for the
  active/near-last session snapshot (and on screen in the TUI). They are not
  appended to state files, logs, databases, notifications, or config. Restarting
  or discarding replaces/clears the in-memory snapshot.
- **Explicit destinations only.** Transcript text leaves the process only when
  you explicitly export it (`mg-asr file` stdout or `--output PATH`, TUI Save /
  Copy), when clipboard delivery copies it (default delivery destination), or
  when an explicit API client requests the session snapshot JSON
  (`mg-asr status --json`, TUI over D-Bus, `GetSnapshot`).
- **No transcript in logs by default.** `--debug-transcripts` is opt-in, global
  (CLI/daemon/TUI), and writes transcript text to **stderr only**. Absent that
  flag, no transcript content reaches stdout/stderr logs, notifications, config,
  or state files. Human `mg-asr status` never prints transcript text.
- **Payload-free crashes and errors.** The binaries install a startup panic hook
  that prints only thread name and source location — never the panic payload
  (which could contain caught third-party transcript text). Error strings use
  fixed descriptions/error codes and bounded non-transcript diagnostics; they do
  not embed transcript prefixes/suffixes. Diagnostic redaction also strips
  transcript/secret fragments from external helper error details.
- **Notifications are fixed strings.** `mg-asr` notification titles/bodies are
  compile-time fixed strings selected only from state/outcome enums
  (`Listening (English)`, `Stopped`, `Copied — press Ctrl+V to paste`, `Pasted`,
  `Copy failed`, `Transcription failed`). Error details and transcripts are never
  accepted by notification builders.
- **No telemetry or runtime downloads.** The app does not phone home or download
  models at runtime. No provider/cloud code is included in v1.0.

## What is stored where

| Path | Contents | Privacy notes |
|---|---|---|
| `$XDG_CONFIG_HOME/mg-asr/config.toml` (default `~/.config/mg-asr/config.toml`) | Non-secret settings: language, push-to-talk, engine threads/beam/low_cpu, post-processing flags, delivery `auto_paste`, input device IDs, shortcut triggers, non-secret provider base URL/model placeholders | Never transcript text; never API keys or tokens. Unknown keys are ignored with key-path-only warnings (never values) and dropped on next save. |
| `$XDG_STATE_HOME/mg-asr/` (default `~/.local/state/mg-asr/`), mode `0700` | Wayland RemoteDesktop restore token: `remote-desktop.token`, mode `0600` | The token is a sensitive capability credential (not transcript text). It is atomically rotated, never logged, never in Doctor JSON, never in config, and redacted from `Debug`. No transcript history or session state is stored here. |
| `$XDG_DATA_HOME/mg-asr/models/` (default `~/.local/share/mg-asr/models/`) | Optional user-installed model packs (TinyASR/VAD, English/Persian punctuation) | Model binaries only; no transcript or user data. System models live in `/usr/share/mg-asr/models` and `/usr/local/share/tinyasr/models`; `MG_ASR_MODEL_DIR` can override. Models are never downloaded at runtime. |
| Clipboard | The most recently delivered/copied transcript text | The clipboard is a shared desktop destination readable by other applications (and clipboard managers may keep history). mg-asr always passes clipboard text on helper stdin, never argv, so it is not visible in process listings. Clear it as described below. |
| Explicit exports (`--output PATH`, TUI Save) | Transcript text in the user-chosen file | Only written on explicit export action; temp file cleanup happens on failure. Delete the file to remove the saved transcript. |
| In-memory daemon/TUI snapshot | Current or most recent session raw/processed text until discard/replacement/exit | Served over the per-user session D-Bus (`GetSnapshot`, `Event`, `status --json`) for clients. Never persisted. |

Secrets: API keys (v1.1 provider features) belong only in Secret Service via
`oo7` (service `mg-asr`, account `provider:<name>`), never in TOML, logs,
notifications, CLI arguments, or exported JSON. No cloud provider is active in
v1.0; optional provider wiring in the plan is strictly opt-in and future (v1.1),
with no implicit transcript upload. Runtime model downloads are never performed.

## `--debug-transcripts`

```bash
mg-asr --debug-transcripts file audio.wav --lang en --output out.txt
mg-asr --debug-transcripts daemon --hidden
mg-asr --debug-transcripts tui --embedded
mg-asr --debug-transcripts tui
```

When enabled, finalized transcript text is logged to stderr as
`mg-asr: debug-transcripts source=file|daemon|tui chars=N text=...` with control
characters, line/paragraph separators, and Unicode format/bidi controls escaped
to one line. It is never written to notifications, config, state, or stdout by
the debug logger. Without the flag (the default), debugging diagnostics contain
only state, latency, and error-code style messages.

For TUI runs, `tui` events are logged by the TUI process itself (including
attached TUI sessions, which receive finished events from the daemon). The
detached daemon started by `daemon --ensure`/autostart has its stdio discarded,
so even when the flag is forwarded its logs are not visible; run a foreground
`mg-asr --debug-transcripts daemon --hidden` in a terminal when you need to
observe daemon debug output.

## How to clear clipboard, pack, and token

**Clipboard** (default delivery destination):

```bash
# Wayland (wl-clipboard):
wl-copy --clear 2>/dev/null || printf '' | wl-copy

# X11 (xclip):
printf '' | xclip -selection clipboard -i
```

Also clear any desktop clipboard-manager history if your GNOME/KDE extensions
keep one. Remember auto-paste and clipboard deliveries use the focused window's
clipboard; clearing it removes the last transcript.

**Optional Persian punctuation pack** (default-off; ~0.6–0.75 GiB worker memory
when active):

```bash
# If installed as the optional Debian package:
sudo apt remove mg-asr-models-fa-punctuation

# If you placed a pack manually in user models:
rm -rf "${XDG_DATA_HOME:-$HOME/.local/share}/mg-asr/models/fa-punctuation"
```

Also ensure `[postproc] persian_punctuation = false` in config (the default).
The worker binary `mg-asr-fa-punct` is lazy and only runs during an explicitly
enabled Persian session; removing the package/model directory removes the pack.
If the worker fails to start, times out, crashes, or breaks its protocol,
Persian punctuation fails closed for the remainder of that daemon/TUI process
run while fast normalized text is retained; restart the daemon or TUI to retry.

**Wayland restore token** (revokes persisted auto-paste consent; next auto-paste
asks for consent again, up to one prompt per attempt):

```bash
rm -f "${XDG_STATE_HOME:-$HOME/.local/state}/mg-asr/remote-desktop.token"
```

Desktop portal permission state for `org.mgasr.MgAsr` is managed by the desktop
environment's portal settings as well.

**Config** (optional, contains no transcripts/secrets): remove
`${XDG_CONFIG_HOME:-$HOME/.config}/mg-asr/config.toml` to return to defaults.

## Data flow and trust boundaries

```text
audio/file PCM ──> ASR engine ──> immutable raw words/segments (in memory)
                                      │
                                      ├─ derived normalized/punctuated text (in memory)
                                      ├─ TUI / explicit export / clipboard delivery
                                      └─ JSON-over-D-Bus snapshot/events for local clients
```

- Raw words are the immutable source of truth; failed or disabled post-processing
  stages never discard them.
- D-Bus is the per-user session bus service `org.mgasr.MgAsr`; there is no
  network listener and no hidden transcript log.
- Export JSON contains `raw` and derived segments and is written only on explicit
  export; Doctor JSON never includes transcript text, API keys, or restore token
  values.
- Clipboard and auto-paste failures keep clipboard copy and surface fixed
  non-transcript statuses; helper stderr/stdout is never logged or included in
  errors.
- `mg-asr doctor` collects only explicit environment keys and bounded capability
  probes (no full environment dump, no transcript, no secrets).

See [desktop-support.md](desktop-support.md) for shortcut/auto-paste behavior and
open desktop validation gates, and [usage.md](usage.md) for commands and
configuration.
