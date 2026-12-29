# AGENTS.md

## Project summary

- `mg-asr` is a GPL-3.0-or-later, CPU-first Debian 13 desktop speech-recognition app built on TinyASR. It supports English and Persian from audio files, microphones, and PipeWire/Pulse system-audio monitors.
- The architecture is one Rust workspace building a primary `mg-asr` binary with daemon, TUI, and CLI modes. A resident per-user daemon owns TinyASR sessions, audio capture, shortcuts, and delivery; the TUI and CLI are thin JSON-over-D-Bus clients.
- The implementation plan is normative: `docs/local_docs/plans/tinyasr-desktop-plan.md`. Task 0.1 scaffolds the Cargo workspace.

## Stack and architecture

- Rust 2024, MSRV 1.89, resolver 3. The MSRV is 1.89 because the pinned TinyASR revision `39021c5372df3d311c9968583c60331e03ab097b` uses AVX-512/target features stabilized only in Rust 1.89 on x86_64 (`rust-toolchain.toml` pins 1.89.0; Debian 13's rustc 1.85 cannot build it). Pin `tinyasr` to git rev `39021c5372df3d311c9968583c60331e03ab097b` and `sherpa-onnx` to `=2.0.4`. Planned libraries include `ratatui`/`crossterm`, `zbus`/`ashpd`, `tokio`, `clap`, `serde`/`toml`, `oo7`, `reqwest`, `ort`/`tokenizers`, and `llama-cpp-2`. Runtime is Rust-only: no Python, Node, Java, or Electron.
- Planned crate boundaries are defined in the plan's "Working Conventions and File Map". `mg-asr-core` holds shared contracts only; `mg-asr-engine` owns `AsrBackend` and TinyASR adapters; audio, post-processing, session runtime, desktop integration, TUI, binary wiring, and benchmarks are separate crates. Do not leak upstream TinyASR types outside `mg-asr-engine`; adapt API mismatches inside that crate.
- D-Bus contract: service `org.mgasr.MgAsr`, object `/org/mgasr/MgAsr`, interface `org.mgasr.MgAsr1`, with JSON strings across the boundary. Default `tui` attaches to the daemon; `tui --embedded` is standalone. Shortcut paths must never open a TUI. File transcription must keep working without a desktop session or D-Bus.
- Immutable raw words are the source of truth. Normalization, English insert-only punctuation, optional async Persian punctuation, and optional guarded Phase 5 rewrites are derived layers. Failures or disabled stages retain raw/normalized text; `Finished` and raw display never wait for async work.
- Engine audio is always 16 kHz mono `f32` in `[-1, 1]`; capture requests 16 kHz mono `s16le` from the audio server and converts. Never capture system audio from raw ALSA. One TinyASR language per session; a language switch creates a fresh session on already-loaded models without reloading model files.

## Validation gates and commands

Run from the repository root. The plan requires every task to pass:

- `cargo fmt --all -- --check`
- `cargo clippy --offline --locked --workspace --all-targets -- -D warnings`
- `dbus-run-session -- cargo test --offline --locked --workspace`
- The tests for the crates touched by the task; use the full workspace test command above where the task/phase gate requires it.

Single-test form used by the plan: `cargo test -p mg-asr-core --test transcript` (generally `-p <crate> --test <name>`).

- Keep default `cargo test --workspace` fast and deterministic with fake external helpers. Real-model, real-audio, hardware, and selected desktop tests use `#[ignore]` and run explicitly, for example:
  - `MG_ASR_MODEL_DIR=/usr/local/share/tinyasr/models cargo test -p mg-asr-engine --test native -- --ignored`
  - `MG_ASR_EN_PUNCT_DIR="$PWD/models/en-punctuation" cargo test -p mg-asr-post --test english_punctuation -- --ignored`
- D-Bus service tests require a private session bus: `dbus-run-session -- cargo test --offline --locked -p mg-asr-desktop --test dbus_service`.
- Performance runs use release builds, four-CPU affinity, and real fixtures: `taskset -c 0-3 cargo run --release -p mg-asr-bench -- engine --audio bench/fixtures/en.wav --lang en --threads 4 --beam 4` (run the `fa` and configuration variants too).
- Packaging verification: `bash tools/verify-deb.sh`.
- Hard performance gates include RTF ≤ 0.35 and stop-to-final p95 ≤ 300 ms on the 4-logical-CPU floor; idle RSS ≤ 160 MiB with the English pack and ≤ 100 MiB with post-processing disabled. Record actual measurements and revision evidence in `bench/results/`; never replace failed measurements with estimates.

## Conventions and invariants

- Follow the plan's phase order and exit gates: v1.0 is Phases 0–4; v1.1 is Phase 5. Do not start a dependent phase before earlier gates have recorded evidence. Phase 0 desktop validation on all four targets (GNOME 48 and KDE Plasma 6.3, each on X11 and Wayland) is release-blocking.
- Identifiers are exact: binary/crate `mg-asr`; portal/D-Bus app ID and service `org.mgasr.MgAsr`; object `/org/mgasr/MgAsr`; interface `org.mgasr.MgAsr1`; desktop file `org.mgasr.MgAsr.desktop`.
- XDG paths: config `$XDG_CONFIG_HOME/mg-asr/config.toml`; state `$XDG_STATE_HOME/mg-asr/` mode `0700`; user models `$XDG_DATA_HOME/mg-asr/models/`. Model resolution order is `MG_ASR_MODEL_DIR`, user models, `/usr/share/mg-asr/models`, `/usr/local/share/tinyasr/models`.
- Secrets belong only in Secret Service via `oo7` (service `mg-asr`, account `provider:<name>`). Never put keys in TOML, logs, notifications, CLI arguments, or exported JSON; only the explicit Phase 5 test seam may use an in-memory store.
- Never send transcript text to stdout/stderr logs, notification bodies, or state files. Only explicit export actions write transcripts. `--debug-transcripts` is opt-in, stderr-only output. There is no hidden transcript history.
- Delivery defaults to clipboard. Auto-paste is opt-in on all four targets; failure keeps the clipboard copy. Do not add `ydotool`/`uinput` or `wtype` paths. Live typing is out of scope.
- Lock language, input, and post-processing settings while a session is active. Do not add runtime model downloads; optional models ship as a separate data package.
- Do not commit model binaries. Acquisition is via manifest-pinned URLs and SHA-256 verification in release tooling, not the runtime.

## Gotchas

- The report and research notes are exploratory background and contain stale placeholders such as `tiny-asr`, `org.example.TinyASR`, `io.github.example.TinyASR`, transcript-history suggestions, and session-only key fallback. When they conflict with the implementation plan, the plan's Settled Decisions and Global Constraints win.
- Never transcribe long files through whole-file `tinyasr-file-core`; it loads the converted recording into RAM (roughly 230 MB per audio hour). Use the streaming native/session path or the child streaming path in 100 ms chunks.
- If a chosen microphone or sink disappears mid-session, stop with a visible error. Never reconnect or silently switch devices. A system-audio monitor is one specific sink (or the default sink at Start), never "all system audio".
- Wayland pipeline order matters: call `register_host_app("org.mgasr.MgAsr")` before portal calls; bind all GlobalShortcuts actions together and treat returned triggers as authoritative. Wayland auto-paste requires a keyboard-only RemoteDesktop session, first-use consent, and an atomically rotated `0600` restore token; otherwise fall back to clipboard and manual `mg-asr toggle`.
- Pass clipboard text on stdin, never argv (privacy and leading `-` handling). `wl-copy`/`xclip` may stay alive to own the selection after a successful copy; do not kill a successful helper. Make clipboard and export paths safe for newlines, control characters, and megabyte-sized text.
- A daemon started without `WAYLAND_DISPLAY`/`DISPLAY` or over SSH must not panic or hang. It should still serve D-Bus and `doctor`, report missing desktop capabilities, and leave file/CLI workflows usable.

## References

- `docs/local_docs/plans/tinyasr-desktop-plan.md` — normative implementation plan, interfaces, file map, task order, invariants, and gates. Read the relevant task and phase gate before editing.
- `docs/local_docs/reports/TinyASR desktop speech plan.md` — product rationale and architecture tradeoffs; older naming and UX details may be superseded by the plan.
- `docs/local_docs/research_notes/TinyASR desktop speech plan/` — supporting evidence and pitfalls: `tinyasr_runtime.md`, `debian_desktop_integration.md`, `english_postprocessing.md`, and `persian_postprocessing.md`. Treat as research input, not current contracts.
