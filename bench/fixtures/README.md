# Local benchmark fixtures (`bench/fixtures/`)

Real-speech benchmark fixtures are **supplied locally and are not committed to git**
(`bench/fixtures/*.wav` is listed in `.gitignore`). Do not commit audio recordings,
model binaries, or generated long-input files here.

## Required local real-speech files

| Local path | Language | Required content |
|---|---|---|
| `bench/fixtures/en.wav` | English (`--lang en`) | Real human English speech recording (not a sine tone, white noise, or digital silence), ideally 15–60 s of continuous dictation-like speech with natural pauses so both periodic re-decodes and stop-to-finalization are exercised. |
| `bench/fixtures/fa.wav` | Persian (`--lang fa`) | Real human Persian (Farsi) speech recording with the same properties as `en.wav`. |

Format notes:

- Any WAV layout readable by `ffmpeg` is accepted. The benchmark runs
  `ffmpeg -v error -i <FILE> -vn -f f32le -ac 1 -ar 16000 -` (override binary with
  `MG_ASR_FFMPEG`) and streams decoded mono `f32` into the session in 100 ms
  (1600-sample) chunks, so 16-bit/24-bit/float, mono/stereo, and non-16 kHz sample
  rates are all converted before reaching the engine.
- Engine input always obeys the global constraint: 16 kHz mono `f32` samples in `[-1, 1]`.

## Current local fixtures and attribution

The local `en.wav` and `fa.wav` fixtures are **not committed** (they are
git-ignored); they were assembled on 2026-12-29 from clips in the Google FLEURS
`dev` split, dataset `https://huggingface.co/datasets/google/fleurs`, licensed
under Creative Commons Attribution 4.0 International (CC BY 4.0,
`https://creativecommons.org/licenses/by/4.0/`).

| Local file | Source clips (FLEURS `dev` IDs, concatenated in order) | Resulting format |
|---|---|---|
| `bench/fixtures/en.wav` | `10035998729701048400`, `10290896634244679159`, `10305808618795196942`, `10312254140358477897` | 45.20 s, 16 kHz mono `pcm_s16le` WAV |
| `bench/fixtures/fa.wav` | `10248965733383306597`, `10390625538063002675` | 53.58 s, 16 kHz mono `pcm_s16le` WAV |

These binaries remain uncommitted and must be replaced or updated if the
license or reproduction requirements change (for example, if attribution needs
to be shipped alongside the audio or FLEURS terms change).

## Model files (outside `bench/fixtures/`)

The harness loads `en-fa.tzf` and `silero_vad.onnx` from `$MG_ASR_MODEL_DIR` when set,
otherwise from `/usr/local/share/tinyasr/models`. Model files are never committed.

## Generated long input (for long-file streaming/memory checks)

Long synthetic or looped inputs are generated on demand outside git (for example under
`/tmp/opencode/`) and passed with `--audio`:

```bash
# Example: 1 hour of 16 kHz mono f32-ready WAV looped from a local real-speech fixture.
ffmpeg -hide_banner -loglevel error -y \
  -stream_loop -1 -i bench/fixtures/en.wav \
  -t 3600 -vn -ac 1 -ar 16000 -c:a pcm_s16le \
  /tmp/opencode/long-en-1h.wav

taskset -c 0-3 cargo run --release -p mg-asr-bench -- \
  engine --audio /tmp/opencode/long-en-1h.wav --lang en --threads 4 --beam 4
```

The harness never buffers the whole recording in RAM: it reads `ffmpeg` stdout and pushes
each 100 ms chunk as it arrives. Do not use `tinyasr-file-core` for long-file checks (it
loads the entire converted recording into memory).

## Quick local smoke check (not baseline evidence)

If real fixtures are not yet available, a synthetic sine WAV can smoke-test the plumbing
only; its numbers are **not** real-speech baseline measurements:

```bash
ffmpeg -hide_banner -loglevel error -y \
  -f lavfi -i "sine=frequency=440:duration=5" -ar 48000 -ac 2 -c:a pcm_s16le \
  /tmp/opencode/mg-asr-smoke-sine.wav
```
