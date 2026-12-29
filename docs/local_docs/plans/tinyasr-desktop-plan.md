# mg-asr Desktop Speech Recognition Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build a GPL-3.0-or-later, CPU-first Debian speech-recognition app on TinyASR that supports English and Persian from files, microphone, and system audio, with a light TUI, global shortcuts, clipboard delivery, opt-in auto-paste, and a layered post-processing pipeline.

**Architecture:** One Rust workspace builds one `mg-asr` binary with daemon, TUI, and CLI modes. A resident per-user daemon owns TinyASR sessions, audio capture, shortcuts, and delivery; the TUI and CLI are thin clients over a JSON-over-D-Bus API. All recognition output is kept as an immutable raw word stream; normalization, punctuation, and later rewrites are derived layers that can fail or be disabled without losing raw text.

**Tech Stack:** Rust 2024 (MSRV 1.89, required by the pinned TinyASR revision), `tinyasr` pinned to rev `39021c5372df3d311c9968583c60331e03ab097b`, `sherpa-onnx = "=2.0.4"` for English punctuation, `ort` + `tokenizers` for the optional Persian punctuation pack, `ratatui`/`crossterm`, `zbus`/`ashpd`, `tokio`, `clap`, `serde`, `toml`, `oo7`, `reqwest`, `llama-cpp-2`, `ffmpeg`, PipeWire/Pulse command-line capture, systemd/XDG autostart, Debian packaging.

**Spec:** `reports/TinyASR desktop speech plan.md` plus the Settled Decisions and Global Constraints below (confirmed 2026-12-29).

## Settled Decisions

- **Target:** Debian 13, GNOME 48 and KDE Plasma 6.3, each on X11 and Wayland. All four sessions are release-blocking targets.
- **License/distribution:** GPL-3.0-or-later, public source, native `.deb` first. No Flatpak/Snap in this plan.
- **Runtime:** Rust-only at runtime; no Python, Java, Electron, or Node. Native TinyASR linkage is primary; the installed `/usr/local/libexec/tinyasr/tinyasr-listen-core` is the fallback.
- **Performance:** CPU-first; 4-core/8 GB floor; GPU optional. Raw finalized text appears within about 300 ms of stopping speech; heavy work is asynchronous or on demand.
- **Language:** Explicit `en` or `fa` per session, persisted last-used language, TUI toggle, dedicated EN/FA shortcuts; no language auto-detection.
- **Dictation:** Toggle-to-talk by default; optional push-to-talk. Clipboard is the default delivery. Auto-paste is opt-in on all four targets; Wayland uses the RemoteDesktop portal with consent, and clipboard-only is always the fallback.
- **Audio:** File input, microphone, and system audio from a PipeWire sink monitor (default output or a specific output).
- **Writing:** Finalized-text clipboard/paste only. No live typing into other applications.
- **Post-processing:** Immutable raw words → deterministic normalization → fast insert-only punctuation → optional local LLM → optional cloud. English punctuation runs automatically; Persian normalization runs automatically, Persian neural punctuation is opt-in and asynchronous; generative/cloud rewrites are opt-in. The whole pipeline can be disabled globally or per session.
- **TUI:** Session dashboard with live partial/final text, state display, Raw/Processed view toggle, and explicit Save, Copy, Save + Copy, Restart, and Discard actions. No inline editor, no hidden history.
- **Output/privacy:** UTF-8 text by default; optional JSON with raw and processed segments, timestamps, language, and processing status. No transcript text in logs, notifications, or crash output unless an explicit debug option is enabled.
- **v1.1 providers:** One OpenAI-compatible cloud adapter with configurable base URL, model, and key; presets for OpenCode, DeepSeek, OpenAI, and custom endpoints. Config lives in XDG TOML; keys live in Secret Service via `oo7`. Anthropic native API is deferred.
- **Phases:** v1.0 = Phases 0–4. v1.1 = Phase 5 (local/cloud generative polish).

## Global Constraints

- Every task must pass `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and the workspace tests it touches. Commit after each task.
- Engine audio is always 16 kHz mono `f32` in `[-1, 1]`; capture requests 16 kHz mono `s16le` from the audio server and converts to `f32`. Never capture system audio from raw ALSA.
- One TinyASR language per session. Switching language creates a fresh session on the same loaded models; it must not reload model files.
- Working identifiers: binary/crate `mg-asr`, portal/D-Bus app ID `org.mgasr.MgAsr`, D-Bus service `org.mgasr.MgAsr`, object `/org/mgasr/MgAsr`, interface `org.mgasr.MgAsr1`, desktop file `org.mgasr.MgAsr.desktop`.
- XDG paths: config `$XDG_CONFIG_HOME/mg-asr/config.toml`; state `$XDG_STATE_HOME/mg-asr/` (mode `0700`); user models `$XDG_DATA_HOME/mg-asr/models/`. System models resolve in order: `MG_ASR_MODEL_DIR`, user models, `/usr/share/mg-asr/models`, `/usr/local/share/tinyasr/models`.
- Secrets never appear in TOML, logs, notifications, CLI arguments, or exported JSON. API keys go through `oo7`; only the explicit Phase 5 test seam may use an in-memory store.
- Transcript text never goes to stdout/stderr logs, notification bodies, or state files. Only explicit export actions write transcripts. `--debug-transcripts` is opt-in and stderr-only.
- Shortcut behavior: toggle starts if idle and stops if listening. Language-specific shortcuts start that language when idle and stop an active session when pressed again. Settings (language, input, post-processing) are locked while a session is active.
- Avoid `ydotool`/`uinput` and `wtype`; neither is a supported path on stock GNOME/KDE Wayland. Do not add transient model downloads at runtime; optional models ship as a separate data package.
- Phase 0 failures on any of the four desktop targets block the dependent phase; record evidence in the matrix rather than silently substituting a weaker behavior.

## Working Conventions and File Map

| Path | Responsibility |
|---|---|
| `crates/mg-asr-core/` | Shared contracts only: language, transcript types/reducer, settings, config schema/load/save, paths, runtime/snapshot types, export schema, `TuiClient` and `ClipboardSink` traits. Depends only on serde/error/channel crates. |
| `crates/mg-asr-engine/` | `AsrBackend` trait, actor worker, pinned native TinyASR backend, installed-CLI fallback backend. No audio or UI code. |
| `crates/mg-asr-audio/` | ffmpeg file decoding, PipeWire/Pulse device inventory, microphone/system-monitor capture actors. |
| `crates/mg-asr-post/` | Deterministic English/Persian normalization, insert-only punctuation adapters, word-equivalence guard, processed-segment types, later rewrite guards. |
| `crates/mg-asr-session/` | Session runtime: wires capture → engine → transcript → fast/async post-processing, snapshots, delivery intent, embedded TUI client. |
| `crates/mg-asr-desktop/` | Platform integration: clipboard, portal/X11 shortcuts, paste, restore-token store, notifications, D-Bus daemon service and client. |
| `crates/mg-asr-tui/` | Ratatui drawing and pure UI state transitions. Knows only `mg-asr-core` contracts, not D-Bus or audio internals. |
| `crates/mg-asr/` | Binary entry point, CLI parsing, command dispatch, embedded-vs-daemon wiring, file/JSON export, binary-level integration tests. |
| `crates/mg-asr-bench/` | Engine and punctuation benchmark helper binary plus reusable metric functions. |
| `models/` | Manifests and pinned acquisition data for English punctuation and optional Persian punctuation; large binaries are fetched by the packaging script, not committed. |
| `packaging/` | Desktop entry, optional systemd user unit, XDG autostart entry, Debian packaging files, license/notice install data. |
| `tools/probes/` | Shell probes used in Phase 0/4 desktop verification. |
| `bench/` | Fixtures (real-speech files supplied locally), synthetic fixtures, regression corpus, and recorded result files. |

Runtime data flow:

```text
audio/file PCM --> AsrBackend worker --> AsrEvent --> Transcript (immutable raw words)
                                                         |
                                                         v
                                          FinalizedSegment --> PostprocPipeline (fast text)
                                                                  | optional async job
                                                                  v
                                                       SessionSnapshot (raw + processed layers)
                                                                  |
                                             D-Bus events --> TUI / CLI / delivery
```

## Review Focus

These are the failure modes most likely to escape per-task happy-path tests. Each has a named test in the task that owns the code.

1. **Hostile or oversized transcript text** (newlines, control characters, megabytes of text, leading `-`) must not hang TUI rendering, clipboard helpers, or export paths. Tests: Task 2.4.
2. **Audio source disappears or changes mid-session** (unplugged headset, Bluetooth profile switch, default sink change) must stop with a visible error, never silently capture another device. Tests: Tasks 2.1 and 4.1.
3. **Post-processing model crashes, times out, returns malformed text, or changes/drops words** must leave deterministic normalized text visible and keep raw words intact. Tests: Tasks 1.5, 1.6, and 4.2.
4. **Overlapping commands and stale async results** (Stop while finalizing, second Start, language change mid-session, late Persian/LLM result) must serialize state and never mix transcripts or languages. Tests: Tasks 1.2, 2.2, 4.2, and 5.5.
5. **Daemon without a graphical environment** (started from systemd before compositor variables, or used over SSH) must not panic or hang; file/CLI work continues and desktop-only capabilities are reported missing. Tests: Tasks 3.2, 3.3, and 4.4.

---

## Phase 0 — Validation Spikes and Benchmark Gates

Exit gate: pinned TinyASR builds and runs on this machine; real-speech baselines are recorded; desktop probes have pass/fail evidence for GNOME/KDE on X11 and Wayland; English punctuation runs from Rust; Persian candidate latency is measured and the optional pack is either approved or excluded from v1.0. No product behavior is claimed until these records exist.

### Task 0.1 — Workspace, license, and pinned TinyASR native probe

**Files:**
- Create: `Cargo.toml`, `rust-toolchain.toml`, `.gitignore`, `LICENSE`, `NOTICE`
- Create: `crates/mg-asr-{core,engine,audio,post,session,desktop,tui,bench}/Cargo.toml` and `src/lib.rs`, `crates/mg-asr/Cargo.toml` and `src/main.rs`
- Create: `crates/mg-asr-engine/examples/native_probe.rs`

**Interfaces:**
- Consumes: upstream `tinyasr` crate at rev `39021c5372df3d311c9968583c60331e03ab097b`.
- Produces: workspace metadata, `mg-asr-engine` crate with the pinned dependency, a manual probe that loads `en-fa.tzf` + `silero_vad.onnx`, opens an `en` session, pushes silence, finishes, and prints event count.

- [ ] **Step 1: Create the workspace skeleton and pin dependencies.** Use edition 2024, `rust-version = "1.89"` (pinned TinyASR uses AVX-512/target features stabilized in Rust 1.89 on x86_64), resolver 3. Add workspace dependencies for `tinyasr` (git + exact rev), `sherpa-onnx = "=2.0.4"`, serde, serde_json, thiserror, crossbeam-channel, tokio, zbus, ashpd, ratatui, crossterm, clap, toml, oo7, reqwest, ort, tokenizers, llama-cpp-2. Do not add model binaries yet.
- [ ] **Step 2: Add licensing and probe files.** Add the GPL-3.0-or-later license and a `NOTICE` naming TinyASR (GPL-3.0-or-later), Silero VAD (MIT), sherpa-onnx/Edge-Punct-Casing (Apache-2.0), and the optional Horizon-Labs punctuation model (Apache-2.0). Implement `native_probe` against the pinned crate’s public Rust API; print `loaded`, then `events=<n>`.
- [ ] **Step 3: Verify the pinned dependency builds and runs.**

Run: `cargo run -p mg-asr-engine --example native_probe -- /usr/local/share/tinyasr/models`
Expected: exit 0, output contains `loaded` and `events=`, no panic.

- [ ] **Step 4: Commit.**

```bash
git init
git add Cargo.toml Cargo.lock rust-toolchain.toml .gitignore LICENSE NOTICE crates
git commit -m "scaffold workspace and verify pinned tinyasr linkage"
```

### Task 0.2 — Benchmark harness and real-speech baseline

**Files:**
- Create: `crates/mg-asr-bench/src/lib.rs`, `crates/mg-asr-bench/src/main.rs`
- Create: `bench/fixtures/README.md` (list required local files, no binaries), `bench/results/phase0.md`
- Test: `crates/mg-asr-bench/tests/metrics.rs`

**Interfaces:**
- Consumes: pinned `tinyasr` crate; local fixtures `bench/fixtures/en.wav`, `bench/fixtures/fa.wav`, and generated long input.
- Produces: `pub fn rtf(audio_ms: u64, wall_ms: u64) -> f64`; CLI `mg-asr-bench engine --audio <FILE> --lang en|fa --threads N --beam N [--low-cpu]` printing one JSON object `{wall_ms, audio_ms, rtf, load_ms, final_ms, rss_kib}`.

- [ ] **Step 1: Write failing metric tests.**

```rust
#[test]
fn rtf_is_wall_over_audio() {
    assert!((rtf(2_000, 500) - 0.25).abs() < 1e-9);
}
```

- [ ] **Step 2: Run the test and confirm it fails to compile because `rtf` is missing.**
- [ ] **Step 3: Implement the metric and benchmark binary.** Load models once, measure warm load, push decoded 16 kHz mono samples in 100 ms chunks, record wall time around the session, measure RSS from `/proc/self/status`, and report JSON on one line. Fail with exit 2 for a missing fixture.
- [ ] **Step 4: Run the benchmark on real English/Persian samples from the 4-logical-CPU floor and record results.** Run `taskset -c 0-3 cargo run --release -p mg-asr-bench -- engine --audio bench/fixtures/en.wav --lang en --threads 4 --beam 4` and the `fa` variant, plus `--low-cpu` and `--beam 1` variants. Write a table to `bench/results/phase0.md` with wall time, RTF, load, finalization latency, and RSS.

Gate: selected defaults must achieve RTF ≤ 0.35 and p95 stop-to-final latency ≤ 300 ms on the 4-logical-CPU run. If the first defaults miss, choose the measured configuration that passes and record it as the default; if no configuration passes, stop and revise the performance scope before Phase 1.

- [ ] **Step 5: Commit.**

```bash
git add crates/mg-asr-bench bench Cargo.lock
git commit -m "add engine benchmark harness and baseline results"
```

### Task 0.3 — Four-session desktop capability probes

**Files:**
- Create: `crates/mg-asr-desktop/examples/shortcut_probe.rs`, `crates/mg-asr-desktop/examples/paste_probe.rs`, `crates/mg-asr-desktop/Cargo.toml`
- Create: `packaging/desktop/org.mgasr.MgAsr.desktop` (probe copy installed user-locally during testing)
- Create: `tools/probes/audio-probe.sh`, `bench/results/phase0-desktop-matrix.md`

**Interfaces:**
- Consumes: `ashpd`, `zbus`, `/usr/bin/pactl`, `/usr/bin/pw-record` or `/usr/bin/parecord`, clipboard tools.
- Produces: probe binaries that (a) register host app ID `org.mgasr.MgAsr`, create a GlobalShortcuts session, request/list bindings, wait for one activation; (b) create a RemoteDesktop keyboard-only session with `persist_mode=2`, store a restore token, and send Ctrl+V after a short delay; plus a matrix file with one row per target session.

- [ ] **Step 1: Write the probes and desktop entry.** The desktop entry must have `Name=mg-asr`, `Exec=/usr/bin/mg-asr tui`, `Terminal=true`, and `StartupWMClass=mg-asr`. Install the development copy to `~/.local/share/applications/org.mgasr.MgAsr.desktop` for probe runs. `audio-probe.sh` prints default sink/source, monitor sources, and captures one second from `@DEFAULT_MONITOR@` or the native sink target.
- [ ] **Step 2: Run the probes on each target session.** For GNOME Wayland, GNOME X11, KDE Wayland, and KDE X11: run `shortcut_probe`, `paste_probe` (focus a scratch text field), clipboard copy/read via `wl-copy`/`xclip`, and `audio-probe.sh`. Also start `mg-asr doctor`-equivalent checks from a transient systemd user unit to verify `WAYLAND_DISPLAY`/`XDG_CURRENT_DESKTOP` availability. Record command, date, pass/fail, actual trigger strings, prompt count, and token persistence across daemon restart and reboot.
- [ ] **Step 3: Apply the gate.** Every cell must show a working primary binding and first-time consent path, or the matrix must contain a blocking defect with owner and reproduction. Manual command shortcuts (`mg-asr toggle`) are recorded as the always-available fallback, not as a substitute for portal support. A Wayland token that cannot persist must still pass with a documented re-consent behavior (still copy-only fallback).
- [ ] **Step 4: Commit.**

```bash
git add crates/mg-asr-desktop/examples crates/mg-asr-desktop/Cargo.toml packaging/desktop tools/probes bench/results/phase0-desktop-matrix.md Cargo.lock
git commit -m "add desktop capability probes and four-session matrix"
```

### Task 0.4 — Post-processing spikes and optional Persian pack decision

**Files:**
- Create: `crates/mg-asr-post/examples/punct_bench.rs`
- Create: `models/en-punctuation/README.md`, `models/en-punctuation/manifest.toml`, `models/fa-punctuation/manifest.toml` (manifests pin upstream URL, license, expected files, and SHA-256)
- Create: `bench/fixtures/postproc/en.jsonl`, `bench/fixtures/postproc/fa.jsonl`
- Create: `bench/results/phase0-postproc.md`

**Interfaces:**
- Consumes: `sherpa-onnx` 2.0.4 `OnlinePunctuation`; `ort` + `tokenizers` for the Persian candidate; model files acquired according to the manifests.
- Produces: measured p50/p95 latency and RSS for English (8 and 75 words) and Persian Horizon-Labs small int8 (30 and 100 words, 2 and 4 threads); a fixture corpus with at least 20 raw/expected cases per language covering numbers, negation, ZWNJ, colloquial Persian, mixed Latin/Persian terms, and protected names.

- [ ] **Step 1: Write the benchmark example and failing corpus checks.** `punct_bench en --model-dir models/en-punctuation --text-file ...` and, for the Persian candidate, the isolated worker `mg-asr-fa-punct --bench --model-dir models/fa-punctuation --text-file ...` (R27) print JSON timings and RSS. Corpus lines are `{ "id": "...", "language": "en|fa", "raw": "..." }`; assert every id is unique and every line parses.
- [ ] **Step 2: Acquire models outside git and record checksums.** Verify licenses in the manifests (English Apache-2.0; Persian candidate Apache-2.0). Do not commit large `.onnx` files.
- [ ] **Step 3: Run measurements and the gate.** English must complete a 75-word paragraph at p95 ≤ 30 ms at 2 threads and load without network. For Persian, approve the `Horizon-Labs/punctuation-restoration-small` int8 pack for Phase 4 only if a 30-word segment p95 is ≤ 1.5 s at 4 threads with RSS ≤ 512 MiB; otherwise record the failure and exclude the pack from v1.0. Save the result table and the decision in `bench/results/phase0-postproc.md`.
- [ ] **Step 4: Commit (no model binaries).**

```bash
git add crates/mg-asr-post/examples models bench/fixtures/postproc bench/results/phase0-postproc.md Cargo.lock
git commit -m "add post-processing benchmarks and model pack manifests"
```

---

## Phase 1 — Engine, File/CLI Core, and Fast Post-Processing

Exit gate: `mg-asr file <audio> --lang en|fa` produces deterministic text/JSON from the pinned engine, falls back to the installed CLI on request, keeps long-file memory bounded, supports the post-processing off switch, and passes all reducer/guard/CLI tests.

### Task 1.1 — Core domain types and transcript reducer

**Files:**
- Create: `crates/mg-asr-core/src/lib.rs`, `language.rs`, `transcript.rs`, `settings.rs`
- Test: `crates/mg-asr-core/tests/transcript.rs`

**Interfaces:**
- Produces:

```rust
pub enum Language { En, Fa }
pub struct Word { pub text: String, pub start_ms: u64, pub end_ms: u64, pub join: bool }
pub enum AsrEvent {
    Commit { words: Vec<Word> },
    Partial { open: Vec<Word>, tail: Vec<Word> },
    Eou { at_ms: u64, probability: f32 },
}
pub struct FinalizedSegment { pub index: usize, pub language: Language, pub words: Vec<Word> }
pub struct TranscriptDelta { pub changed: bool, pub finalized: Vec<FinalizedSegment> }
pub struct Transcript { /* private */ }
impl Transcript {
    pub fn new(language: Language) -> Self;
    pub fn apply(&mut self, event: AsrEvent) -> TranscriptDelta;
    pub fn finish(&mut self) -> TranscriptDelta;
    pub fn raw_words(&self) -> &[Word];
    pub fn partial_words(&self) -> Vec<&Word>;
    pub fn committed_text(&self) -> String;
    pub fn partial_text(&self) -> String;
    pub fn finalized_segments(&self) -> &[FinalizedSegment];
    pub fn has_unfinalized_words(&self) -> bool;
}
pub fn join_words(language: Language, words: &[Word]) -> String;
```

- `PostprocSettings` lives in `settings.rs`: `{ enabled: bool, normalize: bool, english_punctuation: bool, persian_punctuation: bool }`, defaults `true,true,true,false`.

- [ ] **Step 1: Write failing reducer tests.** Include:

```rust
#[test]
fn eou_then_commit_closes_segment_and_keeps_raw_words() {
    let mut t = Transcript::new(Language::En);
    t.apply(AsrEvent::Commit { words: vec![word("hello", 0, 300, false)] });
    t.apply(AsrEvent::Partial { open: vec![word("world", 400, 800, false)], tail: vec![] });
    assert!(t.apply(AsrEvent::Eou { at_ms: 1000, probability: 0.9 }).finalized.is_empty());
    let d = t.apply(AsrEvent::Commit { words: vec![word("world", 400, 800, false)] });
    assert_eq!(d.finalized.len(), 1);
    assert_eq!(d.finalized[0].words.len(), 2);
    assert_eq!(t.partial_text(), "");
    assert_eq!(t.finalized_segments().len(), 1);
}
```

Also test: mid-sentence commit does not finalize; `Eou` with probability ≤ 0.5 does not close; `finish()` finalizes only the unfinalized tail and is idempotent; `join=true` suppresses a space; an empty session finalizes zero segments; partial updates replace the previous partial.

- [ ] **Step 2: Run tests and confirm they fail.** Run: `cargo test -p mg-asr-core --test transcript`
- [ ] **Step 3: Implement language, word joining, and the reducer.** Keep `committed: Vec<Word>`, `partial_open`, `partial_tail`, `finalized: Vec<FinalizedSegment>`, `finalized_words: usize`, and `pending_eou: bool`. `Commit` appends; if `pending_eou`, cut a segment through the new end and clear `pending_eou`. `finish()` commits the trailing unfinalized committed words and clears partial. Never mutate earlier words.
- [ ] **Step 4: Run tests and pass.** Run: `cargo test -p mg-asr-core --test transcript`
- [ ] **Step 5: Commit.**

```bash
git add crates/mg-asr-core
git commit -m "add language and immutable transcript reducer"
```

### Task 1.2 — Engine actor and native TinyASR backend

**Files:**
- Create: `crates/mg-asr-engine/src/lib.rs`, `backend.rs`, `native.rs`, `worker.rs`, `error.rs`
- Test: `crates/mg-asr-engine/tests/worker.rs`, `crates/mg-asr-engine/tests/native.rs`
- Delete: `crates/mg-asr-engine/examples/native_probe.rs` (superseded by production adapter)

**Interfaces:**
- Consumes: `Language`, `Word`, `AsrEvent`.
- Produces:

```rust
pub struct SessionOptions { pub language: Language, pub threads: u16, pub beam: u8, pub low_cpu: bool }
pub enum EngineMode { Stream, File }
pub trait AsrBackend {
    fn start_stream(&mut self, options: &SessionOptions) -> Result<(), EngineError>;
    fn push_stream(&mut self, pcm: &[f32]) -> Result<Vec<AsrEvent>, EngineError>;
    fn finish_stream(&mut self) -> Result<Vec<AsrEvent>, EngineError>;
    fn start_file(&mut self, options: &SessionOptions) -> Result<(), EngineError>;
    fn push_file(&mut self, pcm: &[f32]) -> Result<Vec<AsrEvent>, EngineError>;
    fn finish_file(&mut self) -> Result<Vec<AsrEvent>, EngineError>;
    fn cancel(&mut self);
}
pub enum EngineCommand { Start { mode: EngineMode, options: SessionOptions, ack: crossbeam_channel::Sender<Result<(), EngineError>> }, Audio(Vec<f32>), Finish, Cancel }
pub enum EngineEvent { Events(Vec<AsrEvent>), Finished(Result<(), EngineError>), Cancelled }
pub struct EngineHandle { /* private */ }
impl EngineHandle {
    pub fn spawn(backend: Box<dyn AsrBackend>) -> Self;
    pub fn start(&self, mode: EngineMode, options: SessionOptions) -> Result<(), EngineError>;
    pub fn push(&self, pcm: Vec<f32>) -> Result<(), EngineError>;
    pub fn finish(&self) -> Result<(), EngineError>;
    pub fn cancel(&self) -> Result<(), EngineError>;
    pub fn events(&self) -> &crossbeam_channel::Receiver<EngineEvent>;
}
pub struct NativeBackend { /* Models loaded once, no session while idle */ }
impl NativeBackend { pub fn load(model_dir: &std::path::Path) -> Result<Self, EngineError>; }
```

- [ ] **Step 1: Write failing worker tests with a `FakeBackend`.** Assert: start → audio → finish emits event batches then `Finished(Ok(()))`; a second `start` while active returns `EngineError::Busy`; `cancel` emits `Cancelled` and returns to idle; starting `Fa` after finishing `En` calls `start_stream` again on the same backend instance, and the fake’s load counter remains 1; a backend error becomes `Finished(Err(...))`; bounded audio channel rejects instead of growing without limit.
- [ ] **Step 2: Run tests and confirm they fail to compile.** Run: `cargo test -p mg-asr-engine --test worker`
- [ ] **Step 3: Implement the actor and worker state machine.** Use one owner thread, an unbounded command/ack path for start/finish/cancel, and a bounded PCM queue (`crossbeam_channel::bounded(200)`, 100 ms chunks = 20 s worst case; prefer blocking send with a 2 s timeout). Never share TinyASR objects across threads. `EngineHandle::start` waits for the ack.
- [ ] **Step 4: Implement `NativeBackend` over the pinned Rust API.** Load `en-fa.tzf` and `silero_vad.onnx` once; set threads before creating a session; create a fresh session per `start_*`; use `tinyasr` streaming session for stream mode and `Transcription`/file API for file mode. Convert upstream seconds to integer milliseconds with rounding, preserve `join`, and map partial open+tail and EOU events. On drop/cancel, drop the active session before starting another.
- [ ] **Step 5: Add ignored real-model tests and run them manually.**
  - `native_stream_starts_both_languages_without_reload`: load once, start En, push 1 s silence, finish; start Fa, push 1 s silence, finish; both succeed.
  - `native_file_accepts_chunked_input`: push 1 s silence in 100 ms chunks in file mode, finish without error.
  - Run: `MG_ASR_MODEL_DIR=/usr/local/share/tinyasr/models cargo test -p mg-asr-engine --test native -- --ignored`
- [ ] **Step 6: Run worker and native tests, then commit.**

```bash
cargo test -p mg-asr-engine --test worker
git add crates/mg-asr-engine
git commit -m "add engine actor and native tinyasr backend"
```

### Task 1.3 — Installed-CLI fallback backend

**Files:**
- Create: `crates/mg-asr-engine/src/child.rs`, `crates/mg-asr-engine/tests/fixtures/fake_listen_core.sh`
- Modify: `crates/mg-asr-engine/src/lib.rs`
- Test: `crates/mg-asr-engine/tests/child.rs`

**Interfaces:**
- Consumes: `AsrBackend`.
- Produces: `pub struct ChildBackend`; `impl AsrBackend for ChildBackend`; `pub fn child_backend_from_env() -> Result<ChildBackend, EngineError>`.

Resolution order for the binary: `MG_ASR_TINYASR_CLI`, `/usr/local/libexec/tinyasr/tinyasr-listen-core`, `/usr/libexec/tinyasr/tinyasr-listen-core`. Model paths come from the global model resolver. Child invocation: `tinyasr-listen-core <model.tzf> <silero_vad.onnx> <lang> <threads> <beam>`; stdin is raw `f32le` 16 kHz mono; stdout lines are JSON arrays of events. The child is restarted for each session/language. File mode uses the same streaming child with 100 ms chunks; never use whole-file `tinyasr-file-core` for long files.

- [ ] **Step 1: Write a fake child script and failing tests.** The script consumes stdin and prints one commit JSON line, an EOU line, and a final commit line using upstream field names (`type`, `words[{text,start,end,join}]`, `at`, `p`). Tests: maps JSON events to `AsrEvent` with millisecond timestamps; ignores empty stdout lines; missing executable returns `EngineError::Spawn`; nonzero exit during finish returns `EngineError::ChildExit`; `cancel` kills and reaps; file mode on this backend uses child streaming.
- [ ] **Step 2: Run tests and confirm failure.** Run: `cargo test -p mg-asr-engine --test child`
- [ ] **Step 3: Implement `ChildBackend`.** Spawn with args array, piped stdin/stdout/stderr; reader thread parses complete lines; stderr is captured for diagnostics only (no transcript logging); `finish_*` closes stdin, waits with a 30 s timeout, then kills on timeout. Ensure no orphan processes remain on drop.
- [ ] **Step 4: Re-run tests and do a real smoke test if installed.**

Run: `cargo test -p mg-asr-engine --test child`
Run (ignored): `/usr/local/libexec/tinyasr/tinyasr-listen-core` smoke via `#[ignore]` test with 1 s of zeros.

- [ ] **Step 5: Commit.**

```bash
git add crates/mg-asr-engine
git commit -m "add installed tinyasr cli fallback backend"
```

### Task 1.4 — File decoding through ffmpeg

**Files:**
- Create: `crates/mg-asr-audio/src/lib.rs`, `decode.rs`, `error.rs`
- Test: `crates/mg-asr-audio/tests/decode.rs`

**Interfaces:**
- Produces: `pub struct PcmReader` implementing `Iterator<Item = Result<Vec<f32>, AudioError>>`; `pub fn decode_file(path: &Path) -> Result<PcmReader, AudioError>`. Yields 1600-sample (100 ms) chunks except the last, 16 kHz mono `f32`.

- [ ] **Step 1: Write failing tests.** Generate a 1 s 48 kHz stereo WAV in a temp dir with ffmpeg (`-f lavfi -i sine=frequency=440:duration=1`). Assert chunk lengths are 1600 except last, total ≈ 16,000 samples, RMS > 0.1, every sample in `[-1, 1]`, nonexistent input returns `AudioError::Open`, corrupt input returns an error after starting, and dropping a reader for a long input leaves no living ffmpeg child.
- [ ] **Step 2: Run tests and confirm failure.** Run: `cargo test -p mg-asr-audio --test decode`
- [ ] **Step 3: Implement `PcmReader`.** Spawn `ffmpeg -v error -i <path> -vn -f f32le -ac 1 -ar 16000 -` (binary override `MG_ASR_FFMPEG`), read stdout in fixed byte buffers, handle partial bytes across reads, convert little-endian `f32`, kill and reap on drop, surface stderr only as an error summary.
- [ ] **Step 4: Run tests and pass.** Run: `cargo test -p mg-asr-audio --test decode`
- [ ] **Step 5: Commit.**

```bash
git add crates/mg-asr-audio
git commit -m "add streaming ffmpeg file decoder"
```

### Task 1.5 — Post-processing pipeline core, normalization, and off switch

**Files:**
- Create: `crates/mg-asr-post/src/lib.rs`, `normalize.rs`, `pipeline.rs`, `guard.rs`, `error.rs`
- Test: `crates/mg-asr-post/tests/normalize.rs`, `crates/mg-asr-post/tests/pipeline.rs`

**Interfaces:**
- Consumes: `Language`, `FinalizedSegment`, `PostprocSettings`.
- Produces:

```rust
pub trait Punctuator: Send + Sync {
    fn id(&self) -> &'static str;
    fn punctuate(&self, text: &str) -> Result<String, PostError>;
}
pub struct ProcessedSegment {
    pub index: usize,
    pub raw: String,
    pub text: String,
    pub stages: Vec<String>,
    pub pending: bool,
    pub fallback: Option<String>,
}
pub struct PostprocPipeline { /* settings, optional English/Persian punctuators */ }
impl PostprocPipeline {
    pub fn new(settings: PostprocSettings, english: Option<Arc<dyn Punctuator>>, persian: Option<Arc<dyn Punctuator>>) -> Self;
    pub fn process_fast(&self, segment: &FinalizedSegment) -> ProcessedSegment;
    pub fn apply_persian_overlay(&self, segment: &FinalizedSegment, base: &ProcessedSegment) -> ProcessedSegment;
}
pub fn normalize(language: Language, input: &str) -> String;
pub fn words_equivalent(a: &str, b: &str) -> bool;
```

- [ ] **Step 1: Write failing normalization and pipeline tests.**
  - English: `"  hello ,  world  "` → `"hello, world"`; collapses tabs/newlines to spaces; leaves word case unchanged.
  - Persian: `"كتاب  من  ،  خوب  است ."` → `"کتاب من، خوب است."`; maps `ي→ی`, `ى→ی`, `ك→ک`, `ة→ه`; preserves ZWNJ (`می‌روم`), colloquial forms (`میشه`), and existing digit script; does not strip punctuation or add ZWNJ.
  - `words_equivalent("How are you?", "how are you")` is true; `"don't"` vs `"do not"` is false; `"سلام، دنیا!"` vs `"سلام دنیا"` is true.
  - Pipeline tests: `enabled=false` returns `text == raw` and `stages.is_empty()`; disabled normalize with no punctuator returns raw; enabled normalize without models still normalizes; a stub punctuator that changes words yields normalized text and `fallback = Some("word_sequence_changed")`; Persian fast path leaves `pending=true` only when a Persian punctuator exists and `persian_punctuation` is enabled; a stub Persian punctuator success clears `pending`, appends its stage, and keeps words equivalent; failures keep base text and never panic.
- [ ] **Step 2: Run tests and confirm failure.** Run: `cargo test -p mg-asr-post --test normalize --test pipeline`
- [ ] **Step 3: Implement normalization and word-equivalence guard.** Normalize uses Unicode NFKC plus explicit Persian mappings, whitespace collapse, and punctuation spacing (no space before `.,!?;:،؛؟`, one space after when followed by a non-space character); preserve raw text as a separate field. `words_equivalent` strips punctuation and case-folds, tokenizes on whitespace, and compares token sequences; it must not normalize ZWNJ away inside a word.
- [ ] **Step 4: Implement pipeline and guard fallback.** `process_fast` always starts from normalized raw, runs English punctuation only when enabled and the segment language is English and a punctuator exists; any mismatch/timeout/error falls back to normalized text with a short reason code. Persian punctuation is never run synchronously; `apply_persian_overlay` does the same guard and only attaches marks without rewriting words.
- [ ] **Step 5: Run tests and pass.** Run: `cargo test -p mg-asr-post --test normalize --test pipeline`
- [ ] **Step 6: Commit.**

```bash
git add crates/mg-asr-post
git commit -m "add post-processing pipeline, normalization, and word guard"
```

### Task 1.6 — English punctuation overlay via sherpa-onnx

**Files:**
- Create: `crates/mg-asr-post/src/punctuation/mod.rs`, `english.rs`, `crates/mg-asr-post/tests/english_punctuation.rs`
- Modify: `crates/mg-asr-post/src/pipeline.rs`, `crates/mg-asr-post/src/lib.rs`
- Create (when fetched): `models/en-punctuation/model.int8.onnx`, `bpe.vocab` (ignored by git), manifest from Task 0.4

**Interfaces:**
- Consumes: `Punctuator`, `sherpa_onnx::{OnlinePunctuation, OnlinePunctuationConfig, OnlinePunctuationModelConfig}`.
- Produces: `pub struct EnglishPunctuator`; `impl EnglishPunctuator { pub fn load(model_dir: &Path, threads: u16) -> Result<Self, PostError>; }`; `impl Punctuator for EnglishPunctuator`; `pub fn tidy_english(text: &str) -> String`. Expected model filenames are `model.int8.onnx` and `bpe.vocab`; `Punctuator::id()` returns `"en-sherpa-edge-punct-int8"`.

- [ ] **Step 1: Write failing tests with a stub punctuator and a real-model test.** Stub cases cover word-sequence mismatch fallback, `add_punctuation` failure, successful output, and disabled settings. `tidy_english("hello .  because it works")` → `"Hello. Because it works."`; trailing text gets terminal punctuation; spaces before punctuation are removed; no word is deleted. Real test (ignored unless model files exist): `"how are you i am fine thank you"` returns `"How are you? I am fine. Thank you."`, and a 75-word paragraph’s guard passes.
- [ ] **Step 2: Run tests and confirm failure.** Run: `cargo test -p mg-asr-post --test english_punctuation`
- [ ] **Step 3: Implement `EnglishPunctuator` and post-rules.** Construct the config with CPU provider, the model/BPE paths, and requested thread count; call `add_punctuation`; reject `None` as `PostError::PunctuatorFailed`. `tidy_english` only fixes whitespace, sentence-start casing, and terminal punctuation, and preserves acronyms/casing where the model supplied them. Load the model once at resource initialization, never per segment.
- [ ] **Step 4: Run unit tests and the real test.**

Run: `cargo test -p mg-asr-post --test english_punctuation`
Run with models: `MG_ASR_EN_PUNCT_DIR=models/en-punctuation cargo test -p mg-asr-post --test english_punctuation -- --ignored`

- [ ] **Step 5: Commit.**

```bash
git add crates/mg-asr-post Cargo.lock
git commit -m "add english punctuation overlay"
```

### Task 1.7 — `mg-asr file` CLI and text/JSON export

**Files:**
- Modify: `crates/mg-asr/src/main.rs`, `cli.rs`
- Create: `crates/mg-asr/src/file_cmd.rs`, `export.rs`, `tui_cmd.rs` placeholder dispatch
- Create: `crates/mg-asr-core/src/export.rs`
- Test: `crates/mg-asr/tests/cli_file.rs`
- Test fixture: `crates/mg-asr/tests/fixtures/fake_listen_core.sh`

**Interfaces:**
- Consumes: `decode_file`, `EngineHandle`, `NativeBackend`/`ChildBackend`, `Transcript`, `PostprocPipeline`, model resolver, `PostprocSettings`.
- Produces: `mg-asr file <AUDIO> --lang en|fa [--output PATH] [--format text|json] [--no-postproc] [--backend native|child] [--threads N] [--beam N] [--low-cpu]`.
  - Default output: text on stdout. `--output PATH` writes atomically and prints nothing except status-free success; `--output -` writes to stdout.
  - JSON schema version 1: `{version, language, source:{kind,path}, postprocessing:{enabled,stages}, raw:{words:[{text,start_ms,end_ms,join}],text}, segments:[{index,raw,processed,stages,fallback}], text}`. `text` is the processed display text (or raw when post-processing is off). Every word retains raw timestamps.
  - Exit codes: 0 success, 1 runtime failure, 2 usage error.

- [ ] **Step 1: Write failing CLI integration tests.** Build the binary in tests with `assert_cmd`. Generate a 0.5 s WAV with ffmpeg; set `MG_ASR_BACKEND=child` and `MG_ASR_TINYASR_CLI` to a fake child that emits two commits around an EOU. Tests: text output joins the processed segments; `--format json` parses and satisfies the schema; `--no-postproc` makes `segments[].processed == raw` and `postprocessing.enabled == false`; `fa` preserves Persian words; `--lang de` exits 2; missing audio exits 1; `--output` file contents equal stdout form; stderr contains no transcript sentinel.
- [ ] **Step 2: Run tests and confirm failure.** Run: `cargo test -p mg-asr --test cli_file`
- [ ] **Step 3: Implement CLI parsing and export types.** Use `clap` derive. Resolve models via the global resolver; if the English punctuation model is absent, still normalize and set `fallback = Some("en_punctuator_unavailable")` instead of failing. Load the engine backend once per command. For file mode feed `decode_file` chunks into `EngineMode::File`; collect events through `Transcript` and process segments in order.
- [ ] **Step 4: Implement atomic output writing.** Write to a temp file in the destination directory with `create_new`, flush, then rename; report a clear error if the directory is missing. JSON is pretty-printed with a trailing newline; text uses `\n` at the end.
- [ ] **Step 5: Run all workspace tests and commit.**

```bash
cargo test -p mg-asr --test cli_file
cargo test --workspace
git add crates/mg-asr crates/mg-asr-core
git commit -m "add file transcription cli with text and json export"
```

**Phase 1 gate:** run `cargo test --workspace`; run the CLI on a real English and Persian fixture with the native backend; confirm `--no-postproc` is byte-for-byte raw words, a 10-minute synthetic file keeps process RSS growth under 64 MiB, and the child fallback produces the same schema.

---

## Phase 2 — TUI and Microphone Sessions

Exit gate: a user can run the TUI, select English or Persian, record from a microphone, watch partial and committed text, stop, toggle Raw/Processed, and explicitly Save or Copy. Closing the TUI ends its embedded session cleanly. All UI state transitions and failure paths are covered without requiring a real microphone.

### Task 2.1 — Microphone capture and input inventory

**Files:**
- Create: `crates/mg-asr-audio/src/backend.rs`, `capture.rs`, `devices.rs`, `command.rs`
- Modify: `crates/mg-asr-audio/src/lib.rs`
- Create: `crates/mg-asr-core/src/input.rs`
- Test: `crates/mg-asr-audio/tests/capture.rs`

**Interfaces:**
- Consumes: `pactl`, `pw-record`, `parecord` from PATH.
- Produces:

```rust
pub enum InputSource { Microphone { device: Option<String> }, SystemOutput { sink: Option<String> } }
pub enum InputKind { Microphone, SystemOutput }
pub struct InputDevice { pub id: String, pub label: String, pub kind: InputKind, pub is_default: bool }
pub enum AudioEvent { Chunk(Vec<f32>), SourceLost(String), Failed(String) }
pub struct CaptureHandle { /* kill/stop/reap */ }
pub fn list_inputs() -> Result<Vec<InputDevice>, AudioError>;
pub fn spawn_capture(source: InputSource) -> Result<(CaptureHandle, crossbeam_channel::Receiver<AudioEvent>), AudioError>;
impl CaptureHandle { pub fn stop(self); }
```

- Backend selection: if `pactl info` reports a PipeWire server and `pw-record` exists, use native PipeWire; otherwise `parecord`. Microphone default: `pw-record --raw --format=s16 --rate=16000 --channels=1 -` (or `--target <device>` when chosen); Pulse fallback: `parecord --raw --device=@DEFAULT_SOURCE@ --rate=16000 --channels=1 --format=s16le --client-name=mg-asr --stream-name=mg-asr`. Phase 2 only lists/spawns microphones; system-output variants return `AudioError::NotImplemented` until Task 4.1.

- [ ] **Step 1: Create fake `pactl`/`pw-record` scripts and failing tests.** Fake `pw-record` writes 1600 little-endian s16 samples per chunk and records argv. Tests: device inventory parses sources and marks the default; capture yields 1600-sample `f32` chunks with amplitude conversion; selected device is passed as one argv element (no shell); stop kills and reaps the child; child exit after start emits `SourceLost`; missing binaries return `AudioError::Unavailable`; `SystemOutput` returns `NotImplemented` in this phase.
- [ ] **Step 2: Run tests and confirm failure.** Run: `cargo test -p mg-asr-audio --test capture`
- [ ] **Step 3: Implement command construction and capture actor.** Build args as `Vec<OsString>`, read stdout in a dedicated thread, handle partial 2-byte samples, convert `i16 / 32768.0`, chunk at 1600 samples, and watch child exit status. `CaptureHandle::stop` terminates then reaps. Parse `pactl -f json list sources` and `sinks` when available, with a short-format fallback.
- [ ] **Step 4: Run tests and pass.** Run: `cargo test -p mg-asr-audio --test capture`
- [ ] **Step 5: Commit.**

```bash
git add crates/mg-asr-audio crates/mg-asr-core
git commit -m "add microphone inventory and capture actor"
```

### Task 2.2 — Session runtime controller

**Files:**
- Create: `crates/mg-asr-core/src/session.rs` (shared snapshot/request/command/event types), `client.rs`
- Create: `crates/mg-asr-session/src/lib.rs`, `runtime.rs`, `resources.rs`
- Test: `crates/mg-asr-session/tests/runtime.rs`

**Interfaces:**
- Consumes: `EngineHandle`, `AsrBackend`, `PostprocPipeline`, capture factory, `Transcript`.
- Produces:

```rust
pub struct EngineSettings { pub threads: Option<u16>, pub beam: u8, pub low_cpu: bool }
pub enum DeliveryIntent { None, Clipboard, ClipboardAndPaste }
pub struct StartRequest { pub language: Language, pub input: InputSource, pub postproc: PostprocSettings, pub engine: EngineSettings, pub delivery: DeliveryIntent }
pub enum SessionPhase { Idle, Listening, Finishing, Finished, Error }
pub struct SegmentView { pub index: usize, pub raw: String, pub processed: String, pub stages: Vec<String>, pub pending: bool, pub fallback: Option<String> }
pub struct SessionSnapshot { pub phase: SessionPhase, pub language: Option<Language>, pub input: Option<InputSource>, pub postproc: PostprocSettings, pub raw_text: String, pub partial_text: String, pub processed_text: String, pub segments: Vec<SegmentView>, pub error: Option<String>, pub elapsed_ms: u64 }
pub enum RuntimeCommand { Start(StartRequest), Stop, Cancel, Shutdown }
pub enum RuntimeEvent { Snapshot(SessionSnapshot), Finished { text: String, delivery: DeliveryIntent }, Error(String) }
pub struct RuntimeHandle { /* command sender + event receiver */ }
impl RuntimeHandle {
    pub fn spawn(engine: EngineHandle, resources: PostprocResources) -> Self;
    pub fn spawn_with_capture(engine: EngineHandle, resources: PostprocResources, capture: Arc<dyn CaptureFactory>) -> Self;
    pub fn command(&self, command: RuntimeCommand) -> Result<(), RuntimeError>;
    pub fn events(&self) -> &crossbeam_channel::Receiver<RuntimeEvent>;
}
```

- `PostprocResources { pub english: Option<Arc<dyn Punctuator>>, pub persian: Option<Arc<dyn Punctuator>> }` is loaded once. The runtime constructs a pipeline per `Start` from the request’s settings.
- `CaptureFactory` is a small trait implemented by the audio module (`spawn(source) -> (CaptureHandle, Receiver<AudioEvent>)`); tests inject a fake. `Display`/label strings for device IDs are resolved by the TUI/daemon from `list_inputs`, not stored in the snapshot.

- [ ] **Step 1: Write failing runtime tests with fake backend/capture.** Cover: Start emits listening snapshot and passes audio to engine; finalized segments appear raw-first then processed; Stop stops capture, finishes the engine, finalizes tail, emits `Finished { text, delivery }` matching the request, and sets phase `Finished`; `Cancel` discards transcript and returns to `Idle`; Start while listening returns `RuntimeError::Busy`; settings are taken from the Start request and a new Start may change language; capture source loss or engine failure transitions to `Error` and emits no `Finished`; Stop during `Finishing` is idempotent; restart after finish starts clean timestamps/segments.
- [ ] **Step 2: Run tests and confirm failure.** Run: `cargo test -p mg-asr-session --test runtime`
- [ ] **Step 3: Implement the runtime loop.** Use a single controller thread with `crossbeam_channel::select!` over commands, capture events, and engine events. Keep captures bounded; on full engine queue fail the session with a visible error rather than dropping audio silently. Maintain `Transcript`, `Vec<ProcessedSegment>`, and assemble `SessionSnapshot` after every event; send snapshot updates no more than once per audio chunk. On `Finished` choose text from the last processed segments, falling back to raw when post-processing is disabled.
- [ ] **Step 4: Run tests and pass.** Run: `cargo test -p mg-asr-session --test runtime`
- [ ] **Step 5: Commit.**

```bash
git add crates/mg-asr-core crates/mg-asr-session
git commit -m "add session runtime and snapshot controller"
```

### Task 2.3 — TUI dashboard, key handling, and embedded client

**Files:**
- Create: `crates/mg-asr-tui/src/lib.rs`, `app.rs`, `ui.rs`, `event.rs`, `prompt.rs`
- Create: `crates/mg-asr-session/src/client.rs` (embedded `TuiClient`)
- Modify: `crates/mg-asr-session/src/lib.rs`, `crates/mg-asr/src/main.rs`, `cli.rs`; create `crates/mg-asr/src/tui_cmd.rs`
- Test: `crates/mg-asr-tui/tests/app.rs`, `crates/mg-asr-tui/tests/render.rs`

**Interfaces:**
- Consumes: `TuiClient` from `mg-asr-core::client`:

```rust
pub enum ClientError { Unavailable(String), Rejected(String), Transport(String) }
pub trait TuiClient {
    fn snapshot(&self) -> Result<SessionSnapshot, ClientError>;
    fn start(&self, request: StartRequest) -> Result<(), ClientError>;
    fn stop(&self) -> Result<(), ClientError>;
    fn cancel(&self) -> Result<(), ClientError>;
    fn copy_last(&self) -> Result<(), ClientError>;
    fn list_inputs(&self) -> Result<Vec<InputDevice>, ClientError>;
    fn subscribe(&self) -> Result<crossbeam_channel::Receiver<RuntimeEvent>, ClientError>;
}
```

- Produces: `mg-asr tui --embedded` (Phase 2 path) launching an embedded runtime client; pure `AppState` transition methods used by the event loop. In Phase 3 the same TUI binary uses a D-Bus client by default.

- [ ] **Step 1: Write failing app/render tests.** Use `ratatui::backend::TestBackend`. Tests: header shows phase, language, input label, and post-processing On/Off; listening state shows partial text differently from committed text; Raw/Processed toggle changes the transcript pane only; during Listening, keys for language/input/postproc show a locked hint and do not call the client; after `Finished`, Save/Copy/Save+Copy/Restart/Discard are enabled; `Discard` calls cancel and clears; `Restart` sends a new Start; `q` during Listening sends Cancel before exit; a 10,000-character transcript renders without panic and wraps/clips inside the pane; Persian text renders without changing logical characters; no full text is logged.
- [ ] **Step 2: Run tests and confirm failure.** Run: `cargo test -p mg-asr-tui`
- [ ] **Step 3: Implement `AppState` and rendering.** Layout: header/status line, transcript pane (committed + dim partial; view badge Raw/Processed/Polish in v1.1), footer with key hints. Keys: `Ctrl+R` start/stop, `Tab` Raw/Processed, `p` post-processing on/off (idle only), `l` language (idle only), `i` input (idle only), `s` Save, `c` Copy, `b` Save + Copy, `r` Restart, `d` Discard, `q` quit. Settings overlay lists inputs from the client and model availability. Do not poll at high frequency; redraw on snapshot/event or 250 ms tick.
- [ ] **Step 4: Implement the embedded client in `mg-asr-session/src/client.rs` and wire `tui --embedded`.** Construct engine, resources, runtime, and an embedded `TuiClient` (Save prompt handled by TUI; Copy delegates to an injected `ClipboardSink`; see Task 2.4). If no microphone is available, the TUI still opens and shows a clear input error when Start is attempted.
- [ ] **Step 5: Run tests and pass.** Run: `cargo test -p mg-asr-tui && cargo test -p mg-asr --test cli_file`
- [ ] **Step 6: Commit.**

```bash
git add crates/mg-asr-tui crates/mg-asr crates/mg-asr-core crates/mg-asr-session
git commit -m "add tui dashboard and embedded runtime client"
```

### Task 2.4 — Save and copy actions with safe clipboard helpers

**Files:**
- Create: `crates/mg-asr-core/src/export.rs`, `crates/mg-asr-core/src/clipboard.rs` (`ClipboardSink` trait)
- Create: `crates/mg-asr-desktop/src/clipboard.rs`
- Modify: `crates/mg-asr-desktop/src/lib.rs`, `crates/mg-asr-tui/src/app.rs`, `crates/mg-asr-session/src/client.rs`
- Test: `crates/mg-asr-desktop/tests/clipboard.rs`, `crates/mg-asr-tui/tests/export.rs`, `crates/mg-asr-core/tests/export.rs`
- Create: `crates/mg-asr-desktop/tests/fixtures/fake-wl-copy`, `fake-xclip`, `fake-xdotool` scripts

**Interfaces:**
- Produces:

```rust
pub trait ClipboardSink: Send + Sync {
    fn copy(&self, text: &str) -> Result<(), String>;
}
pub fn write_text_atomic(path: &Path, text: &str) -> Result<(), std::io::Error>;
pub fn default_save_path() -> PathBuf; // Documents if present, else HOME; mg-asr-YYYYMMDD-HHMMSS.txt
```

- Clipboard detection: Wayland when `XDG_SESSION_TYPE=wayland` and `wl-copy` exists; X11 when `XDG_SESSION_TYPE=x11` and `xclip` exists; otherwise `Unavailable`. Wayland uses `wl-copy` with text on stdin (never argv). X11 uses `xclip -selection clipboard -i` with text on stdin. Helpers get a 2 s startup/ownership wait (for X11, confirm via `xclip -selection clipboard -o`); a hung helper is killed and reported. Clipboard processes may keep running to serve the selection; do not kill a helper that already succeeded.

- [ ] **Step 1: Write failing clipboard/export tests.** Clipboard: sentinel text round-trips through fake helpers; leading `-` text is passed on stdin; 1 MiB text and newlines do not hang; missing tool yields `Unavailable`; helper exceeding the timeout yields an error and is killed; no text appears in fake argv log. Export: atomic write creates the file, overwrites only when requested, and leaves no temp file on failure; missing directory is a clear error; default path has the timestamp pattern and does not overwrite an existing file (append `-1`, `-2`, …).
- [ ] **Step 2: Run tests and confirm failure.** Run: `cargo test -p mg-asr-desktop --test clipboard && cargo test -p mg-asr-core --test export && cargo test -p mg-asr-tui --test export`
- [ ] **Step 3: Implement clipboard, atomic export, and TUI actions.** `Copy` exports the currently selected view (Processed unless Raw is selected); `Save` opens a path prompt prefilled with the default; if the file exists, prompt before overwrite; `Save + Copy` performs both and reports each result. Never create a session-history file. Display clipboard errors in the status line without leaking transcript text.
- [ ] **Step 4: Wire `ClipboardSink` into the embedded client and run tests.** Run: `cargo test -p mg-asr-desktop && cargo test -p mg-asr-tui && cargo test -p mg-asr-core`
- [ ] **Step 5: Commit.**

```bash
git add crates/mg-asr-core crates/mg-asr-desktop crates/mg-asr-tui crates/mg-asr
git commit -m "add tui save and copy actions"
```

**Phase 2 gate:** with `cargo run -p mg-asr -- tui --embedded` on this machine, record English and Persian microphone sessions; verify stop-to-final display p95 ≤ 300 ms over 10 runs, post-processing off shows identical raw/processed text, Raw/Processed toggle works, Save creates only the chosen file, Copy succeeds, and quitting while listening leaves no `pw-record`/engine child behind.

---

## Phase 3 — Resident Service, Shortcuts, and Delivery

Exit gate: a per-user daemon starts at login, owns the single runtime, binds global shortcuts on GNOME/KDE X11+Wayland, copies completed hotkey dictations to the clipboard, offers opt-in auto-paste with consent, and exposes a working CLI/TUI client. No TUI window opens on a shortcut path.

### Task 3.1 — Config schema, paths, and atomic store

**Files:**
- Create: `crates/mg-asr-core/src/config.rs`, `paths.rs`
- Modify: `crates/mg-asr-core/src/lib.rs`
- Test: `crates/mg-asr-core/tests/config.rs`

**Interfaces:**
- Produces:

```rust
pub struct Config {
    pub version: u32,
    pub general: GeneralConfig,      // language: Language, push_to_talk: bool
    pub engine: EngineSettings,      // threads: Option<u16> (None = auto), beam: u8 = 4, low_cpu: bool = false
    pub postproc: PostprocSettings,
    pub delivery: DeliveryConfig,    // auto_paste: bool = false
    pub input: InputConfig,          // microphone: Option<String>, system_output: Option<String>
    pub shortcuts: ShortcutConfig,   // toggle, english, persian: String (X11/preferred triggers)
    pub providers: BTreeMap<String, ProviderConfig>, // empty until Phase 5; no secrets
}
pub fn config_path() -> PathBuf;
pub fn state_dir() -> PathBuf;
pub fn load_config() -> Result<Config, ConfigError>;
pub fn save_config_atomic(path: &Path, config: &Config) -> Result<(), ConfigError>;
```

- Defaults: language `En`; threads `None`; beam 4; low_cpu false; post-processing defaults from Task 1.1; auto_paste false; shortcut strings `Ctrl+Alt+Space`, `Ctrl+Alt+E`, `Ctrl+Alt+P` (parsed by the X11 backend; portal uses them as preferred hints only). `threads=None` resolves to physical cores clamped to `2..=4`. Config is non-secret; state paths use mode `0700`. Unknown TOML keys produce a warning and are dropped on next save; missing fields take defaults. Version mismatch fails with a clear message.

- [ ] **Step 1: Write failing tests.** `missing_file_returns_defaults`; default roundtrip equals input; mode of state dir is 0700; unknown key warns without failing; invalid language returns an error naming the field; serialized default config contains no `key`, `token`, `secret`, or `api` field; atomic save leaves old file intact if serialization fails.
- [ ] **Step 2: Run tests and confirm failure.** Run: `cargo test -p mg-asr-core --test config`
- [ ] **Step 3: Implement paths/config load/save.** Use `std::env` XDG variables with HOME fallbacks, `/etc`-independent defaults, `toml` + serde, and temp-file-plus-rename save in the destination directory.
- [ ] **Step 4: Run tests and pass; commit.**

```bash
cargo test -p mg-asr-core --test config
git add crates/mg-asr-core
git commit -m "add xdg config store and defaults"
```

### Task 3.2 — Resident daemon, JSON-over-D-Bus API, and lifecycle

**Files:**
- Create: `crates/mg-asr-desktop/src/service.rs`, `dbus.rs`, `identity.rs`, `daemon.rs`
- Create: `packaging/autostart/mg-asr-daemon.desktop`, `packaging/systemd/mg-asr.service`
- Modify: `crates/mg-asr/src/main.rs`, `cli.rs`
- Test: `crates/mg-asr-desktop/tests/dbus_service.rs`, `crates/mg-asr/tests/daemon_cli.rs`

**Interfaces:**
- D-Bus service `org.mgasr.MgAsr`, object `/org/mgasr/MgAsr`, interface `org.mgasr.MgAsr1`:
  - Methods: `Start(String /* StartRequest JSON */) -> Result<(), String>`, `Stop() -> Result<(), String>`, `Cancel() -> Result<(), String>`, `Toggle(String /* "en" | "fa" | "" */) -> Result<(), String>`, `GetSnapshot() -> String`, `ListInputs() -> String`, `CopyLast() -> Result<(), String>`, `SetAutoPaste(bool) -> Result<(), String>`, `Doctor() -> String`.
  - Signal: `Event(String /* RuntimeEvent JSON */)`; the daemon also emits an initial/updated `GetSnapshot`.
- `mg-asr daemon` starts the service; a second instance gets `NameTaken` and exits 0 without disrupting the first. The daemon uses `Config` for last-used language/input/postprocessing and `auto_paste` unless the request overrides. `Toggle("")` uses last-used language; `Toggle("en"|"fa")` uses that language and persists it. Delivery for hotkey/CLI toggle sessions is `Clipboard` when `auto_paste=false`, `ClipboardAndPaste` when true. TUI-started sessions use `Clipboard` only if the TUI explicitly calls `CopyLast` later.
- XDG autostart entry `mg-asr-daemon.desktop` has `Exec=/usr/bin/mg-asr daemon --hidden`, `OnlyShowIn=GNOME;KDE;`, `NoDisplay=true`, `X-GNOME-Autostart-enabled=true`. The `mg-asr.service` unit is an optional alternative (`After=graphical-session.target`, `PartOf=graphical-session.target`, `Restart=on-failure`); single-instance logic makes enabling both harmless.
- Identity: before any portal call, call `ashpd::register_host_app("org.mgasr.MgAsr")` on the portal connection. The desktop entry from Task 0.3 must be installed for this app ID.

- [ ] **Step 1: Write failing service tests under a private bus.** Use `dbus-run-session -- cargo test -p mg-asr-desktop --test dbus_service`. Spawn the daemon with fake backend/capture via test environment and a temp config/state. Assert: name is owned; `GetSnapshot` returns valid JSON in `Idle`; `Toggle("en")` starts, second `Toggle` stops; `Finished` event arrives; `GetSnapshot` exposes processed text; `Start` while listening returns an error string, not a second session; a second daemon exits 0 and the first still answers; starting with `WAYLAND_DISPLAY` and `DISPLAY` unset still serves D-Bus and reports desktop capabilities missing in `Doctor`, without panic.
- [ ] **Step 2: Run tests and confirm failure.** Run: `dbus-run-session -- cargo test -p mg-asr-desktop --test dbus_service`
- [ ] **Step 3: Implement the service actor.** Use a current-thread Tokio runtime for zbus and a blocking bridge for the runtime event channel. Request the well-known name with `DO_NOT_QUEUE`; on `NameTaken`, exit 0. Serialize Toggle/Start transitions through the runtime, update config for last-used language/input, and emit `Event` as JSON. Stub shortcut/delivery hooks behind traits until Tasks 3.3/3.4 implement them.
- [ ] **Step 4: Implement CLI/build wiring and packaging files.** Add subcommand `daemon [--hidden]`; `mg-asr doctor` may initially call `Doctor`. Verify the service unit parses with `systemd-analyze --user verify packaging/systemd/mg-asr.service` if available.
- [ ] **Step 5: Run tests and pass; commit.**

```bash
dbus-run-session -- cargo test -p mg-asr-desktop --test dbus_service
cargo test -p mg-asr --test daemon_cli
git add crates/mg-asr-desktop crates/mg-asr packaging/autostart packaging/systemd Cargo.lock
git commit -m "add resident daemon with dbus api and autostart files"
```

### Task 3.3 — Global shortcuts on portals and X11

**Files:**
- Create: `crates/mg-asr-desktop/src/shortcuts/mod.rs`, `portal.rs`, `x11.rs`, `dispatch.rs`, `report.rs`
- Modify: `crates/mg-asr-desktop/src/service.rs`, `identity.rs`
- Test: `crates/mg-asr-desktop/tests/shortcuts.rs`

**Interfaces:**
- Produces:

```rust
pub enum ShortcutCommand { Toggle, ToggleLanguage(Language), PushToTalkStart, PushToTalkStop }
pub struct BindingReport { pub action: &'static str, pub requested: String, pub actual: Option<String>, pub backend: &'static str }
pub struct ShortcutRuntime { /* handle to background source + receiver */ }
pub fn spawn_shortcuts(config: &ShortcutConfig, push_to_talk: bool) -> Result<(ShortcutRuntime, crossbeam_channel::Receiver<ShortcutCommand>), ShortcutError>;
```

- Wayland: create a GlobalShortcuts portal session; call `register_host_app` first; on first run bind all actions (`toggle`, `toggle-en`, `toggle-fa`) in one `BindShortcuts` call after checking `ListShortcuts`; use actual returned triggers as the source of truth; handle `Activated`, `Deactivated`, and `ShortcutsChanged`; session loss rebinds/reports unavailable. Do not require `ConfigureShortcuts` v2. If bind returns empty or unsupported, expose manual instructions in `doctor`/TUI (bind `mg-asr toggle`, `mg-asr toggle --lang en|fa` in desktop settings) and mark portal binding unavailable.
- X11: grab configured triggers on the root window via `x11rb`/`global-hotkey`; emit pressed/released events. Wayland never uses XWayland grabs.
- Push-to-talk: when enabled, press starts a session and release stops it; if the backend does not provide release events, report push-to-talk unavailable and keep toggle behavior.

- [ ] **Step 1: Write failing dispatch/report tests.** Map action IDs to commands; toggle in each session phase: Idle → Start, Listening → Stop, Finishing → ignored; language-specific commands start with that language when idle and Stop when active; push-to-talk press/release ordering; a missing portal backend returns `ShortcutError::Unavailable` with manual instructions and never panics; actual portal trigger strings are preserved in `BindingReport` and not replaced with requested strings.
- [ ] **Step 2: Run tests and confirm failure.** Run: `cargo test -p mg-asr-desktop --test shortcuts`
- [ ] **Step 3: Implement portal backend and X11 backend.** Portal runs on the same Tokio runtime as zbus; reuse Task 0.3 probe code. X11 runs on a dedicated thread with an event loop and clean shutdown. Daemon converts commands to `Toggle`/`Start`/`Stop` using config and delivery setting. No TUI launch is ever triggered.
- [ ] **Step 4: Add `ShortcutCommand` delivery into service and run tests.** Run: `cargo test -p mg-asr-desktop --test shortcuts && dbus-run-session -- cargo test -p mg-asr-desktop --test dbus_service`
- [ ] **Step 5: Commit.**

```bash
git add crates/mg-asr-desktop
git commit -m "add portal and x11 global shortcut backends"
```

### Task 3.4 — Clipboard delivery, opt-in auto-paste, and restore-token store

**Files:**
- Create: `crates/mg-asr-desktop/src/delivery/mod.rs`, `x11.rs`, `wayland.rs`, `tokens.rs`
- Modify: `crates/mg-asr-desktop/src/service.rs`, `clipboard.rs`
- Test: `crates/mg-asr-desktop/tests/delivery.rs`

**Interfaces:**
- Consumes: `ClipboardSink`, `DeliveryIntent`, `ashpd::desktop::remote_desktop`.
- Produces:

```rust
pub trait PasteBackend: Send {
    fn paste(&mut self) -> Result<(), PasteError>;
}
pub struct DeliveryManager { /* clipboard + optional paste backend */ }
impl DeliveryManager {
    pub fn deliver(&mut self, text: &str, intent: DeliveryIntent) -> DeliveryOutcome;
}
pub enum DeliveryOutcome { Copied, CopiedAndPasted, CopiedPasteFailed(String), CopyFailed(String) }
pub struct RestoreTokenStore { /* state_dir()/remote-desktop.token, mode 0600 */ }
```

- X11 paste: after successful clipboard copy, wait until `xclip -selection clipboard -o` equals the text (short timeout), then run `xdotool key --clearmodifiers ctrl+v`. If any step fails, the clipboard copy remains and the outcome is `CopiedPasteFailed`.
- Wayland paste: request a keyboard-only RemoteDesktop session with `persist_mode=2` and stored restore token; on first use the user must consent; send Ctrl+V via `NotifyKeyboardKeysym` (or keycodes if keysym is rejected); save the rotated restore token atomically with mode 0600. If consent is denied, token invalid, portal unavailable, or the call times out, keep the clipboard copy and return `CopiedPasteFailed`; never loop prompts.
- Only deliver when intent requests it. `DeliveryIntent::Clipboard` never invokes paste. `CopyLast` always uses clipboard only. Paste always targets the currently focused window and documents “sends Ctrl+V”; no focused-app detection.

- [ ] **Step 1: Write failing delivery tests.** Fake `xclip`/`xdotool`/portal adapter. Assert: clipboard-only never calls paste; auto-paste copies first and sends Ctrl+V exactly once; failed/timed-out clipboard means paste is not attempted; xdotool failure returns `CopiedPasteFailed`; restore token file has mode 0600 and rotates atomically; corrupt/old token triggers one fresh consent request, not a loop; denial leaves clipboard text and returns `CopiedPasteFailed`; text never appears in process arguments or error strings; special/leading-dash/large text is safe.
- [ ] **Step 2: Run tests and confirm failure.** Run: `cargo test -p mg-asr-desktop --test delivery`
- [ ] **Step 3: Implement delivery in the daemon.** On `RuntimeEvent::Finished { text, delivery }`, call `DeliveryManager`; send a text-free notification (Task 3.5); update last delivery status in memory. On failure the clipboard remains; the TUI/notification tells the user to paste manually. Handle TUI focus caveat in TUI settings text (auto-paste targets whatever window has focus, including a terminal).
- [ ] **Step 4: Run tests and pass; commit.**

```bash
cargo test -p mg-asr-desktop --test delivery
git add crates/mg-asr-desktop
git commit -m "add clipboard delivery and opt-in auto-paste backends"
```

### Task 3.5 — CLI controls, notifications, and TUI D-Bus client

**Files:**
- Create: `crates/mg-asr-desktop/src/notifications.rs`, `client.rs`, `doctor.rs`
- Modify: `crates/mg-asr/src/cli.rs`, `commands.rs`, `main.rs`, `crates/mg-asr-tui/src/app.rs`, `crates/mg-asr-session/src/client.rs`
- Test: `crates/mg-asr/tests/cli_control.rs`, `crates/mg-asr-desktop/tests/notifications.rs`, `crates/mg-asr-tui/tests/dbus_client.rs`

**Interfaces:**
- CLI: `mg-asr` or `mg-asr tui` (TUI via D-Bus); `mg-asr tui --embedded` (explicit standalone TUI); `mg-asr toggle [--lang en|fa]`, `stop`, `cancel`, `status [--json]`, `devices [--json]`, `doctor [--json]`, `daemon [--hidden]`, `file ...` from Phase 1. Control commands connect to `org.mgasr.MgAsr`; if unavailable, they try to launch `mg-asr daemon --ensure` detached and retry once; on failure exit 1 with an actionable message.
- `DbusClient` implements `TuiClient`; subscribe receives daemon `Event` signals on a background task and forwards them to a crossbeam channel. TUI default attaches to D-Bus, starts if needed, and leaves the daemon running on quit.
- Notifications: only state/outcome strings, e.g. `Listening (English)`, `Copied — press Ctrl+V to paste`, `Pasted`, `Transcription failed`. Never transcript text. Use `notify-rust` or the portal notification backend; ignore notification failures.
- `Doctor` returns JSON with `session_type`, `desktop`, `dbus_running`, `shortcut_backend`, `shortcut_bindings`, `clipboard_backend`, `paste_backend`, `audio_server`, `input_backend`, `model_dir`, `models`, `postproc`, `capabilities`, and `warnings`; no transcript, secrets, or full environment dump.

- [ ] **Step 1: Write failing CLI/notification tests.** Under `dbus-run-session`, start daemon with fakes; `status --json` parses snapshot; `toggle --lang fa` starts and persists `fa`; second `toggle` stops; `stop`/`cancel` exit 0; `doctor --json` includes required keys and no secret sentinel; when no daemon/no session bus, control commands exit 1 with a message, while `file` still works. Notification builder tests assert bodies never contain a supplied transcript sentinel. TUI D-Bus client tests assert snapshot + event updates drive the same `AppState` transitions as the embedded client.
- [ ] **Step 2: Run tests and confirm failure.** Run: `dbus-run-session -- cargo test -p mg-asr --test cli_control && cargo test -p mg-asr-desktop --test notifications && cargo test -p mg-asr-tui --test dbus_client`
- [ ] **Step 3: Implement CLI controls, notifications, and D-Bus client.** Make `ensure_daemon` single-flight using the D-Bus name check and a short connect retry. Persist last-used language via daemon config on `toggle --lang`. Emit notifications only from daemon delivery/state transitions.
- [ ] **Step 4: Implement TUI default D-Bus mode.** Keep `--embedded` for headless/SSH/fallback. Remove Phase 2 assumption that TUI owns the session in default mode. Ensure `q` only detaches; use `d`/Cancel to discard an active dictation.
- [ ] **Step 5: Run tests and pass; commit.**

```bash
cargo test --workspace
dbus-run-session -- cargo test -p mg-asr --test cli_control
git add crates/mg-asr crates/mg-asr-desktop crates/mg-asr-tui crates/mg-asr-session
git commit -m "add daemon cli controls notifications and tui dbus client"
```

**Phase 3 gate:** on each of the four sessions, verify: daemon acquires its name; actual shortcut triggers are shown by `doctor`; toggle opens no window; dictation copies to clipboard; enabling auto-paste produces first-use consent and pastes; restarting/rebooting follows the Phase 0 token behavior; TUI attaches, shows live text, and exits leaving the daemon alive; manual fallback `mg-asr toggle` works if portal permission is denied.

---

## Phase 4 — System Audio, Optional Persian Pack, and v1.0 Release

Exit gate: system-audio capture from monitors works with explicit device identity and failure semantics; optional Persian punctuation is packaged and async; `.deb` installs on Debian 13; privacy and performance gates pass; four-session matrix is clean.

### Task 4.1 — System-output capture from sink monitors

**Files:**
- Modify: `crates/mg-asr-audio/src/capture.rs`, `devices.rs`, `backend.rs`
- Modify: `crates/mg-asr-tui/src/app.rs`, `crates/mg-asr-core/src/input.rs`
- Test: `crates/mg-asr-audio/tests/system_capture.rs`
- Create: `tools/probes/bluetooth-audio-check.md` (procedure, expected observations)

**Interfaces:**
- Completes `InputSource::SystemOutput { sink: Option<String> }` and `InputKind::SystemOutput`.
- Device inventory returns sinks as system outputs with display labels `System audio — <description>` and marks the default sink; default input UI uses a synthetic `System audio (default output)` option that resolves to default at Start.
- PipeWire native capture for a resolved sink name:
  `pw-record --raw --format=s16 --rate=16000 --channels=1 --target <sink> -P '{"stream.capture.sink":true,"node.dont-fallback":true,"node.dont-reconnect":true}' -`
- Pulse/PipeWire-Pulse fallback: `parecord --raw --device=<sink>.monitor --rate=16000 --channels=1 --format=s16le ...`; default monitor uses `@DEFAULT_MONITOR@` only for the default option. If a specific sink disappears and `pw-record` exits, emit `SourceLost` and do not reopen or switch devices.

- [ ] **Step 1: Write failing tests.** Fake `pactl`/`pw-record`/`parecord`: inventory lists sinks with kind and default; specific sink args include the exact target and `stream.capture.sink=true`, `node.dont-fallback=true`, `node.dont-reconnect=true`; Pulse fallback uses `<sink>.monitor`; default monitor uses `@DEFAULT_MONITOR@` when Pulse is the only backend; child exit after sink removal emits `SourceLost` (runtime shows Error, no `Finished`); no command captures a source when SystemOutput was requested.
- [ ] **Step 2: Run tests and confirm failure.** Run: `cargo test -p mg-asr-audio --test system_capture`
- [ ] **Step 3: Implement sink resolution, capture args, and UI choices.** Resolve default sink at Start with `pactl get-default-sink` (fallback parse `pactl info`). Extend input settings overlay with “System audio (default output)” and a specific-output list. Labels include the device description; never say “all system audio”. Record no application audio state.
- [ ] **Step 4: Manual hardware check.** Run `audio-probe.sh` and a real TUI/system-audio session on this machine with wired output and, if available, a Bluetooth headset in A2DP; verify monitor capture, default-sink switch, sink removal, and that monitor-only capture does not switch an A2DP headset into HFP. Record observations in `tools/probes/bluetooth-audio-check.md`. Handle device-loss errors as above; no code-based profile switching.
- [ ] **Step 5: Run tests and commit.**

```bash
cargo test -p mg-asr-audio --test system_capture
git add crates/mg-asr-audio crates/mg-asr-tui crates/mg-asr-core tools/probes
git commit -m "add system audio monitor capture and device-loss handling"
```

### Task 4.2 — Optional Persian punctuation pack and async overlay

**Files:**
- Create: `crates/mg-asr-post/src/punctuation/persian.rs`, `crates/mg-asr-post/src/model_pack.rs`
- Modify: `crates/mg-asr-post/src/lib.rs`, `pipeline.rs`; `crates/mg-asr-core/src/session.rs` (snapshot `SegmentView` may add `polish` fields later); `crates/mg-asr-session/src/runtime.rs`, `resources.rs`; `crates/mg-asr-tui/src/app.rs`
- Create: `models/fa-punctuation/manifest.toml` (from Task 0.4), packaging files in Task 4.3
- Test: `crates/mg-asr-post/tests/persian_punctuation.rs`, `crates/mg-asr-session/tests/async_post.rs`

**Interfaces:**
- Consumes: `ort` (CPU execution provider) + `tokenizers` for Horizon-Labs `punctuation-restoration-small` int8 (approved in Task 0.4).
- Produces: `pub struct PersianPunctuator`; `impl PersianPunctuator { pub fn load(model_dir: &Path, threads: u16) -> Result<Self, PostError>; pub fn is_available(model_dir: &Path) -> bool; }`; implements `Punctuator` with id `"fa-horizon-punct-small-int8"`. Model files: `model.onnx`, `tokenizer.json`, `labels.json`, `manifest.toml` in `/usr/share/mg-asr/models/fa-punctuation` or user model dir.
- Punctuation labels map to Persian marks: comma `،`, period `.`, question `؟`, colon `:`; dash label omitted because research marks it unreliable. Token labels are aggregated to whitespace-word boundaries; never change word text. Long segments are split into overlapping windows of at most 50 words with 8-word left overlap; marks from overlap are taken only from the non-overlapping side. Verify `words_equivalent` before attaching.
- Runtime: when `postproc.enabled && postproc.persian_punctuation` and a Persian punctuator is available, finalize fast text immediately (`pending=true`), enqueue the segment to a single low-priority worker (bounded queue of 8, drop-oldest pending job), and apply the result only if the session generation and segment index still match. `Finished` is emitted immediately with fast text and must never wait for punctuation. For sessions with `DeliveryIntent::Clipboard` or `ClipboardAndPaste`, cancel pending jobs at Stop and deliver the fast text. For TUI sessions (`DeliveryIntent::None`), late results for the same finished session may still update the snapshot view while actions are already usable; a new Start, Restart, or Cancel invalidates them. If the pack is absent, the TUI hides/locks the toggle with “Persian punctuation pack not installed”.

- [ ] **Step 1: Write failing tests.** With a stub token classifier returning fixed labels, assert marks are inserted at the correct word boundaries, words/ZWNJ/ZWNJ-adjacent characters are unchanged, and an output that would change words is rejected. Pipeline test asserts `persian_punctuation=false` never marks pending. Runtime tests: raw fast segment exists before the async job resolves; later overlay updates the same segment to punctuated text and clears `pending`; a stale result from an earlier session/segment is ignored; a failing/slow job leaves fast text and sets a nonfatal fallback; queue overflow does not block live audio; `Finished` emits immediately with fast text while a job is still pending; delivery-intent sessions cancel pending jobs at Stop; a late TUI result updates a finished snapshot, but a new Start discards it; absent pack prevents enabling. Real-model test (ignored unless pack is installed): Persian sample returns same words with at least one inserted `،` or `.` and passes guard.
- [ ] **Step 2: Run tests and confirm failure.** Run: `cargo test -p mg-asr-post --test persian_punctuation && cargo test -p mg-asr-session --test async_post`
- [ ] **Step 3: Implement model-pack loader and classifier.** Validate manifest version/license/hash of `model.onnx`; load tokenizer and labels; run ONNX session with `num_threads` from settings capped at 2 for background work; enforce a per-segment timeout via worker isolation (do not block runtime controller); catch all panics/errors and return `PostError::PunctuatorFailed`.
- [ ] **Step 4: Wire resources loader and TUI toggle.** TUI can toggle Persian punctuation only when model pack is found; toggling sends settings for the next Start; default remains off. Update snapshot/serialization so JSON carries the final processed text and fallback; Phase 5 adds rewrite layers without changing these fields.
- [ ] **Step 5: Run tests, real-model test if approved, and commit.**

```bash
cargo test -p mg-asr-post --test persian_punctuation
cargo test -p mg-asr-session --test async_post
cargo test -p mg-asr-tui
git add crates/mg-asr-post crates/mg-asr-session crates/mg-asr-core crates/mg-asr-tui models/fa-punctuation Cargo.lock
git commit -m "add optional persian punctuation pack with async overlay"
```

### Task 4.3 — Native `.deb` packaging and runtime assets

**Files:**
- Create: `packaging/debian/control`, `rules`, `changelog`, `copyright`, `mg-asr.install`, `mg-asr-models-fa-punctuation.install`, `source/format`
- Create: `tools/fetch-models.sh` (pinned URLs + SHA-256 verification, no runtime network)
- Create: `packaging/desktop/org.mgasr.MgAsr.desktop` (final entry; keep in sync with Task 0.3)
- Modify: `packaging/autostart/mg-asr-daemon.desktop`, `packaging/systemd/mg-asr.service`
- Test: `tools/verify-deb.sh`

**Interfaces:**
- Produces two binary packages from one source package:
  - `mg-asr`: `/usr/bin/mg-asr`, `/usr/share/applications/org.mgasr.MgAsr.desktop`, `/etc/xdg/autostart/mg-asr-daemon.desktop`, `/usr/lib/systemd/user/mg-asr.service`, `/usr/share/mg-asr/models/en-fa.tzf`, `/usr/share/mg-asr/models/silero_vad.onnx`, `/usr/share/mg-asr/models/en-punctuation/{model.int8.onnx,bpe.vocab,manifest.toml}`, licenses/notices, GPL source/notice compliance files.
  - `mg-asr-models-fa-punctuation`: optional pack under `/usr/share/mg-asr/models/fa-punctuation/`, depends on `mg-asr (= ${binary:Version})`.
- `Depends: ffmpeg, libc6`; `Recommends: pipewire-bin | pulseaudio-utils, wl-clipboard, xclip, xdotool, xdg-desktop-portal`. App works with reduced capabilities if a recommended tool is absent; `doctor` reports it.
- `debian/rules` builds release binary with `cargo build --release --locked --offline` using vendored crates or a source tarball containing all sources; binary includes the pinned TinyASR source notice and upstream commit. `debian/copyright` lists GPL-3.0-or-later for the app/TinyASR, MIT for Silero VAD, Apache-2.0 for sherpa-onnx/Edge-Punct-Casing/Horizon-Labs, and source URLs + commit.

- [ ] **Step 1: Write the packaging files and model fetch script.** `tools/fetch-models.sh` downloads the two punctuation models and TinyASR models only when preparing a release; verifies SHA-256 from manifests; fails on mismatch. No postinst script enables services or prompts users.
- [ ] **Step 2: Add `tools/verify-deb.sh`.** It builds with `dpkg-buildpackage -us -uc -b`, runs `dpkg-deb -c` and `dpkg-deb -f`, checks required files and `Depends`/`Recommends`, verifies the desktop entry `Exec` and app ID match the portal ID, and asserts no model binaries are committed in git.
- [ ] **Step 3: Build the packages and inspect them.** Run: `bash tools/verify-deb.sh`. Expected: both `.deb` files exist; `lintian` has no errors (warnings reviewed); package contents match the list above.
- [ ] **Step 4: Clean-install verification on a disposable Debian 13 VM/snapshot (manual).** Install `mg-asr`, verify `mg-asr file` and TUI; install the optional Persian package, verify the pack appears; inspect `/usr/share/doc/mg-asr/copyright` and license texts; remove packages and verify no leftover daemon process. Do not perform this on the host without confirmation.
- [ ] **Step 5: Commit.**

```bash
git add packaging tools/fetch-models.sh tools/verify-deb.sh
git commit -m "add debian packaging and optional persian model package"
```

### Task 4.4 — Privacy, diagnostics, and documentation hardening

**Files:**
- Modify: `crates/mg-asr-desktop/src/doctor.rs`, `service.rs`, `notifications.rs`; `crates/mg-asr/src/{main,cli,file_cmd}.rs`
- Create: `crates/mg-asr-core/src/logging.rs` (redaction-safe helpers if needed)
- Create: `README.md`, `docs/usage.md`, `docs/desktop-support.md`, `docs/privacy.md`
- Test: `crates/mg-asr/tests/privacy.rs`, `crates/mg-asr-desktop/tests/doctor.rs`

**Interfaces:**
- `--debug-transcripts` is a global CLI/daemon flag that logs transcript text to stderr only; absent it, no transcript content reaches logs/notifications/state. Panic output and error strings must not embed typed text: use error codes and lengths, never prefixes/suffixes of user text in errors.
- `mg-asr doctor [--json]` reports capabilities without secrets/transcript. `docs/desktop-support.md` records the four-session matrix, shortcut behavior, auto-paste consent/token caveats, manual fallback, audio monitor semantics, and Bluetooth profile note. `docs/privacy.md` states no history, what is stored where, cloud opt-in, and how to clear clipboard/pack. `README.md` covers build, install, usage, keybindings, models, license, and troubleshooting.

- [ ] **Step 1: Write failing privacy tests.** Run the file and daemon paths with a sentinel transcript; capture stderr and notification calls; assert the sentinel is absent from logs, error output, config, state files, and notifications. Run once with `--debug-transcripts` and assert the sentinel appears only on stderr. Assert doctor JSON has no `api_key`, `token`, or sentinel values. Test error cases (missing file, corrupt audio, model missing) do not include transcript input from prior state.
- [ ] **Step 2: Run tests and confirm failure.** Run: `cargo test -p mg-asr --test privacy && cargo test -p mg-asr-desktop --test doctor`
- [ ] **Step 3: Implement logging/redaction and doctor details.** Replace any ad hoc `eprintln!` transcript output with state/latency/code messages. Ensure notifications use fixed strings. Add doctor checks for portal availability, clipboard/paste backends, audio server, model presence, Persian pack, shortcut binding report, daemon status, systemd/autostart state, and warnings such as “portal shortcuts unavailable; bind `mg-asr toggle` manually”.
- [ ] **Step 4: Write the documentation files and run tests.** Include exact manual fallback commands and the fact that auto-paste sends Ctrl+V to the focused window. Run: `cargo test -p mg-asr --test privacy && cargo test -p mg-asr-desktop --test doctor`
- [ ] **Step 5: Commit.**

```bash
git add README.md docs crates/mg-asr crates/mg-asr-desktop crates/mg-asr-core
git commit -m "add privacy guards diagnostics and user documentation"
```

### Task 4.5 — v1.0 performance, regression, and four-session release gate

**Files:**
- Create: `bench/results/v1.0.md`, `bench/scenarios/v1.0.json`
- Create: `crates/mg-asr-bench/src/gates.rs`
- Test: `crates/mg-asr-bench/tests/gates.rs`
- Create: `tools/release-checklist.md`

**Interfaces:**
- Scenario file records platform, session type, binary hash, settings, p50/p95 latency, RSS, CPU idle, RTF, and pass/fail.
- `gates.rs` evaluates recorded JSON against thresholds; release gate fails if any required scenario fails.

- [ ] **Step 1: Write failing gate tests.** Feed synthetic metrics where RTF 0.35 passes and 0.36 fails; final latency p95 300 ms passes and 301 ms fails; idle daemon RSS ≤ 160 MiB with English pack and ≤ 100 MiB with post-processing disabled; idle CPU ≤ 1% averaged over 10 s; long-file RSS growth < 64 MiB over a 1-hour synthetic input; optional Persian async p95 ≤ 2 s and RSS increase ≤ 512 MiB only if the pack is shipped. Also require the English/Persian regression corpora to keep word sequences unchanged after normalization/punctuation.
- [ ] **Step 2: Run the tests and confirm failure.** Run: `cargo test -p mg-asr-bench --test gates`
- [ ] **Step 3: Implement the gate evaluator.** Read JSON records and emit machine-readable pass/fail plus reasons. Keep thresholds in one constant table and reference them in `tools/release-checklist.md`.
- [ ] **Step 4: Execute the full v1.0 verification matrix and record results.**
  - Build release binary and `.deb` from a clean checkout; run all workspace tests; run `taskset -c 0-3` benchmarks for file/stream en/fa, English punctuation on/off, Persian pack if shipped, long file, daemon idle RSS/CPU.
  - On each of GNOME Wayland, GNOME X11, KDE Wayland, KDE X11: install `.deb` on a disposable Debian 13 image, exercise TUI mic, hotkey toggle, bilingual hotkeys, clipboard, opt-in auto-paste, system audio default/specific sink, source loss, manual fallback, and privacy checks. Record pass/fail and evidence paths in `bench/results/v1.0.md`.
  - Run `cargo test --workspace` and record the output summary.
- [ ] **Step 5: Run the release checklist and commit.**

```bash
cargo test --workspace
bash tools/verify-deb.sh
git add bench/scenarios/v1.0.json bench/results/v1.0.md crates/mg-asr-bench tools/release-checklist.md Cargo.lock
git commit -m "add v1.0 performance gates and release verification"
```

**Phase 4 gate:** all Task 4.5 scenarios pass; every four-session cell is verified on the packaged build; no unresolved blocker remains in the Phase 0 matrix. Tag `v1.0.0` only after this gate and user review.

---

## Phase 5 — v1.1 Generative Polish Providers

Exit gate: optional local or cloud rewriting runs only on finalized text, never blocks raw/fast display, never applies unguarded changes, and never leaks keys or transcripts. With no providers enabled, behavior is identical to v1.0.

### Task 5.1 — Provider config and Secret Service key storage

**Files:**
- Create: `crates/mg-asr-core/src/provider.rs`
- Modify: `crates/mg-asr-core/src/config.rs`, `crates/mg-asr-desktop/src/service.rs`, `dbus.rs`, `doctor.rs` (report provider names and configured status only)
- Test: `crates/mg-asr-core/tests/providers.rs`, `crates/mg-asr-desktop/tests/secrets.rs`

**Interfaces:**
- Produces:

```rust
pub enum ProviderPreset { OpenCode, DeepSeek, OpenAi, Custom }
pub enum ProviderConfig {
    OpenAiCompatible { preset: ProviderPreset, base_url: String, model: String, enabled: bool, timeout_ms: u64, max_output_tokens: u32 },
    LocalLlama { model_path: PathBuf, enabled: bool, threads: u16, timeout_ms: u64, max_output_tokens: u32 },
}
pub trait SecretStore: Send + Sync {
    fn set(&self, provider: &str, key: &str) -> Result<(), SecretError>;
    fn get(&self, provider: &str) -> Result<Option<String>, SecretError>;
    fn delete(&self, provider: &str) -> Result<(), SecretError>;
}
pub struct KeyringSecretStore; // oo7; service "mg-asr", account "provider:<name>"
```

- Preset base URLs: OpenCode `https://opencode.ai/inference/openai/v1`; DeepSeek `https://api.deepseek.com/v1`; OpenAI `https://api.openai.com/v1`; Custom empty. Model names have no hardcoded default and must be set by the user before enabling. Defaults: `enabled=false`, `timeout_ms=20_000`, `max_output_tokens=400`. API keys exist only in `SecretStore`. D-Bus adds `SetProviderKey(provider, key) -> Result<(), String>` and `DeleteProviderKey(provider)`; they are never logged or echoed. TUI masked key entry sends the key once.
- `Doctor` reports `{provider, kind, enabled, model, key_configured: bool}` only.

- [ ] **Step 1: Write failing tests.** With an in-memory secret store, set/get/delete roundtrips; setting the same provider overwrites; the config TOML sentinel key never appears; enabling a cloud provider without a model fails validation; enabling with a model passes; doctor output reports `key_configured` but not the key; saving config never touches the keyring; missing keyring returns a clear error and keeps the provider disabled.
- [ ] **Step 2: Run tests and confirm failure.** Run: `cargo test -p mg-asr-core --test providers`
- [ ] **Step 3: Implement provider types, presets, validation, and keyring store.** Use `oo7` in `KeyringSecretStore`; never fall back to plaintext. Extend config and D-Bus identity handling; redact secrets in error paths.
- [ ] **Step 4: Run tests and pass; commit.**

```bash
git add crates/mg-asr-core crates/mg-asr-desktop Cargo.lock
git commit -m "add provider config and keyring secret storage"
```

### Task 5.2 — Rewrite guard engine

**Files:**
- Create: `crates/mg-asr-post/src/guard.rs`
- Test: `crates/mg-asr-post/tests/rewrite_guard.rs`

**Interfaces:**
- Produces:

```rust
pub enum GuardViolation { EmptyOutput, ControlCharacters, NumbersChanged, NegationChanged, ProtectedTermMissing(String), EditRatioTooHigh { ratio: f32 }, LengthOutOfBounds { ratio: f32 } }
pub fn validate_rewrite(input: &str, candidate: &str, language: Language, protected_terms: &[String]) -> Result<(), GuardViolation>;
```

- Rules: strip surrounding whitespace; reject empty or control characters other than whitespace; tokenize into normalized tokens (Unicode-aware, case-folded for Latin, ZWNJ preserved inside words). Reject unless the multiset of numeric tokens is identical, the multiset of negation tokens is identical (English lexicon at minimum `not, no, never, n't, cannot, nobody, nothing, none, neither, nor`; Persian lexicon covers `نه، نخیر، هیچ، هیچ‌کس، هیچ‌چیز، نکن، نیست، نیستم، نیستی، نیستند، نمی...` with explicit token forms), every protected term present in input remains present unchanged, token edit ratio ≤ 0.30, and length ratio is within `0.5..=1.6`. Punctuation-only differences are allowed. Guard never mutates text.

- [ ] **Step 1: Write failing tests.** Include: identical text passes; punctuation/spacing-only change passes; changed number `20`→`30` fails `NumbersChanged`; dropped `not` fails `NegationChanged`; Persian negation and number changes fail; missing protected term `"OpenCode"` fails; adding a sentence pushes edit ratio over 0.30 and fails; empty output and embedded NUL fail; a two-word filler cleanup passes; Unicode normalization does not let fullwidth digits bypass the number check.
- [ ] **Step 2: Run tests and confirm failure.** Run: `cargo test -p mg-asr-post --test rewrite_guard`
- [ ] **Step 3: Implement guard with Unicode-aware tokenization.** Normalize Unicode NFKC for comparison only; preserve ZWNJ as part of a word during tokenization; compare numeric token multisets after canonicalizing digit forms; keep original text untouched. Thresholds live in one constants block.
- [ ] **Step 4: Run tests and pass; commit.**

```bash
cargo test -p mg-asr-post --test rewrite_guard
git add crates/mg-asr-post
git commit -m "add deterministic rewrite guard"
```

### Task 5.3 — OpenAI-compatible cloud provider adapter

**Files:**
- Create: `crates/mg-asr-desktop/src/providers/mod.rs`, `cloud.rs`, `presets.rs`
- Modify: `crates/mg-asr-desktop/src/service.rs`, `doctor.rs`
- Test: `crates/mg-asr-desktop/tests/cloud_provider.rs`

**Interfaces:**
- Consumes: `ProviderConfig`, `SecretStore`, `validate_rewrite`.
- Produces:

```rust
pub struct RewriteRequest { pub language: Language, pub text: String, pub protected_terms: Vec<String>, pub timeout: std::time::Duration }
pub trait RewriteProvider: Send + Sync {
    fn id(&self) -> &str;
    fn rewrite(&self, request: &RewriteRequest) -> Result<String, RewriteError>;
}
pub struct OpenAiCompatibleProvider { /* base URL, model, key handle, client */ }
```

- Request: `POST <base_url>/chat/completions` with `Authorization: Bearer <key>` read from SecretStore at call time, JSON body `{model, messages:[{role:"system", content:"<minimal-edit prompt>"},{role:"user", content:"<text>"}], temperature:0, max_tokens:<configured>, stream:false}`. Parse `choices[0].message.content`; trim only outer whitespace. Any HTTP error, timeout, empty/malformed response, or missing key returns `RewriteError`; never logs request/response bodies, headers, or keys. Prompt instructs: preserve words/numbers/negation/protected terms, add minimal punctuation/grammar edits only, return only the transcript. Use `reqwest` rustls; no proxies beyond standard env behavior.

- [ ] **Step 1: Write failing mock-server tests.** Use a local HTTP test server. Assert: expected path/body shape and Bearer header; key read from in-memory store; success returns candidate text; 401, 500, timeout, malformed JSON, and empty content return typed errors; API key and transcript sentinel are absent from captured logs/error strings; base URL with/without trailing slash works; OpenAI preset URLs match the constants; provider is not called when disabled or when `enabled=false` in service logic.
- [ ] **Step 2: Run tests and confirm failure.** Run: `cargo test -p mg-asr-desktop --test cloud_provider`
- [ ] **Step 3: Implement the adapter and D-Bus service hook.** Use a dedicated blocking worker/low-priority thread for requests so the async control loop never awaits network work; cap concurrent requests to one; timeout enforced by client. Resolve secret immediately before the request and drop it after.
- [ ] **Step 4: Run tests and pass; commit.**

```bash
cargo test -p mg-asr-desktop --test cloud_provider
git add crates/mg-asr-desktop Cargo.lock
git commit -m "add openai-compatible cloud rewrite provider"
```

### Task 5.4 — Local llama.cpp provider

**Files:**
- Create: `crates/mg-asr-desktop/src/providers/local.rs`
- Modify: `crates/mg-asr-desktop/src/providers/mod.rs`, `crates/mg-asr-session/src/runtime.rs`, `resources.rs`, `crates/mg-asr-desktop/src/service.rs`
- Test: `crates/mg-asr-desktop/tests/local_provider.rs`

**Interfaces:**
- Consumes: `llama-cpp-2` crate and a user-supplied GGUF path (no bundled weights, no automatic download). `LocalLlama` provider config from Task 5.1.
- Produces: `pub struct LocalLlamaProvider`; implements `RewriteProvider`. Load the GGUF once in a low-priority worker; thread count is limited to `min(config.threads, 2)`; generation uses temperature 0, bounded output tokens, and timeout. If loading/generation fails or is cancelled, return error and free resources; never block TinyASR or the runtime control loop. While a session is actively listening/finishing, local rewrite jobs are deferred (queued per finalized text) until idle or triggered by the user; cloud jobs may run after finalization as configured.

- [ ] **Step 1: Write failing tests with a fake rewrite engine.** Tests: disabled/missing model returns typed error; active session defers local job until runtime reports Finished; timeout returns error and does not leak partial generated text; two queued jobs collapse to one latest request; thread count passed to backend is capped at 2; provider drop releases resources. A `#[ignore]` real-GGUF smoke test checks that a tiny configured model either generates text or returns a structured error without hanging, and never logs prompt text by default.
- [ ] **Step 2: Run tests and confirm failure.** Run: `cargo test -p mg-asr-desktop --test local_provider`
- [ ] **Step 3: Implement the adapter behind a `RewriteBackend` seam** so tests use a fake backend and production uses `llama-cpp-2`. Load model lazily on first enabled job; use a single worker thread with a bounded queue; keep prompt outside logs.
- [ ] **Step 4: Run tests and pass; commit.**

```bash
cargo test -p mg-asr-desktop --test local_provider
git add crates/mg-asr-desktop crates/mg-asr-session Cargo.lock
git commit -m "add optional local llama.cpp rewrite provider"
```

### Task 5.5 — Opt-in async polish UX and export layers

**Files:**
- Modify: `crates/mg-asr-core/src/session.rs`, `client.rs`; `crates/mg-asr-session/src/runtime.rs`; `crates/mg-asr-tui/src/app.rs`, `ui.rs`; `crates/mg-asr-desktop/src/dbus.rs`, `client.rs`, `service.rs`; `crates/mg-asr/src/export.rs`
- Create: `crates/mg-asr-session/src/rewrite.rs`
- Test: `crates/mg-asr-session/tests/rewrite_flow.rs`, `crates/mg-asr-tui/tests/polish.rs`, `crates/mg-asr/tests/export_layers.rs`

**Interfaces:**
- Extend snapshot segment/view model with optional derived layer:
  `SegmentView` gains `rewritten: Option<String>`, `rewrite_state: RewriteState` (`Off | Pending | Applied | Rejected(String)`), and `SessionSnapshot` gains `rewrite_provider: Option<String>`. Fast fields (`raw`, `processed`) are never overwritten.
- TUI view cycles `Raw → Processed → Polish` with `Tab`; `Polish` is shown only when a rewrite exists or is pending. Explicit `p` in Finished state starts polish for the configured enabled provider if none ran; per-profile `auto_polish` (config, default false) may request polish automatically after Finished. While Listening, no rewrite worker is invoked. On completion, playback never blocks; `polish` display shows pending indicator and swaps in only after guard passes. If guard rejects, `rewritten` stays `None`, `fallback`/rejection records a compact reason code, and Processed remains available.
- Export: TUI Save/Copy exports the selected view (`Raw`, `Processed`, or `Polish`). JSON adds `layers: {raw: {...}, processed: {...}, rewritten: {text: Option<String>, provider: Option<String>, state: RewriteState, guard: Option<String>}}`; existing `segments[].raw`/`processed`/`text` stay for v1.0 backward compatibility. Raw words/timestamps are unchanged.
- D-Bus adds `PolishLast() -> Result<(), String>` and provider summaries (no keys) in `Doctor`/settings.

- [ ] **Step 1: Write failing flow tests.** With a delayed fake provider: `Finished` emits fast snapshot before rewrite; `PolishLast`/auto-polish marks `Pending`; guard-passed result sets `rewritten` and `Applied` without changing raw/processed; guard rejection keeps `rewritten=None` and records rejection; a stale result from a previous session is dropped; a second Session start cancels pending polish; export JSON contains all three layers and raw word timestamps; TUI tab order and pending/fallback rendering match; disabled provider leaves UI unchanged. Assert no transcript sentinel in logs or notifications.
- [ ] **Step 2: Run tests and confirm failure.** Run: `cargo test -p mg-asr-session --test rewrite_flow && cargo test -p mg-asr-tui --test polish && cargo test -p mg-asr --test export_layers`
- [ ] **Step 3: Implement rewrite coordinator and snapshot updates.** One rewrite worker; jobs carry `session_generation`, segment indices, provider id, protected-term list; only accept results when generation matches and guard passes. Construct `validate_rewrite` inputs from the finalized fast text and candidate; protected terms come from an optional `[glossary]` list in config (allowed to remain empty).
- [ ] **Step 4: Implement TUI polish view and export layers.** Show provider name and state in header/status; never block UI on network/generation; error messages use codes like `provider_timeout` not provider payloads. Wire `PolishLast` through D-Bus and daemon config (`auto_polish` false default).
- [ ] **Step 5: Run tests and pass; commit.**

```bash
cargo test -p mg-asr-session --test rewrite_flow
cargo test -p mg-asr-tui --test polish
cargo test -p mg-asr --test export_layers
git add crates/mg-asr-core crates/mg-asr-session crates/mg-asr-tui crates/mg-asr-desktop crates/mg-asr
git commit -m "add opt-in async polish layers and guarded export"
```

**Phase 5 gate:** with no provider enabled, all v1.0 tests and benchmarks still pass and no network calls occur. With a mock cloud endpoint and a local fake backend, record: raw/fast latency unchanged; polish only after Finished; guard rejection keeps fast text; exported JSON includes all layers and raw timestamps; `config.toml`, logs, notifications, and doctor contain neither key nor transcript. Update README/usage docs and bump to `v1.1.0` after user review.

---

## Execution Notes

- Each task is independently reviewable; do not start a later phase before the prior gate is recorded.
- Tests requiring real models/audio must use `#[ignore]` and be run explicitly by the phase gate so the default `cargo test --workspace` stays fast and deterministic.
- If a task reveals an interface mismatch with the pinned TinyASR API, keep the crate-internal interfaces in this plan stable and adapt inside the engine backend; do not leak upstream types outside `mg-asr-engine`.
- Keep `bench/results/` evidence files with actual commands, hardware/CPU affinity, and binary/source revision; do not replace failed measurements with estimates.
