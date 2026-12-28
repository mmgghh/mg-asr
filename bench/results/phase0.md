# Phase 0 engine benchmark baseline (Task 0.2)

- Date recorded: 2026-12-29
- Base revision: `985a906` (branch `tinyasr-desktop-plan`) plus Task 0.2 benchmark harness
- Pinned engine: `tinyasr` git rev `39021c5372df3d311c9968583c60331e03ab097b` (`tinyasr` crate API version 10)
- Measurement host CPU: Intel(R) Core(TM) i7-6500U @ 2.50 GHz, 2 physical cores / 4 logical CPUs (SMT), AVX2/FMA, no AVX-512; `taskset -c 0-3` pins to logical CPUs 0–3 (all 4 logical CPUs of this machine). Note: this machine has 2 physical cores, so it is an SMT 4-logical-CPU host rather than a 4-physical-core desktop.

## Gate status: BLOCKED by missing real-speech fixtures (controller ruling R6)

`bench/fixtures/en.wav` and `bench/fixtures/fa.wav` are **not present on this machine**.

- **Phase 0 real-speech baseline and performance gate are NOT satisfied here.**
- Per controller ruling R6 and `AGENTS.md`, no real-speech measurements are fabricated or estimated. Every real-fixture measurement cell below is `—` (unmeasured).
- The Phase 0 performance gate requires real-speech fixtures run on the 4-logical-CPU floor (`taskset -c 0-3`): selected defaults must achieve **RTF ≤ 0.35** and **p95 stop-to-final latency (`final_ms` p95) ≤ 300 ms**. If defaults miss, choose the measured configuration that passes and record it as default; if no configuration passes, stop and revise performance scope before Phase 1.

### Missing-fixture exit-code verification (actual run on this machine)

Exact plan command (run with release build already compiled):

```text
$ taskset -c 0-3 cargo run --release -p mg-asr-bench -- engine --audio bench/fixtures/en.wav --lang en --threads 4 --beam 4
mg-asr-bench: fixture not found: bench/fixtures/en.wav
exit code: 2   (stdout: empty; stderr: mg-asr-bench: fixture not found: bench/fixtures/en.wav)
```

`--audio bench/fixtures/fa.wav --lang fa` likewise exits with code `2` and empty stdout. Missing fixture is checked before model loading or spawning `ffmpeg`.

## What the harness measures

CLI: `mg-asr-bench engine --audio <FILE> --lang en|fa --threads N --beam N [--low-cpu]` prints one JSON line:
`{"wall_ms":...,"audio_ms":...,"rtf":...,"load_ms":...,"final_ms":...,"rss_kib":...}`.

- `load_ms`: in-process `tinyasr::Models::load_file` (`en-fa.tzf` + `silero_vad.onnx` from `$MG_ASR_MODEL_DIR` if set, else `/usr/local/share/tinyasr/models`) plus `models.set_threads(threads)`; models are loaded once per run and reused by the session (OS page cache warm).
- `audio_ms`: decoded audio samples × 1000 / 16000 after `ffmpeg` conversion to 16 kHz mono `f32le`.
- `wall_ms`: wall time around the whole streaming session (`Session::new` + `session.push` of 100 ms / 1600-sample chunks pushed back-to-back with no real-time sleeps + `session.finish()`). Audio decoding runs concurrently on the `ffmpeg` child and is reaped before `finish()`.
- `final_ms`: stop-to-final latency for that session — wall time of `session.finish()` after all audio chunks have been pushed.
- `rtf`: `mg_asr_bench::rtf(audio_ms, wall_ms)` = `wall_ms / audio_ms` (`0.0` when `audio_ms == 0`).
- `rss_kib`: `VmRSS` from `/proc/self/status` read after `session.finish()`.
- Transcript text is never printed to stdout or stderr; stdout carries only the single JSON object on success. Corrupt/undecodable audio exits `1` (nonzero `ffmpeg` exit is detected by reaping `ffmpeg`, so partial decode is never reported as a passing run).

## Required real-speech baseline table (4-logical-CPU run — UNMEASURED / BLOCKED)

| Fixture (`--lang`) | Configuration | `wall_ms` | `audio_ms` | RTF | Load `load_ms` | Finalization `final_ms` | RSS `rss_kib` | Status |
|---|---|---|---|---|---|---|---|---|
| `bench/fixtures/en.wav` (`en`) | threads=4, beam=4 (candidate default) | — | — | — | — | — | — | BLOCKED: fixture missing |
| `bench/fixtures/en.wav` (`en`) | threads=4, beam=4, `--low-cpu` | — | — | — | — | — | — | BLOCKED: fixture missing |
| `bench/fixtures/en.wav` (`en`) | threads=4, beam=1 | — | — | — | — | — | — | BLOCKED: fixture missing |
| `bench/fixtures/en.wav` (`en`) | threads=4, beam=1, `--low-cpu` | — | — | — | — | — | — | BLOCKED: fixture missing |
| `bench/fixtures/fa.wav` (`fa`) | threads=4, beam=4 (candidate default) | — | — | — | — | — | — | BLOCKED: fixture missing |
| `bench/fixtures/fa.wav` (`fa`) | threads=4, beam=4, `--low-cpu` | — | — | — | — | — | — | BLOCKED: fixture missing |
| `bench/fixtures/fa.wav` (`fa`) | threads=4, beam=1 | — | — | — | — | — | — | BLOCKED: fixture missing |
| `bench/fixtures/fa.wav` (`fa`) | threads=4, beam=1, `--low-cpu` | — | — | — | — | — | — | BLOCKED: fixture missing |

All durations in the table are in milliseconds (`ms`), `rss_kib` in KiB.

## Exact commands to run once fixtures are supplied

Prerequisites:

1. Place real-speech `bench/fixtures/en.wav` and `bench/fixtures/fa.wav` locally (see `bench/fixtures/README.md`).
2. Confirm model files exist in `$MG_ASR_MODEL_DIR` (if set) or `/usr/local/share/tinyasr/models`.
3. Build the release binary once so Cargo build messages do not clutter runs:

   ```bash
   export PATH="$HOME/.cargo/bin:$PATH"
   cargo build --release -p mg-asr-bench
   ```

Single-run commands (exact plan commands plus `fa` and `--low-cpu` / `--beam 1` variants):

```bash
# Candidate defaults (beam 4, low_cpu off)
taskset -c 0-3 cargo run --release -p mg-asr-bench -- engine --audio bench/fixtures/en.wav --lang en --threads 4 --beam 4
taskset -c 0-3 cargo run --release -p mg-asr-bench -- engine --audio bench/fixtures/fa.wav --lang fa --threads 4 --beam 4

# --low-cpu variants (beam 4)
taskset -c 0-3 cargo run --release -p mg-asr-bench -- engine --audio bench/fixtures/en.wav --lang en --threads 4 --beam 4 --low-cpu
taskset -c 0-3 cargo run --release -p mg-asr-bench -- engine --audio bench/fixtures/fa.wav --lang fa --threads 4 --beam 4 --low-cpu

# --beam 1 variants
taskset -c 0-3 cargo run --release -p mg-asr-bench -- engine --audio bench/fixtures/en.wav --lang en --threads 4 --beam 1
taskset -c 0-3 cargo run --release -p mg-asr-bench -- engine --audio bench/fixtures/fa.wav --lang fa --threads 4 --beam 1

# Combined low-CPU + beam 1 variants (optional extra candidates)
taskset -c 0-3 cargo run --release -p mg-asr-bench -- engine --audio bench/fixtures/en.wav --lang en --threads 4 --beam 1 --low-cpu
taskset -c 0-3 cargo run --release -p mg-asr-bench -- engine --audio bench/fixtures/fa.wav --lang fa --threads 4 --beam 1 --low-cpu
```

Repeated runs for the **p95 stop-to-final ≤ 300 ms** gate (`final_ms` is a single stop-to-final sample per process run; collect N=20 samples per configuration):

```bash
mkdir -p /tmp/opencode/phase0-bench
collect() {
  local name="$1"; shift
  : > "/tmp/opencode/phase0-bench/${name}.jsonl"
  for i in $(seq 1 20); do
    taskset -c 0-3 cargo run --quiet --release -p mg-asr-bench -- engine "$@" \
      >> "/tmp/opencode/phase0-bench/${name}.jsonl" || return 1
  done
}
collect en-default    --audio bench/fixtures/en.wav --lang en --threads 4 --beam 4
collect fa-default    --audio bench/fixtures/fa.wav --lang fa --threads 4 --beam 4
collect en-lowcpu     --audio bench/fixtures/en.wav --lang en --threads 4 --beam 4 --low-cpu
collect fa-lowcpu     --audio bench/fixtures/fa.wav --lang fa --threads 4 --beam 4 --low-cpu
collect en-beam1      --audio bench/fixtures/en.wav --lang en --threads 4 --beam 1
collect fa-beam1      --audio bench/fixtures/fa.wav --lang fa --threads 4 --beam 1
collect en-beam1-low  --audio bench/fixtures/en.wav --lang en --threads 4 --beam 1 --low-cpu
collect fa-beam1-low  --audio bench/fixtures/fa.wav --lang fa --threads 4 --beam 1 --low-cpu

python3 - <<'PY'
import json, pathlib, statistics
for p in sorted(pathlib.Path('/tmp/opencode/phase0-bench').glob('*.jsonl')):
    rows = [json.loads(line) for line in p.read_text().splitlines() if line.strip()]
    f = sorted(r['final_ms'] for r in rows)
    p95 = f[max(0, -(-95 * len(f) // 100) - 1)]
    rtf_med = statistics.median(r['rtf'] for r in rows)
    print(f"{p.stem:16s} final_ms p95={p95}ms median_rtf={rtf_med:.4f} "
          f"gate_rtf<=0.35:{rtf_med <= 0.35} gate_p95<=300ms:{p95 <= 300}")
PY
```

Record the measured rows and the chosen default configuration back into the baseline table above before treating Phase 0 performance evidence as satisfied.

## Non-gate smoke test only (synthetic sine WAV — NOT real-speech baseline)

> **WARNING:** Everything in this section uses temporary synthetic sine-wave audio generated in `/tmp/opencode` purely to verify the binary works end to end. Sine tones are **not human speech**; these numbers are **smoke-test plumbing evidence only**, are **not** the Phase 0 real-speech baseline, and must **not** be used to pass the Phase 0 gate or select engine defaults.

Inputs generated with:

```bash
ffmpeg -hide_banner -loglevel error -y -f lavfi -i "sine=frequency=440:duration=5" -ar 48000 -ac 2 -c:a pcm_s16le /tmp/opencode/mg-asr-smoke-sine.wav
ffmpeg -hide_banner -loglevel error -y -f lavfi -i "sine=frequency=300:duration=0.35" -ar 16000 -ac 1 -c:a pcm_s16le /tmp/opencode/mg-asr-smoke-short.wav
```

Runs executed via `taskset -c 0-3 cargo run --quiet --release -p mg-asr-bench -- engine ...` (all exited `0`, one JSON line on stdout):

| Smoke label | Args after `engine` | Raw JSON output |
|---|---|---|
| `sine-en-b4` | `--audio /tmp/opencode/mg-asr-smoke-sine.wav --lang en --threads 4 --beam 4` | `{"wall_ms":452,"audio_ms":5000,"rtf":0.0904,"load_ms":347,"final_ms":110,"rss_kib":62412}` |
| `sine-fa-b4` | `--audio /tmp/opencode/mg-asr-smoke-sine.wav --lang fa --threads 4 --beam 4` | `{"wall_ms":460,"audio_ms":5000,"rtf":0.092,"load_ms":347,"final_ms":119,"rss_kib":63048}` |
| `sine-en-b4-lowcpu` | `--audio /tmp/opencode/mg-asr-smoke-sine.wav --lang en --threads 4 --beam 4 --low-cpu` | `{"wall_ms":447,"audio_ms":5000,"rtf":0.0894,"load_ms":349,"final_ms":109,"rss_kib":66892}` |
| `sine-fa-b4-lowcpu` | `--audio /tmp/opencode/mg-asr-smoke-sine.wav --lang fa --threads 4 --beam 4 --low-cpu` | `{"wall_ms":462,"audio_ms":5000,"rtf":0.0924,"load_ms":346,"final_ms":121,"rss_kib":66808}` |
| `sine-en-b1` | `--audio /tmp/opencode/mg-asr-smoke-sine.wav --lang en --threads 4 --beam 1` | `{"wall_ms":439,"audio_ms":5000,"rtf":0.0878,"load_ms":346,"final_ms":101,"rss_kib":67076}` |
| `sine-fa-b1` | `--audio /tmp/opencode/mg-asr-smoke-sine.wav --lang fa --threads 4 --beam 1` | `{"wall_ms":448,"audio_ms":5000,"rtf":0.0896,"load_ms":345,"final_ms":107,"rss_kib":62172}` |
| `short-en-b4` (350 ms tail chunk) | `--audio /tmp/opencode/mg-asr-smoke-short.wav --lang en --threads 4 --beam 4` | `{"wall_ms":172,"audio_ms":350,"rtf":0.49142857142857144,"load_ms":343,"final_ms":81,"rss_kib":63064}` |

Additional error-path checks verified on this machine:

- Corrupt input (`/tmp/opencode/mg-asr-corrupt.wav` containing `"not audio data"`): exits `1`, stdout is empty, stderr reports `ffmpeg exited with exit status: ...`, and no `ffmpeg` child process remains running.
