# Phase 0 Post-Processing Spikes (Task 0.4)

**Gate status (2026-12-29): PASS for the post-processing spikes; revised under Task 4.2.**
- **English (always-on fast path): PASS.** 75-word p95 = **11.78 ms** at 2 threads
  (≤ 30 ms gate), load and inference complete with no network.
- **Persian Horizon-Labs `punctuation-restoration-small` int8: APPROVED for Phase 4 only**
  as the optional, opt-in, asynchronous Persian pack for Phase 4/v1.0 (not an always-on
  default). The initial Task 0.4 measurement used the `punct_bench fa` example that linked
  both `sherpa-onnx` and `ort`, which under-reported the isolated worker's memory
  (467.2 MiB steady / 526.5 MiB peak). Task 4.2 moved the model into the isolated
  `mg-asr-fa-punct` worker binary (no `sherpa-onnx` symbols); authoritative isolated-worker
  measurements are **35–40 ms** typical 30-word p95 at 2 threads (one 58.1 ms outlier, still
  ≤ 1.5 s gate), **560–582 MiB** steady RSS, and **560–661 MiB** load-time peak across
  repeats. Per the R17 follow-up, the pack's incremental memory was measured against the
  realistic whole-app budget: with the daemon loaded (~93 MiB) the direct combined steady
  RSS was **658.0 MiB** and the direct combined `VmHWM` was **665.2 MiB** (conservative
  additive upper bound using the highest prior worker peak ~754 MiB), on the 8 GB floor
  (~8.4–9.2% of installed RAM). Because the pack is optional, default-off, and now spawns
  its worker lazily on first use (disabled configuration retains no model memory), the R17
  follow-up decision is **KEEP** for v1.0.
  The original Phase 0 "RSS ≤ 512 MiB" isolated-session figure is superseded by this
  worker-isolation measurement and whole-app-budget ruling; the pack is not required for
  file/English workflows.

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
words and 187 Persian words; the benchmark slices the first 8/75 and 30/100 whitespace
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

# Persian, isolated worker 2-thread session, 20 timed runs (first 30 and 100 words)
cargo build --release --offline --locked -p mg-asr-fa-punct
taskset -c 0-3 ./target/release/mg-asr-fa-punct --bench \
  --model-dir models/fa-punctuation \
  --text-file /tmp/opencode/postproc/fa-corpus.txt --runs 20 --threads 2

# Persian, isolated worker 4-thread session, 20 timed runs
taskset -c 0-3 ./target/release/mg-asr-fa-punct --bench \
  --model-dir models/fa-punctuation \
  --text-file /tmp/opencode/postproc/fa-corpus.txt --runs 20 --threads 4

# No-network verification (fresh network namespace with no interfaces):
unshare -rn taskset -c 0-3 ./target/release/mg-asr-fa-punct --bench \
  --model-dir models/fa-punctuation \
  --text-file /tmp/opencode/postproc/fa-corpus.txt --runs 20 --threads 2
```

The Task 0.4 example `punct_bench fa` was removed in Task 4.2: as an example of
`mg-asr-post` it linked both `sherpa-onnx` and `ort` into one binary, so the two static
ONNX Runtime copies conflicted and the process under-reported the isolated worker's RSS
and latency. The Persian benchmark now lives in `mg-asr-fa-punct --bench`, which links
only `ort`. Passing one `--threads` value measures one isolated session's RSS; passing no
`--threads` runs 2 and 4 sequentially in one process, so the second session's RSS includes
allocator pages retained from the first.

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

### Persian — Horizon-Labs `punctuation-restoration-small` int8 (`ort` + `tokenizers` isolated worker)

Task 4.2 isolated-worker measurement (2026-12-29, release build of `mg-asr-fa-punct`,
`ort 2.0.0-rc.10`, `tokenizers 0.21.4`; each row is an isolated 20-run process):

| Input | Threads | Load ms | p50 ms | p95 ms | Steady RSS (KiB / MiB) | Peak RSS (KiB / MiB) | Marks inserted |
|---|---:|---:|---:|---:|---:|---:|---:|
| 30 words | 2 | 3,680 | 34.259 | **35.951** | 579,932 / 566.3 | 611,372 / 597.0 | — |
| 100 words | 2 | 3,680 | 132.659 | 137.631 | 579,932 / 566.3 | 611,372 / 597.0 | 14 |
| 30 words | 4 | 3,602 | 35.897 | 39.861 | 592,724 / 578.8 | 592,724 / 578.8 | — |
| 100 words | 4 | 3,602 | 138.152 | 144.166 | 592,724 / 578.8 | 592,724 / 578.8 | 14 |

Raw JSON (representative 2-thread isolated worker run):
```json
{"language":"fa","model":"Horizon-Labs/punctuation-restoration-small (ModernBERT int8)","runs":20,"warmup":3,"results":[{"threads":2,"load_ms":3680,"rss_kib":579932,"peak_rss_kib":611372,"p50_ms_30w":34.2585,"p95_ms_30w":35.950900000000004,"p50_ms_100w":132.65949999999998,"p95_ms_100w":137.63115,"inserted_marks_100w":14}]}
```

Raw JSON (representative 4-thread isolated worker run):
```json
{"language":"fa","model":"Horizon-Labs/punctuation-restoration-small (ModernBERT int8)","runs":20,"warmup":3,"results":[{"threads":4,"load_ms":3602,"rss_kib":592724,"peak_rss_kib":592724,"p50_ms_30w":35.8965,"p95_ms_30w":39.86055000000001,"p50_ms_100w":138.1515,"p95_ms_100w":144.1655,"inserted_marks_100w":14}]}
```

Raw JSON (`unshare -rn`, isolated 2-thread worker, no network namespace):
```json
{"language":"fa","model":"Horizon-Labs/punctuation-restoration-small (ModernBERT int8)","runs":20,"warmup":3,"results":[{"threads":2,"load_ms":3604,"rss_kib":574692,"peak_rss_kib":574692,"p50_ms_30w":34.0805,"p95_ms_30w":36.038799999999995,"p50_ms_100w":132.5235,"p95_ms_100w":134.69735000000003,"inserted_marks_100w":14}]}
```

Repeat-run variation (3 repeats per thread count, 20 timed runs each, plus the no-network
2-thread run):
- 2 threads: load 3,604–3,709 ms; steady RSS 574,692–580,556 KiB (561.2–566.9 MiB);
  peak RSS 574,692–638,588 KiB (561.2–623.6 MiB); 30-word p95 35.05–36.25 ms;
  100-word p95 134.11–137.63 ms. One earlier run on a busier host measured 4,214 ms
  load and 58.10 ms 30-word p95.
- 4 threads: load 3,602–3,691 ms; steady RSS 577,016–592,724 KiB (563.5–578.8 MiB);
  peak RSS 577,016–630,876 KiB (563.5–616.1 MiB); 30-word p95 36.89–39.86 ms;
  100-word p95 144.17–149.94 ms.
- Across all Task 4.2 isolated repeats, steady RSS was 560–582 MiB and the highest observed
  load-time peak was 676,848 KiB (661.0 MiB) in an earlier run.

Persistent worker protocol measurement (the production mode: one worker started with a
model dir and reused across segments of 30 and 100 words, 2 threads):
- ready: `VmRSS` 577,860 KiB (564.3 MiB), `VmHWM` 585,712 KiB (572.0 MiB);
- after 30-word and 100-word requests: `VmRSS` 578,380 KiB (564.8 MiB), `VmHWM`
  585,712 KiB (572.0 MiB).

Whole-app follow-up (R17): a release daemon (`mg-asr daemon --hidden`, private session bus,
models loaded via runtime construction, English and optional Persian pack configured but
Persian punctuation disabled) measured idle `VmRSS` 95,224 KiB (93.0 MiB), `VmHWM` 95,224
KiB (93.0 MiB), with no `mg-asr-fa-punct` child process spawned. With the isolated Persian
worker running alongside it (persistent protocol, after 30- and 100-word requests), daemon
`VmRSS` was 95,420 KiB (93.2 MiB) and worker `VmRSS` 578,380 KiB (564.8 MiB): combined
steady RSS was 673,800 KiB (**658.0 MiB**) and direct combined `VmHWM` was 681,132 KiB
(**665.2 MiB**). Adding the daemon HWM (95,420 KiB) to the highest prior worker peak
(676,848 KiB) gives a conservative additive bound of 772,268 KiB (**754.1 MiB**), still
under 10% of the 8 GB floor. Because the pack is default-off and the worker spawns only on
the first punctuated Persian segment, a default configuration retains no worker memory.

Latency gate: **PASS** — 30-word p95 35–40 ms typical (58.1 ms outlier) ≤ 1.5 s; 100-word
p95 134–150 ms; load ~3.6–4.2 s; no network required. Memory note: the isolated worker
(560–582 MiB steady, up to 661 MiB peak) exceeds the original Task 0.4 467.2 MiB / 526.5
MiB figures, which were measured through the conflicting two-runtime example; the R17
whole-app follow-up above is the binding Task 4.2 memory check and results in KEEP.

## 5. Gate decision and follow-ups

- **English pack approved for the always-on fast path** (Apache-2.0, int8, 47 MiB RSS,
  11.8 ms p95 for 75 words). It satisfies the load-without-network and latency gates.
- **Persian Horizon-Labs pack APPROVED for Phase 4 only**, as the optional, opt-in,
  asynchronous Persian data package for Phase 4/v1.0 (not an always-on default; Persian
  punctuation remains disabled by default and runs only asynchronously when enabled). It
  meets the latency gate by a wide margin. Under the R17 follow-up, Task 4.2 replaced the
  conflicting in-process benchmark with the isolated `mg-asr-fa-punct` worker; its
  measured incremental memory (560–582 MiB steady; direct combined steady ~658 MiB and
  direct combined peak ~665 MiB with the ~93 MiB daemon, conservative additive bound
  ~754 MiB on an 8 GB floor) is accepted as bounded within the realistic whole-app budget
  because the worker is lazy and the pack is default-off. **Decision: KEEP for v1.0.** The
  original Phase 0 isolated 512 MiB figure is superseded by this worker-isolation
  correction and whole-app-budget ruling.
- **Concerns / follow-ups:**
  1. **Resolved in Task 4.2 (R17 follow-up):** the pre-isolation example reported
     467.2 MiB steady / 526.5 MiB peak; the isolated worker reports 560–582 MiB steady and
     up to 661 MiB peak across repeats. With the daemon alongside the persistent worker,
     direct combined steady RSS was ~658.0 MiB and direct combined `VmHWM` ~665.2 MiB
     (conservative additive upper bound ~754 MiB using the highest prior worker peak). The
     worker is spawned lazily on the first punctuated Persian segment, so
     disabled/default-off configurations retain no model memory. Decision: keep the
     optional pack; packaging (Task 4.3) must install the worker alongside the model and
     document that enabling it adds roughly 0.6–0.75 GiB of separate-process memory.
  2. **Resolved in Task 4.2:** the Persian benchmark and production worker share
     `PersianModel`, the `mg-asr-punct-core::persian` word-boundary label insertion,
     50-word/8-word-overlap windowing, Persian mark rendering (dash omitted), and
     `words_equivalent` guard. The corpus `expected`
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
