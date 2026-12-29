# Bluetooth A2DP and Wired System-Audio Monitor Check (Task 4.1)

## Status on this host: manual hardware check NOT RUN

**Manual hardware session check was NOT RUN on this machine.** Phase 4 proceeds
under recorded controller waiver **R20** (hardware and desktop-matrix gates remain
open; this document does **not** claim a hardware or Phase 0 desktop gate pass).

### Observed host facts (recorded 2026-12-29)

- Host kernel / OS: `Linux mg1 6.12.121+deb13-amd64` (Debian 13).
- Session environment reported by `audio-probe.sh`:
  `XDG_CURRENT_DESKTOP=GNOME XDG_SESSION_TYPE=wayland WAYLAND_DISPLAY=wayland-0 DISPLAY=:0`.
- Audio server: PipeWire `1.4.2` and WirePlumber running, plus `pipewire-pulse`.
- Capture/inspection tools on `PATH`:
  - `pactl`: **MISSING** (`pulseaudio-utils` is not installed)
  - `parecord`: **MISSING** (`pulseaudio-utils` is not installed)
  - `pw-record`: present at `/usr/bin/pw-record`
  - `wpctl`: present at `/usr/bin/wpctl`
  - `bluetoothctl`: present at `/usr/bin/bluetoothctl` (no Bluetooth A2DP headset
    connected or tested)
- `wpctl status` sinks at probe time: **only `Dummy Output`**
  (`* 35. Dummy Output [vol: 1.00]`). No active wired-speaker sink or Bluetooth A2DP
  sink was present in the graph, so neither wired monitor audio nor A2DP behavior
  could be exercised end to end.

### `tools/probes/audio-probe.sh` execution result on this host

Command run:

```bash
bash tools/probes/audio-probe.sh -o /tmp/opencode/mg-asr-audio-probe-task41
```

Result (`exit_code=1`):

```text
tool pactl: MISSING (install 'pulseaudio-utils'; required for Pulse default sink/source and monitor list)
tool parecord: MISSING (install 'pulseaudio-utils'; preferred monitor capture tool)
tool pw-record: FOUND (/usr/bin/pw-record)
default_sink=<pactl-missing>
default_source=<pactl-missing>
monitor_sources=<pactl-missing>
recorder=pw-record
DIAGNOSTIC: 'pw-record' needs an explicit monitor --target when parecord/pactl monitor names are unavailable; refusing to record the default source (could be a microphone). Re-run with --target <monitor-source-node> or install 'pulseaudio-utils' (parecord).
RESULT: FAIL (no safe monitor target for pw-record)
```

Safety invariant observed: with `pactl` and `parecord` missing, `audio-probe.sh`
refused to guess a `pw-record` target and never fell back to recording the default
source (microphone).

A real `mg-asr` TUI system-audio session on wired speakers or a Bluetooth A2DP
headset was **not** run because the `pactl`/`parecord` tooling and non-dummy output
sinks / Bluetooth headset required for a valid hardware check were absent.
Automated verification on this host instead used fake `pactl` / `pw-record` /
`parecord` scripts (`crates/mg-asr-audio/tests/system_capture.rs`, plus the existing
`capture` and TUI suites) and covered sink inventory, exact monitor argv, default
sink resolution at Start, Pulse monitor fallback, `SourceLost` without reopen,
no-microphone fallback, and hostile sink names. Runtime mapping of `SourceLost` to
`SessionPhase::Error` without `Finished` is covered by
`crates/mg-asr-session/tests/runtime.rs::capture_source_loss_and_failed_transition_to_error_without_finished`.

---

## Procedure for a future desktop run (with real audio hardware)

Run on Debian 13 with PipeWire + WirePlumber (GNOME 48 or KDE Plasma 6.3, on both
Wayland and X11 for the release matrix), wired speakers/headphones, and — for the
Bluetooth section — an A2DP-capable Bluetooth headset.

### Invariants under test

1. System audio is captured only from a PipeWire sink monitor (one specific sink
   resolved at Start, or the Pulse default monitor alias for the default option).
   Raw ALSA (`arecord`, `hw:*`, `plughw:*`) is never used.
2. Capture requests 16 kHz mono `s16`/`s16le` and delivers 16 kHz mono `f32` chunks.
3. Selecting system output never captures a microphone or default source.
4. When a specific sink disappears (or the A2DP profile changes so the A2DP sink
   disappears), capture emits `SourceLost`; the session transitions to visible
   `Error`, keeps already-recognized raw text visible, never emits `Finished` for
   that session, and never reconnects or switches to another sink/microphone.
5. Monitor-only capture never switches a Bluetooth A2DP headset into HFP/HSP and
   never runs profile-switching commands (`pactl set-card-profile` etc.).

### 0. Preparation

Install Pulse compatibility tools (`pactl`, `parecord`) and build the binary:

```bash
sudo apt-get install -y pulseaudio-utils pipewire-bin
cargo build --offline --locked --release
export MG_ASR_BIN="$PWD/target/release/mg-asr"
```

Record baseline state (no transcript content is written to logs):

```bash
pactl info
pactl get-default-sink
pactl get-default-source
pactl list short sinks
pactl list short sources
pactl -f json list cards | jq -r '.[] | "\(.name) active=\(.active_profile)"'
"$MG_ASR_BIN" devices
```

Expected `mg-asr devices` observations:

- Microphones appear as `<name> — <label> (microphone...)`.
- Sinks appear as `<sink-name> — System audio — <description> (system output...)`;
  the default sink carries `, default`.
- No monitor source (`.monitor`) is listed as a microphone.
- No entry is labelled "all system audio" (or similar).

### 1. Probe script and backend sanity

```bash
bash tools/probes/audio-probe.sh
```

Expected: `RESULT: PASS` (default sink/source listed, monitor sources listed, and
at least 32,000 bytes of 16 kHz mono s16le captured from `@DEFAULT_MONITOR@` or
`<default-sink>.monitor`).

To verify the native PipeWire command `mg-asr` builds, play speech/music to the
default sink and run manually (replace `<SINK>` with a sink from `pactl list short sinks`):

```bash
timeout --signal=INT --kill-after=2s 3s pw-record --raw --format=s16 --rate=16000 --channels=1 \
  --target <SINK> \
  -P '{"stream.capture.sink":true,"node.dont-fallback":true,"node.dont-reconnect":true}' - \
  > /tmp/opencode/pw-monitor-test.s16le
ls -l /tmp/opencode/pw-monitor-test.s16le   # expect well over 32,000 bytes of non-silent PCM
```

Expected: file grows while audio plays on `<SINK>`; size reflects ~32,000 bytes/s
(allowing startup latency). Stop playback and confirm the recorded PCM becomes
quiet/silent (monitor hears sink output, not room microphone).

### 2. Wired output: specific sink and default system output in TUI

Run a standalone TUI session (keeps file/CLI independent of daemon state for this
probe, or run `mg-asr daemon` + `mg-asr tui` to also verify the D-Bus path):

```bash
"$MG_ASR_BIN" tui --embedded
```

Steps:

1. Press `i` to open the input settings overlay.
2. Verify the selector shows, in order:
   - `Default microphone (server default)`
   - specific microphones
   - `System audio (default output)`
   - specific sinks labelled `System audio — <description>` (default marked
     `(default)`).
3. Choose a specific wired sink (`System audio — ...`) with Enter.
   Expected: overlay closes; header line `Input:` shows the sink's
   `System audio — <description>` label; status line shows `Input: System audio — ...`.
4. Play spoken audio to that wired sink (for example `pw-play speech.wav`, or any
   PipeWire-routed media player playing speech). Press `Ctrl+R` to start.
   Expected:
   - Phase becomes `Listening`; recognized words from the *played audio* appear.
   - Speaking quietly into the room microphone (while the sink plays silence)
     produces **no** words — the microphone is not being captured.
   - `l`, `p`, `i` show a locked-settings hint while Listening.
5. Press `Ctrl+R` to stop. Expected: session reaches `Finished` normally and text
   stays visible; nothing is auto-typed (clipboard delivery only if explicitly
   configured in daemon mode).
6. Repeat with `System audio (default output)` (`SystemOutput { sink: None }`).
   Expected: header shows `System audio (default output)`; at Start `mg-asr` runs
   `pactl get-default-sink` and targets that resolved sink with `pw-record`
   (`--target <resolved>` and `-P` monitor flags), capturing monitor audio only.

### 3. Wired default-sink switch mid-session (no silent switch)

Setup: two output sinks exist (for example `wired-speakers` A and `usb-dac` B).
Set default sink to A:

```bash
pactl set-default-sink <SINK_A>
```

1. In TUI select `System audio (default output)`, start with `Ctrl+R`, and play
   continuous speech/music to A.
2. While Listening, switch the server default sink to B manually (GNOME Sound
   settings / KDE Audio Volume, or `pactl set-default-sink <SINK_B>` in another
   terminal — this is a user/system action, not `mg-asr`).
3. Expected while `mg-asr` continues Listening:
   - `mg-asr` does **not** reopen or migrate capture to sink B or to a microphone.
     On native PipeWire, `pw-record` stays bound to the resolved target `<SINK_A>`
     (`--target <SINK_A>` plus `node.dont-fallback=true` and
     `node.dont-reconnect=true`), so it keeps capturing A's monitor (or silence if
     A is idle), never B's audio by virtue of a default change.
   - Verify the running child argv (no transcript content in argv):

     ```bash
     pgrep -a pw-record
     ```

     Expected: a single `pw-record` process with `--target <SINK_A>` and `-P
     {"stream.capture.sink":true,"node.dont-fallback":true,"node.dont-reconnect":true}`.
     No second `pw-record` or `parecord` is spawned, and no `arecord` runs.
4. Stop with `Ctrl+R` and confirm normal `Finished`.

### 4. Wired sink removal mid-session (`SourceLost` -> Error, no Finished)

Setup: target a specific sink on a removable device (USB DAC, USB headset, or
HDMI/DisplayPort monitor output).

1. Select `System audio — <removable output>` in TUI and start with `Ctrl+R` while
   playing audio.
2. Physically unplug the USB device (or disable/remove the sink via hardware
   disconnect), or for a dry-run without physical unplug, find the `pw-record` PID
   and terminate it (`kill <pid>` — simulates the capture child exiting when its
   monitor node disappears).
3. Expected:
   - `pw-record` exits; `mg-asr` emits `SourceLost` and transitions to `Phase: Error`
     (red `Phase: Error` in header; `Error: audio source lost: ...` line under the
     status area; status line reports the error).
   - `Finished` is **not** emitted for the failed session (in daemon mode no
     clipboard/paste delivery for an unfinished `Finished` payload occurs; raw text
     recognized before the loss remains visible in the pane).
   - `pgrep -a pw-record` / `pgrep -a parecord` shows **no** replacement capture
     process after teardown: `mg-asr` never reopens or switches to another sink or
     default source.
4. Plug the device back in (if physically unplugged), press `d` (Discard) to return
   to Idle, reopen `i` (`u` refreshes the list if needed), and start a new session.
   Expected: fresh session starts cleanly on the reselected sink.

### 5. Bluetooth A2DP headset: monitor capture and no A2DP -> HFP switch

Setup: pair and connect a Bluetooth headset, ensure it is in A2DP sink mode:

```bash
bluetoothctl connect <BT_MAC>
pactl list short sinks | grep -i bluez
pactl -f json list cards | jq -r '.[] | select(.name|test("bluez")) | .active_profile'
```

Expected baseline: a sink such as `bluez_output.<...>.a2dp` (or `bluez_output.<...>.1`)
exists; the headset card `active_profile` starts with `a2dp` (for example
`a2dp-sink` or `a2dp_sink`, or contains `a2dp`).

Record `BEFORE_DEFAULT_SOURCE=$(pactl get-default-source)` and
`BEFORE_PROFILE=$(pactl -f json list cards | jq -r '.[] | select(.name|test("bluez")) | .active_profile')`.

1. In TUI select `System audio — <Bluetooth headset description>` (and in a second
   run select `System audio (default output)` with the BT headset as default sink).
2. Start with `Ctrl+R` while playing spoken audio/music to the headset.
3. While Listening and during normal `Finished` afterwards, check from another
   terminal:

   ```bash
   pactl -f json list cards | jq -r '.[] | select(.name|test("bluez")) | .active_profile'
   pactl get-default-source
   pgrep -a pw-record
   ```

Expected observations:

- System-audio monitor capture receives audio played to the headset (speech played
  through the headset is transcribed).
- `active_profile` stays **A2DP** (`== "$BEFORE_PROFILE"`) for the entire capture.
  It never flips to `headset-head-unit` / `headset_head_unit` / HFP / HSP. That is
  the core property of sink-monitor capture (`stream.capture.sink=true`) versus
  opening a Bluetooth microphone source.
- `mg-asr` never runs `pactl set-card-profile` or `bluetoothctl` commands (audit
  with `ps -ef | grep -E 'pactl|bluetoothctl'` while starting/stopping a session:
  only `get-default-sink`/`info`/`list` queries may appear, never `set-card-profile`).
- No new capture process targets `bluez_input.*` or any `.monitor`-less source.

### 6. Bluetooth sink removal / user-initiated A2DP -> HFP switch mid-session

1. With an active system-audio session on the Bluetooth A2DP sink, simulate a
   profile change or disconnect:
   - Disconnect the headset (`bluetoothctl disconnect <BT_MAC>` or power off the
     headset), **or**
   - Manually switch the card profile to HFP from desktop audio settings / `pactl
     set-card-profile <card> <hfp-profile>` (explicit user/test action — never
     performed by `mg-asr`).
2. Expected:
   - The A2DP sink node is removed by WirePlumber; `pw-record` exits and `mg-asr`
     emits `SourceLost`, transitioning the session to visible `Error` with no
     `Finished` event.
   - `mg-asr` does not switch to the headset's HFP microphone source, another sink,
     or default source, and does not issue any `set-card-profile` command to
     restore A2DP or switch profiles.
3. Reconnect the headset in A2DP, press `d` (Discard), refresh inputs with `i` then
   `u`, and start a fresh session. Expected: clean capture resumes on the newly
   selected sink.

### 7. Pulse / PipeWire-Pulse fallback checks

Force the Pulse fallback by hiding `pw-record` from `PATH` (for example run in an
environment with `pipewire-bin` not on `PATH` while `pactl` and `parecord` are on
`PATH`) or on a classic PulseAudio server, then repeat Sections 2–4.

Expected arguments:

- Specific sink `<S>`: `parecord --raw --device=<S>.monitor --rate=16000 --channels=1
  --format=s16le --client-name=mg-asr --stream-name=mg-asr` (no positional output
  filename; PCM goes to stdout).
- Default `System audio (default output)`: `--device=@DEFAULT_MONITOR@`.

**Known Pulse default-monitor semantics difference (record actual observation):**

`@DEFAULT_MONITOR@` is resolved by the Pulse/PipeWire-Pulse server when the stream
is connected. Unlike the native PipeWire path (which resolves the concrete default
sink name at Start and passes `node.dont-fallback=true,node.dont-reconnect=true`
with an explicit `--target`), `@DEFAULT_MONITOR@` behavior on a mid-session default
sink change depends on server implementation. Record below whether a Pulse
`@DEFAULT_MONITOR@` stream stays on the original monitor or follows a default-sink
change, and whether sink removal ends the stream (`SourceLost` -> `Error`).

### Results recording matrix (fill on real hardware)

| Target session | Output / headset | Check (monitor, default switch, removal, A2DP no-HFP) | Observed result | Pass/Fail | Date / commit / notes |
| --- | --- | --- | --- | --- | --- |
| GNOME 48 Wayland | Wired | | NOT RUN | — | |
| GNOME 48 Wayland | Bluetooth A2DP | | NOT RUN | — | |
| GNOME 48 X11 | Wired | | NOT RUN | — | |
| GNOME 48 X11 | Bluetooth A2DP | | NOT RUN | — | |
| KDE Plasma 6.3 Wayland | Wired | | NOT RUN | — | |
| KDE Plasma 6.3 Wayland | Bluetooth A2DP | | NOT RUN | — | |
| KDE Plasma 6.3 X11 | Wired | | NOT RUN | — | |
| KDE Plasma 6.3 X11 | Bluetooth A2DP | | NOT RUN | — | |
| Pulse fallback (`parecord`) | Specific sink / `@DEFAULT_MONITOR@` | | NOT RUN | — | Record `@DEFAULT_MONITOR@` switch behavior |
