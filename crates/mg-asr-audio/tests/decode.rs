#![cfg(unix)]

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use mg_asr_audio::{AudioError, PcmReader, decode_file};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);
// Serializes tests that spawn ffmpeg or change MG_ASR_FFMPEG so environment
// overrides and /proc child checks never interfere across threads.
static TEST_LOCK: Mutex<()> = Mutex::new(());

fn lock_tests() -> MutexGuard<'static, ()> {
    TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        for _ in 0..100 {
            let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "mg-asr-decode-{tag}-{}-{id}-{nanos}",
                std::process::id()
            ));
            match fs::create_dir(&path) {
                Ok(()) => {
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
                        .expect("set temp dir permissions");
                    return Self { path };
                }
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("failed to create temp dir {}: {err}", path.display()),
            }
        }
        panic!("failed to create a unique temp dir after retries");
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

// Declared after `lock_tests()` in every test so env restoration happens before
// releasing the lock (locals drop in reverse declaration order).
struct EnvGuard {
    previous: Option<OsString>,
}

impl EnvGuard {
    fn set(value: &OsStr) -> Self {
        let previous = std::env::var_os("MG_ASR_FFMPEG");
        // SAFETY: every test in this binary holds `TEST_LOCK` for the entire
        // lifetime of `EnvGuard`, and no other thread in this process reads or
        // writes environment variables without holding `TEST_LOCK`.
        unsafe { std::env::set_var("MG_ASR_FFMPEG", value) };
        Self { previous }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: protected by `TEST_LOCK` held by the declaring test; see above.
        unsafe {
            match &self.previous {
                Some(prev) => std::env::set_var("MG_ASR_FFMPEG", prev),
                None => std::env::remove_var("MG_ASR_FFMPEG"),
            }
        }
    }
}

fn system_ffmpeg() -> PathBuf {
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join("ffmpeg");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from("/usr/bin/ffmpeg")
}

fn generate_sine_wav(path: &Path, duration_secs: u32, rate: u32, channels: u32) {
    // ffmpeg's default sine amplitude yields RMS ~0.0625, so boost by 3x to get
    // a signal comfortably above RMS 0.1 while staying below full scale.
    let filter = format!("sine=frequency=440:duration={duration_secs}");
    let rate_arg = rate.to_string();
    let channels_arg = channels.to_string();
    let ffmpeg = system_ffmpeg();
    let output = Command::new(&ffmpeg)
        .args([
            OsStr::new("-v"),
            OsStr::new("error"),
            OsStr::new("-y"),
            OsStr::new("-f"),
            OsStr::new("lavfi"),
            OsStr::new("-i"),
            OsStr::new(&filter),
            OsStr::new("-af"),
            OsStr::new("volume=3"),
            OsStr::new("-ar"),
            OsStr::new(&rate_arg),
            OsStr::new("-ac"),
            OsStr::new(&channels_arg),
            path.as_os_str(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .expect("run ffmpeg to generate test WAV");
    assert!(
        output.status.success(),
        "fixture ffmpeg failed with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

fn write_executable(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).expect("write helper script");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
        .expect("make helper script executable");
    path
}

fn write_f32le_file(path: &Path, samples: &[f32]) {
    let mut bytes = Vec::with_capacity(samples.len() * 4);
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    fs::write(path, bytes).expect("write raw f32le fixture");
}

fn ffmpeg_pids_for_input(input: &Path) -> Vec<u32> {
    let needle = input.as_os_str().as_bytes();
    let mut pids = Vec::new();
    for entry in fs::read_dir("/proc").expect("read /proc").flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        let Ok(cmdline) = fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        if cmdline.split(|b| *b == 0).any(|arg| arg == needle) {
            pids.push(pid);
        }
    }
    pids
}

fn assert_clean_error(error: &AudioError) {
    assert!(
        error.to_string().len() <= 2048,
        "error summary too long: {error}"
    );
    assert!(
        !error.to_string().chars().any(char::is_control),
        "error summary contains control characters: {error:?}"
    );
}

#[test]
fn decodes_48khz_stereo_sine_into_16khz_mono_100ms_chunks() {
    let _lock = lock_tests();
    let _env = EnvGuard::set(system_ffmpeg().as_os_str());
    let temp = TempDir::new("sine");
    let wav = temp.path().join("tone-48k-stereo.wav");
    generate_sine_wav(&wav, 1, 48_000, 2);

    let mut reader: PcmReader = decode_file(&wav).expect("decode_file starts on valid WAV");
    let mut chunks = Vec::new();
    for item in reader.by_ref() {
        chunks.push(item.expect("valid WAV should not produce decode errors"));
    }
    assert!(
        reader.next().is_none(),
        "exhausted reader must stay exhausted"
    );

    assert!(
        chunks.len() > 1,
        "expected multiple 100 ms chunks, got {}",
        chunks.len()
    );
    for (idx, chunk) in chunks[..chunks.len() - 1].iter().enumerate() {
        assert_eq!(chunk.len(), 1600, "chunk {idx} must be 1600 samples");
    }
    let last = chunks.last().expect("non-empty chunks");
    assert!(!last.is_empty(), "final chunk must not be empty");
    assert!(
        last.len() <= 1600,
        "final chunk must not exceed 1600 samples"
    );

    let total: usize = chunks.iter().map(Vec::len).sum();
    assert!(
        (total as f64 - 16_000.0).abs() <= 160.0,
        "1 s at 16 kHz should yield ~16,000 samples, got {total}"
    );

    let mut sum_sq = 0.0f64;
    for sample in chunks.iter().flatten() {
        assert!(
            sample.is_finite() && (-1.0..=1.0).contains(sample),
            "sample {sample} outside [-1, 1]"
        );
        sum_sq += f64::from(*sample) * f64::from(*sample);
    }
    let rms = (sum_sq / total as f64).sqrt();
    assert!(rms > 0.1, "expected sine RMS > 0.1, got {rms}");
}

#[test]
fn nonexistent_input_returns_open_error() {
    let _lock = lock_tests();
    let _env = EnvGuard::set(system_ffmpeg().as_os_str());
    let temp = TempDir::new("missing");
    let missing = temp.path().join("sub").join("does-not-exist.wav");

    match decode_file(&missing) {
        Err(err @ AudioError::Open(_)) => {
            assert_clean_error(&err);
            let _: &dyn std::error::Error = &err;
            fn assert_send_sync<T: Send + Sync>() {}
            assert_send_sync::<AudioError>();
        }
        Err(other) => panic!("expected AudioError::Open, got {other:?}"),
        Ok(_) => panic!("expected AudioError::Open, got Ok(PcmReader)"),
    }
}

#[test]
fn corrupt_input_returns_error_after_start_without_panic() {
    let _lock = lock_tests();
    let _env = EnvGuard::set(system_ffmpeg().as_os_str());
    let temp = TempDir::new("corrupt");
    let corrupt = temp.path().join("corrupt.wav");
    let mut garbage = Vec::with_capacity(8192);
    for i in 0..8192u32 {
        garbage.push((i.wrapping_mul(37) ^ 0xA5) as u8);
    }
    fs::write(&corrupt, garbage).expect("write corrupt fixture");

    let mut reader = decode_file(&corrupt).expect("ffmpeg starts on existing corrupt file");
    let first = reader
        .next()
        .expect("corrupt input must yield an error item");
    let err = first.expect_err("corrupt input must not yield valid PCM");
    assert!(
        !matches!(err, AudioError::Open(_)),
        "corrupt existing file is not an Open error: {err:?}"
    );
    assert_clean_error(&err);
    assert!(
        reader.next().is_none(),
        "reader must terminate after an error"
    );
}

#[test]
fn dropping_after_first_chunk_kills_and_reaps_ffmpeg_child() {
    let _lock = lock_tests();
    let _env = EnvGuard::set(system_ffmpeg().as_os_str());
    let temp = TempDir::new("drop");
    let wav = temp.path().join("long-60s-unique-input.wav");
    generate_sine_wav(&wav, 60, 16_000, 1);

    let mut reader = decode_file(&wav).expect("start long decode");
    let first = reader
        .next()
        .expect("first chunk available")
        .expect("first chunk ok");
    assert_eq!(first.len(), 1600);

    let pids = ffmpeg_pids_for_input(&wav);
    assert_eq!(
        pids.len(),
        1,
        "expected one ffmpeg process reading {}, found {pids:?}",
        wav.display()
    );
    let pid = pids[0];
    let proc_entry = PathBuf::from(format!("/proc/{pid}"));
    assert!(
        proc_entry.exists(),
        "ffmpeg {pid} should be alive before drop"
    );

    drop(reader);

    assert!(
        !proc_entry.exists(),
        "ffmpeg {pid} must be killed and reaped after drop (no live process or zombie)"
    );
    assert!(
        ffmpeg_pids_for_input(&wav).is_empty(),
        "no living ffmpeg process may still reference the dropped input"
    );
}

#[test]
fn handles_partial_f32_reads_and_final_partial_chunk() {
    let _lock = lock_tests();
    let temp = TempDir::new("partial-bytes");
    let raw = temp.path().join("samples.f32le");
    let mut expected = vec![1.5f32, -1.5f32];
    for i in 0..3_498u32 {
        expected.push((i % 200) as f32 * 0.005 - 0.5);
    }
    assert_eq!(expected.len(), 3_500);
    write_f32le_file(&raw, &expected);

    // `dd bs=3` writes 3-byte blocks, forcing partial 4-byte f32 samples across reads.
    let script = write_executable(
        temp.path(),
        "odd-bytes-ffmpeg.sh",
        &format!(
            "#!/bin/sh\nexec dd if='{}' bs=3 status=none\n",
            raw.display()
        ),
    );
    let _env = EnvGuard::set(script.as_os_str());

    let mut reader = decode_file(&raw).expect("start decode from fake ffmpeg");
    let mut chunks = Vec::new();
    for item in reader.by_ref() {
        chunks.push(item.expect("clean f32le stream must decode"));
    }
    assert!(reader.next().is_none());

    let lengths: Vec<usize> = chunks.iter().map(Vec::len).collect();
    assert_eq!(
        lengths,
        vec![1600, 1600, 300],
        "expected 2 full + 1 partial chunk"
    );

    let got: Vec<f32> = chunks.into_iter().flatten().collect();
    let want: Vec<f32> = expected.iter().map(|s| s.clamp(-1.0, 1.0)).collect();
    assert_eq!(got.len(), want.len());
    for (idx, (g, w)) in got.iter().zip(want.iter()).enumerate() {
        assert!(
            (g - w).abs() < 1e-6,
            "sample {idx} mismatch: got {g}, want {w}"
        );
    }
}

#[test]
fn rejects_non_finite_samples_without_yielding_them() {
    let _lock = lock_tests();
    let temp = TempDir::new("nonfinite");
    let raw = temp.path().join("nan.f32le");
    let mut samples = vec![0.25f32; 16];
    samples[7] = f32::NAN;
    write_f32le_file(&raw, &samples);

    let script = write_executable(
        temp.path(),
        "nan-ffmpeg.sh",
        &format!("#!/bin/sh\nexec cat '{}'\n", raw.display()),
    );
    let _env = EnvGuard::set(script.as_os_str());

    let mut reader = decode_file(&raw).expect("start decode from fake ffmpeg");
    let first = reader.next().expect("expected decode error for NaN sample");
    let err = first.expect_err("NaN must never be yielded as PCM");
    assert!(
        matches!(err, AudioError::Decode(_)),
        "expected Decode error, got {err:?}"
    );
    assert_clean_error(&err);
    assert!(reader.next().is_none());
}

#[test]
fn drains_large_stderr_without_deadlock_and_summarizes_bounded_tail() {
    let _lock = lock_tests();
    let temp = TempDir::new("stderr-flood");
    let stderr_file = temp.path().join("stderr.txt");
    let mut payload = String::from("HEAD_MARKER_SHOULD_BE_DROPPED\n");
    for _ in 0..4_000 {
        payload.push_str("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\r\n");
    }
    payload.push_str("FINAL_FATAL_MARKER_98765\n");
    assert!(payload.len() > 256 * 1024);
    fs::write(&stderr_file, payload).expect("write stderr payload");

    let script = write_executable(
        temp.path(),
        "noisy-ffmpeg.sh",
        &format!("#!/bin/sh\ncat '{}' >&2\nexit 3\n", stderr_file.display()),
    );
    let _env = EnvGuard::set(script.as_os_str());

    // Create a real input file so decode_file's open check passes.
    let input = temp.path().join("input.wav");
    fs::write(&input, b"dummy").expect("write dummy input");

    let mut reader = decode_file(&input).expect("noisy fake ffmpeg starts");
    let first = reader.next().expect("expected error from failing ffmpeg");
    let err = first.expect_err("non-zero exit must be an error");
    assert!(
        matches!(err, AudioError::Ffmpeg(_)),
        "expected Ffmpeg error, got {err:?}"
    );
    assert_clean_error(&err);
    let message = err.to_string();
    assert!(
        message.contains("FINAL_FATAL_MARKER_98765"),
        "error summary should keep the tail of stderr: {message}"
    );
    assert!(
        !message.contains("HEAD_MARKER_SHOULD_BE_DROPPED"),
        "error summary must be bounded to a tail, not the whole stderr: {message}"
    );
    assert!(reader.next().is_none());
}

#[test]
fn mg_asr_ffmpeg_override_and_spawn_error_classification() {
    let _lock = lock_tests();
    let temp = TempDir::new("env-override");
    let wav = temp.path().join("input.wav");
    generate_sine_wav(&wav, 1, 16_000, 1);

    let marker = temp.path().join("override-used.marker");
    let wrapper = write_executable(
        temp.path(),
        "wrapper-ffmpeg.sh",
        &format!(
            "#!/bin/sh\ntouch '{}'\nexec '{}' \"$@\"\n",
            marker.display(),
            system_ffmpeg().display()
        ),
    );
    let _env = EnvGuard::set(wrapper.as_os_str());

    let mut reader = decode_file(&wav).expect("decode via MG_ASR_FFMPEG wrapper");
    let first = reader
        .next()
        .expect("wrapper produces audio")
        .expect("first chunk ok");
    assert_eq!(first.len(), 1600);
    assert!(
        marker.exists(),
        "MG_ASR_FFMPEG override binary was not invoked"
    );
    drop(reader);

    // Point override at a missing executable: input exists, so this is Spawn, not Open.
    // SAFETY: protected by `TEST_LOCK` held for this whole test; `_env` restores on drop.
    unsafe { std::env::set_var("MG_ASR_FFMPEG", temp.path().join("missing-ffmpeg")) };
    match decode_file(&wav) {
        Err(err @ AudioError::Spawn(_)) => assert_clean_error(&err),
        Err(other) => panic!("expected AudioError::Spawn for missing ffmpeg binary, got {other:?}"),
        Ok(_) => panic!("expected AudioError::Spawn for missing ffmpeg binary, got Ok(reader)"),
    }
}
