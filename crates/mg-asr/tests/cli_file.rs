#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::time::Duration;

use assert_cmd::Command;
use serde_json::{Value, json};
use tempfile::TempDir;

const SENTINEL: &str = "SENTINEL_TRANSCRIPT_4C9E";

struct CliFixture {
    _temp: TempDir,
    wav: PathBuf,
    model_dir: PathBuf,
    absent_punct_dir: PathBuf,
}

impl CliFixture {
    fn new() -> Self {
        let temp = tempfile::Builder::new()
            .prefix("mg-asr-cli-file-")
            .tempdir_in("/tmp/opencode")
            .unwrap_or_else(|_| tempfile::tempdir().expect("create temp dir"));

        let model_dir = temp.path().join("models");
        fs::create_dir_all(&model_dir).unwrap();
        fs::write(model_dir.join("en-fa.tzf"), b"dummy asr model").unwrap();
        fs::write(model_dir.join("silero_vad.onnx"), b"dummy vad model").unwrap();

        let absent_punct_dir = temp.path().join("absent-en-punct");
        fs::create_dir_all(&absent_punct_dir).unwrap();

        let wav = temp.path().join("sample.wav");
        let ffmpeg = std::env::var_os("MG_ASR_FFMPEG").unwrap_or_else(|| "ffmpeg".into());
        let status = StdCommand::new(ffmpeg)
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=0.5",
            ])
            .arg("-vn")
            .args(["-ac", "1", "-ar", "16000", "-c:a", "pcm_s16le"])
            .arg(&wav)
            .status()
            .expect("spawn ffmpeg to generate 0.5 s WAV");
        assert!(status.success(), "ffmpeg failed to generate fixture WAV");

        Self {
            _temp: temp,
            wav,
            model_dir,
            absent_punct_dir,
        }
    }

    fn command(&self) -> Command {
        let root = self._temp.path();
        let mut cmd = Command::cargo_bin("mg-asr").expect("mg-asr binary");
        cmd.env("HOME", root)
            .env("XDG_CONFIG_HOME", root.join("xdg-config"))
            .env("XDG_STATE_HOME", root.join("xdg-state"))
            .env("XDG_DATA_HOME", root.join("xdg-data"))
            .env("MG_ASR_BACKEND", "child")
            .env("MG_ASR_TINYASR_CLI", fake_script())
            .env("MG_ASR_MODEL_DIR", &self.model_dir)
            .env("MG_ASR_EN_PUNCT_DIR", &self.absent_punct_dir)
            .env_remove("FAKE_LISTEN_CORE_MODE")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .timeout(Duration::from_secs(30));
        cmd
    }

    fn file_command(&self, lang: &str) -> Command {
        let mut cmd = self.command();
        cmd.arg("file").arg(&self.wav).args(["--lang", lang]);
        cmd
    }

    fn success_text(&self, extra_args: &[&str]) -> Vec<u8> {
        let assert = self.file_command("en").args(extra_args).assert().success();
        let output = assert.get_output();
        assert!(
            output.stderr.is_empty(),
            "expected empty stderr, got {:?}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout.clone()
    }
}

fn fake_script() -> PathBuf {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("fake_listen_core.sh");
    let mut perms = fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).unwrap();
    path
}

fn assert_object_keys(value: &Value, expected: &[&str]) {
    let obj = value.as_object().expect("expected JSON object");
    assert_eq!(
        obj.len(),
        expected.len(),
        "unexpected key count in {value}: expected keys {expected:?}"
    );
    for key in expected {
        assert!(obj.contains_key(*key), "missing key {key:?} in {value}");
    }
}

#[test]
fn text_output_joins_processed_segments_and_feeds_pcm_to_child() {
    let fx = CliFixture::new();
    let stdout = fx.success_text(&[]);
    assert_eq!(stdout, b"hello world again\n");

    // Child consumed the decoded 0.5 s of 16 kHz mono f32le audio (8000 samples = 32000 bytes).
    let pcm = fs::metadata(fx.model_dir.join("stdin.bin")).unwrap();
    assert_eq!(pcm.len(), 32_000, "child did not receive full decoded PCM");
}

#[test]
fn json_output_matches_version_one_schema_and_raw_timestamps() {
    let fx = CliFixture::new();
    let assert = fx
        .file_command("en")
        .args(["--format", "json"])
        .assert()
        .success();
    let output = assert.get_output();
    assert!(output.stderr.is_empty());
    assert!(output.stdout.ends_with(b"\n"));

    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_object_keys(
        &value,
        &[
            "version",
            "language",
            "source",
            "postprocessing",
            "raw",
            "segments",
            "text",
        ],
    );
    assert_eq!(value["version"], json!(1));
    assert_eq!(value["language"], json!("en"));

    assert_object_keys(&value["source"], &["kind", "path"]);
    assert_eq!(value["source"]["kind"], json!("file"));
    assert_eq!(value["source"]["path"], json!(fx.wav.to_string_lossy()));

    assert_object_keys(&value["postprocessing"], &["enabled", "stages"]);
    assert_eq!(value["postprocessing"]["enabled"], json!(true));
    assert_eq!(value["postprocessing"]["stages"], json!(["normalize"]));

    assert_object_keys(&value["raw"], &["words", "text"]);
    assert_eq!(value["raw"]["text"], json!("hello world again"));
    let words = value["raw"]["words"].as_array().unwrap();
    assert_eq!(words.len(), 3);
    for word in words {
        assert_object_keys(word, &["text", "start_ms", "end_ms", "join"]);
    }
    assert_eq!(
        value["raw"]["words"],
        json!([
            {"text": "hello", "start_ms": 2, "end_ms": 123, "join": false},
            {"text": "world", "start_ms": 200, "end_ms": 300, "join": false},
            {"text": "again", "start_ms": 310, "end_ms": 457, "join": false},
        ])
    );

    let segments = value["segments"].as_array().unwrap();
    assert_eq!(
        segments.len(),
        1,
        "commit + EOU + final commit must form one segment"
    );
    assert_object_keys(
        &segments[0],
        &["index", "raw", "processed", "stages", "fallback"],
    );
    assert_eq!(segments[0]["index"], json!(0));
    assert_eq!(segments[0]["raw"], json!("hello world again"));
    assert_eq!(segments[0]["processed"], json!("hello world again"));
    assert_eq!(segments[0]["stages"], json!(["normalize"]));
    assert_eq!(segments[0]["fallback"], json!("en_punctuator_unavailable"));
    assert_eq!(value["text"], json!("hello world again"));
}

#[test]
fn config_postproc_disabled_disables_file_postprocessing_and_no_postproc_still_forces_off() {
    let fx = CliFixture::new();
    let cfg_dir = fx._temp.path().join("xdg-config").join("mg-asr");
    fs::create_dir_all(&cfg_dir).unwrap();
    fs::write(
        cfg_dir.join("config.toml"),
        "version = 1\n[postproc]\nenabled = false\nnormalize = false\nenglish_punctuation = false\npersian_punctuation = false\n",
    )
    .unwrap();

    // Without --no-postproc, config enabled=false disables post-processing.
    let assert = fx
        .file_command("en")
        .args(["--format", "json"])
        .assert()
        .success();
    let value: Value = serde_json::from_slice(&assert.get_output().stdout).unwrap();
    assert_eq!(value["postprocessing"]["enabled"], json!(false));
    assert_eq!(value["postprocessing"]["stages"], json!([]));
    assert_eq!(value["text"], value["raw"]["text"]);
    assert_eq!(value["segments"][0]["stages"], json!([]));

    // --no-postproc remains an explicit forced-off override.
    let assert = fx
        .file_command("fa")
        .args(["--no-postproc", "--format", "json"])
        .assert()
        .success();
    let value: Value = serde_json::from_slice(&assert.get_output().stdout).unwrap();
    assert_eq!(value["postprocessing"]["enabled"], json!(false));
    assert_eq!(value["text"], json!("سلام دنیا كتاب"));
}

#[test]
fn no_postproc_disables_stages_and_keeps_raw_words() {
    let fx = CliFixture::new();

    let stdout = fx.success_text(&["--no-postproc"]);
    assert_eq!(stdout, b"hello world again\n");

    let assert = fx
        .file_command("en")
        .args(["--no-postproc", "--format", "json"])
        .assert()
        .success();
    let value: Value = serde_json::from_slice(&assert.get_output().stdout).unwrap();
    assert_eq!(value["postprocessing"]["enabled"], json!(false));
    assert_eq!(value["postprocessing"]["stages"], json!([]));
    assert_eq!(value["raw"]["text"], json!("hello world again"));
    assert_eq!(value["text"], value["raw"]["text"]);
    for segment in value["segments"].as_array().unwrap() {
        assert_eq!(segment["processed"], segment["raw"]);
        assert_eq!(segment["stages"], json!([]));
        assert_eq!(segment["fallback"], Value::Null);
    }
}

#[test]
fn persian_language_preserves_persian_words_and_normalizes() {
    let fx = CliFixture::new();

    let assert = fx.file_command("fa").assert().success();
    assert_eq!(assert.get_output().stdout, "سلام دنیا کتاب\n".as_bytes());

    let assert = fx
        .file_command("fa")
        .args(["--format", "json"])
        .assert()
        .success();
    let value: Value = serde_json::from_slice(&assert.get_output().stdout).unwrap();
    assert_eq!(value["language"], json!("fa"));
    assert_eq!(value["postprocessing"]["enabled"], json!(true));
    assert_eq!(value["raw"]["text"], json!("سلام دنیا كتاب"));
    assert_eq!(value["text"], json!("سلام دنیا کتاب"));
    assert_eq!(
        value["raw"]["words"],
        json!([
            {"text": "سلام", "start_ms": 0, "end_ms": 120, "join": false},
            {"text": "دنیا", "start_ms": 120, "end_ms": 240, "join": false},
            {"text": "كتاب", "start_ms": 260, "end_ms": 400, "join": false},
        ])
    );
    let segments = value["segments"].as_array().unwrap();
    assert_eq!(segments.len(), 1);
    assert_eq!(segments[0]["raw"], json!("سلام دنیا كتاب"));
    assert_eq!(segments[0]["processed"], json!("سلام دنیا کتاب"));
    assert_eq!(segments[0]["fallback"], Value::Null);
}

#[test]
fn transcript_finish_finalizes_tail_and_processes_segments_in_order() {
    let fx = CliFixture::new();
    let assert = fx
        .file_command("en")
        .env("FAKE_LISTEN_CORE_MODE", "multi")
        .args(["--format", "json"])
        .assert()
        .success();
    let value: Value = serde_json::from_slice(&assert.get_output().stdout).unwrap();

    let words = value["raw"]["words"].as_array().unwrap();
    let texts: Vec<&str> = words.iter().map(|w| w["text"].as_str().unwrap()).collect();
    assert_eq!(texts, ["first", "segment", "tail", "words"]);
    assert_eq!(value["raw"]["text"], json!("first segment tail words"));
    assert_eq!(value["text"], json!("first segment tail words"));

    let segments = value["segments"].as_array().unwrap();
    assert_eq!(segments.len(), 2);
    assert_eq!(segments[0]["index"], json!(0));
    assert_eq!(segments[0]["raw"], json!("first segment"));
    assert_eq!(segments[0]["processed"], json!("first segment"));
    assert_eq!(segments[1]["index"], json!(1));
    assert_eq!(segments[1]["raw"], json!("tail words"));
    assert_eq!(segments[1]["processed"], json!("tail words"));
}

#[test]
fn output_path_is_atomic_and_dash_writes_stdout() {
    let fx = CliFixture::new();

    let text_stdout = fx.success_text(&[]);
    let out_txt = fx.model_dir.join("out.txt");
    fs::write(&out_txt, b"stale contents that must be replaced").unwrap();

    let assert = fx
        .file_command("en")
        .arg("--output")
        .arg(&out_txt)
        .assert()
        .success();
    assert!(assert.get_output().stdout.is_empty());
    assert!(assert.get_output().stderr.is_empty());
    assert_eq!(fs::read(&out_txt).unwrap(), text_stdout);

    let assert = fx
        .file_command("en")
        .args(["--output", "-"])
        .assert()
        .success();
    assert_eq!(assert.get_output().stdout, text_stdout);

    let json_stdout = fx.success_text(&["--format", "json"]);
    let out_json = fx.model_dir.join("out.json");
    let assert = fx
        .file_command("en")
        .args(["--format", "json", "--output"])
        .arg(&out_json)
        .assert()
        .success();
    assert!(assert.get_output().stdout.is_empty());
    let written_json = fs::read(&out_json).unwrap();
    assert_eq!(written_json, json_stdout);
    assert!(written_json.ends_with(b"\n"));
    let _: Value = serde_json::from_slice(&written_json).unwrap();

    // No leftover temp files next to destination after writes.
    let leftovers: Vec<PathBuf> = fs::read_dir(&fx.model_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().ends_with(".tmp"))
        })
        .collect();
    assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
}

#[test]
fn missing_output_directory_and_bad_target_fail_cleanly() {
    let fx = CliFixture::new();
    let missing_dir = fx.model_dir.join("missing-parent");
    let target = missing_dir.join("out.txt");

    let assert = fx
        .file_command("en")
        .arg("--output")
        .arg(&target)
        .assert()
        .code(1);
    let output = assert.get_output();
    assert!(output.stdout.is_empty());
    assert!(!target.exists());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("output directory"), "stderr: {stderr}");
    assert!(stderr.contains("missing-parent"), "stderr: {stderr}");
    assert!(!missing_dir.exists());

    // Existing directory as output target fails and cleans its temporary file.
    let assert = fx
        .file_command("en")
        .arg("--output")
        .arg(&fx.model_dir)
        .assert()
        .code(1);
    assert!(assert.get_output().stdout.is_empty());
    assert!(fx.model_dir.is_dir());
    let parent = fx.model_dir.parent().unwrap();
    let temp_leftovers: Vec<_> = fs::read_dir(parent)
        .unwrap()
        .chain(fs::read_dir(&fx.model_dir).unwrap())
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .is_some_and(|name| name.to_string_lossy().ends_with(".tmp"))
        })
        .collect();
    assert!(
        temp_leftovers.is_empty(),
        "temp files left: {temp_leftovers:?}"
    );
}

#[test]
fn lang_de_and_invalid_options_exit_2() {
    let fx = CliFixture::new();

    let assert = fx.file_command("de").assert().code(2);
    let output = assert.get_output();
    assert!(output.stdout.is_empty());
    assert!(!output.stderr.is_empty());
    assert!(!String::from_utf8_lossy(&output.stderr).contains(SENTINEL));

    fx.file_command("en")
        .args(["--format", "yaml"])
        .assert()
        .code(2);
    fx.file_command("en")
        .args(["--backend", "bogus"])
        .assert()
        .code(2);
    fx.file_command("en")
        .args(["--threads", "not-a-number"])
        .assert()
        .code(2);
}

#[test]
fn missing_audio_exits_1_with_clear_error_before_backend_work() {
    let fx = CliFixture::new();
    let missing = fx.model_dir.join("does-not-exist.wav");

    // Even with native selected and no real models, missing audio is reported directly.
    let assert = fx
        .command()
        .arg("file")
        .arg(&missing)
        .args(["--lang", "en", "--backend", "native"])
        .assert()
        .code(1);
    let output = assert.get_output();
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("audio"),
        "expected audio error, got: {stderr}"
    );
    assert!(stderr.contains("does-not-exist.wav"), "stderr: {stderr}");
    assert!(!stderr.contains(SENTINEL));
    assert!(!fx.model_dir.join("child-args.log").exists());
}

#[test]
fn stderr_never_contains_transcript_sentinel_on_success_or_failure() {
    let fx = CliFixture::new();

    let assert = fx
        .file_command("en")
        .env("FAKE_LISTEN_CORE_MODE", "sentinel")
        .assert()
        .success();
    let output = assert.get_output();
    assert!(String::from_utf8_lossy(&output.stdout).contains(SENTINEL));
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains(SENTINEL),
        "transcript sentinel leaked to stderr on success"
    );

    let assert = fx
        .file_command("en")
        .env("FAKE_LISTEN_CORE_MODE", "fail")
        .assert()
        .code(1);
    let output = assert.get_output();
    assert!(output.stdout.is_empty(), "partial export leaked on failure");
    assert!(
        !output.stderr.is_empty(),
        "expected a non-transcript error on stderr"
    );
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains(SENTINEL),
        "child stderr transcript sentinel leaked to stderr on failure: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn backend_flag_overrides_env_and_forwards_session_options() {
    let fx = CliFixture::new();

    // Env selects child by default and passes language/threads/beam to child argv.
    let assert = fx
        .file_command("en")
        .env("MG_ASR_BACKEND", "child")
        .args(["--threads", "3", "--beam", "2"])
        .assert()
        .success();
    assert_eq!(assert.get_output().stdout, b"hello world again\n");
    let args_log = fs::read_to_string(fx.model_dir.join("child-args.log")).unwrap();
    let args: Vec<&str> = args_log.lines().collect();
    assert_eq!(args.len(), 5);
    assert_eq!(args[2], "en");
    assert_eq!(args[3], "3");
    assert_eq!(args[4], "2");

    // --backend child overrides MG_ASR_BACKEND=native.
    fs::remove_file(fx.model_dir.join("child-args.log")).unwrap();
    fx.file_command("en")
        .env("MG_ASR_BACKEND", "native")
        .args(["--backend", "child"])
        .assert()
        .success();
    assert!(fx.model_dir.join("child-args.log").exists());

    // --backend native overrides MG_ASR_BACKEND=child: dummy files fail native load, no child spawned.
    fs::remove_file(fx.model_dir.join("child-args.log")).unwrap();
    let assert = fx
        .file_command("en")
        .env("MG_ASR_BACKEND", "child")
        .args(["--backend", "native"])
        .assert()
        .code(1);
    assert!(!String::from_utf8_lossy(&assert.get_output().stderr).contains(SENTINEL));
    assert!(!fx.model_dir.join("child-args.log").exists());
}

#[test]
fn corrupt_explicit_english_punct_pack_still_exports_normalized_text() {
    let fx = CliFixture::new();
    let corrupt_punct = fx.model_dir.join("corrupt-en-punct");
    fs::create_dir_all(&corrupt_punct).unwrap();
    fs::write(corrupt_punct.join("model.int8.onnx"), b"not an onnx model").unwrap();
    fs::write(corrupt_punct.join("bpe.vocab"), b"not a vocab").unwrap();

    let assert = fx
        .file_command("en")
        .env("MG_ASR_EN_PUNCT_DIR", &corrupt_punct)
        .args(["--format", "json"])
        .assert()
        .success();
    let output = assert.get_output();
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains(SENTINEL),
        "sentinel leaked to stderr during corrupt punct pack fallback"
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["text"], json!("hello world again"));
    assert_eq!(
        value["segments"][0]["processed"],
        json!("hello world again")
    );
    assert_eq!(value["segments"][0]["stages"], json!(["normalize"]));
    assert_eq!(
        value["segments"][0]["fallback"],
        json!("en_punctuator_unavailable")
    );
}
