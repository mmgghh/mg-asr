# Phase 0 Four-Session Desktop Capability Matrix (Task 0.3)

**Gate status (2026-12-29): BLOCKED — 0 of 4 target sessions run; all 4 cells NOT RUN / BLOCKED.**
**Phase 0 exit gate is NOT satisfied.** Per the implementation plan's Phase 0 exit gate
("desktop probes have pass/fail evidence for GNOME/KDE on X11 and Wayland … No product
behavior is claimed until these records exist"), Global Constraints ("Phase 0 failures on
any of the four desktop targets block the dependent phase; record evidence in the matrix
rather than silently substituting a weaker behavior"), and the Phase 4 release gate ("no
unresolved blocker remains in the Phase 0 matrix"), no desktop capability is claimed from
this document.

- Branch: `tinyasr-desktop-plan`; base commit before Task 0.3: `a27f6e6` (probes, desktop entry,
  script, and matrix committed in Task 0.3 on this branch).
- Host matrix prepared date: `2026-12-29` (timezone `+03:30`, Asia/Tehran host).
- Matrix rule: `NOT RUN / BLOCKED` below means **no portal pass/fail result exists**. These
  cells are NOT "portal failed" and NOT "portal passed". Every row remains a release-blocking
  open gate item until measured commands below are executed **inside the active target
  graphical session** by a human operator and their real outputs replace the `NOT RUN` values.

## Gate rules (Task 0.3 Steps 2–3 and Global Constraints)

1. Each of the four targets — **GNOME Wayland, GNOME X11, KDE Wayland, KDE X11** — must show:
   - a working primary binding (`toggle` returned by GlobalShortcuts with a non-empty actual
     `trigger_description` and an observed `Activated` signal),
   - the first-time consent path working,
   - clipboard copy/read working (`wl-copy`/`wl-paste` on Wayland, `xclip` on X11),
   - system-audio monitor capture working via the audio server (`audio-probe.sh`, never raw
     ALSA), and
   - the `systemd-run --user` transient unit check confirming `WAYLAND_DISPLAY` and
     `XDG_CURRENT_DESKTOP` availability (or a recorded defect with exact observed environment).
2. Otherwise the matrix MUST retain a **blocking defect with owner and reproduction** for each
   failing or unrun cell. A blocker in this matrix blocks Phase 0 exit-gate sign-off and the
   Phase 4 release gate.
3. Manual command shortcuts (`mg-asr toggle`, `mg-asr toggle --lang en|fa`) and the manual
   `Ctrl+V` clipboard paste are the **always-available fallback**, recorded for reference,
   **never a substitute for portal support**.
4. A Wayland restore token that cannot persist (or is not re-issued by the backend) **still
   passes** `paste_probe` if keyboard-only consent and Ctrl+V injection succeed, **provided**
   the matrix documents the exact re-consent behavior (how many prompts on restart and on
   reboot, which `status`/`token_error` were seen) and keeps the copy-only fallback. Never loop
   prompts: `paste_probe` issues at most one `Start` per invocation and `shortcut_probe` issues
   at most one `BindShortcuts` per session.
5. Wayland pipeline order is fixed in both probes: `ashpd::register_host_app("org.mgasr.MgAsr")`
   runs **before** any portal proxy or portal method call on ashpd's shared connection. Portal
   triggers returned by `ListShortcuts` / `BindShortcuts` are authoritative — requested
   preferred triggers (`CTRL+ALT+SPACE`, `CTRL+ALT+E`, `CTRL+ALT+P`) are hints only.
6. Privacy/evidence hygiene: never record real transcript text, API keys, or restore token
   strings in this matrix or in committed files. All clipboard tests use the fixed non-secret
   marker `mg-asr-paste-probe-OK`. Keep audio capture files outside the repository (never commit
   audio binaries or tokens). Record failed measurements as failures — never replace with estimates.

---

## 1. Current environment facts on this host (measured 2026-12-29, NOT target probe evidence)

Measured with `uname -a`, `cat /etc/os-release`, `dpkg-query -W …`, `loginctl list-sessions`,
`loginctl show-session 3`, `ps -ef`, `command -v …`, `wpctl status`, `tty`, and direct environment
inspection from this repository's agent shell on `2026-12-29` (between `01:35:29+03:30` and
`01:47:00+03:30`):

| Fact | Observed value / command output summary |
|---|---|
| OS / kernel | Debian GNU/Linux 13 (trixie), `DEBIAN_VERSION_FULL=13.8`; `Linux mg1 6.12.121+deb13-amd64 #1 SMP PREEMPT_DYNAMIC Debian 6.12.121-1 (2026-12-06) x86_64` |
| Agent process session context | `tty` → `not a tty` (no controlling terminal); `loginctl` session lookup for `self` → `Failed to get path for session 'self': Caller does not belong to any known session.` `XDG_SESSION_ID` unset. The agent is **outside** any logind graphical session. |
| Ambient shell env (inherited from harness, not an owned session) | `XDG_CURRENT_DESKTOP=GNOME`, `XDG_SESSION_TYPE=wayland`, `WAYLAND_DISPLAY=wayland-0`, `DISPLAY=:0`, `DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus`, `XDG_RUNTIME_DIR=/run/user/1000`. Controller ruling R6 records the host constraint as a `tty` context without desktop session ownership. |
| Existing logind sessions (`loginctl list-sessions`) | Session `1` (`uid=1000`, `CLASS=manager`, `TTY=-`, leader `967`, systemd user manager); session `3` (`seat0`, `TTY=tty2`, `TYPE=wayland`, `CLASS=user`, `Service=gdm-password`, leader `2147`, started `2026-12-25 13:10:13 +0330`, `Active=yes`, `IdleHint=yes`, **`LockedHint=yes`** — locked, idle). No Xorg session running (`Xorg` absent from `ps`; only rootless `/usr/bin/Xwayland :0 -rootless` child of `gnome-shell`). |
| GNOME packages / session files | `gnome-shell 48.7-0+deb13u2`, `gnome-session-bin 48.0-1+deb13u1`. `/usr/share/wayland-sessions/gnome.desktop`, `gnome-wayland.desktop`, `/usr/share/xsessions/gnome-xorg.desktop`, `gnome.desktop` exist. Only GNOME Wayland is currently running (locked). |
| KDE Plasma packages / binaries | **KDE Plasma NOT installed**: `dpkg-query` reports `plasma-desktop`, `kwin-wayland`, `xdg-desktop-portal-kde` `not-installed`; `command -v plasmashell`, `kwin_wayland` → `MISSING`. Neither KDE Wayland nor KDE X11 session can run on this host as-is. |
| Portal packages and backends | `xdg-desktop-portal 1.20.3+ds-1`, `xdg-desktop-portal-gnome 48.0-2` (`/usr/share/xdg-desktop-portal/portals/gnome.portal` lists `org.freedesktop.impl.portal.GlobalShortcuts` and `org.freedesktop.impl.portal.RemoteDesktop` for `UseIn=gnome`), `xdg-desktop-portal-gtk 1.15.3-1` (`gtk.portal` does **not** list `GlobalShortcuts` or `RemoteDesktop`; it lacks `RemoteDesktop` — relevant if `XDG_CURRENT_DESKTOP` routes to `gtk` backend). `xdg-desktop-portal-kde` not installed. Processes `xdg-desktop-portal` (pid 2708) and `-gnome` (pid 2861), `-gtk` (pid 3032) belong to the pre-existing user session. |
| Audio stack and tools | `pipewire 1.4.2-1`, `pipewire-pulse 1.4.2-1` installed and running (`/usr/bin/pipewire`, `pipewire-pulse`); WirePlumber running (`wpctl` present). **`pulseaudio-utils` NOT installed** (`unknown ok not-installed`): `pactl` and `parecord` are **MISSING**. `/usr/bin/pw-record` present. Read-only `wpctl status` reports default sink `35. Dummy Output` (`auto_null`) and default source `55. Built-in Audio Analog Stereo` (system monitor source listing via `pactl` unavailable). **No audio was captured from the host's real devices during Task 0.3.** |
| Clipboard / paste tools | `wl-copy` and `wl-paste` present (`wl-clipboard 2.2.1-2`), `xclip` present (`xclip 0.13-4`). `xdotool` **MISSING** (`xdotool` package not installed). Scratch GUI editor `/usr/bin/gnome-text-editor` present; `gedit`, `kate`, `mousepad` missing. |
| mg-asr desktop identity artifacts | `packaging/desktop/org.mgasr.MgAsr.desktop` exists in repo with `Name=mg-asr`, `Exec=/usr/bin/mg-asr tui`, `Terminal=true`, `StartupWMClass=mg-asr`; `desktop-file-validate` exits `0` with zero output. `/usr/bin/mg-asr` not installed yet (expected in Phase 0). Per R6 and AGENTS, the development `.desktop` was **NOT** installed into `~/.local/share/applications`: `ls ~/.local/share/applications/org.mgasr.MgAsr.desktop` → `No such file or directory` (verified after all smokes). `$HOME/.local/state/mg-asr` also does not exist. |

### Why all four rows are NOT RUN here (R6 summary)

- **GNOME Wayland:** a GNOME 48 Wayland session exists on `tty2`, but it is `LockedHint=yes`,
  `IdleHint=yes`, owned by a different logind session, and this agent process belongs to no
  logind session and has no controlling terminal (`tty`). Probing against that ambient
  bus/portal connection would (a) not test the agent's session context, (b) pop/queue consent
  dialogs on a locked unattended screen, (c) mutate portal permission state for
  `org.mgasr.MgAsr` without operator observation of prompt counts or activation, and (d)
  violate R6's explicit instruction not to fabricate or claim four-session pass/fail evidence.
- **GNOME X11:** GNOME on Xorg is offered by GDM (`gnome-xorg.desktop`) but **no Xorg session is
  running** on this host; logging into a new display-manager session requires local operator
  action and switching VT/session.
- **KDE Wayland and KDE X11:** KDE Plasma 6.3 and `xdg-desktop-portal-kde` are **not installed**
  on this host (`plasmashell`, `kwin_wayland`, `plasma-desktop`, `kwin-wayland` all absent).
- **Cross-cutting tool gaps for full Step 2 commands:** `pactl` and `parecord` (`pulseaudio-utils`)
  and `xdotool` are missing on this host.

---

## 2. Four-session capability matrix (one row per target)

Legend: `NOT RUN` = not executed in a target session; every cell is a release-blocking gate item.

| Target session | Overall gate | `shortcut_probe` (`toggle`, `toggle-en`, `toggle-fa`) | Primary actual trigger string(s) | Shortcut prompt count | `paste_probe` (keyboard-only, `persist_mode=2`, Ctrl+V) | Paste prompt count (first use / restore) | Restore token persistence (restart / reboot) | Clipboard copy/read | `audio-probe.sh` | `systemd-run --user` env check | Blocking defect |
|---|---|---|---|---|---|---|---|---|---|---|---|
| **GNOME Wayland** (`GNOME`, `wayland`, GNOME 48) | **NOT RUN / BLOCKED** | NOT RUN / BLOCKED (no pass/fail) | `<not measured>` | `<not measured>` | NOT RUN / BLOCKED | `<not measured>` | `<not measured>` | NOT RUN / BLOCKED | NOT RUN / BLOCKED | NOT RUN / BLOCKED | `B-0.3-GNOME-WL` |
| **GNOME X11** (`GNOME`, `x11`, GNOME 48 on Xorg) | **NOT RUN / BLOCKED** | NOT RUN / BLOCKED (no pass/fail) | `<not measured>` | `<not measured>` | NOT RUN / BLOCKED | `<not measured>` | `<not measured>` | NOT RUN / BLOCKED | NOT RUN / BLOCKED | NOT RUN / BLOCKED | `B-0.3-GNOME-X11` |
| **KDE Wayland** (`KDE`, `wayland`, Plasma 6.3) | **NOT RUN / BLOCKED** | NOT RUN / BLOCKED (no pass/fail) | `<not measured>` | `<not measured>` | NOT RUN / BLOCKED | `<not measured>` | `<not measured>` | NOT RUN / BLOCKED | NOT RUN / BLOCKED | NOT RUN / BLOCKED | `B-0.3-KDE-WL` |
| **KDE X11** (`KDE`, `x11`, Plasma 6.3) | **NOT RUN / BLOCKED** | NOT RUN / BLOCKED (no pass/fail) | `<not measured>` | `<not measured>` | NOT RUN / BLOCKED | `<not measured>` | `<not measured>` | NOT RUN / BLOCKED | NOT RUN / BLOCKED | NOT RUN / BLOCKED | `B-0.3-KDE-X11` |

### Per-target evidence records (fill every field on target runs; all currently NOT RUN)

Each record lists the required Step 2 evidence fields verbatim. Replace `NOT RUN` / `<not measured>`
only from real runs on that exact target session (never copy values between Wayland/X11 or GNOME/KDE).

#### 2.1 GNOME Wayland (GNOME 48, `XDG_SESSION_TYPE=wayland`, `XDG_CURRENT_DESKTOP=GNOME`)

| Field | Value |
|---|---|
| Command(s) | `NOT RUN` — runbook in §4.1 (common commands in §4.0 with Wayland clipboard commands) |
| Date | `<not measured>` (record `date -Iseconds` on target run date) |
| Pass/fail | `NOT RUN` — overall **BLOCKED**; shortcut_probe `<not run>`; paste_probe `<not run>`; clipboard `<not run>`; audio `<not run>`; systemd env `<not run>` |
| Actual trigger strings | `toggle=<not measured>`, `toggle-en=<not measured>`, `toggle-fa=<not measured>` (from `shortcut_probe` JSON `actual_triggers`, not requested hints) |
| Prompt count | shortcuts: `<not measured>`; paste first use (`--no-restore`): `<not measured>`; paste restore run: `<not measured>`; post-reboot restore: `<not measured>` |
| Token persistence across daemon restart and reboot | Process-restart (probe/daemon restart) persistence: `<not measured>`; across OS reboot persistence: `<not measured>`; re-consent behavior / copy-only fallback if non-persistent: `<not measured>`; `0600` file / `0700` dir mode check: `<not measured>` |
| `systemd-run --user` doctor-equivalent env result | `WAYLAND_DISPLAY=<not measured>`, `XDG_CURRENT_DESKTOP=<not measured>`, `DISPLAY=<not measured>`, `XDG_SESSION_TYPE=<not measured>` |
| Manual fallback (reference only, NOT a substitute) | `mg-asr toggle` — `<not measured>` (cannot substitute for portal support) |
| Blocking defect / owner | `B-0.3-GNOME-WL` — owner: mg-asr desktop maintainer + human operator on GNOME Wayland session |

#### 2.2 GNOME X11 (GNOME 48 on Xorg, `XDG_SESSION_TYPE=x11`, `XDG_CURRENT_DESKTOP=GNOME`)

| Field | Value |
|---|---|
| Command(s) | `NOT RUN` — runbook in §4.2 (common commands in §4.0 with X11 `xclip` clipboard commands) |
| Date | `<not measured>` (record `date -Iseconds` on target run date) |
| Pass/fail | `NOT RUN` — overall **BLOCKED**; shortcut_probe `<not run>`; paste_probe `<not run>`; clipboard `<not run>`; audio `<not run>`; systemd env `<not run>` |
| Actual trigger strings | `toggle=<not measured>`, `toggle-en=<not measured>`, `toggle-fa=<not measured>` |
| Prompt count | shortcuts: `<not measured>`; paste first use: `<not measured>`; paste restore: `<not measured>`; post-reboot restore: `<not measured>` |
| Token persistence across daemon restart and reboot | Process-restart persistence: `<not measured>`; across OS reboot: `<not measured>`; re-consent / copy-only fallback: `<not measured>`; `0600`/`0700` mode check: `<not measured>` |
| `systemd-run --user` doctor-equivalent env result | `WAYLAND_DISPLAY=<not measured (expected unset on X11)>`, `XDG_CURRENT_DESKTOP=<not measured (expected GNOME)>`, `DISPLAY=<not measured>`, `XDG_SESSION_TYPE=<not measured>` |
| Manual fallback (reference only, NOT a substitute) | `mg-asr toggle` — `<not measured>`; X11 native grab backend (`x11rb` root grabs, Task 3.3) and `xclip`+`xdotool` X11 paste (Task 2.4) are separate non-portal X11 paths, not substitutes for cells marked blocked |
| Blocking defect / owner | `B-0.3-GNOME-X11` — owner: mg-asr desktop maintainer + human operator on GNOME X11 session |

#### 2.3 KDE Wayland (KDE Plasma 6.3, `XDG_SESSION_TYPE=wayland`, `XDG_CURRENT_DESKTOP=KDE`)

| Field | Value |
|---|---|
| Command(s) | `NOT RUN` — runbook in §4.3 (common commands in §4.0 with Wayland clipboard commands) |
| Date | `<not measured>` (record `date -Iseconds` on target run date) |
| Pass/fail | `NOT RUN` — overall **BLOCKED**; shortcut_probe `<not run>`; paste_probe `<not run>`; clipboard `<not run>`; audio `<not run>`; systemd env `<not run>` |
| Actual trigger strings | `toggle=<not measured>`, `toggle-en=<not measured>`, `toggle-fa=<not measured>` |
| Prompt count | shortcuts: `<not measured>`; paste first use: `<not measured>`; paste restore: `<not measured>`; post-reboot restore: `<not measured>` |
| Token persistence across daemon restart and reboot | Process-restart persistence: `<not measured>`; across OS reboot: `<not measured>`; re-consent / copy-only fallback: `<not measured>` (note research-note risks to verify on real Plasma 6.3: KDE bugs 480235 and 517454 describe token non-persistence across reboot or issuance when persistence unchecked — background risks, NOT measured here); `0600`/`0700` mode check: `<not measured>` |
| `systemd-run --user` doctor-equivalent env result | `WAYLAND_DISPLAY=<not measured>`, `XDG_CURRENT_DESKTOP=<not measured (expected KDE)>`, `DISPLAY=<not measured>`, `XDG_SESSION_TYPE=<not measured>` |
| Manual fallback (reference only, NOT a substitute) | `mg-asr toggle` — `<not measured>`; KDE GlobalShortcuts `ConfigureShortcuts` v2 must NOT be required (runtime `version` check only; Trixie Plasma 6.3 backend may predate v2) |
| Blocking defect / owner | `B-0.3-KDE-WL` — owner: mg-asr desktop maintainer + human operator on Plasma 6.3 Wayland session |

#### 2.4 KDE X11 (KDE Plasma 6.3, `XDG_SESSION_TYPE=x11`, `XDG_CURRENT_DESKTOP=KDE`)

| Field | Value |
|---|---|
| Command(s) | `NOT RUN` — runbook in §4.4 (common commands in §4.0 with X11 `xclip` clipboard commands) |
| Date | `<not measured>` (record `date -Iseconds` on target run date) |
| Pass/fail | `NOT RUN` — overall **BLOCKED**; shortcut_probe `<not run>`; paste_probe `<not run>`; clipboard `<not run>`; audio `<not run>`; systemd env `<not run>` |
| Actual trigger strings | `toggle=<not measured>`, `toggle-en=<not measured>`, `toggle-fa=<not measured>` |
| Prompt count | shortcuts: `<not measured>`; paste first use: `<not measured>`; paste restore: `<not measured>`; post-reboot restore: `<not measured>` |
| Token persistence across daemon restart and reboot | Process-restart persistence: `<not measured>`; across OS reboot: `<not measured>`; re-consent / copy-only fallback: `<not measured>`; `0600`/`0700` mode check: `<not measured>` |
| `systemd-run --user` doctor-equivalent env result | `WAYLAND_DISPLAY=<not measured (expected unset on X11)>`, `XDG_CURRENT_DESKTOP=<not measured (expected KDE)>`, `DISPLAY=<not measured>`, `XDG_SESSION_TYPE=<not measured>` |
| Manual fallback (reference only, NOT a substitute) | `mg-asr toggle` — `<not measured>`; X11 `x11rb` grabs and `xclip`+`xdotool` paths are separate non-portal X11 paths, never substitutes for blocked matrix cells |
| Blocking defect / owner | `B-0.3-KDE-X11` — owner: mg-asr desktop maintainer + human operator on Plasma 6.3 X11 session |

---

## 3. Blocking defects register (open — release-blocking)

Severity for every row: **P0 release-blocking** (Phase 0 exit gate unmet until resolved with measured evidence).

| ID | Target / cells affected | Current status | Blocking reason on this host | Owner | Reproduction / closure steps | Closure criteria |
|---|---|---|---|---|---|---|
| `B-0.3-GNOME-WL` | GNOME Wayland (all Step 2 cells) | OPEN (`NOT RUN`) | Agent runs outside any logind session (`tty: not a tty`, `Caller does not belong to any known session`); only GNOME session present is locked (`LockedHint=yes`) on `tty2`; R6 forbids running/installing here; `pactl`/`parecord` (`pulseaudio-utils`) missing on host. | mg-asr desktop maintainer (code/runbook owner) + human desktop QA operator on target GNOME Wayland session | Run §4.0 + §4.1 inside an **unlocked, active GNOME 48 Wayland** terminal session (install `pulseaudio-utils` on target if needed; desktop file installed per §4.0) | All GNOME Wayland cells measured PASS with primary `toggle` trigger + `Activated` + first-use consent + clipboard copy/read + 1s monitor audio + systemd user env vars, OR each failed cell updated to measured `FAIL` with exact defect, command, date, log, owner, and reproduction. Fallback `mg-asr toggle` documented separately. |
| `B-0.3-GNOME-X11` | GNOME X11 (all Step 2 cells) | OPEN (`NOT RUN`) | No GNOME Xorg session running (`Xorg` absent; only GNOME Wayland on `tty2`); agent outside any logind session; `pactl`/`parecord`/`xdotool` missing on host. | mg-asr desktop maintainer + human desktop QA operator on target GNOME X11 session | Log into `GNOME on Xorg` from GDM (`/usr/share/xsessions/gnome-xorg.desktop`); verify `XDG_SESSION_TYPE=x11` and `DISPLAY` set, `WAYLAND_DISPLAY` unset; run §4.0 + §4.2 | Same gate rules as §1 for GNOME X11 cells. If GlobalShortcuts or RemoteDesktop portal fails on X11, record measured `FAIL` with returned error/`status` and keep cell blocking per Step 3 (X11 `x11rb` / `xclip`+`xdotool` / manual `mg-asr toggle` recorded separately, not substituted silently). |
| `B-0.3-KDE-WL` | KDE Wayland (all Step 2 cells) | OPEN (`NOT RUN`) | KDE Plasma 6.3 not installed (`plasma-desktop`, `kwin-wayland`, `xdg-desktop-portal-kde` `not-installed`; `plasmashell`, `kwin_wayland` binaries missing); `pactl`/`parecord` missing; agent outside session. | mg-asr desktop maintainer + human desktop QA operator on Plasma 6.3 Wayland session/VM | Provision a Debian 13 Plasma 6.3 Wayland environment (`sudo apt install kde-plasma-desktop plasma-workspace-wayland kwin-wayland xdg-desktop-portal-kde pulseaudio-utils wl-clipboard` on the **target** machine/VM — admin consent required; verify `plasmashell --version` reports `6.3.x`), log into Plasma (Wayland), then run §4.0 + §4.3 | Same gate rules as §1 for KDE Wayland cells, including explicit token restart/reboot prompt-count record (non-persistent token passes paste only with documented re-consent behavior and copy-only fallback). |
| `B-0.3-KDE-X11` | KDE X11 (all Step 2 cells) | OPEN (`NOT RUN`) | KDE Plasma 6.3 not installed (same missing packages/binaries as above); `pactl`/`parecord`/`xdotool` missing; agent outside session. | mg-asr desktop maintainer + human desktop QA operator on Plasma 6.3 X11 session/VM | Provision Plasma 6.3 X11 on target (packages above plus `xclip xdotool` and Plasma X11 session package shipped in Trixie `plasma-workspace-x11` if split on target image), log into Plasma (X11), verify `XDG_SESSION_TYPE=x11`, then run §4.0 + §4.4 | Same gate rules as §1 for KDE X11 cells. |

> Note on `NOT RUN` vs `FAIL`: Step 3 requires every cell to work or carry a blocking defect with
> owner and reproduction. Above, `NOT RUN` cells already carry open blocking defects with owner
> and reproduction, so they are not silently treated as passing. When an operator runs the
> probes, replace `NOT RUN` with actual `PASS` or `FAIL` values and move resolved defect IDs to
> a "Resolved blockers (evidence attached)" subsection rather than deleting history.

---

## 4. Exact target runbook (run ONLY inside each target graphical session)

These commands were **not run** on this host against real portals (per R6). They are provided
verbatim for an operator logged into each target session on Debian 13.

### 4.0 Common preparation (all four sessions)

1. Open a terminal **inside the target graphical session itself** (GNOME Terminal / Konsole,
   not an SSH or tty login). Confirm expected session environment:

   | Target | `XDG_CURRENT_DESKTOP` | `XDG_SESSION_TYPE` | `WAYLAND_DISPLAY` | `DISPLAY` |
   |---|---|---|---|---|
   | GNOME Wayland | `GNOME` | `wayland` | set (e.g. `wayland-0`) | usually set by Xwayland |
   | GNOME X11 | `GNOME` | `x11` | `<unset>` (empty) | set (e.g. `:0`) |
   | KDE Wayland | `KDE` | `wayland` | set (e.g. `wayland-0`) | usually set by Xwayland |
   | KDE X11 | `KDE` | `x11` | `<unset>` (empty) | set (e.g. `:0`) |

   ```bash
   printf 'desktop=%s session_type=%s wayland=%s display=%s\n' \
     "${XDG_CURRENT_DESKTOP:-<unset>}" "${XDG_SESSION_TYPE:-<unset>}" \
     "${WAYLAND_DISPLAY:-<unset>}" "${DISPLAY:-<unset>}"
   date -Iseconds
   ```

2. Target-only tool prerequisites (skip packages already installed; on target only, with admin consent):
   - All targets: `pulseaudio-utils` (`pactl`, `parecord` — required by `audio-probe.sh` primary path and monitor listing), `pipewire-bin` (`pw-record`).
   - Wayland targets: `wl-clipboard` (`wl-copy`, `wl-paste`).
   - X11 targets (and X11 spot-checks): `xclip`, and `xdotool` for the separate X11 native paste path check.
   - Scratch GUI text editor: GNOME `gnome-text-editor` (installed with GNOME), KDE `kate` or `kwrite` (`sudo apt install kate` on target if absent).
   ```bash
   command -v pactl parecord pw-record xclip xdotool wl-copy wl-paste gnome-text-editor kate
   pactl info | grep -E 'Default Sink|Default Source'
   ```

3. Build probes from repo checkout on the target (Rust toolchain per `rust-toolchain.toml`, lockfile committed with `zbus_macros` pinned to `5.13.2`):
   ```bash
   export PATH="$HOME/.cargo/bin:$PATH"
   cd /path/to/mg_asr   # checkout of this branch (Task 0.3 commit)
   cargo build -p mg-asr-desktop --examples --locked
   ls -la target/debug/examples/shortcut_probe target/debug/examples/paste_probe
   ```

4. Install the development desktop file **on the target session only** (required so
   `org.freedesktop.host.portal.Registry` resolves app ID `org.mgasr.MgAsr` to
   `org.mgasr.MgAsr.desktop` and GNOME does not reject shortcuts — research note references
   xdg-desktop-portal-gnome issue #183):
   ```bash
   install -Dm644 packaging/desktop/org.mgasr.MgAsr.desktop \
     ~/.local/share/applications/org.mgasr.MgAsr.desktop
   update-desktop-database ~/.local/share/applications || true
   ls -la ~/.local/share/applications/org.mgasr.MgAsr.desktop
   grep -E '^(Name|Exec|Terminal|StartupWMClass)=' ~/.local/share/applications/org.mgasr.MgAsr.desktop
   ```
   Expected grep lines: `Name=mg-asr`, `Exec=/usr/bin/mg-asr tui`, `Terminal=true`,
   `StartupWMClass=mg-asr`. Note: `Exec=/usr/bin/mg-asr tui` stays exact for packaging; the
   probe binaries run directly from `target/debug/examples/` and do not require `/usr/bin/mg-asr`
   to exist during Phase 0. Do **not** run the desktop entry itself to test probes (it launches
   a terminal `tui`); the probes are invoked directly below.
   Also verify portal routing for this session: on GNOME, `gnome.portal` provides
   GlobalShortcuts and RemoteDesktop; on KDE, `xdg-desktop-portal-kde` must be installed and
   `kde.portal` selected (check `ls /usr/share/xdg-desktop-portal/portals/` and
   `systemctl --user status xdg-desktop-portal` if a portal call reports unsupported).

5. **`mg-asr doctor`-equivalent transient systemd user unit check** (plan Step 2). `mg-asr doctor`
   itself is implemented later (Task 3.5); until then run this environment-equivalent check and
   record its exact output and exit status:
   ```bash
   systemd-run --user --pipe --wait --collect \
     --unit=mg-asr-probe-env-check \
     -- /bin/sh -c 'echo "WAYLAND_DISPLAY=${WAYLAND_DISPLAY:-<unset>}"; echo "XDG_CURRENT_DESKTOP=${XDG_CURRENT_DESKTOP:-<unset>}"; echo "DISPLAY=${DISPLAY:-<unset>}"; echo "XDG_SESSION_TYPE=${XDG_SESSION_TYPE:-<unset>}"'
   echo "systemd_env_rc=$?"
   ```
   - On Wayland targets, expected: `WAYLAND_DISPLAY=wayland-0` (or actual socket name) and
     `XDG_CURRENT_DESKTOP=GNOME` (or `KDE`). On X11 targets: `WAYLAND_DISPLAY=<unset>` and
     `XDG_CURRENT_DESKTOP=GNOME`/`KDE` with `DISPLAY=:0`.
   - If `systemd-run --user` fails with `Failed to connect to bus: No medium found` / socket
     missing, record it as a failure of the systemd user session environment check (do not
     substitute `systemd-run --system`, which runs as root and tests nothing about the user session).

### Common evidence-capture convention

Create a directory **outside** the repo to hold JSON/log outputs so `git status` stays clean:
```bash
mkdir -p "$HOME/mg-asr-phase0-evidence"
cd "$HOME/mg-asr-phase0-evidence"
REPO=/path/to/mg_asr
cd "$REPO" && export PATH="$HOME/.cargo/bin:$PATH"
OUT="$HOME/mg-asr-phase0-evidence"
date -Iseconds | tee "$OUT/run-date.txt"
```
All `cargo run` / binary commands below write stdout (one-line JSON) to `*.json` and stderr
diagnostics to `*.log` and print `rc=$?` immediately — record both `rc` and JSON fields in §2.

### Probe output fields and exit codes to record

Both examples print **one compact JSON object on stdout** (and human-readable progress on
stderr). Common fields: `env`, `host_app_registered`, `portal_version`, `session_created`,
`session_closed_cleanly`, `pass` (boolean), `status`, `stage`, `error`.

- `shortcut_probe` fields to copy into the matrix:
  - `actual_triggers` (authoritative `id -> trigger_description` map — record all three strings),
  - `primary_binding_ok`, `all_requested_bound`, `missing_action_ids`,
  - `bind_requests_issued` (must be `1` on any run reaching `BindShortcuts`),
  - `activation_received`, `activated_shortcut_id`,
  - `list_error` (if `ListShortcuts` failed before `BindShortcuts` — note even if bind still worked),
  - `pass`, `status`, `stage`, `error`.
  - Exit codes: `0` = pass (`primary_binding_ok` and an `Activated` event for this session
    received), `1` = failure (`denied_or_cancelled`, `timeout` at `bind_shortcuts` or `activation`
    stage, `empty_bindings`, `missing_primary_binding`, `session_closed`, `unsupported`,
    `portal_unavailable`, `portal_error`), `2` = CLI usage error.
- `paste_probe` fields to copy into the matrix:
  - `persist_mode` (must be `2`), `requested_devices` (`"keyboard_only"`),
  - `keyboard_granted`, `pointer_granted`, `touchscreen_granted` (keyboard-only expectation:
    `keyboard_granted=true`; record `pointer_granted`/`touchscreen_granted` — investigate if an
    X11 backend grants pointer despite keyboard-only request),
  - `restore_requested`, `token_load_status`, `token_returned`, `token_saved`,
    `token_rotated`, `token_mode_octal` (`"0600"`), `token_persisted` (local file mode/read-back
    only — see `token_persistence_scope`), `token_error`,
  - `start_requests_issued` (must be `1` — proves single `Start` with no prompt loop),
  - `injection_method` (`"keysym"` primary or `"keycode"` fallback), `ctrl_v_sent`,
  - `pass`, `status`, `stage`, `error`.
  - Exit codes: `0` = Ctrl+V sent with keyboard granted (passes even when `token_persisted` is
    `false` per Step 3 **if** matrix documents re-consent behavior and keeps copy-only fallback),
    `1` = failure (`denied_or_cancelled`, `timeout` at `start`/`select_devices`/`register_host_app`
    stage, `keyboard_not_granted`, `paste_failed`, `unsupported`, `portal_unavailable`, etc.),
    `2` = CLI usage error.
- **Prompt count** is an **operator-observed** count of compositor/portal dialogs shown on screen
  during each invocation (the probe cannot count compositor dialogs directly). Record separately:
  `prompt_count.shortcut_bind`, `prompt_count.paste_first_use`, `prompt_count.paste_restore_process_restart`,
  `prompt_count.paste_restore_after_reboot`. Expected healthy values: first-use `1` (or `0` if a
  previously granted portal permission legitimately restores without dialog — note prior grant
  explicitly), restore-after-restart/reboot `0` when token restores silently, `>0` when re-consent
  happens (document re-consent behavior per Step 3). Also record whether each `prompt_count`
  observation required manual dialog clicks.

### 4.1 GNOME Wayland specifics

Run §4.0 steps 1–5 (including systemd transient env check) in a GNOME Wayland session, then:

1. `shortcut_probe`:
   ```bash
   date -Iseconds | tee "$OUT/gnome-wl-sc-date.txt"
   timeout 150s cargo run -p mg-asr-desktop --example shortcut_probe --locked -- \
     --prompt-timeout-secs 120 --activation-timeout-secs 60 \
     >"$OUT/gnome-wl-shortcut.json" 2>"$OUT/gnome-wl-shortcut.log"
   echo "shortcut_rc=$?"
   cat "$OUT/gnome-wl-shortcut.json"
   tail -n 30 "$OUT/gnome-wl-shortcut.log"
   ```
   Operator actions: approve/configure the 3 bindings in the dialog when shown (count dialogs);
   after `Press one of the bound shortcuts now` appears on stderr, press one **actual returned**
   trigger shown in `shortcut_probe: authoritative returned bindings` within 60s. Record actual
   triggers and which `activated_shortcut_id` fired. Also test a second run (new process, same
   desktop session) to verify `ListShortcuts`/portal permission behavior without binding loop.
2. Clipboard copy/read (Wayland) — bounded read into a file avoids terminal control echo and `wl-paste` hangs:
   ```bash
   command -v wl-copy wl-paste
   printf '%s' 'mg-asr-paste-probe-OK' | wl-copy
   echo "wl_copy_rc=$?"
   timeout 5s wl-paste > "$OUT/gnome-wl-clip-read.txt"
   echo "wl_paste_rc=$?"
   cat "$OUT/gnome-wl-clip-read.txt"; echo
   test "$(cat "$OUT/gnome-wl-clip-read.txt")" = 'mg-asr-paste-probe-OK' && echo "clipboard_read=PASS" || echo "clipboard_read=FAIL"
   ```
   Note: `wl-copy` stays alive in the background to own the selection — do not kill a successful
   helper (expected per clipboard ownership model).
3. `paste_probe` (RemoteDesktop keyboard-only, `persist_mode=2`):
   - Prepare clipboard (`printf '%s' 'mg-asr-paste-probe-OK' | wl-copy`) and open
     `gnome-text-editor` with a new empty scratch document **visible on screen**.
   - **Run 1 — first-use consent** (force fresh consent via `--no-restore`, still saves rotated token):
     ```bash
     timeout 180s cargo run -p mg-asr-desktop --example paste_probe --locked -- \
       --no-restore --delay-ms 8000 \
       >"$OUT/gnome-wl-paste-run1.json" 2>"$OUT/gnome-wl-paste-run1.log"
     echo "paste_run1_rc=$?"
     cat "$OUT/gnome-wl-paste-run1.json"
     ```
     As soon as the consent dialog closes (and after it appears, click `Allow` once), click into
     the scratch `gnome-text-editor` text field within the 8-second delay before Ctrl+V fires.
     Check visually that the editor received the clipboard marker (`mg-asr-paste-probe-OK` pasted
     once, cursor pasted — record `visual_paste_observed=yes/no` alongside JSON `ctrl_v_sent`).
     Record `prompt_count` observed, `token_returned`, `token_mode_octal`, `token_persisted`.
   - Verify modes without printing token content:
     ```bash
     STATE_DIR="${XDG_STATE_HOME:-$HOME/.local/state}/mg-asr"
     stat -c '%a %n' "$STATE_DIR" "$STATE_DIR/remote-desktop-restore-token"
     # Expected: 700 on directory, 600 on file.
     ```
   - **Run 2 — restore across process (daemon-equivalent) restart** (same login session, new process):
     Re-copy marker to clipboard if needed, clear the scratch editor line, run without `--no-restore`:
     ```bash
     timeout 180s cargo run -p mg-asr-desktop --example paste_probe --locked -- \
       --delay-ms 8000 \
       >"$OUT/gnome-wl-paste-run2.json" 2>"$OUT/gnome-wl-paste-run2.log"
     echo "paste_run2_rc=$?"
     cat "$OUT/gnome-wl-paste-run2.json"
     ```
     Check `token_load_status="loaded"`, `restore_requested=true`, and record observed
     `prompt_count` (`0` = silent restore across process restart; `>0` = re-consent behavior).
   - **Run 3 — persistence across full OS reboot**: reboot machine, log back into **GNOME Wayland**
     (same user), re-open scratch editor and clipboard marker, and run the exact Run 2 command
     writing to `gnome-wl-paste-reboot.json` / `.log`. Record `token_load_status`,
     `restore_requested`, observed `prompt_count`, `pass`/`status`, and describe re-consent
     behavior if prompted. If token fails to restore on boot, also verify clipboard fallback
     (`wl-copy` + manual `Ctrl+V`) works and record it.
4. `audio-probe.sh` (see §4.5 for command and non-silence check).

### 4.2 GNOME X11 specifics

Run §4.0 steps 1–5 in a logged-in `GNOME on Xorg` session (`XDG_SESSION_TYPE=x11`, `WAYLAND_DISPLAY`
unset). Then run §4.1 steps 1–4 substituting filenames `gnome-wl-*` with `gnome-x11-*`, with two X11 differences:
- Clipboard copy/read uses `xclip` (selection `clipboard`):
  ```bash
  command -v xclip
  printf '%s' 'mg-asr-paste-probe-OK' | xclip -selection clipboard -i
  echo "xclip_copy_rc=$?"
  timeout 5s xclip -selection clipboard -o > "$OUT/gnome-x11-clip-read.txt"
  echo "xclip_paste_rc=$?"
  cat "$OUT/gnome-x11-clip-read.txt"; echo
  test "$(cat "$OUT/gnome-x11-clip-read.txt")" = 'mg-asr-paste-probe-OK' && echo "clipboard_read=PASS" || echo "clipboard_read=FAIL"
  ```
- For `paste_probe` Ctrl+V target, focus a GUI scratch field (e.g. `gnome-text-editor` window;
  avoid relying on Xwayland-only windows if testing native X11 focus — record which app window was
  focused). Also record the separate X11 native path status (never substitute for portal cell):
  `xdotool` availability (`command -v xdotool`) and, if installed, X11-native `xclip` copy followed
  by `xdotool key --clearmodifiers ctrl+v` in a focused scratch field (this is Task 2.4's planned
  X11 auto-paste path, distinct from `paste_probe`). Record `xdotool` result in the notes row of
  GNOME X11 §2.2 so Step 3 reviewers see both portal measurement and X11-native fallback evidence.

### 4.3 KDE Wayland specifics

Run §4.0 steps 1–5 in a Plasma 6.3 Wayland session (`XDG_CURRENT_DESKTOP=KDE`, `XDG_SESSION_TYPE=wayland`,
`xdg-desktop-portal-kde` installed). Then run §4.1 steps 1–4 with filenames `kde-wl-*`:
- Use Wayland `wl-copy` / `wl-paste` clipboard commands from §4.1 step 2.
- Use `kate` or `kwrite` (or another GUI scratch editor field) for `paste_probe` focus.
- Record `portal_version` from both probes (do NOT require GlobalShortcuts `version >= 2` or
  `ConfigureShortcuts`; Task 3.3 forbids requiring `ConfigureShortcuts` v2 on Trixie Plasma 6.3).
- Pay special attention to `paste_probe` `token_returned`, `token_persisted`, and `prompt_count`
  on Run 2 (process restart) and Run 3 (after reboot): KDE backend versions differ in token
  issuance and reboot persistence. Record exact observed prompt counts and re-consent behavior.

### 4.4 KDE X11 specifics

Run §4.0 steps 1–5 in a Plasma 6.3 X11 session (`XDG_CURRENT_DESKTOP=KDE`, `XDG_SESSION_TYPE=x11`).
Run §4.2 steps (with `xclip` clipboard commands, filenames `kde-x11-*`, and `kate`/`kwrite` or other
GUI scratch field focused). Record `xdotool` X11-native path status separately as in §4.2 without
substituting it for blocked portal cells.

### 4.5 `audio-probe.sh` (all four targets)

Run in each target session (install `pulseaudio-utils` on target first so `pactl` and `parecord`
exist for monitor enumeration and `@DEFAULT_MONITOR@` capture). Keep output outside the repo.
During the ~2-second capture window, play known non-private test audio (for example
`speaker-test -c 2 -t wav -l 1` started in another terminal, or a music/video file) so the sink
monitor has non-silent signal to check:

```bash
PLAY_DIR="$HOME/mg-asr-phase0-evidence/audio-$(date +%s)"
mkdir -p "$PLAY_DIR"
# In a second terminal during capture: speaker-test -c 2 -t wav -l 1
timeout 30s "$REPO/tools/probes/audio-probe.sh" -o "$PLAY_DIR" > "$PLAY_DIR/audio-probe.log" 2>&1
echo "audio_probe_rc=$?"
cat "$PLAY_DIR/audio-probe.log"
```

Record in §2:
- `default_sink`, `default_source`, `monitor_source` list, `capture_target` (expected
  `@DEFAULT_MONITOR@` or `<default_sink>.monitor`), `capture_tool` (`parecord`), and
  `capture_1s_bytes` (`32000` = 16 kHz × 1 ch × 2 bytes × 1 s, `s16le`).
- `RESULT:` line (`PASS`, `PARTIAL`, or `FAIL`) and `rc` (`0` only for `PASS`, `1` for
  `PARTIAL`/`FAIL`, `2` for usage/raw-ALSA rejection).
- Optional non-silence check (only meaningful while test sound is playing):
  ```bash
  if cmp -n 32000 /dev/zero "$PLAY_DIR/monitor-1s.s16le" >/dev/null 2>&1; then
    echo "monitor_signal=all-zero-bytes (was audio playing?)"
  else
    echo "monitor_signal=non-zero-samples-present"
  fi
  ```
- Confirm no raw ALSA was used (`audio-probe.sh` never invokes `arecord` and rejects `hw:`/`plughw:` targets).
- Do **not** copy or commit `monitor-raw.s16le` / `monitor-1s.s16le` into git.

---

## 5. Non-desktop checks actually run on this host (compile/unit/smoke ONLY — NOT four-session evidence)

All commands below were executed in `/home/mohammad/projects/mg_asr/.worktrees/tinyasr-desktop-plan`
on Debian 13 on `2026-12-29`. None of these is a target-session portal pass/fail result, and none
installed the desktop file into `~/.local/share/applications`.

1. **Formatting:**
   ```bash
   cargo fmt --all
   cargo fmt --check
   ```
   Result: exit `0` (PASS).

2. **Clippy (workspace, all targets including examples, warnings denied):**
   ```bash
   cargo clippy --workspace --all-targets -- -D warnings
   cargo clippy --workspace --all-targets --locked --offline -- -D warnings
   ```
   Result: exit `0`, zero warnings (`Finished dev profile`), PASS.

3. **Workspace tests:**
   ```bash
   cargo test --workspace
   cargo test --workspace --locked --offline
   ```
   Result: exit `0`. Summary: 12 unit/integration tests passed (`5` in `mg-asr-bench`
   `tests/metrics.rs`, `7` new unit tests in `mg-asr-desktop` `probe::tests`); all other crates'
   test/doc-test targets passed with `0` tests; no failures, no ignored tests run.

4. **Unit tests in `mg-asr-desktop` (`src/probe.rs`, no D-Bus or desktop needed):**
   - `shortcut_actions_match_contract`: exact IDs `toggle`, `toggle-en`, `toggle-fa` and `APP_ID=org.mgasr.MgAsr`.
   - `persist_mode_is_two`: `PersistMode::ExplicitlyRevoked` numeric value `2`; keyboard-only bitflag contains `Keyboard`.
   - `ctrl_v_sequences_press_and_release_exactly_once`: keysym sequence `(0xFFE3 down, 0x0076 down, 0x0076 up, 0xFFE3 up)` and evdev fallback `(29 down, 47 down, 47 up, 29 up)` — Ctrl pressed before `V` and released after `V`, each once.
   - `default_token_path_prefers_xdg_state_home`: `$XDG_STATE_HOME/mg-asr/remote-desktop-restore-token`, `$HOME/.local/state/...` fallback, `None` when both unset.
   - `token_roundtrip_modes_redaction_and_atomic_rotation`: writes into `0700` dir, file mode `0600` (`stat` verified via `metadata`), rotates token atomically, leaves no `.tmp` files, tightens `0755` `mg-asr` dir back to `0700`, `Debug` formatting is `RestoreToken(<redacted>)` (never leaks token string).
   - `corrupt_or_symlink_tokens_are_ignored_without_error`: missing → `Missing`; empty, whitespace-only, interior newline, NUL byte, and 5000-byte oversized files and symlinks → `InvalidIgnored` (caller proceeds to at most one fresh consent, never loops); oversized file read is bounded by `.take(MAX_TOKEN_BYTES + 1)`.
   - `error_classification_maps_common_portal_cases`: `ResponseError::Cancelled`/`PortalError::NotAllowed` → `denied_or_cancelled`, `RequiresVersion`/`InterfaceNotFound` → `unsupported`, `Address`/`ServiceUnknown` → `portal_unavailable`.

5. **CLI `--help` and non-desktop error/timeout smokes (bounded with `timeout`):**
   - `target/debug/examples/shortcut_probe --help` and `target/debug/examples/paste_probe --help`:
     both exit `0` immediately, print usage, flags, exit codes, and instructions (including prompt-count recording).
   - Unreachable session bus socket with display vars unset:
     ```bash
     env -u WAYLAND_DISPLAY -u DISPLAY -u XDG_CURRENT_DESKTOP \
       DBUS_SESSION_BUS_ADDRESS="unix:path=/tmp/opencode/nonexistent-bus.sock" \
       timeout 20s target/debug/examples/shortcut_probe
     # rc=1 (completed in <10 ms, no panic, no timeout kill)
     ```
     Output: single-line JSON on stdout with `"status":"portal_unavailable"`, `"stage":"register_host_app"`, `"host_app_registered":false`, `"pass":false`, `"bind_requests_issued":0`; stderr one-line diagnostic `ZBus Error: I/O error: No such file or directory (os error 2)`.
     `paste_probe` under the identical environment with `--token-path /tmp/opencode/paste-smoke/token`:
     `rc=1`, `"status":"portal_unavailable"`, `"stage":"register_host_app"`, `"persist_mode":2`, `"requested_devices":"keyboard_only"`, and token directory **not** created (`test -e` → `NO`).
   - Private session bus via `dbus-run-session` with no session compositor:
     `dbus-run-session -- env -u WAYLAND_DISPLAY -u DISPLAY -u XDG_CURRENT_DESKTOP XDG_SESSION_TYPE=tty timeout 20s …` →
     both probes exited `rc=1` with valid JSON `"status":"timeout"`, `"stage":"register_host_app"`,
     `error="timed out after 15s registering host app org.mgasr.MgAsr via org.freedesktop.host.portal.Registry"`.
     Cause observed on the private bus: D-Bus activation started the host's `/usr/libexec/xdg-desktop-portal`,
     which blocked starting `org.freedesktop.secrets` / `fuse` document portal outside a real session.
     This smoke verified that `register_host_app` is bounded by `call_timeout` and **never hangs indefinitely**
     (exit in 15s, clean exit code 1, no token written). All processes spawned by the private buses exited;
     `ps` afterwards showed only the pre-existing user-session daemons (PIDs 2708, 2861, 3032 etc.).
     Note for Tasks 3.1/3.3/3.5: the real daemon's `register_host_app` and `doctor` must likewise bound portal
     calls with timeouts and never block daemon startup or `Doctor()` on a headless session bus.

6. **Desktop entry and shell script static validation:**
   - `desktop-file-validate packaging/desktop/org.mgasr.MgAsr.desktop` → exit `0`, **no output**
     (zero warnings/hints/errors).
   - `bash -n tools/probes/audio-probe.sh` → exit `0`.
   - `shellcheck tools/probes/audio-probe.sh` → exit `0` (zero findings).
   - `tools/probes/audio-probe.sh` file mode `-rwxr-xr-x` (executable, git mode `100755`).

7. **`audio-probe.sh` behavior tests (no real microphone capture; fake tools under `/tmp/opencode`):**
   - `--help`: exit `0`.
   - Minimal PATH with coreutils only (all audio tools missing): exit `1`, explicit `DIAGNOSTIC: missing tool 'pactl' …` (and for `parecord`, `pw-record`, `wpctl`) plus `RESULT: FAIL (no capture tool)`.
   - Raw ALSA rejection: `audio-probe.sh --target hw:0,1` → exit `2` with
     `ERROR: raw ALSA target 'hw:0,1' is forbidden; use @DEFAULT_MONITOR@, <sink>.monitor, or a PipeWire node target`.
     `audio-probe.sh` never invokes `arecord` and rejects `hw:`/`plughw:`/`alsahw:`/`sysdefault` targets in both `--target` and candidate lists.
   - Fake `pactl` + fake `parecord` writing 2s of 16 kHz mono s16le bytes: exit `0`, printed
     `default_sink=alsa_output.pci-test`, `default_source=alsa_input.pci-test`,
     `monitor_source=alsa_output.pci-test.monitor`, `capture_target=@DEFAULT_MONITOR@`,
     `capture_1s_bytes=32000`, `info_complete=true`, `RESULT: PASS`; output slice verified exact size `32000` bytes.
   - Fake `parecord` failing on `@DEFAULT_MONITOR@` and succeeding on `<default_sink>.monitor`:
     script tried both in order (2 `parecord` invocations logged) and passed with
     `capture_target=alsa_output.pci-test.monitor`, `RESULT: PASS`, exit `0`.
   - `pw-record` only (no `pactl`/`parecord`) with explicit `--target native-monitor-node`: capture
     succeeded and script reported honest `RESULT: PARTIAL` (exit `1`, `info_complete=false`)
     because `pactl` listing was missing — never labeled full `PASS`.
   - `pw-record` only without `--target` (this host's real tool situation): exit `1`,
     `RESULT: FAIL (no safe monitor target for pw-record)` and explicit diagnostic refusing to
     record the default source because it could be a microphone. Never silently captured mic.
   - Real host environment run (`timeout 30s tools/probes/audio-probe.sh -o /tmp/opencode/audio-probe-real`):
     `rc=1`, printed missing `pactl`/`parecord` diagnostics, read-only `wpctl status` fallback block,
     and the `pw-record` monitor-target refusal — no microphone or raw ALSA audio captured, no hang.

---

## 6. How to close this gate

1. An operator runs §4 on each target session (GNOME Wayland, GNOME X11 on real Xorg, KDE Plasma
   6.3 Wayland, KDE Plasma 6.3 X11 — on machines/VMs with the required packages installed).
2. Update §2's four-row matrix and per-target records with: exact command(s), `date -Iseconds`
   date, `PASS`/`FAIL` per sub-check and overall, actual trigger strings from `actual_triggers`,
   operator-observed `prompt_count` values, token persistence across process (daemon-equivalent)
   restart and full OS reboot (or documented re-consent behavior + copy-only fallback check),
   `systemd-run --user` env results, and log/JSON artifact names (kept outside git; never commit
   restore tokens or real transcripts).
3. Mark each `B-0.3-*` defect `CLOSED (verified PASS on <date>, commit <sha>)` with linked evidence
   paths, or keep it OPEN with measured failure details, exact error/status, owner, and minimal
   reproduction. Do not mark a cell `PASS` because manual `mg-asr toggle` or X11-native grabs work
   when the cell's measured probe failed.
4. Only when all four target rows satisfy Step 3 (working primary binding + first-time consent
   path, with documented re-consent/copy-only fallback where tokens cannot persist, and no open
   blockers required by the release gate) may Phase 0's desktop exit-gate item be signed off.
