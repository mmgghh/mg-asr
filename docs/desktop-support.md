# Desktop Support and Validation Status

## Gate status: open (honest record)

**The four-session desktop validation matrix is NOT RUN and remains OPEN under
recorded controller waiver R20.** **No Phase 0 desktop gate, Phase 4 release
gate, or hardware/Bluetooth check is claimed as passed.** The detailed
four-session probe matrix and blocker register live in
`bench/results/phase0-desktop-matrix.md`; hardware/Bluetooth procedures and
`NOT RUN` result records live in `tools/probes/bluetooth-audio-check.md`.

Authoritative targets (all release-blocking once gate evidence is produced):

| Target session | Shortcut probe (`toggle`, `toggle-en`, `toggle-fa`) | Auto-paste consent / Ctrl+V | Clipboard copy/read | System-audio monitor probe | Wired / Bluetooth hardware check | `systemd-run --user` env check |
|---|---|---|---|---|---|---|
| **GNOME 48 Wayland** | NOT RUN / OPEN (R20) | NOT RUN / OPEN (R20) | NOT RUN / OPEN (R20) | NOT RUN / OPEN (R20) | NOT RUN / OPEN (R20) | NOT RUN / OPEN (R20) |
| **GNOME 48 X11** | NOT RUN / OPEN (R20) | NOT RUN / OPEN (R20) | NOT RUN / OPEN (R20) | NOT RUN / OPEN (R20) | NOT RUN / OPEN (R20) | NOT RUN / OPEN (R20) |
| **KDE Plasma 6.3 Wayland** | NOT RUN / OPEN (R20) | NOT RUN / OPEN (R20) | NOT RUN / OPEN (R20) | NOT RUN / OPEN (R20) | NOT RUN / OPEN (R20) | NOT RUN / OPEN (R20) |
| **KDE Plasma 6.3 X11** | NOT RUN / OPEN (R20) | NOT RUN / OPEN (R20) | NOT RUN / OPEN (R20) | NOT RUN / OPEN (R20) | NOT RUN / OPEN (R20) | NOT RUN / OPEN (R20) |

`NOT RUN` means no pass/fail result exists; these cells are not passes. The
host used for implementation lacks an owned unlocked graphical session and KDE
packages, `pactl`/`parecord`, `xdotool`, and real audio hardware; the R20 waiver
allowed implementation to proceed but did not clear these gates. Recorded
automated evidence covers fake-helper tests only. The Phase 0 real-speech
performance gate is also open (`bench/results/phase0.md` records the candidate
`--low-cpu` English stop-to-final p95 of 446 ms > 300 ms on a 2-physical-core
SMT host; a true 4-core re-measure is still required).

## Shortcut behavior

- **Wayland:** XDG GlobalShortcuts portal (`org.freedesktop.portal.GlobalShortcuts`).
  Host app ID `org.mgasr.MgAsr` is registered before any portal proxy/session
  call. All three actions (`toggle`, `toggle-en`, `toggle-fa`) are bound together
  in exactly one `BindShortcuts` call after `ListShortcuts`; the portal-returned
  trigger descriptions are authoritative and preserved verbatim in Doctor binding
  reports. `ConfigureShortcuts` v2 is not required. Portal/backend unavailability,
  denial, empty bindings, or lost sessions report unavailable with manual
  instructions (no prompt loop). Wayland never uses XWayland grabs.
- **X11:** `x11rb` root-window passive grabs for configured triggers
  (`[shortcuts] toggle/english/persian`, defaults `Ctrl+Alt+Space`,
  `Ctrl+Alt+E`, `Ctrl+Alt+P`).
- **Command semantics:** `toggle` starts when idle and stops when listening.
  Language-specific shortcuts start that language when idle and stop an active
  session when pressed again. Settings (language, input, post-processing) are
  locked while a session is active. Shortcut dispatch never opens a TUI.
- **Push-to-talk:** toggle is the default. `general.push_to_talk` is honored only
  where the backend supplies release events; otherwise Doctor warns and toggle
  shortcuts are used. Language shortcuts remain toggle-style.

### Manual fallback (always available)

Bind these exact commands in desktop keyboard settings (GNOME Settings →
Keyboard → Custom Shortcuts, or KDE System Settings → Shortcuts → Custom):

```text
mg-asr toggle
mg-asr toggle --lang en
mg-asr toggle --lang fa
```

Additional CLI controls (never open a TUI):

```bash
mg-asr toggle          # start/stop using persisted last-used language
mg-asr toggle --lang en
mg-asr toggle --lang fa
mg-asr stop            # finalize and deliver
mg-asr cancel          # discard session
mg-asr status          # concise human status, no transcript text
```

When shortcuts are unavailable, `mg-asr doctor` warns:
`portal shortcuts unavailable; bind \`mg-asr toggle\` manually`. Manual fallback
is a dependable fallback but is not a substitute for the open four-session portal
gate cells above.

## Clipboard and auto-paste caveats

- **Default delivery is clipboard-only** (`[delivery] auto_paste = false`).
  Clipboard text is passed to `wl-copy` (Wayland) or `xclip` (X11) on **stdin**,
  never argv. Helper stderr/stdout that might echo text is never surfaced.
- **Auto-paste is opt-in on all targets** (`[delivery] auto_paste = true` or
  D-Bus `SetAutoPaste(true)`). It copies to the clipboard first and then sends
  **Ctrl+V to the currently focused window** (there is no focused-application
  detection or selection). Live typing into other applications is out of scope.
- **Failure keeps the clipboard copy.** If paste fails, is denied, times out, or
  is unavailable, `Copied — press Ctrl+V to paste` is shown and the user pastes
  manually. `CopyLast`/TUI `c` always copies only and never auto-pastes.
- **Wayland auto-paste** uses a keyboard-only RemoteDesktop portal session
  (`DeviceType::Keyboard` only) with first-use consent. A restore token enables
  repeat use; it is stored at
  `$XDG_STATE_HOME/mg-asr/remote-desktop.token` mode `0600` in a `0700`
  directory, atomically rotated, treated as a sensitive credential, never logged,
  serialized to Doctor, or formatted in `Debug`. If the token is missing,
  corrupt, rejected, or not re-issued, at most one fresh consent flow is attempted
  and the app falls back to clipboard with manual Ctrl+V (never an infinite
  prompt loop). GNOME 48 and KDE Plasma 6.3 both require real-session validation
  (open cells above); KDE/KDE-bug token persistence risks are recorded as
  unverified caveats in `bench/results/phase0-desktop-matrix.md`.
- **X11 auto-paste** requires `xclip` (clipboard) and `xdotool` (Ctrl+V to the
  focused window); the clipboard owner must remain alive long enough for the
  paste. If either helper is missing, Doctor reports the backend unavailable and
  delivery stays on clipboard.
- **Wayland clipboard read-back** differs from X11: `wl-copy` may fork a
  background owner after exiting 0; successful owners are deliberately never
  killed because they serve the selection.
- **Unsupported paths:** `ydotool`/`uinput` and `wtype` are never used; neither is
  a supported stock GNOME/KDE Wayland path. Only the portal and clipboard
  fallback exist.
- **Headless/SSH daemons:** a daemon started without `WAYLAND_DISPLAY`/`DISPLAY`
  still serves D-Bus and `doctor`, reports missing desktop capabilities, and
  leaves file/CLI workflows usable. It does not panic, hang, or touch portals.

## Audio monitor semantics

- Inputs are either a microphone or system audio from a PipeWire/Pulse sink
  monitor. Capture requests 16 kHz mono `s16le` from the audio server and
  converts to engine 16 kHz mono `f32`; raw ALSA (`arecord`, `hw:*`, `plughw:*`)
  is never used.
- **System audio is one specific sink** chosen in input settings (or the default
  sink resolved at Start when `System audio (default output)` is chosen), never
  “all system audio”.
- Native PipeWire capture uses `pw-record --raw --format=s16 --rate=16000
  --channels=1 --target <sink> -P
  '{"stream.capture.sink":true,"node.dont-fallback":true,"node.dont-reconnect":true}' -`.
  Pulse/PipeWire-Pulse fallback uses `parecord ... --device=<sink>.monitor` or
  `--device=@DEFAULT_MONITOR@` only for the default-output option. Known
  `@DEFAULT_MONITOR@` default-switch behavior depends on the server and is an
  open hardware-check item.
- **Device loss:** if the selected microphone or sink disappears, or its capture
  child exits (unplug, Bluetooth profile change, monitor node removed), the
  session transitions to visible `Error`, keeps already-recognized raw text, and
  never emits `Finished`/delivery for that failed session. The app never
  reconnects or silently switches to another device/microphone/default source;
  discard (`d`) and start a fresh session after restoring the device.
- **Bluetooth A2DP note:** choosing a Bluetooth A2DP sink as system audio captures
  its sink monitor and does **not** switch the headset into HFP/HSP; no
  profile-switching commands (`pactl set-card-profile`, etc.) are ever run. If
  the A2DP sink disappears or the user/profile switches the headset to HFP, the
  session ends with `SourceLost` → visible `Error` (no silent microphone
  fallback). The real Bluetooth hardware check is **NOT RUN** under R20; see
  `tools/probes/bluetooth-audio-check.md`.

## Diagnostics and expected desktop tool gaps

Run `mg-asr doctor` (see [usage.md](usage.md)) to inspect portal availability,
shortcut bindings, clipboard/paste backends, audio server/input backend,
model/pack/worker presence, daemon status, autostart/systemd state, and warnings.
If the optional Persian worker fails or times out, Persian punctuation fails
closed for that daemon/TUI run until the process restarts (normalized text is
retained); see [privacy.md](privacy.md).
Recommended Debian packages:

```bash
sudo apt install ffmpeg pipewire-bin pulseaudio-utils wl-clipboard xclip xdotool xdg-desktop-portal
# optional Persian punctuation pack/worker:
sudo apt install ./target/deb/mg-asr-models-fa-punctuation_*.deb
```

Any missing recommended helper reduces capability and is reported by Doctor
rather than hidden. No maintainer script enables services or prompts for portal
consent; autostart/systemd state is detected from installed files.
