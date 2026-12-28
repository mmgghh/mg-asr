# Phase 0 Post-Processing Spikes (Task 0.4)

**Gate status (2026-12-29): PASS.**
- **English (always-on fast path): PASS.** 75-word p95 = **11.78 ms** at 2 threads
  (≤ 30 ms gate), load and inference complete with no network.
- **Persian Horizon-Labs `punctuation-restoration-small` int8: APPROVED for Phase 4 only**
  as the optional, opt-in, asynchronous Persian pack for Phase 4/v1.0 (not an always-on
  default). 30-word p95 = **36.59 ms** at 4 threads (≤ 1.5 s gate); isolated-session
  steady-state RSS = **467.2 MiB** (≤ 512 MiB gate). Per controller ruling, the Phase 0
  "RSS ≤ 512 MiB" gate means steady-state resident set after load/warmup (`VmRSS` /
  `rss_kib`), consistent with the plan's steady-state RSS convention and this benchmark's
  field naming. **Phase 4 risk (not a Phase 0 gate failure):** transient load-time peak
  RSS (`VmHWM`) is **526.5 MiB**; see "Concerns / follow-ups" below. The pack is not
  required for file/English workflows.

- Branch: `tinyasr-desktop-plan`; base revision before Task 0.4: `ceb3845`
  (`ceb384584862f4a5ad72014fca22913327778393`).
- Measurement date: `2026-12-29T02:24:25+03:30` (Asia/Tehran).
- Benchmark binary built by: `cargo build --release --offline --example punct_bench -p mg-asr-post`
  with Rust `1.89.0`, `sherpa-onnx 2.0.4`, `ort 2.0.0-rc.10`, `tokenizers 0.21.4`.

## 1. Environment and CPU affinity

| Item | Observed value |
|---|---|
| OS / kernel | Debian GNU/Linux 13 (trixie), `Linux mg1 6.12.121+deb13-amd64 #1 SMP PREEMPT_DYNAMIC Debian 6.12.121-1 (2026-12-06) x86_64` |
| CPU | Intel(R) Core(TM) i7-6500U CPU @ 2.50 GHz, 2 physical cores / 4 logical CPUs (0–3) |
| Memory | 15,838 MiB total (16 GB host; project floor is 4 logical CPUs / 8 GB) |
| CPU affinity | `taskset -c 0-3` on every benchmark invocation (all four logical CPUs available, matching the 4-CPU floor) |
| Runtime | `rustc 1.89.0`, `cargo 1.89.0` |

All timing runs were executed sequentially with no other benchmark process running.
`warmup = 3`, `runs = 100` for English and `runs = 20` for Persian per input/thread
configuration. Latency values are wall-clock per inference call; p95 uses linear
interpolation on sorted samples. Transcript text is never emitted by the benchmark —
stdout is one JSON line of timings/sizes/counts only.

## 2. Model packs, licenses, and checksums

Model binaries were acquired outside git into ignored model directories. Manifests pin
upstream URLs, licenses, expected files, byte sizes, and SHA-256 values; recomputed
checksums match the manifests exactly.

| Pack | File | Bytes | SHA-256 (verified) |
|---|---|---|---|
| `models/en-punctuation/` | `model.int8.onnx` | 7,490,500 | `9d611f445fe4a46186080fe161be6059d87d72eb88d3a8cb00c1a06e83a6067e` |
| | `bpe.vocab` | 149,430 | `e118b7ad88c54db562517df49e1cffd4836d166c34fb190fd311d7f34eb238f5` |
| `models/fa-punctuation/` | `model.onnx` (`model_quantized.onnx`) | 268,414,381 | `5679870be92c7fa47c9be9b2872fac389ef28d43d2c33f35e1315b93a82f4ace` |
| | `tokenizer.json` | 34,363,286 | `f34b44a6dc8a0eef651bfa10e8325057530152606a69d9c3b6ae02efb1558f0a` |
| | `config.json` | 2,110 | `f457c77954f0720ff2c0624b92714fb551bd19c42fba0625ee7af1740df49e05` |

Licenses:
- **English pack:** Apache-2.0. Edge-Punct-Casing weights (Apache-2.0, verified from the
  upstream GitHub license) redistributed by k2-fsa/sherpa-onnx (Apache-2.0) in
  `sherpa-onnx-online-punct-en-2024-08-06.tar.bz2`. Detailed attribution is in
  `models/en-punctuation/README.md`.
- **Persian candidate:** Apache-2.0. Horizon-Labs/punctuation-restoration-small
  (`mmBERT-small` / ModernBERT token classification; base `jhu-clsp/mmBERT-small`,
  Apache-2.0), verified from the Hugging Face model card/API on 2026-12-29.

`models/*/.gitignore` and the root `.gitignore` keep all downloaded `.onnx`, vocab,
tokenizer, and config binaries untracked. Only manifests, the English README, and the
fixtures/results are committed.

## 3. Exact commands

Reproducible input text files are derived from the committed corpus fixtures (197 English
words and 196 Persian words; the benchmark slices the first 8/75 and 30/100 whitespace
words respectively):

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo build --release --offline --example punct_bench -p mg-asr-post

jq -r .raw bench/fixtures/postproc/en.jsonl | paste -sd' ' - > /tmp/opencode/postproc/en-corpus.txt
jq -r .raw bench/fixtures/postproc/fa.jsonl | paste -sd' ' - > /tmp/opencode/postproc/fa-corpus.txt

# English, 2 threads, 100 timed runs (first 8 and 75 words)
taskset -c 0-3 ./target/release/examples/punct_bench en \
  --model-dir models/en-punctuation \
  --text-file /tmp/opencode/postproc/en-corpus.txt --threads 2 --runs 100

# Persian, isolated 2-thread session, 20 timed runs (first 30 and 100 words)
taskset -c 0-3 ./target/release/examples/punct_bench fa \
  --model-dir models/fa-punctuation \
  --text-file /tmp/opencode/postproc/fa-corpus.txt --runs 20 --threads 2

# Persian, isolated 4-thread session, 20 timed runs
taskset -c 0-3 ./target/release/examples/punct_bench fa \
  --model-dir models/fa-punctuation \
  --text-file /tmp/opencode/postproc/fa-corpus.txt --runs 20 --threads 4

# No-network verification (fresh network namespace with no interfaces):
unshare -rn taskset -c 0-3 ./target/release/examples/punct_bench en \
  --model-dir models/en-punctuation \
  --text-file /tmp/opencode/postproc/en-corpus.txt --threads 2 --runs 100
unshare -rn taskset -c 0-3 ./target/release/examples/punct_bench fa \
  --model-dir models/fa-punctuation \
  --text-file /tmp/opencode/postproc/fa-corpus.txt --runs 20 --threads 4
```

`punct_bench fa ...` with no `--threads` runs both 2 and 4 threads in one process. Because
the two sessions are constructed sequentially, the second session's RSS/peak includes
allocator pages retained from the first; the gate table below therefore uses one isolated
process per thread configuration (`--threads 2` and `--threads 4`).

## 4. Measured results

### English — `sherpa-onnx` `OnlinePunctuation` (Edge-Punct-Casing CNN-BiLSTM int8)

| Input | Threads | Load ms | First-use ms | p50 ms | p95 ms | RSS (KiB / MiB) | Peak RSS (KiB / MiB) | Marks inserted |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 8 words | 2 | 73 | 7 | 7.023 | 7.210 | 48,036 / 46.9 | 48,036 / 46.9 | — |
| 75 words | 2 | 73 | 7 | 11.426 | **11.781** | 48,036 / 46.9 | 48,036 / 46.9 | 16 |

Raw JSON (normal run):
```json
{"language":"en","model":"sherpa-onnx OnlinePunctuation (Edge-Punct-Casing int8)","threads":2,"runs":100,"warmup":3,"load_ms":73,"first_ms":7,"rss_kib":48036,"peak_rss_kib":48036,"p50_ms_8w":7.023,"p95_ms_8w":7.21015,"p50_ms_75w":11.4255,"p95_ms_75w":11.78135,"inserted_marks_75w":16}
```

Raw JSON (`unshare -rn`, no network namespace):
```json
{"language":"en","model":"sherpa-onnx OnlinePunctuation (Edge-Punct-Casing int8)","threads":2,"runs":100,"warmup":3,"load_ms":72,"first_ms":8,"rss_kib":49572,"peak_rss_kib":49572,"p50_ms_8w":6.9505,"p95_ms_8w":7.31315,"p50_ms_75w":11.3405,"p95_ms_75w":11.949649999999998,"inserted_marks_75w":16}
```

Gate: **PASS** — 75-word p95 11.78 ms ≤ 30 ms at 2 threads, 8-word p95 7.21 ms, model
load 73 ms and inference run successfully with no network namespace. `ldd` shows only
system libc/libstdc++/libm/libgcc (ONNX Runtime is statically linked inside the example).

### Persian — Horizon-Labs `punctuation-restoration-small` int8 (`ort` + `tokenizers`)

| Input | Threads | Load ms | p50 ms | p95 ms | RSS (KiB / MiB) | Peak RSS (KiB / MiB) | Marks inserted |
|---|---:|---:|---:|---:|---:|---:|---:|
| 30 words | 2 | 2,109 | 35.314 | 35.979 | 467,660 / 456.7 | 538,984 / 526.4 | — |
| 100 words | 2 | 2,109 | 101.797 | 102.970 | 467,660 / 456.7 | 538,984 / 526.4 | 15 |
| 30 words | 4 | 2,169 | 35.933 | **36.589** | 478,400 / 467.2 | 539,116 / 526.5 | — |
| 100 words | 4 | 2,169 | 100.050 | 102.323 | 478,400 / 467.2 | 539,116 / 526.5 | 15 |

Raw JSON (isolated 2-thread session):
```json
{"language":"fa","model":"Horizon-Labs/punctuation-restoration-small (ModernBERT int8)","runs":20,"warmup":3,"results":[{"threads":2,"load_ms":2109,"rss_kib":467660,"peak_rss_kib":538984,"p50_ms_30w":35.314,"p95_ms_30w":35.9785,"p50_ms_100w":101.79650000000001,"p95_ms_100w":102.9695,"inserted_marks_100w":15}]}
```

Raw JSON (isolated 4-thread session):
```json
{"language":"fa","model":"Horizon-Labs/punctuation-restoration-small (ModernBERT int8)","runs":20,"warmup":3,"results":[{"threads":4,"load_ms":2169,"rss_kib":478400,"peak_rss_kib":539116,"p50_ms_30w":35.933,"p95_ms_30w":36.5893,"p50_ms_100w":100.05000000000001,"p95_ms_100w":102.32265000000001,"inserted_marks_100w":15}]}
```

Raw JSON (`unshare -rn`, isolated 4-thread session, no network namespace):
```json
{"language":"fa","model":"Horizon-Labs/punctuation-restoration-small (ModernBERT int8)","runs":20,"warmup":3,"results":[{"threads":4,"load_ms":2094,"rss_kib":478552,"peak_rss_kib":539008,"p50_ms_30w":35.698499999999996,"p95_ms_30w":36.5861,"p50_ms_100w":99.54050000000001,"p95_ms_100w":100.94949999999999,"inserted_marks_100w":15}]}
```

Gate: **PASS on latency and steady-state RSS** — 30-word p95 36.59 ms ≤ 1.5 s at 4 threads;
isolated-session steady-state RSS (`VmRSS`) 478,400 KiB (467.2 MiB) ≤ 512 MiB
(524,288 KiB); 100-word p95 102.32 ms; load ~2.1 s; no network required. Transient
load-time peak `VmHWM` is 539,116 KiB (526.5 MiB), recorded as a Phase 4 risk rather
than a Phase 0 gate failure. Adding a 4th thread does not materially speed up inference
on this 30-word input (35.9 vs 36.6 ms), so Phase 4 should keep 2 threads as a sensible
default unless later measurements show otherwise.

## 5. Gate decision and follow-ups

- **English pack approved for the always-on fast path** (Apache-2.0, int8, 47 MiB RSS,
  11.8 ms p95 for 75 words). It satisfies the load-without-network and latency gates.
- **Persian Horizon-Labs pack APPROVED for Phase 4 only**, as the optional, opt-in,
  asynchronous Persian data package for Phase 4/v1.0 (not an always-on default; Persian
  punctuation remains disabled by default and runs only asynchronously when enabled). It
  meets the latency gate by a wide margin and its steady-state RSS (467.2 MiB) is below
  512 MiB. The Phase 0 RSS gate is steady-state `VmRSS`/`rss_kib` after load/warmup; the
  transient load-time peak `VmHWM` of 526.5 MiB is a Phase 4 risk, not a Phase 0 gate
  failure.
- **Concerns / follow-ups:**
  1. **Phase 4 memory risk (not a Phase 0 gate failure):** transient load-time peak RSS
     (`VmHWM`) reaches 526.5 MiB on this host even though steady-state RSS after
     load/warmup is 467.2 MiB. Task 4.2 must measure the Persian pack's attributable
     incremental steady-state and peak RSS against a realistic whole-app budget (baseline
     app + pack), rather than requiring an impossible whole-app peak ≤ 512 MiB. If the
     pack's incremental memory cannot be bounded within that realistic budget, exclude
     the pack from v1.0.
  2. The Persian spike uses a per-token argmax + end-of-token reconstruction to exercise
     insert-only timing; Task 4.2 must port the exact reference post-processing and
     validate against the raw/expected corpus. The benchmark guard already verifies
     that stripping inserted marks reproduces the original words. The corpus `expected`
     values model only deterministic normalization plus insert-only punctuation (Persian)
     and punctuation/casing/`tidy_english` (English); they never expect punctuation-layer
     output to merge/split words, insert ZWNJ, or add tanween/diacritics.

## 6. Fixture corpus and tests

- `bench/fixtures/postproc/en.jsonl`: 25 cases covering `numbers`, `negation`,
  `mixed-latin`, and `protected-names`. `expected` reflects only insert-only
  punctuation plus English casing/`tidy_english`; protected names carry their proper
  casing in `raw` so the corpus does not require brand-specific recasing.
- `bench/fixtures/postproc/fa.jsonl`: 28 cases covering `numbers`, `negation`, `zwnj`
  (each raw includes U+200C and `expected` preserves it), `colloquial`, `mixed-latin`
  (raw includes real ASCII Latin terms such as PDF, Android, Python/GitHub, Linux/Docker),
  and `protected-names` (Latin protected names preserved). `expected` reflects only
  deterministic normalization plus insert-only punctuation; ZWNJ and colloquial forms are
  input categories preserved in the word sequence, not generated by the punctuation layer.
- `cargo test -p mg-asr-post --test postproc_corpus`: 3 tests pass (unique ids across
  both languages, schema parse, required category coverage, non-empty `expected`, word
  preservation with no ZWNJ/diacritic additions, ASCII Latin terms in mixed-latin, and
  malformed JSON/duplicate-id failure checks).
- Temporary text files used for early measurements (`en.txt`/`fa.txt`) were removed from
  the repository; measurements use text generated from the committed JSONL fixtures as
  shown in §3.
