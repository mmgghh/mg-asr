# v1.0 Release Checklist

**Status rule:** do not tag `v1.0.0` until every required scenario in
`bench/scenarios/v1.0.json` passes the gate evaluator, every four-session cell
is verified on the packaged build, no Phase 0 matrix blocker remains open, and a
user review has approved the recorded evidence. A `NOT RUN`, `FAIL`, or
`UNKNOWN` scenario is not a pass.

## Threshold table (single source: `crates/mg-asr-bench/src/gates.rs` `THRESHOLDS`)

| Field | Threshold | Rule |
|---|---|---|
| `max_rtf_p95` | 0.35 | RTF p95 ≤ 0.35 |
| `max_final_latency_p95_ms` | 300 | stop-to-final latency p95 ≤ 300 ms |
| `max_idle_rss_en_pack_mib` | 160 | idle daemon RSS with English punctuation pack ≤ 160 MiB |
| `max_idle_rss_postproc_disabled_mib` | 100 | idle daemon RSS with post-processing disabled ≤ 100 MiB |
| `max_idle_cpu_pct` | 1 | idle CPU averaged over the sampling window ≤ 1% |
| `idle_cpu_window_secs` | 10 | idle CPU averaging window ≥ 10 s |
| `max_long_file_rss_growth_mib` | 64 | 1-hour synthetic input RSS growth < 64 MiB (strict) |
| `long_file_min_duration_secs` | 3600 | long-file input duration ≥ 3600 s (1 hour) |
| `max_persian_async_p95_ms` | 2000 | optional Persian async punctuation p95 ≤ 2000 ms (≤ 2 s) |
| `max_persian_rss_increase_mib` | 512 | optional Persian async RSS increase ≤ 512 MiB (only if pack shipped) |

The evaluator also requires:

- all required scenario ids in `REQUIRED_SCENARIO_IDS` (plus `persian-async`
  when `persian_pack_shipped` is true) present exactly once;
- every listed scenario recorded `PASS` (not `FAIL`, `NOT RUN`, or `UNKNOWN`)
  with evidence paths and threshold-compliant metrics;
- both English and Persian regression corpora present at the declared paths,
  every line validated (id/language/non-empty/unique), `expected != raw`, and
  each case run through the real deterministic `mg_asr_post::normalize` (plus
  `tidy_english` for English) with no word-sequence change, and `expected`
  word-equivalent to both raw and processed output. Neural punctuation output is
  additionally verified by the ignored real-model corpus tests (run from repo root
  after the release build in **Release commands** below, because the command uses
  `$PWD/target/release/mg-asr-fa-punct`; absolute paths are required because Cargo
  executes integration tests inside the package directory, and explicitly set
  missing paths now fail instead of skipping). Expect `2 passed` and the printed
  checked-case counts (25 English, 28 Persian).

## Release commands

Run from the repository root with the pinned Rust 1.89 toolchain and warm
offline cache:

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo fmt --all -- --check
cargo clippy --offline --locked --workspace --all-targets -- -D warnings
dbus-run-session -- cargo test --offline --locked --workspace
cargo test --offline --locked -p mg-asr-bench --test gates

# Release preparation populates/verifies pinned models under $PWD/models/
# (including $PWD/models/tinyasr/ and models/en-punctuation/). This downloads
# and SHA-256-verifies (cached); use --check to verify already-fetched files.
bash tools/fetch-models.sh

cargo build --release --offline --locked --bin mg-asr --bin mg-asr-fa-punct --bin mg-asr-bench

# Ignored real-model corpus tests use the built release Persian worker.
MG_ASR_EN_PUNCT_DIR="$PWD/models/en-punctuation" \
MG_ASR_FA_PUNCT_DIR="$PWD/models/fa-punctuation" \
MG_ASR_FA_PUNCT_WORKER="$PWD/target/release/mg-asr-fa-punct" \
cargo test --offline --locked -p mg-asr-post --test postproc_corpus -- --ignored --nocapture

bash tools/verify-deb.sh
```

Run the performance benchmarks on the 4-logical-CPU floor with real local
fixtures (`bench/fixtures/en.wav`, `bench/fixtures/fa.wav`; not committed) and
the pinned models:

```bash
export PATH="$HOME/.cargo/bin:$PATH"
# `tools/fetch-models.sh` populates $PWD/models/tinyasr/ and $PWD/models/en-punctuation/.
# Runtime model resolution checks MG_ASR_MODEL_DIR, user models, /usr/share/mg-asr/models,
# and /usr/local/share/tinyasr/models; it does not auto-discover repo models/tinyasr/.
# Set MG_ASR_MODEL_DIR to the verified directory you fetched/installed (either
# "$PWD/models/tinyasr" after fetch-models, or /usr/local/share/tinyasr/models).
export MG_ASR_MODEL_DIR="${MG_ASR_MODEL_DIR:-$PWD/models/tinyasr}"
export MG_ASR_EN_PUNCT_DIR="$PWD/models/en-punctuation"

# Engine streaming benchmarks (repeat 20 runs for p50/p95 stop-to-final latency)
taskset -c 0-3 ./target/release/mg-asr-bench engine \
  --audio bench/fixtures/en.wav --lang en --threads 4 --beam 4 --low-cpu
taskset -c 0-3 ./target/release/mg-asr-bench engine \
  --audio bench/fixtures/fa.wav --lang fa --threads 4 --beam 4 --low-cpu

# File mode reads config; isolate XDG_CONFIG_HOME so documented postproc scenarios
# are reproducible regardless of the user's personal config.toml.
file_cfg=$(mktemp -d /tmp/opencode/mg-asr-file-config.XXXXXX)
XDG_CONFIG_HOME="$file_cfg" taskset -c 0-3 ./target/release/mg-asr file bench/fixtures/en.wav --lang en --threads 4 --beam 4 --low-cpu --output -
XDG_CONFIG_HOME="$file_cfg" taskset -c 0-3 ./target/release/mg-asr file bench/fixtures/en.wav --lang en --threads 4 --beam 4 --low-cpu --no-postproc --output -
XDG_CONFIG_HOME="$file_cfg" taskset -c 0-3 ./target/release/mg-asr file bench/fixtures/fa.wav --lang fa --threads 4 --beam 4 --low-cpu --output -
rm -rf "$file_cfg"

# Optional Persian async punctuation worker (only if the pack is shipped).
# Derive the whitespace-joined corpus from the committed JSONL fixture:
mkdir -p /tmp/opencode/postproc /tmp/opencode/v1
jq -r .raw bench/fixtures/postproc/fa.jsonl | paste -sd' ' - > /tmp/opencode/postproc/fa-corpus.txt
taskset -c 0-3 ./target/release/mg-asr-fa-punct --bench \
  --model-dir models/fa-punctuation \
  --text-file /tmp/opencode/postproc/fa-corpus.txt --runs 20 --threads 2

# Long synthetic file (1 hour, generated outside git under /tmp/opencode).
# RSS growth is (sampled max VmRSS after model warmup - post-warmup baseline VmRSS) / 1024;
# run in background, capture baseline at ~5 s, sample VmRSS from /proc/$pid/status every
# second (or periodically) until exit, then record rss_growth_mib in the scenario JSON.
mkdir -p /tmp/opencode/v1
ffmpeg -hide_banner -loglevel error -y -stream_loop -1 -i bench/fixtures/en.wav \
  -t 3600 -vn -ac 1 -ar 16000 -c:a pcm_s16le /tmp/opencode/long-en-1h.wav
taskset -c 0-3 ./target/release/mg-asr-bench engine \
  --audio /tmp/opencode/long-en-1h.wav --lang en --threads 4 --beam 4 --low-cpu \
  > /tmp/opencode/v1/long-file-1h.json &
long_pid=$!
# After ~5 s warmup: read baseline `VmRSS:` from /proc/$long_pid/status, then sample it
# until the process exits; compute max_rss_kib - baseline_kib (divide by 1024 for MiB).
wait "$long_pid"

# Daemon idle RSS/CPU harness (repeat for postproc.enabled=true and false;
# set POSTPROC_ENABLED=false for the disabled run to write the config override):
dbus-run-session -- bash -s <<'EOF'
repo="$PWD"; base=$(mktemp -d /tmp/opencode/mg-asr-idle.XXXXXX)
export XDG_CONFIG_HOME="$base/config" XDG_STATE_HOME="$base/state" XDG_DATA_HOME="$base/data"
export MG_ASR_MODEL_DIR="${MG_ASR_MODEL_DIR:-$repo/models/tinyasr}"
export MG_ASR_EN_PUNCT_DIR="$repo/models/en-punctuation"
if [ "${POSTPROC_ENABLED:-true}" = "false" ]; then
  mkdir -p "$base/config/mg-asr"
  printf 'version = 1\n[postproc]\nenabled = false\n' > "$base/config/mg-asr/config.toml"
fi
env -u WAYLAND_DISPLAY -u DISPLAY "$repo/target/release/mg-asr" daemon --hidden &
dpid=$!
trap 'kill "$dpid" 2>/dev/null || true; wait "$dpid" 2>/dev/null || true; rm -rf "$base"' EXIT
sleep 5
rss_kib=$(awk '/VmRSS:/ {print $2}' "/proc/$dpid/status")
c0=$(awk '{print $14 + $15}' "/proc/$dpid/stat")
sleep 10
c1=$(awk '{print $14 + $15}' "/proc/$dpid/stat")
awk -v r="$rss_kib" -v a="$c0" -v b="$c1" 'BEGIN { printf "rss_mib=%.2f idle_cpu_pct=%.2f\n", r/1024, ((b-a)/100.0)/10.0*100.0 }'
find "/proc/$dpid/task" -name children -exec cat {} +   # must be empty (no mg-asr-fa-punct)
EOF
```

Record every measured value, exact command, binary/package SHA-256, host CPU
topology, date, and evidence path in `bench/scenarios/v1.0.json` and
`bench/results/v1.0.md`. Never estimate or reuse another host/configuration's
numbers. Evaluate the recorded matrix:

```bash
./target/release/mg-asr-bench gates --scenario bench/scenarios/v1.0.json
echo "gate_rc=$?"   # 0 only if every required scenario and corpus passes
```

## Required evidence before tagging

1. **Workspace verification:** fmt/clippy/full workspace test summary,
   `tools/verify-deb.sh` output including lintian result and package hashes.
2. **Profile:** Debian 13, 4-logical-CPU floor, CPU model/topology, settings
   (threads, beam, low-cpu, postproc on/off, Persian pack default-off), commit.
3. **Performance matrix:** file/stream en/fa, English post-processing on/off,
   Persian pack if shipped, long 1-hour file RSS growth, daemon idle RSS with
   English pack and post-processing disabled, idle CPU averaged over ≥ 10 s.
4. **Regression corpora:** `bench/fixtures/postproc/en.jsonl` and `fa.jsonl`
   pass the gate evaluator's actual normalization/tidy pipeline checks, and the
   ignored real-model English/Persian corpus tests pass their word-equivalence
   checks (`postproc_corpus -- --ignored` command above).
5. **Four-session packaged-build matrix (one row per cell, release-blocking):**
   on disposable Debian 13 images/snapshots, install the built `.deb` and check
   each of:
   - **GNOME 48 Wayland** (`desktop-gnome-wayland`)
   - **GNOME 48 X11** (`desktop-gnome-x11`)
   - **KDE Plasma 6.3 Wayland** (`desktop-kde-wayland`)
   - **KDE Plasma 6.3 X11** (`desktop-kde-x11`)

   For every cell exercise TUI microphone, hotkey toggle, bilingual hotkeys,
   clipboard delivery, opt-in auto-paste (consent/restore-token and fallback),
   system audio from default output and a specific sink, source loss (no silent
   reconnect), manual `mg-asr toggle` fallback, and privacy checks (no transcript
   in logs/notifications/state). Record pass/fail and evidence paths for each
   cell, including `systemd-run --user` env check and restore-token mode checks.
6. **Clean-install VM:** install both packages on a disposable Debian 13 VM,
   verify `mg-asr file`, TUI, optional Persian pack discovery, license texts,
   and removal with no leftover daemon (`clean-install-vm`).
7. **Hardware/Bluetooth:** run wired and Bluetooth A2DP system-audio monitor
   checks from `tools/probes/bluetooth-audio-check.md` on target hardware
   (`hardware-bluetooth`), including no A2DP→HFP profile switch and source-loss
   behavior.
8. **Gate report:** `mg-asr-bench gates --scenario bench/scenarios/v1.0.json`
   output with `"pass": true` and empty reasons. Any open Phase 0 matrix blocker
   keeps the Phase 4 release gate unmet.

## Tagging reminder

Do **not** create or push tag `v1.0.0` while any required scenario is
`NOT RUN`, `FAIL`, or `UNKNOWN`, any threshold fails, or user review is
incomplete. Tag only after the Phase 4 gate passes and the user explicitly
reviews and approves the release evidence.
