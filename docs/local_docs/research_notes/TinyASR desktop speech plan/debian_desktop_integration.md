# TinyASR Desktop Integration on Debian: Global Shortcuts, Text Delivery, Audio Capture, and Service UX

## Baseline and Scope: Debian 13 (Trixie) in Late 2026

### Takeaway
Debian 13 “Trixie” is the reference platform: it ships GNOME 48 and KDE Plasma 6.3, with PipeWire 1.4.2 and WirePlumber 0.5.8 as the default sound stack for most desktops. This is the first Debian stable where GNOME applications can use the XDG GlobalShortcuts portal, while KDE has supported its portal backend since Plasma 5.27.

### Cited Findings
- Debian 13 was released on 9 August 2025 with GNOME 48 and KDE Plasma 6.3 among its desktop environments — [Debian News](https://www.debian.org/News/2025/20250809).
- Trixie ships `xdg-desktop-portal` 1.20.3+ds-1 — [Debian package search](https://packages.debian.org/trixie/xdg-desktop-portal); forky/sid had moved to 1.22.1 by late 2026 — [Debian package tracker](https://tracker.debian.org/pkg/xdg-desktop-portal).
- Trixie ships PipeWire 1.4.2 and WirePlumber 0.5.8; PipeWire has been the default sound server since Bookworm and is the default in most Trixie desktop environments — [Debian Wiki: PipeWire](https://wiki.debian.org/PipeWire), [Collabora: Debian Trixie release](https://www.collabora.com/news-and-blog/news-and-events/debian-trixie-the-2025-flavor-release.html).
- GNOME 48 added full support for the GlobalShortcuts portal — [GNOME 48 developer release notes](https://release.gnome.org/48/developers/).
- The Plasma 5.27.0 changelog lists “Implementation of the GlobalShortcuts portal” in `xdg-desktop-portal-kde` — [KDE Plasma 5.27.0 changelog](https://kde.org/announcements/changelogs/plasma/5/5.26.5-5.27.0/).
- As of October 2026, Arch Wiki’s portal backend table lists both `xdg-desktop-portal-gnome` and `xdg-desktop-portal-kde` as supporting GlobalShortcuts, RemoteDesktop, ScreenCast, Notification, Secret, and related interfaces; `xdg-desktop-portal-gtk` does not support GlobalShortcuts or RemoteDesktop — [Arch Wiki: XDG Desktop Portal](https://wiki.archlinux.org/title/XDG_Desktop_Portal).
- The GlobalShortcuts and RemoteDesktop portal descriptions cover version 2 of each interface — [GlobalShortcuts docs](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.GlobalShortcuts.html), [RemoteDesktop docs](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.RemoteDesktop.html).

### Inferences
- Target Debian 13 as the primary platform, but keep the code capable of running on Debian 12 and testing/unstable. Debian 12’s older GNOME predates the GNOME portal backend, so a manual-shortcut fallback is mandatory even if it is not the primary target.
- Feature-detect at runtime rather than relying only on desktop names or Debian versions: query whether the portal interface exists, its `version`, whether the backend implements it, and which CLI tools are installed.
- “Most desktops” is not “all desktops”: an audio backend must support both PipeWire-native capture and PulseAudio/pulse-compatible capture (including classic PulseAudio and PipeWire’s `pipewire-pulse`).

### Gaps
- No Debian 13 hardware test was run for this report. Behavior of Trixie’s specific GNOME 48 and Plasma 6.3 portal builds may differ from the current upstream code and documentation cited here.
- Trixie’s exact backend versions (for example `xdg-desktop-portal-gnome` 48.x and `xdg-desktop-portal-kde` 6.3.x) should be verified on a test image before relying on newer v2 features.

## Global Shortcuts on GNOME Wayland, KDE Plasma Wayland, and X11

### Takeaway
Use the XDG GlobalShortcuts portal on GNOME 48+ and KDE Plasma Wayland; it is the only sanctioned, desktop-neutral mechanism for system-wide shortcuts. It requires a real application ID, a `.desktop` file, and user consent, and it can present a different shortcut than the app requested. On X11, use X11 key grabs (`x11rb` or the X11-only `global-hotkey` crate). Everywhere else, document a manual desktop shortcut that runs `tiny-asr toggle`.

### Cited Findings
- **Portal model.** GlobalShortcuts lets an app create a session, then call `BindShortcuts(session_handle, shortcuts, parent_window, options)`. Each shortcut has an ID, a user-visible `description`, and an optional `preferred_trigger`. The portal “will typically” show a dialog allowing the user to configure the shortcuts. An app may attempt to bind shortcuts of a session only once. The result is a subset of requested shortcuts (possibly empty) with description and trigger description, not a guaranteed key combination — [GlobalShortcuts docs](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.GlobalShortcuts.html).
- **Activation signals.** `Activated(session_handle, shortcut_id, timestamp, options)` fires when a bound shortcut is activated, regardless of which app has focus; `Deactivated` also exists. `ListShortcuts` returns active shortcuts, or previously bound shortcuts if `BindShortcuts` has not been called for the session. `ShortcutsChanged` reports changes made outside the app — [GlobalShortcuts docs](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.GlobalShortcuts.html).
- **v2 additions.** `ConfigureShortcuts` (to show a configuration UI) was added in interface version 2. The KDE backend exposes version 2 and implements `ConfigureShortcuts` by opening the KDE shortcut settings page; the KDE portal merge request for v2 is dated April 2025 — [GlobalShortcuts docs](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.GlobalShortcuts.html), [KDE portal source](https://github.com/KDE/xdg-desktop-portal-kde/blob/master/src/globalshortcuts.cpp), [KDE portal MR !380](https://invent.kde.org/plasma/xdg-desktop-portal-kde/-/merge_requests/380).
- **Host application identity.** For unsandboxed apps, `org.freedesktop.host.portal.Registry.Register(app_id, options)` associates the D-Bus peer with an application ID that must match the basename of a `.desktop` file. Registration can happen only once, must precede every portal method call on that connection, and should be redone if the portal restarts — [Registry portal docs](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.host.portal.Registry.html). `ashpd::register_host_app(app_id)` performs this for non-sandboxed apps — [ashpd docs](https://docs.rs/ashpd/latest/ashpd/fn.register_host_app.html).
- **GNOME app-ID failures are real.** A September 2025 `xdg-desktop-portal-gnome` issue documents `BindShortcuts` failing with “Method BindShortcuts is not implemented on interface org.gnome.Settings.GlobalShortcutsProvider” when no app ID was supplied; GNOME maintainers traced it to the lack of an app ID and pointed to the host Registry portal — [xdg-desktop-portal-gnome issue #183](https://gitlab.gnome.org/GNOME/xdg-desktop-portal-gnome/-/work_items/183). Later reports say GNOME rejects app IDs that are not reverse-DNS and not backed by an installed `.desktop` file — [Electron issue #51875](https://github.com/electron/electron/issues/51875), [ytmdesktop2 issue #266](https://github.com/Venipa/ytmdesktop2/issues/266).
- **GNOME support boundary.** GNOME 48 added system-wide global shortcut support for apps; GNOME 48 developer notes call it fully supported — [GNOME 48 developer release notes](https://release.gnome.org/48/developers/). GNOME Shell’s private D-Bus interfaces are restricted to expected callers, and `Eval` is disabled except in unsafe mode, so apps must not depend on them — [GNOME Discourse explanation](https://discourse.gnome.org/t/terminal-command-to-open-app-drawer-and-switch-between-applications/8226).
- **KDE native API.** KDE also has a compositor-specific D-Bus API: service `org.kde.kglobalaccel`, object `/kglobalaccel`, interface `org.kde.KGlobalAccel`, with methods such as `doRegister(actionId)`, `setShortcut` / `setShortcutKeys`, `shortcut`, and `unRegister`; `actionId` is a string array with at least four components (component, action, etc., as enforced by the daemon). KDE’s portal backend uses KGlobalAccel internally — [KGlobalAccel D-Bus XML](https://github.com/KDE/kglobalaccel/blob/master/src/org.kde.KGlobalAccel.xml), [kglobalacceld source](https://invent.kde.org/plasma/kglobalacceld/-/blob/master/src/kglobalacceld.cpp), [KDE portal source](https://github.com/KDE/xdg-desktop-portal-kde/blob/master/src/globalshortcuts.cpp).
- **X11 key grabs.** `global-hotkey` supports Windows, macOS, and Linux “X11 Only” — [docs.rs/global-hotkey](https://docs.rs/global-hotkey/latest/global_hotkey). `x11rb` exposes X11 protocol bindings and an optional `xtest` feature for XTEST — [docs.rs/x11rb](https://docs.rs/x11rb/latest/x11rb/). X11 is a separate session type: `xdotool` and XTEST operate on X11 windows — [xdotool manual](https://man.archlinux.org/man/xdotool.1.en).
- **Manual fallback is universally available on GNOME.** GNOME Settings supports user-created “Custom Shortcuts” that run an arbitrary command — [GNOME Help: Set keyboard shortcuts](https://help.gnome.org/gnome-help/keyboard-shortcuts-set.html). A desktop custom shortcut can run `tiny-asr toggle` without involving the app’s own shortcut UI.

### Inferences
- **Recommended priority order:**
  1. Wayland + GlobalShortcuts portal available and working: portal via `ashpd::desktop::global_shortcuts`.
  2. X11 session: native X11 key grab (`x11rb`/`global-hotkey`) or a manual command shortcut.
  3. Portal unavailable/denied/unsupported (notably GNOME before 48, some wlroots setups, or missing portal backend): show exact instructions to bind `tiny-asr toggle` in the desktop’s custom-shortcut settings, and keep the rest of the app working.
  4. Do not use direct `KGlobalAccel` as the default KDE path; it is KDE-only, has its own action-ID/conflict model, and the portal exists to abstract it. It can be a later optional backend if portal behavior proves insufficient.
- **Bind all needed actions at once on first run** (for example `toggle-dictation`, `paste-last-result`, possibly `cancel-dictation`), because a session allows only one `BindShortcuts` attempt. Use `ListShortcuts` on later sessions to recover existing bindings before deciding whether to prompt again. Handle an empty result or a user-selected different trigger by updating the UI with the portal’s trigger description.
- **App identity plan:** install the `.desktop` file under a reverse-DNS ID such as `io.github.example.TinyASR.desktop`; launch the installed desktop file/app so portal identity is consistent; call `register_host_app` first on the daemon’s portal connection. For Flatpak/Snap builds, rely on the sandbox-provided app ID and skip host registration. A systemd-launched daemon without a matching `.desktop` file and app-ID registration is likely to fail on GNOME.
- **Shortcut semantics:** default to toggle-on/toggle-off. Push-to-talk via `Deactivated` is less portable and should be optional until tested on both GNOME and KDE. `preferred_trigger` is a hint only; never assume the user’s actual binding.
- **X11 detection:** use X11 grabs when `XDG_SESSION_TYPE=x11` (and no Wayland session); on Wayland do not rely on XWayland grabs, because native Wayland clients are not X11 clients and cannot receive XTEST/XGrabKey events.
- **Older GNOME:** shipping a GNOME Shell extension is possible but adds review, version-compatibility, and packaging burden. A documented manual custom shortcut calling the CLI is the lower-risk fallback.

### Gaps
- No primary documentation states exactly which `preferred_trigger` strings GNOME 48 and KDE Plasma 6.3 accept, whether GNOME always emits `Deactivated`, or how their dialogs behave if the user dismisses the first binding attempt. These need runtime tests on Debian 13.
- Trixie’s Plasma 6.3 backend may predate the April 2025 GlobalShortcuts v2 merge; the app must not require `ConfigureShortcuts`. Runtime `version` checking is required.
- KDE bug reports show shortcut-registration bugs around Plasma 6.3-era releases, including stale command bindings and global-shortcut reuse issues — [KDE bug 498575](https://bugs.kde.org/show_bug.cgi?id=498575), [KDE bug 492992](https://bugs.kde.org/show_bug.cgi?id=492992). The exact fixed versions in Trixie were not verified.

## Text Delivery: Clipboard, Automatic Paste, and Live Typing

### Takeaway
Default to clipboard-only delivery: `wl-copy` on Wayland and `xclip` on X11. Offer automatic paste as an opt-in layer: X11 can use `xclip` + `xdotool key --clearmodifiers ctrl+v`; GNOME/KDE Wayland can use keyboard injection through the RemoteDesktop portal (with explicit user consent and persistence tokens). Avoid `uinput`/`ydotool` by default because it needs `/dev/uinput`, typically root or a privileged udev rule, and a persistent virtual-input daemon. `wtype` is not a general Wayland solution because GNOME/KDE do not implement the required virtual-keyboard protocol.

### Cited Findings
- **Three distinct behaviors.**
  - *Clipboard only:* put the transcript on the clipboard; user pastes manually.
  - *Automatic paste:* put text on the clipboard, then synthesize the paste shortcut into the currently focused app.
  - *Live typing:* synthesize every character as key events while the user speaks or as text arrives.
- **wl-copy behavior.** `wl-copy` copies stdin/text to the Wayland clipboard. By default it forks and serves paste requests in the background; `--foreground` prevents forking. It supports `--paste-once`, `--clear`, `--sensitive` (a hint to clipboard managers), explicit `--type`, and `--seat` — [wl-copy(1)](https://man.archlinux.org/man/extra/wl-clipboard/wl-copy.1.en).
- **wl-clipboard fallback mechanics.** Unless the compositor implements the wlroots data-control protocol, `wl-clipboard` uses a hack that briefly pops up a tiny transparent surface; this can cause visible flashing on some desktops/tiling compositors, and if the compositor does not focus that popup, `wl-copy`/`wl-paste` can hang — [wl-copy(1) BUGS](https://man.archlinux.org/man/extra/wl-clipboard/wl-copy.1.en). GNOME and KDE use their own compositors, not wlroots data-control.
- **wl-clipboard-rs constraint.** The Rust `wl-clipboard-rs` crate requires the compositor to support `ext-data-control` or `wlr-data-control` (for regular clipboard access); its README states this requirement — [wl-clipboard-rs](https://github.com/YaLTeR/wl-clipboard-rs). That makes the CLI `wl-copy` (with its popup fallback) or a real Wayland window approach more likely to work on stock GNOME/KDE than `wl-clipboard-rs`.
- **xclip behavior.** `xclip` reads stdin/files into an X selection. In silent/default mode it forks into the background and waits for selection requests; with `-loops 0` (default) it waits indefinitely until another client takes the selection. `-selection clipboard` selects `XA_CLIPBOARD` (default is `XA_PRIMARY`); `-o` prints selection contents — [xclip(1)](https://man.archlinux.org/man/xclip.1.en).
- **X11 synthetic keys.** `xdotool` uses X11 XTEST and Xlib; `xdotool key --clearmodifiers ctrl+v` sends the chord to the active window. Typing a specific window instead switches to XSendEvent, which many apps ignore or reject; typing unusual symbols under non-US keymaps can produce wrong characters — [xdotool(1)](https://man.archlinux.org/man/xdotool.1.en).
- **ydotool requirements.** `ydotool` uses the kernel `uinput` framework to create a virtual input device. It is not X-specific and works on X11, Wayland, and consoles. `ydotoold` needs access to `/dev/uinput`, which usually requires root permissions. Since v1.0.0 the daemon is mandatory. It does not automatically recognize custom keyboard layouts and requires per-device layout configuration on some compositors — [ydotool README](https://github.com/ReimuNotMoe/ydotool).
- **uinput security.** `/dev/uinput` allows arbitrary input injection; its default permissions are `root:root 0660`. Third-party udev rules sometimes make it world-writable, which snapd explicitly treats as unsafe — [Snap uinput interface](https://snapcraft.io/docs/reference/interfaces/uinput-interface/).
- **wtype support.** `wtype` implements “xdotool type for Wayland” and sends keys through the Wayland virtual-keyboard protocol — [wtype README](https://github.com/atx/wtype). Users on GNOME and KDE report “Compositor does not support the virtual keyboard protocol”; issue #45 remained active for GNOME, KDE Plasma, and Ubuntu 26.04 in 2026 — [wtype issue #45](https://github.com/atx/wtype/issues/45). It is useful on compositors that implement that protocol (typically wlroots-based compositors), not on stock GNOME/KDE.
- **RemoteDesktop portal mechanics.** The portal session lifecycle is `CreateSession` → `SelectDevices(types)` → `Start` (shows user dialog and returns granted devices). Input can be sent either through D-Bus `NotifyKeyboardKeycode` / `NotifyKeyboardKeysym` (and pointer/touch methods), only for device types granted at `Start`, or through an EIS file descriptor from `ConnectToEIS()` using libei. Once EIS is connected, `Notify*` methods must not be used. The session can be input-only; screen-cast sources are optional — [RemoteDesktop docs](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.RemoteDesktop.html).
- **Persistence.** RemoteDesktop v2 allows `persist_mode` (0 none, 1 lifetime of app, 2 until explicitly revoked) and `restore_token` in `SelectDevices`. A successful persistent start returns a new restore token. Tokens are single-use and invalidated after use; if restoration fails, the user is prompted normally — [RemoteDesktop docs](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.RemoteDesktop.html). Persistence must be requested on RemoteDesktop `SelectDevices`, not on ScreenCast calls — [RemoteDesktop docs](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.RemoteDesktop.html), [OpenUU issue #54](https://github.com/onekb/OpenUU/issues/54).
- **RemoteDesktop persistence caveats.** KDE bug reports from the Plasma 6.0 era say the remote-desktop restore token was invalidated across reboots on KDE while surviving on GNOME — [KDE bug 480235](https://bugs.kde.org/show_bug.cgi?id=480235). A 2026 KDE bug says a restore token was issued even when the user unchecked session restore, fixed for 6.6.6 — [KDE bug 517454](https://bugs.kde.org/show_bug.cgi?id=517454). Expect backend-version-dependent prompting.
- **Ashpd support.** `ashpd` 0.14.3 exposes portal modules including `global_shortcuts`, `remote_desktop`, `clipboard`, `notification`, and `secret` — [ashpd desktop module](https://docs.rs/ashpd/latest/ashpd/desktop/index.html). It is a Rust/zbus wrapper over the XDG portal D-Bus interfaces — [ashpd crate docs](https://docs.rs/ashpd/latest/ashpd/).

### Inferences
- **Default product behavior should be “copy transcript to clipboard.”** Automatic paste should be an explicit setting because the focused target may be a terminal, password field, chat app, or the TUI itself, and synthetic paste can be disruptive.
- **Wayland automatic paste design:**
  - Use the RemoteDesktop portal to request only `KEYBOARD` (and pointer only if needed) with `persist_mode=2` and a stored `restore_token`.
  - After `Start`, send the paste shortcut using `NotifyKeyboardKeysym` or `NotifyKeyboardKeycode` (e.g. Control down, `v`, `v` up, Control up), or use EIS/libei if a lower-level, long-lived input device is required.
  - Store the rotated restore token in `$XDG_STATE_HOME/tiny-asr/` with mode `0600`. On denial, cancellation, `NotSupported`, or backend error, silently keep the transcript on the clipboard and notify the user that they can paste manually.
  - Do not depend on persistence to avoid the first-run prompt; the user must grant keyboard control at least once, and some versions/backends will ask again.
- **X11 automatic paste design:** `xclip -selection clipboard -i` (or `printf ... | xclip -selection clipboard`) followed by `xdotool key --clearmodifiers ctrl+v`. Wait briefly for clipboard ownership before sending the chord. If `xdotool` is absent, fall back to clipboard-only.
- **`ydotool` fallback (opt-in, non-default):**
  - Only offer it as an advanced backend for native installs when the user has installed and enabled `ydotoold` and created an appropriate `/dev/uinput` permission setup.
  - Example paste chord with Linux input keycodes: `ydotool key 29:1 47:1 47:0 29:0` (Ctrl press, V press/release, Ctrl release; Ctrl=V codes 29/47 from Linux input event codes), followed by clipboard copy. This works at the kernel input layer on both Wayland and X11 but inherits keyboard-layout and security drawbacks.
  - Never request root or install a world-writable `/dev/uinput` udev rule from the app. Do not bundle this backend in Flatpak or Snap builds.
- **`wtype` backend:** optional only on wlroots-style compositors that advertise `zwp_virtual_keyboard_v1`; detect at runtime (`wtype` failure fallback) and never present it as a GNOME/KDE solution.
- **Paste shortcut is not universal.** Ctrl+V is the common GUI shortcut, but terminals commonly use Ctrl+Shift+V (or Shift+Insert), some remote clients intercept it, and Wayland provides no general supported way to identify the focused application or its widget type. Document automatic paste as “send Ctrl+V to the focused window” and leave the manual clipboard path always available.
- **Live typing should not be a primary feature.** `xdotool type`, `wtype`, and `ydotool type` all depend on keyboard-layout/keymap translation, interact badly with dead keys, compose/IME, Unicode input methods, and fast synthetic key delivery, and are more fragile than clipboard + paste. If offered at all, restrict to a clearly labeled experimental mode on supported compositors/sessions.
- **Clipboard ownership:** on Wayland `wl-copy` forks and stays resident to serve the clipboard; on X11 `xclip` stays resident until another app takes the selection. The daemon must manage or tolerate these helper processes; on shutdown it should not kill a still-needed clipboard owner unless the user explicitly clears the clipboard. `wl-copy --paste-once` is an option for sensitive text, but the man page warns it can break XWayland pasting — [wl-copy(1)](https://man.archlinux.org/man/extra/wl-clipboard/wl-copy.1.en).
- **`wl-copy` execution context matters:** because its fallback creates a hidden toplevel surface, it needs valid `WAYLAND_DISPLAY`, compositor focus cooperation, and a timeout/watchdog in the daemon. Launching from an XDG autostart or graphical session target is safer than starting before the compositor sets up the environment.

### Gaps
- No end-to-end Debian 13 test confirms GNOME 48 or Plasma 6.3 RemoteDesktop input-only sessions, `NotifyKeyboardKeysym` behavior, and restore-token persistence. This must be tested before promising “auto-paste” as reliable on Trixie.
- There is no universal Wayland API for “paste into the focused app” or for detecting the target app’s paste shortcut.
- Interaction of `wl-copy --paste-once`/`--sensitive` with common clipboard managers was not verified. Clipboard history tools may retain dictated text regardless of the hint.

## Audio Capture: Microphone, System/Monitor Sources, Bluetooth, and 16 kHz Mono

### Takeaway
Capture at the audio server, not from raw ALSA, and request 16 kHz mono signed-16-bit PCM from the server so PipeWire or PulseAudio performs resampling/remixing. Microphone capture targets an input source. System-audio capture targets a sink monitor: in PulseAudio-compatible interfaces use `@DEFAULT_MONITOR@` or a named `<sink>.monitor`; with native PipeWire use `stream.capture.sink=true` plus the sink as `--target`. There is one monitor per sink, not a single global “all system audio” source.

### Cited Findings
- **Debian 13 audio stack.** Trixie uses PipeWire 1.4.2 with WirePlumber 0.5.8 as the default for most desktops, and `pipewire-pulse` provides the PulseAudio-compatible daemon — [Debian Wiki: PipeWire](https://wiki.debian.org/PipeWire), [Collabora](https://www.collabora.com/news-and-blog/news-and-events/debian-trixie-the-2025-flavor-release.html), [Debian package: pipewire-pulse](https://packages.debian.org/trixie/pipewire-pulse).
- **Monitor sources in PulseAudio.** “All sinks have a corresponding monitor source” (stated in the `module-null-sink` documentation), and a null sink whose data is dropped is a practical way to plumb output to input — [PulseAudio Modules](https://www.freedesktop.org/wiki/Software/PulseAudio/Documentation/User/Modules/).
- **`parecord`/`pacat` options.** `parecord` is `pacat` in record mode. It writes to the specified file or to stdout if no file is given. `--device=SINKORSOURCE` accepts a symbolic source name and special names `@DEFAULT_SINK@`, `@DEFAULT_SOURCE@`, and `@DEFAULT_MONITOR@`. Defaults are 44.1 kHz, 2 channels, and `s16ne`; `--rate`, `--channels`, `--format`, and `--raw` control capture. `--raw` is the default for `pacat`/`parec`, while `parecord` otherwise writes an encoded file format — [pacat(1)](https://man.archlinux.org/man/pacat.1.en).
- **Native PipeWire capture.** `pw-record` is `pw-cat` in record mode. Options include `--target` (value can be an `object.serial` ID or a `node.name`), `--rate` (default 48000), `--channels` (default 2), `--format` (default `s16`; values include `s16`, `s32`, `f32`), `--raw`, `-P/--properties` as a JSON object, and `--quality` for resampling (0–15, default 4). With no container specified and stdout as output, libsndfile would normally choose AU unless raw mode is set — [pw-cat(1)](https://docs.pipewire.org/page_man_pw-cat_1.html).
- **PipeWire capture-sink property.** `stream.capture.sink` (“Try to capture the sink output instead of source output”) is a documented PipeWire stream key — [PipeWire key names](https://docs.pipewire.org/group__pw__keys.html).
- **Practical PipeWire gotcha.** A December 2026 bug report with reproduction and fix says `pw-record --target <sink>` alone links the default microphone because WirePlumber only accepts a sink as a capture target when `stream.capture.sink=true` is set. Adding the property makes it link to the sink’s `monitor_*` ports. Removing the selected sink could cause WirePlumber to fall back to another sink; adding `node.dont-fallback=true` and `node.dont-reconnect=true` makes `pw-record` exit instead — [Vocalinux issue #1118](https://github.com/VocaHQ/vocalinux/issues/1118), [Vocalinux PR #1120](https://github.com/VocaHQ/vocalinux/pull/1120). WirePlumber’s own monitor test expects a capture stream with `stream.capture.sink=true` to link to monitor ports — [WirePlumber capture-from-monitor test](https://github.com/PipeWire/wireplumber/blob/master/tests/scripts/scripts/linking/capture-from-monitor.lua).
- **Monitors are ports, not ordinary device nodes.** WirePlumber creates monitor ports on streams with input ports (sinks and capture streams), and the `stream.features.audio.monitor-ports` setting defaults to `true`; this is what tools such as `pavucontrol` use — [WirePlumber well-known settings](https://pipewire.pages.freedesktop.org/wireplumber/daemon/configuration/settings.html). A PipeWire bug/issue thread confirms monitors are ports on sink nodes rather than standalone source devices in the native graph, and that the Pulse compatibility layer exposes monitor sources — [minutes issue #69](https://github.com/silverstein/minutes/issues/69).
- **Multiple sinks.** WirePlumber tracks a default sink/source and allows streams to target specific sinks; `linking.follow-default-target` moves streams that targeted the default when the default changes, and `stream.restore-target` restores manually moved streams — [WirePlumber well-known settings](https://pipewire.pages.freedesktop.org/wireplumber/daemon/configuration/settings.html). PulseAudio’s monitor is defined per sink, so each sink’s monitor captures only audio sent to that sink — [PulseAudio Modules](https://www.freedesktop.org/wiki/Software/PulseAudio/Documentation/User/Modules/).
- **Bluetooth headset profile behavior.** WirePlumber’s `bluetooth.autoswitch-to-headset-profile` defaults to `true`: headsets expose a microphone, and the device automatically switches to headset mode (HSP/HFP) when an application starts recording, then switches back afterward. Headset mode has “considerably lower audio quality than A2DP” and is only active while a capture stream is present — [WirePlumber well-known settings](https://pipewire.pages.freedesktop.org/wireplumber/daemon/configuration/settings.html). Bluetooth codec/profile capabilities and roles (A2DP sink/source, HFP/HSP, LE Audio BAP) are configured in WirePlumber’s Bluetooth monitor — [WirePlumber Bluetooth configuration](https://pipewire.pages.freedesktop.org/wireplumber/daemon/configuration/bluetooth.html).

### Inferences
- **Recommended microphone capture commands (PCM s16le, 16 kHz, mono, stdout):**
  - PipeWire native, named source:
    ```sh
    pw-record --raw --format=s16 --rate=16000 --channels=1 \
      --target <source-node-name> -
    ```
  - PulseAudio-compatible (works with PulseAudio and `pipewire-pulse`):
    ```sh
    parecord --raw --device=@DEFAULT_SOURCE@ \
      --rate=16000 --channels=1 --format=s16le \
      --client-name=tiny-asr --stream-name="TinyASR microphone"
    ```
  - List choices with `pactl list short sources` (monitor sources appear as `<sink>.monitor`) and `pactl list short sinks`; on PipeWire, `wpctl status` also shows graph nodes.
- **Recommended system-audio capture commands:**
  - PulseAudio-compatible default-output monitor:
    ```sh
    parecord --raw --device=@DEFAULT_MONITOR@ \
      --rate=16000 --channels=1 --format=s16le \
      --client-name=tiny-asr --stream-name="TinyASR system audio"
    ```
  - PipeWire native, specific sink (node name from `pactl list short sinks`/`wpctl status`):
    ```sh
    pw-record --raw --format=s16 --rate=16000 --channels=1 \
      --target <sink-node-name> \
      -P '{"stream.capture.sink":true,"node.dont-fallback":true,"node.dont-reconnect":true}' -
    ```
  - With the Pulse path, choose a specific output by passing its monitor source name (for example a `<sink>.monitor` shown by `pactl list short sources`) instead of `@DEFAULT_MONITOR@`.
- **PipeWire first when available:** `parecord` is portable across classic PulseAudio and PipeWire-Pulse, but native `pw-record` plus `stream.capture.sink` is the most explicit way to guarantee a sink monitor and to control fallback. A pragmatic daemon checks whether `pactl info` reports a PipeWire server and which binaries exist, then selects accordingly. If only one path should be implemented first, the PulseAudio-compatible path (`parecord`) covers more installations; add native `pw-record` as a second backend.
- **Do not use raw ALSA/`cpal` as the primary system-audio path.** Raw ALSA sees hardware devices, not PipeWire/PulseAudio monitor ports; server-side capture is required to tap routed output. `libpulse-binding` exposes the PulseAudio API but its docs warn the API is low-level, not directly thread-safe, and has a complex mainloop/locking model; shelling out to `parecord`/`pw-record` is simpler for an MVP and avoids C linking, at the cost of parsing process output.
- **16 kHz mono conversion belongs at the server.** Request 16 kHz, 1 channel, s16le from `pw-record`/`parecord`; both servers resample/remix client streams. `pw-cat` explicitly resamples when its rate differs from the server and exposes `--quality`; `pacat` accepts `--rate`, `--channels`, and `--format`. This avoids maintaining a separate resampler and keeps the capture buffer small (16,000 samples/sec × 2 bytes = 32 KB/s). If the ASR engine wants normalized f32, convert in Rust after reading complete frames.
- **“System audio” UX:** present “Microphone” and “System audio (default output)” as primary modes, plus an optional “Specific output” picker. `@DEFAULT_MONITOR@` follows the default sink; a sink-specific choice is needed when apps play to another output. Do not label a single monitor as “all audio.”
- **Multiple simultaneous outputs:** to capture everything reliably, the user must either (a) choose one sink’s monitor, (b) capture each active monitor and mix them (risk of clock drift and double-counting), or (c) route the relevant apps to a common virtual sink (PulseAudio `module-null-sink`, PipeWire `pw-loopback`/configuration) and capture that sink’s monitor. A virtual sink does not automatically capture apps that remain on a hardware sink. The null-sink monitor pattern is documented for plumbing output to input — [PulseAudio Modules](https://www.freedesktop.org/wiki/Software/PulseAudio/Documentation/User/Modules/).
- **Bluetooth/headset behavior to expect (and document):**
  - Capturing a Bluetooth sink’s monitor captures whatever is being sent through that sink; if the headset is in A2DP mode, that is the high-quality stereo stream.
  - Capturing the monitor of the sink should not by itself link a capture stream to the headset’s microphone or trigger HFP switching; WirePlumber’s autoswitch is driven by recording from the headset device. This is an inference from the documented autoswitch trigger and monitor-port design and needs hardware verification.
  - If the user chooses the headset microphone as the input, WirePlumber may switch the headset to HFP/HSP, which degrades the output path to low-quality call audio; a simultaneous monitor capture of that sink then also reflects the HFP output. Classic Bluetooth headsets generally cannot sustain A2DP output and mic input simultaneously.
  - Use the microphone + monitor combination only when the user understands echo/feedback risks; for meeting/system-audio transcription, monitor-only capture avoids room noise and is usually the right mode.
- **Process lifecycle:** spawn capture as a child process with piped stdout; read raw PCM in a blocking thread or async pipe. On stop, SIGINT/terminate the child and reap it. If a sink disappears, prefer stopping with an error (`node.dont-fallback`) over silently switching to another sink.

### Gaps
- No test was run on Debian 13 with PipeWire-Pulse to confirm `@DEFAULT_MONITOR@` support and behavior when the default sink changes.
- Bluetooth behavior is not directly documented for monitor capture: whether monitor capture ever triggers headset profile switching, and whether hardware-offloaded Bluetooth audio appears in the monitor, remains unverified. Test with A2DP-only, HFP-only, and simultaneous headset-mic use.
- Capturing all outputs simultaneously is not a first-class feature of PipeWire/PulseAudio; clock drift and mixing strategy for multiple monitors were not investigated.
- The precise resampling quality/CPU tradeoff of `pw-record --quality` vs `parecord` on low-end Debian hardware is untested.

## Service Lifecycle, UX, Keyring, and TUI Constraints

### Takeaway
Run one resident per-user daemon that owns shortcut registration, audio capture, transcription, clipboard/paste delivery, and notifications. Make the TUI and CLI thin D-Bus clients. Use a systemd user unit tied to `graphical-session.target` (or XDG autostart where needed), keep the tray optional, and store API keys with `oo7` (host Secret Service, or the file backend plus Secret portal in sandboxes). The TUI must never be opened on the shortcut path, because taking focus would break automatic paste, and portal shortcuts are consumed by the compositor and never reach the TUI’s key reader.

### Cited Findings
- **Graphical-session lifecycle.** `graphical-session.target` is a passive user target active whenever a graphical session is running; services that should stop with the session should have `PartOf=graphical-session.target` — [systemd.special(7)](https://www.freedesktop.org/software/systemd/man/latest/systemd.special.html). The same page documents `xdg-desktop-autostart.target` for desktop environments that opt into XDG autostart — [systemd.special(7)](https://www.freedesktop.org/software/systemd/man/latest/systemd.special.html).
- **Environment caveat.** For portals and Wayland utilities, `XDG_CURRENT_DESKTOP` and `WAYLAND_DISPLAY` must be visible in the systemd user session; Arch Wiki’s portal troubleshooting recommends checking `systemctl --user show-environment` and importing these variables before the compositor starts (`systemctl --user import-environment ...`, `dbus-update-activation-environment ...`) when they are missing — [Arch Wiki: XDG Desktop Portal](https://wiki.archlinux.org/title/XDG_Desktop_Portal).
- **Portal shortcuts require a live session.** Shortcuts are bound to a portal session and to the application; activation is delivered as D-Bus signals on that session — [GlobalShortcuts docs](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.GlobalShortcuts.html). A short-lived CLI process cannot hold the shortcut session on its own.
- **Tray status.** `ksni` is a Rust implementation of the KDE/freedesktop StatusNotifierItem specification with async (Tokio by default), runtime-agnostic, and blocking options — [docs.rs/ksni](https://docs.rs/ksni/latest/ksni/). Stock GNOME Shell does not display StatusNotifierItem/AppIndicator icons without the “AppIndicator and KStatusNotifierItem Support” extension — [GNOME Shell Extensions: AppIndicator Support](https://extensions.gnome.org/extension/615/appindicator-support/).
- **Notifications.** `notify-rust` sends XDG desktop notifications over D-Bus and supports summaries, bodies, icons, timeouts, hints, and actions — [docs.rs/notify-rust](https://docs.rs/notify-rust/latest/notify_rust/). Sandboxed apps can use `ashpd::desktop::notification` — [ashpd desktop module](https://docs.rs/ashpd/latest/ashpd/desktop/index.html).
- **Ratatui/TUI input.** Ratatui is a Rust TUI library with immediate rendering; it “does not include any input handling,” and its default backend is Crossterm — [docs.rs/ratatui](https://docs.rs/ratatui/latest/ratatui/). Keystrokes handled by a compositor global shortcut do not become terminal input, so the TUI sees only keys the compositor/terminal forwards to it.
- **Keyring model.** `oo7` stores secrets through either an `org.freedesktop.Secret` D-Bus backend or an encrypted file backend compatible with libsecret. For sandboxed apps it recommends the file backend, optionally encrypted with a secret from the `org.freedesktop.portal.Secret` portal, because that avoids exposing app secrets to other applications able to talk to `org.freedesktop.Secrets`; `Keyring::new()` selects a backend automatically based on sandbox status — [docs.rs/oo7](https://docs.rs/oo7). The Secret Service API is implemented by desktop keyrings such as GNOME Keyring and KWallet — [docs.rs/secret-service](https://docs.rs/secret-service).
- **Background portal for autostart/background.** `org.freedesktop.portal.Background.RequestBackground` accepts `reason`, `autostart`, `commandline`, and `dbus-activatable`, and returns whether background/autostart was allowed; it is the sandbox-compatible way to request login startup — [Background portal docs](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.Background.html).
- **Flatpak background caveat.** A Flatpak mailing-list answer notes the Background portal can create an autostart entry for a flatpak app, but “isn’t as robust as, say, a systemd service”; a host systemd unit for the sandboxed command is possible only as an extra admin step — [Flatpak mailing list, August 2022](https://lists.freedesktop.org/archives/flatpak/2022-August/002276.html).

### Inferences
- **Process/architecture split (single binary, multiple modes):**
  - `tiny-asr daemon`: owns the D-Bus name (for example `org.example.TinyASR`), the portal sessions, audio child process, model/transcriber worker, clipboard/paste helpers, and notification deduplication.
  - `tiny-asr` (default): interactive TUI client. It calls daemon methods over D-Bus for status, selected device, start/stop, text delivery mode, API-key entry, and transcript history. It never captures audio or shortcuts itself.
  - `tiny-asr toggle|start|stop|cancel|status|devices|doctor`: CLI client for desktop custom shortcuts, scripts, and diagnostics.
  - Closing the TUI must leave the daemon running. If the daemon is not running, a CLI/TUI call should either start it via D-Bus activation/systemd or print an actionable error.
- **Systemd user unit example (native `.deb` install):**
  ```ini
  [Unit]
  Description=TinyASR dictation daemon
  After=graphical-session.target
  PartOf=graphical-session.target

  [Service]
  Type=simple
  ExecStart=%h/.local/bin/tiny-asr daemon
  Restart=on-failure
  RestartSec=2

  [Install]
  WantedBy=graphical-session.target
  ```
  Install and enable with `systemctl --user daemon-reload && systemctl --user enable --now tiny-asr.service`. If `graphical-session.target` is inactive or the service starts without `WAYLAND_DISPLAY`, an XDG autostart entry in `~/.config/autostart/` that launches `tiny-asr daemon` is the pragmatic fallback because it inherits the graphical session environment. Verify with `systemctl --user status tiny-asr` and `tiny-asr doctor`.
- **IPC and single instance:** D-Bus is preferable to a custom Unix socket because the app already needs D-Bus for portals, notifications, keyring, and desktop integration. A zbus service that requests its well-known bus name with `DO_NOT_QUEUE` gives single-instance behavior: the second daemon fails to acquire the name and exits or forwards its request to the first. D-Bus activation can start the service on demand. A `$XDG_RUNTIME_DIR` lock file is a secondary guard against races.
- **Keyring implementation:** use `oo7` as the primary API. On native installs, host Secret Service backs GNOME Keyring/KWallet; on Flatpak/Snap, let `oo7` use its file backend plus the Secret portal. Store the API key under a dedicated schema/attributes such as `service=tiny-asr`, `account=<provider>`. Non-secret settings (source, model, paste mode, shortcut metadata) go in `$XDG_CONFIG_HOME/tiny-asr/config.toml`; never write the API key there or in logs, crash reports, or TUI scrollback. If the keyring is locked, prompt to unlock; if unavailable, keep the key in memory for the session only rather than falling back to plaintext.
- **Tray policy:** make the tray optional and auto-disable it if `org.kde.StatusNotifierWatcher` is absent (common on stock GNOME). `ksni` can expose status, toggle, paste-last, settings/open-TUI, and quit. Notifications and the global shortcut remain the primary UX.
- **Notification policy:** notify on state transitions (listening, transcribing, done/failed) and copy/paste outcome, but do not put the full transcript in notification bodies by default, because lock-screen and notification-history surfaces may persist it. Use notification actions only where the server supports them; portal availability varies.
- **TUI constraints in detail:**
  - Never open a terminal window or focus the TUI in response to the global shortcut. Doing so steals focus from the target app, so auto-paste would paste into the TUI/terminal or fail. Run transcription and paste silently in the daemon, with notifications as feedback.
  - The global shortcut combination will not arrive as a TUI key event; the TUI should display its status and offer separate, non-conflicting controls (for example `Ctrl+R` to start/stop from within the TUI). Tell users not to bind a key they need to type inside the TUI’s text fields as a global shortcut.
  - If the TUI has focus and the user presses the global shortcut, auto-paste targets the terminal. Either force clipboard-only for triggers originating while a TUI is attached, warn in the UI, or document that auto-paste inserts into whichever window has focus. There is no portable way to detect focus from the daemon.
  - Keep the TUI “light”: no inline waveform at high frame rate; poll/stream compact status and optional partial transcript over D-Bus; push rendering updates at a modest rate and redraw only on changes. This is a design inference from ratatui’s immediate-rendering model.
  - For headless/SSH or TTY-only sessions, the TUI should still start and report which desktop features are unavailable; audio may work if the user’s PipeWire/Pulse server is reachable, but clipboard/paste and shortcuts will not.

### Gaps
- No measurement of idle RSS/CPU for a Rust daemon embedding Tokio, zbus, and portal sessions versus a smaller CLI-only helper was performed; “light” must be validated with `/proc` or systemd memory accounting.
- Actual availability and behavior of `graphical-session.target` on Debian 13 GNOME and Plasma 6.3, and whether `WAYLAND_DISPLAY` is present in the systemd user manager environment, were not tested.
- KWallet’s Secret Service behavior on Trixie when the wallet is locked or unavailable, and oo7’s file/Secret-portal backend under KDE Flatpak, were not verified.
- D-Bus activation plus systemd service interplay on Debian 13 was not tested; one activation mechanism should be chosen and documented to avoid duplicate daemons.

## Sandboxing and Wayland Security: Forced Compromises and User Documentation

### Takeaway
Wayland deliberately prevents unfocused apps from reading keys or injecting input; portals make both features possible with per-app user consent. Flatpak and strict Snap builds therefore get portal shortcuts, clipboard, microphone/system audio through a sound-server socket, and sandboxed secret storage—but not host systemd units, host `/dev/uinput`, or broad host keyring access. Ship a native `.deb` for the full feature set and treat Flatpak/Snap as clipboard-first, portal-consent builds.

### Cited Findings
- **Flatpak default isolation.** Flatpak apps by default have no host files beyond runtime/app/`~/.var/app/$FLATPAK_ID`/`$XDG_RUNTIME_DIR/app/$FLATPAK_ID`, no network, no device nodes, no X11/system D-Bus/PulseAudio, and filtered session D-Bus access. Default session-bus policy allows owning the app’s own ID/namespaces and talking only to patterns of its own ID, the bus itself, and `org.freedesktop.portal.*` — [Flatpak Sandbox Permissions](https://docs.flatpak.org/en/latest/sandbox-permissions.html).
- **Flatpak permissions relevant to TinyASR.**
  - `--socket=wayland`, `--socket=x11`, or `--socket=fallback-x11` (the latter should accompany `--socket=wayland` for Wayland-native apps) — [Flatpak Sandbox Permissions](https://docs.flatpak.org/en/latest/sandbox-permissions.html).
  - `--socket=pulseaudio` grants PulseAudio access, including microphone input, output/playback, MIDI, and ALSA `/dev/snd` devices; Flatpak calls it potentially sensitive — [Flatpak Sandbox Permissions](https://docs.flatpak.org/en/latest/sandbox-permissions.html).
  - `--device=all` exposes devices; newer `--device=input` and `--device=usb` are narrower options. Device permissions are static — [Flatpak Sandbox Permissions](https://docs.flatpak.org/en/latest/sandbox-permissions.html).
  - Talking to a named D-Bus service requires `--talk-name=NAME`; `--socket=session-bus` or system-bus disables filtering and is a security risk — [Flatpak Sandbox Permissions](https://docs.flatpak.org/en/latest/sandbox-permissions.html).
- **Flatpak keyring practice.** Flathub review guidance says apps needing app-owned secret storage should use the Secret portal and its per-app master secret rather than requesting `--talk-name=org.freedesktop.secrets`, which grants broad access to the host keyring — [Flathub PR #19 discussion](https://github.com/flathub/com.squidservers.SquidServers/pull/19), [oo7 docs](https://docs.rs/oo7). A 2023 portal issue says KWallet supports `org.freedesktop.secrets` but the Secret portal itself was GNOME-only at that time; maturity on KDE should be checked — [xdg-desktop-portal issue #970](https://github.com/flatpak/xdg-desktop-portal/issues/970).
- **Snap portals.** To use XDG desktop portals from a snap, the snap needs the `desktop` interface (which gives access to portals) and must actually call portal APIs; the `desktop` interface is auto-connected — [Snap: XDG Desktop Portals](https://snapcraft.io/docs/explanation/snap-development/xdg-desktop-portals/), [Snap: desktop interface](https://snapcraft.io/docs/reference/interfaces/desktop-interface/).
- **Snap audio.** `audio-record` allows microphone/recording access via the system audio service, is disabled by default, is a companion to `audio-playback`, and must be connected manually (`sudo snap connect <snap>:audio-record`). Snapd’s audio mediation only verifies that the snap is connected to `audio-record`, not which command uses it — [Snap: audio-record interface](https://snapcraft.io/docs/reference/interfaces/audio-record-interface/).
- **Snap uinput.** The `uinput` interface allows writing `/dev/uinput` for arbitrary input-device emulation. It is super-privileged, not auto-connected, and snapd will not install udev rules to make `/dev/uinput` world-writable — [Snap: uinput interface](https://snapcraft.io/docs/reference/interfaces/uinput-interface/).
- **Snap secrets.** Both the Secret portal and `password-manager-service` exist; Snap docs recommend the Secret portal because it limits access to secrets owned by the application and provides a per-app master secret, requiring `xdg-desktop-portal` 1.5.0+ — [Snap: XDG Desktop Portals](https://snapcraft.io/docs/explanation/snap-development/xdg-desktop-portals/).
- **Snap autostart.** A snap app can declare `autostart: <desktop-file>` and ship a desktop file under `$SNAP_USER_DATA/.config/autostart`; snapd starts the app with the user’s desktop session, using arguments from the file’s `Exec=` line — [The snap format](https://snapcraft.io/docs/the-snap-format).
- **Wayland policy.** Global shortcuts and RemoteDesktop are mediated by portals and user dialogs; GNOME’s shell D-Bus interface is private/restricted and `Eval` is disabled outside unsafe mode — [GlobalShortcuts docs](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.GlobalShortcuts.html), [RemoteDesktop docs](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.RemoteDesktop.html), [GNOME Discourse](https://discourse.gnome.org/t/terminal-command-to-open-app-drawer-and-switch-between-applications/8226).
- **uinput is a policy bypass.** Because `/dev/uinput` permits arbitrary input injection, using it moves the trust decision from the compositor/portal to device permissions and a daemon — [Snap: uinput interface](https://snapcraft.io/docs/reference/interfaces/uinput-interface/).

### Inferences
- **Capability matrix by install channel:**
  | Capability | Native `.deb` (recommended) | Flatpak | Strict Snap |
  |---|---|---|---|
  | Global shortcut | GlobalShortcuts portal (GNOME 48+/KDE); X11 grab on X11 | GlobalShortcuts portal through default portal D-Bus access; relies on app ID | `desktop` interface + portal APIs (if host portal supports them) |
  | Clipboard | `wl-copy`/`xclip` | `wl-copy` with Wayland socket; X11 via fallback socket | Wayland/X11 plugs + portal-compatible tools |
  | Auto-paste | RemoteDesktop portal or X11 xdotool; optional opt-in ydotool | RemoteDesktop portal only; no host uinput | RemoteDesktop portal only; `uinput` super-privileged, not auto-connected |
  | Audio | PipeWire/PulseAudio directly | `--socket=pulseaudio` (broad permission) | `audio-record` + `audio-playback`, audio-record manually connected |
  | API keys | Host Secret Service via oo7 | Secret portal + oo7 file backend; do not request host keyring | Secret portal; or `password-manager-service` if unavoidable |
  | Autostart | systemd user unit | Background portal autostart (user can deny) | `autostart` desktop file / snapd session integration |
  | Tray | SNI on KDE; needs extension on GNOME | Requires extra D-Bus talk-name for StatusNotifierWatcher and host support | Likely fragile; do not depend on it |
  | Notifications | `notify-rust` or portal | `ashpd` notification portal | Portal/desktop integration |
- **Flatpak manifest direction:** request only `--socket=wayland`, `--socket=fallback-x11`, `--socket=pulseaudio`, and network as needed; make network optional if local models are supported. Do not request `--socket=session-bus`, `--device=all`, or `--talk-name=org.freedesktop.secrets`. Portal APIs are already reachable by default. Treat the Background portal autostart as best-effort and explain how to launch the app manually if background/autostart is denied. Tray support should be omitted or gated behind an optional add-on.
- **Snap direction:** set plugs for `desktop`, `audio-playback`, `audio-record`, and `network`; document that `audio-record` is not auto-connected. Do not request `uinput`. If system-audio monitor capture is permitted through `audio-record` on the target PipeWire host, it should work like any Pulse-compatible capture, but this is unverified.
- **Security/privacy documentation the app should ship:**
  1. **Permission explanation:** why global shortcuts need a portal permission; why auto-paste asks for “remote control”/keyboard access via RemoteDesktop; why microphone/system-audio capture is sensitive; why the app never asks for root.
  2. **System audio scope:** monitor capture records what is played to the selected/default output, which can include calls, notifications, password-manager feedback, and other private audio. It cannot hear room speech; microphone mode can.
  3. **Clipboard persistence:** dictated text on the clipboard may be stored by clipboard managers/history tools; `--sensitive` is only a hint, and automatic paste typically requires leaving the transcript on the clipboard. Offer explicit “clear clipboard” and optional history-off defaults.
  4. **No transcript logging by default:** logs contain state/errors and never transcript text or API keys. If history is offered, store it under XDG state/data with `0600` and make it opt-in.
  5. **Auto-paste trust:** automatic paste synthesizes Ctrl+V into whatever window is focused, potentially terminals, password managers, or the TUI; the manual clipboard path is always available. The user must opt in.
  6. **`ydotool`/uinput warning (native only):** clearly state it requires `/dev/uinput` access, typically root or a persistent udev rule, and that any process with that access can inject arbitrary input. Do not suggest world-writable `/dev/uinput`; present it only for users who accept the risk.
  7. **Sandbox limitations:** list which features are unavailable/limited in Flatpak/Snap (auto-paste with uinput, host keyring, systemd service, tray on GNOME, possibly autostart).
  8. **Wayland vs X11 differences:** global shortcuts through a user-configurable dialog; paste shortcut may differ by app; XWayland apps are a separate compatibility category; on GNOME before 48, use a custom desktop shortcut.

### Gaps
- Whether Flatpak’s `--socket=pulseaudio` exposes sink monitor sources under PipeWire in practice on Trixie was not verified; the docs only say it grants PulseAudio access including input/output.
- Snap GlobalShortcuts/RemoteDesktop behavior through the `desktop` interface on GNOME 48/KDE 6.3 was not tested, and Snap’s portal support depends on the host `xdg-desktop-portal`.
- Flathub policy for a background dictation daemon requesting RemoteDesktop keyboard permission and GlobalShortcuts was not reviewed; expect manual moderation.
- KDE’s Secret portal support in current Trixie/KDE releases remains uncertain from the older issue; `oo7` backend behavior under KDE Flatpak needs testing.

## Recommended Implementation Approach and Graceful Degradation

### Takeaway
Build a single Rust binary with a portal-first daemon, D-Bus IPC, and CLI/TUI clients. Use `ashpd` for GlobalShortcuts and RemoteDesktop, `wl-copy`/`xclip` for clipboard, `xdotool`/X11 grabs on X11, `pw-record`/`parecord` for audio, `oo7` for secrets, and `ratatui` for the TUI. Ship a native Debian package first; add optional opt-in privileged paste backends and sandbox packaging later. Every feature should have an explicit fallback state shown in `tiny-asr doctor` and the TUI.

### Cited Findings
- **Portal crate.** `ashpd` 0.14.3 is an async Rust wrapper around XDG portal D-Bus interfaces built on `zbus`; it provides `GlobalShortcuts`, `RemoteDesktop`, `Background`, `Notification`, `Secret`, and host app registration — [ashpd docs](https://docs.rs/ashpd/latest/ashpd/), [ashpd desktop module](https://docs.rs/ashpd/latest/ashpd/desktop/index.html), [register_host_app](https://docs.rs/ashpd/latest/ashpd/fn.register_host_app.html).
- **Secrets crate.** `oo7` 0.7.3 is async-only and supports host Secret Service (`zbus`/D-Bus) and encrypted file backends; it automatically chooses based on sandbox state and offers migration from host secrets to sandbox files — [oo7 docs](https://docs.rs/oo7).
- **TUI crates.** Ratatui 0.30.2 recommends adding `ratatui` and `crossterm`; it handles rendering and terminal setup, not key handling — [ratatui docs](https://docs.rs/ratatui/latest/ratatui/).
- **Tray/notification crates.** `ksni` 0.4.0 implements StatusNotifierItem; `notify-rust` 4.19.1 sends XDG notifications — [ksni docs](https://docs.rs/ksni/latest/ksni/), [notify-rust docs](https://docs.rs/notify-rust/latest/notify_rust/).
- **X11 crates.** `global-hotkey` is X11-only on Linux; `x11rb` provides X11 bindings and an `xtest` feature — [global-hotkey docs](https://docs.rs/global-hotkey/latest/global_hotkey), [x11rb docs](https://docs.rs/x11rb/latest/x11rb/).
- **Audio crate/CLI options.** `pw-record` supports raw s16 at 16 kHz mono with `--target` and `-P` properties; `parecord` supports `--device=@DEFAULT_MONITOR@`, `--rate`, `--channels`, `--format`, and `--raw` — [pw-cat(1)](https://docs.pipewire.org/page_man_pw-cat_1.html), [pacat(1)](https://man.archlinux.org/man/pacat.1.en). `libpulse-binding` is available for native PulseAudio integration but documents its complexity and thread-safety constraints — [libpulse-binding docs](https://docs.rs/libpulse-binding/latest/libpulse_binding/).
- **Tools already validated by their maintainers:** `wl-copy`/`xclip` own clipboard selections in background processes; `xdotool` sends XTEST input; `wtype` requires virtual-keyboard protocol; `ydotool` requires `uinput` and `ydotoold` — [wl-copy(1)](https://man.archlinux.org/man/extra/wl-clipboard/wl-copy.1.en), [xclip(1)](https://man.archlinux.org/man/xclip.1.en), [xdotool(1)](https://man.archlinux.org/man/xdotool.1.en), [wtype README](https://github.com/atx/wtype), [ydotool README](https://github.com/ReimuNotMoe/ydotool).

### Inferences

**Suggested crate set (run `cargo add` and let Cargo resolve current compatible versions):**
- `tokio` (async runtime)
- `zbus` (D-Bus service/clients; also re-exported by ashpd/oo7)
- `ashpd` 0.14.x (portals: global_shortcuts, remote_desktop, background, notification, secret)
- `oo7` 0.7.x (keyring)
- `serde`, `toml` or `serde_json` (non-secret config)
- `ratatui` 0.30.x + `crossterm` (TUI)
- `notify-rust` 4.x (native notifications; use ashpd notification portal in sandbox builds)
- `ksni` 0.4.x (optional tray)
- `global-hotkey` or `x11rb` (X11 shortcut backend; `x11rb` with XTEST for paste if desired)
- `anyhow`/`thiserror`, `tracing`, `tracing-subscriber`, `directories` or `etcetera` for XDG paths
- `clap` (subcommands)

**Daemon backend selection logic:**
1. **Session detection:** read `XDG_SESSION_TYPE`, `WAYLAND_DISPLAY`, `DISPLAY`, `XDG_CURRENT_DESKTOP`, and D-Bus `org.freedesktop.portal.Desktop` availability.
2. **Shortcuts:**
   - Wayland + portal interface present: `register_host_app("io.github.example.TinyASR")` (native builds only) → GlobalShortcuts session → `ListShortcuts` or `BindShortcuts` for all actions → listen for `Activated`.
   - X11: grab configured hotkey with X11 backend; no user portal dialog.
   - Otherwise: no in-app shortcut; status clearly says “Bind `tiny-asr toggle` in your desktop’s custom shortcuts.”
3. **Clipboard:** if Wayland (`WAYLAND_DISPLAY` set), spawn `wl-copy -t 'text/plain;charset=utf-8'` (or `--type text/plain`); if X11 (`DISPLAY` set), spawn `xclip -selection clipboard -i`; if both exist on a Wayland session, prefer `wl-copy` so native Wayland apps see it. Verify helper availability and surface errors.
4. **Auto-paste (disabled by default):**
   - X11: `xdotool key --clearmodifiers ctrl+v`.
   - Wayland GNOME/KDE: RemoteDesktop keyboard-only session, with `persist_mode=2`, token persistence, and `NotifyKeyboardKeysym`/`NotifyKeyboardKeycode`.
   - Wayland wlroots: optional `wtype -M ctrl v -m ctrl` or paste chord equivalent; only if `wtype` succeeds in a capability check.
   - Optional advanced native-only: `ydotool key 29:1 47:1 47:0 29:0` when `ydotoold` is reachable and the user explicitly enables it.
   - Otherwise fallback: transcript on clipboard, notification “Copied — press Ctrl+V to paste.”
5. **Audio:**
   - If PipeWire server and `pw-record` available: use `pw-record` for both microphone (`--target <source>`) and system audio (`--target <sink>` plus `stream.capture.sink=true`, `node.dont-fallback=true`, `node.dont-reconnect=true`); enumerate choices from `pactl`/`wpctl`.
   - Else if `parecord`/`pactl` available (classic PulseAudio or PipeWire fallback): use `parecord --raw --device=@DEFAULT_SOURCE@` or `--device=@DEFAULT_MONITOR@`, with an optional specific source name.
   - Always request `--rate=16000 --channels=1 --format=s16le` (Pulse) or `--rate=16000 --channels=1 --format=s16` (PipeWire) and read raw bytes from stdout. If no capture tool is available, report the package names to install rather than falling back to raw ALSA.
   - Default selection: “Microphone” uses the default source; “System audio” uses the default sink monitor. Offer a device picker with human-readable descriptions from `pactl`/`wpctl`.
6. **Secrets:** `oo7::Keyring::new()`; store key under `service=tiny-asr` and provider name. On failure, offer session-memory-only entry. Never persist keys in config, TUI history, logs, or command-line arguments.

**D-Bus interface sketch (for CLI/TUI clients):**
- Bus name: `org.example.TinyASR` (or `io.github.example.TinyASR` if matching app ID is preferred). Object `/org/example/TinyASR`.
- Methods: `Toggle()`, `Start()`, `Stop()`, `Cancel()`, `GetStatus() -> (state, source, mode, last_error)`, `ListDevices() -> ...`, `SetSource(kind, id)`, `SetDeliveryMode(clipboard_only|paste)`, `PasteLast()`, `ClearClipboard()`, `ShowSettings()`.
- Signals: `StateChanged(state)`, `TranscriptReady(text, delivered_via)`, `ErrorOccurred(message)`, `ShortcutBindingsChanged(...)`.
- CLI/TUI connect to the well-known name; the daemon owns portal sessions and long-lived resources. If no daemon is running, systemd/D-Bus activation starts it.

**Feature/degradation matrix:**
- **GNOME 48+ Wayland:** portal shortcut via `ashpd` + app ID + `.desktop`; clipboard via `wl-copy`; optional auto-paste via RemoteDesktop portal (expect first-run consent, possible re-prompts); audio via PipeWire/Pulse; notifications via `notify-rust`; tray unavailable without user extension; systemd user unit after `graphical-session.target`.
- **KDE Plasma 6.3 Wayland:** portal shortcut via `ashpd`; KGlobalAccel is internal/optional fallback only; clipboard via `wl-copy`; optional auto-paste via RemoteDesktop portal with token handling and prompt fallback; audio via PipeWire/Pulse; tray via `ksni`; notifications via `notify-rust`.
- **X11 (GNOME/KDE/other):** X11 global hotkey via `global-hotkey` or `x11rb`; clipboard via `xclip`; auto-paste via `xdotool`; audio through Pulse/PipeWire; no portal consent needed.
- **GNOME pre-48 Wayland / other non-portal Wayland:** no app-created shortcut; user manually binds `tiny-asr toggle`; clipboard via `wl-copy`; auto-paste unavailable unless user opts into `ydotool` (not default); audio normal.
- **wlroots compositor (Sway/Hyprland):** portal support varies; use compositor keybinding to `tiny-asr toggle` as the reliable path; clipboard via `wl-copy`; paste optionally via `wtype`; audio normal.
- **Flatpak/Snap:** portal shortcuts and clipboard; audio via allowed socket/plug; no systemd user unit, no host keyring talk if avoidable, no uinput/ydotool; autostart via Background portal or snap autostart; TUI works inside sandbox terminal but D-Bus naming follows app ID.
- **Headless/SSH:** diagnostics explain missing desktop session; transcription from file/stdin can remain useful, but global shortcuts, clipboard, and auto-paste are unavailable.

**Diagnostics command (`tiny-asr doctor`) checks:**
- Session (`XDG_SESSION_TYPE`, `WAYLAND_DISPLAY`, `DISPLAY`, `XDG_CURRENT_DESKTOP`).
- D-Bus session bus and portal (`org.freedesktop.portal.Desktop`), GlobalShortcuts/RemoteDesktop interface versions, host app registration result.
- `.desktop` file name/install path; whether portal reports the expected app ID.
- `wl-copy`, `xclip`, `xdotool`, `wtype`, `ydotool`, `ydotoold`, `pw-record`, `parecord`, `pactl`, `wpctl`, `systemctl --user is-active graphical-session.target`.
- Keyring backend availability and locked state.
- Audio devices/sources and whether system-audio monitor capture produces non-silent PCM.

**Phased rollout:**
1. **MVP (native Debian):** daemon + D-Bus IPC + CLI/TUI; PipeWire/Pulse capture (mic + @DEFAULT_MONITOR@/pw-record); clipboard-only delivery; GlobalShortcuts portal and manual-shortcut instructions; systemd user unit; oo7 keyring; notifications; doctor command.
2. **Wayland auto-paste:** RemoteDesktop keyboard-only session with `persist_mode=2`, token storage, rotated-token handling, and graceful denial fallback.
3. **X11 parity:** native X11 hotkey + xclip + xdotool; optional x11rb direct implementation to avoid external tools.
4. **Optional advanced backend:** opt-in ydotool backend for native installs with explicit security warning and no automatic permission changes.
5. **Packaging:** `.deb` with desktop file and recommended dependency list; Flatpak manifest limited to portal/audio permissions; Snap only if telemetry shows demand and portal behavior is validated.

### Gaps
- No implementation or benchmark was performed; memory/CPU figures for the proposed daemon/TUI split are unknown.
- RemoteDesktop portal and GlobalShortcuts behavior on actual Trixie GNOME 48/Plasma 6.3 images must be validated before advertising automatic paste as production-ready.
- The choice of D-Bus service name versus app ID/Flatpak naming requires testing across native and sandboxed installs.
- Debian packaging policy details (which helper binaries should be `Depends` versus `Recommends`, and whether shipping desktop files and systemd user units under `/usr` is acceptable for a given upload) were not researched.
